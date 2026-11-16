//! `limit-resume ready`: switches a warned session the moment its turn ends, instead of at the
//! next pass.
//!
//! The pass runs every two minutes and switches sessions one after another, so on 2026-11-10 a
//! session that had ended its turn on `HANDOFF-PENDING` waited 18 to 163 s for its successor
//! (8 handoffs), although the switch itself takes a few seconds. Claude Code's Stop hook
//! (`bg-task-guard`) now starts this command, detached, when a turn's last line is the marker.
//!
//! The hook is only a signal: another Stop hook may still block that stop, and the hook cannot
//! see the terminal. So this command applies the pass's own gates (`prepare::attempt`) to the
//! one session, polling for up to `WAIT` until the screen shows the finished turn. Anything it
//! cannot switch (no room, quota fine again, a draft in the prompt box) is left to the pass,
//! which nudges or switches as before.
//!
//! It runs beside the pass and beside other `ready` processes, without the pass lock:
//!
//! - `session_lock` lets one of them switch a session at a time.
//! - The pass rewrites the state file from the copy it read at its start, so this command never
//!   writes it. Every switch is recorded as a marker, `switched/<session id>.json`, holding the
//!   state entry. The pass adopts markers at its start (`absorb`), and `prepare::attempt` checks
//!   the marker under the session lock, so neither a pass in flight nor a `ready` that read the
//!   state file before a pass wrote it switches the session again.
//! - A marker lost to a crash is covered by `prepare::switch`, which refuses when another
//!   account already holds a newer transcript of the session.
//! - The target account is the one the warning planned inside the pass (`plan`), so concurrent
//!   switches do not pile onto one account.

use crate::prepare::{self, Mode};
use crate::{log, now_ms, orca, screen_lines, Footer};
use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long the finished turn may take to show on screen after the Stop hook fired. Past it the
/// stop was blocked or a background task still runs, and the pass takes the session.
const WAIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(300);
const KEEP_MS: i64 = 86_400_000;

pub fn marker_dir() -> PathBuf {
    crate::state_path().with_file_name("switched")
}

pub fn run(args: &[String]) -> Result<()> {
    let usage = "usage: limit-resume ready --session <id> --handle <terminal handle>";
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
    let id = arg("--session").context(usage)?;
    let handle = arg("--handle").context(usage)?;
    let start = Instant::now();
    let state = read_state();
    let entry = state["prepare"][id.as_str()].clone();
    // Only a session the pass warned (or `limit-resume prepare` asked) hands off here.
    if entry["phase"] != "warned" {
        return Ok(());
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let sessions = crate::sessions_by_handle(&home);
    let Some(s) = sessions.get(handle.as_str()).filter(|s| &s.id == id) else { return Ok(()) };
    let view = loop {
        let view = orca(&["terminal", "read", "--terminal", handle, "--screen", "--json"]).ok().and_then(|v| Footer::parse(&screen_lines(&v)));
        match view {
            Some(v) if v.done && !v.blocked => break v,
            _ if start.elapsed() > WAIT => {
                log(&format!("ready: {id} in {handle} shows no finished turn after {} s, left to the pass", WAIT.as_secs()));
                return Ok(());
            }
            _ => std::thread::sleep(POLL),
        }
    };
    let list = orca(&["terminal", "list", "--limit", "1000", "--json"])?;
    let terminals = list["result"]["terminals"].as_array().cloned().unwrap_or_default();
    let Some(t) = terminals.iter().find(|t| t["handle"] == handle.as_str()) else { return Ok(()) };
    let (_, accounts) = crate::probed(&home)?;
    let Some(acct) = accounts.iter().find(|a| a.home == s.config) else { return Ok(()) };
    let mut load = prepare::planned(prepare::load(&sessions), &state["prepare"], &sessions);
    let title = t["title"].as_str().unwrap_or_default();
    match prepare::attempt(t, &view, s, acct, &accounts, &mut load, &entry, now_ms(), Mode::Fast) {
        Some(next) if next["phase"] != "warned" => {
            log(&format!("{title}: ready switched {id} {:.1} s after its turn ended", start.elapsed().as_secs_f64()));
        }
        _ => log(&format!("{title}: ready did not switch {id}, left to the pass")),
    }
    Ok(())
}

/// The pass writes the state file in place, so a read may land mid-write; a few retries cover it.
fn read_state() -> Value {
    for _ in 0..5 {
        if let Some(v) = std::fs::read(crate::state_path()).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
            return v;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Value::Null
}

/// Records `entry`, the state of a session `ready` switched, for the pass to adopt.
pub fn mark(dir: &Path, id: &str, entry: &Value) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{id}.json.tmp"));
    std::fs::write(&tmp, serde_json::to_vec(entry)?)?;
    std::fs::rename(&tmp, dir.join(format!("{id}.json")))?;
    Ok(())
}

/// The marker of `id` when it records a switch away from terminal `old`.
pub fn marked(dir: &Path, id: &str, old: &str) -> Option<Value> {
    let entry: Value = serde_json::from_slice(&std::fs::read(dir.join(format!("{id}.json"))).ok()?).ok()?;
    (entry["old"] == old).then_some(entry)
}

/// Adopts the markers into the pass's `state`. A marker is newer than the entry it replaces
/// exactly until a pass has written it to the state file: entries carry the start time of the
/// pass that wrote them, and every pass that starts after a marker adopts it first. So a marker
/// no newer than its entry is already in the state file (or superseded by a later warning) and
/// is removed.
pub fn absorb(dir: &Path, state: &mut Map<String, Value>, now: i64) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for path in entries.flatten().map(|e| e.path()) {
        let Some(id) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")) else { continue };
        let Some(marker) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        let at = marker["at"].as_i64().unwrap_or(0);
        let known = state.get(id).and_then(|e| e["at"].as_i64()).is_some_and(|have| have >= at);
        if known || now - at >= KEEP_MS {
            let _ = std::fs::remove_file(&path);
        } else {
            state.insert(id.to_string(), marker);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("limit-resume-ready-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_marker_is_adopted_once_and_removed_when_the_state_file_holds_it() {
        let dir = dir("absorb");
        let switched = json!({ "phase": "switched", "at": 2_000, "old": "term_old", "successor": "term_new", "to": "/h/cc7" });
        mark(&dir, "sid", &switched).unwrap();
        assert_eq!(marked(&dir, "sid", "term_old"), Some(switched.clone()));
        assert_eq!(marked(&dir, "sid", "term_other"), None, "a marker of an earlier terminal does not cover this one");
        assert_eq!(marked(&dir, "none", "term_old"), None);

        // The pass read its state before the switch: the entry is still the warning.
        let mut state = json!({ "sid": { "phase": "warned", "at": 1_000 } }).as_object().cloned().unwrap();
        absorb(&dir, &mut state, 3_000);
        assert_eq!(state["sid"], switched);
        assert!(dir.join("sid.json").exists(), "kept until a pass has written the state file");

        // The next pass reads the entry back from the state file: the marker has done its work.
        absorb(&dir, &mut state, 4_000);
        assert_eq!(state["sid"], switched);
        assert!(!dir.join("sid.json").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stale_marker_never_replaces_a_newer_entry() {
        let dir = dir("stale");
        mark(&dir, "sid", &json!({ "phase": "switched", "at": 2_000, "old": "term_old", "successor": "term_new" })).unwrap();
        // The successor was warned again later; the old marker must not undo that.
        let warned = json!({ "phase": "warned", "at": 9_000 });
        let mut state = json!({ "sid": warned }).as_object().cloned().unwrap();
        absorb(&dir, &mut state, 10_000);
        assert_eq!(state["sid"], warned);
        assert!(!dir.join("sid.json").exists());

        // A session the state file no longer lists (pruned) still gets its marker, unless it aged out.
        mark(&dir, "gone", &json!({ "phase": "switched", "at": 5_000, "old": "t", "successor": "n" })).unwrap();
        let mut empty = Map::new();
        absorb(&dir, &mut empty, 6_000);
        assert_eq!(empty["gone"]["phase"], "switched");
        let mut empty = Map::new();
        absorb(&dir, &mut empty, 5_000 + KEEP_MS);
        assert!(empty.is_empty() && !dir.join("gone.json").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
