//! Event-driven account switching on unexpected 429 / usage-limit stops (`StopFailure` & `Stop`).
//!
//! Normally `limit-resume` polls Orca terminals every 120 s (`main.rs`). When a session hits a 429,
//! usage limit or usage-credits stop without a prior `prepare` warning, waiting up to two minutes
//! stalls the task. Registering `limit-resume hook` on Claude Code's `StopFailure` (and letting
//! `bg-task-guard` signal on `Stop` synthetic limit replies) starts `limit-resume react`
//! detached within milliseconds:
//!
//! 1. `hook`: reads Claude Code's `StopFailure` JSON from stdin. Outside Orca (`ORCA_TERMINAL_HANDLE`
//!    unset), or for non-limit errors (`server_error` / `overloaded`, handled by `api-watch`), exits
//!    0 in a few milliseconds. For limit / 429 / credits failures, spawns `limit-resume react`
//!    detached in its own process group.
//! 2. `react`: polls the terminal up to `WAIT` until the screen/transcript settles out of running,
//!    dismisses a limit menu with Esc if shown, verifies the session is genuinely blocked with an
//!    empty prompt box, acquires the per-session lock (`session_lock`), coordinates target load and
//!    `modelOut` across concurrent `react` calls via a short `react_lock` + `claims/` markers, and
//!    moves the session (or hands off to AG1/Codex when all Claude accounts are out).
//! 3. Markers under `react/` (`moved/`, `model-out/`, `ag1/`) record state changes without racing
//!    the 120 s pass's `state.json` rewrite; `absorb` merges them at the start of the next pass.

use crate::{ag1, log, model, now_ms, orca, prepare, route, screen_lines, Footer, Session};
use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(300);
const CLAIM_TTL_MS: i64 = 120_000;
const MARKER_KEEP_MS: i64 = 86_400_000;

/// Entry point for `limit-resume hook` (registered on Claude Code `StopFailure`).
/// Always exits cleanly so hook execution never interferes with Claude Code.
pub fn hook_cli() -> Result<()> {
    let Ok(handle) = std::env::var("ORCA_TERMINAL_HANDLE") else {
        return Ok(());
    };
    let handle = handle.trim();
    if handle.is_empty() {
        return Ok(());
    }
    let mut input = String::new();
    if std::io::stdin().take(256 * 1024).read_to_string(&mut input).is_err() {
        return Ok(());
    }
    let Ok(payload) = serde_json::from_str::<Value>(&input) else {
        return Ok(());
    };
    let Some(session) = payload["session_id"].as_str().map(str::trim).filter(|s| !s.is_empty() && !s.contains('/')) else {
        return Ok(());
    };
    if !should_react(&payload) {
        return Ok(());
    }
    spawn_react(session, handle);
    Ok(())
}

/// True when a `StopFailure` payload reports a 429, rate-limit, usage-limit, or credits exhaustion,
/// or its transcript ends on one when the payload carries no specific error type.
pub fn should_react(payload: &Value) -> bool {
    let fields: Vec<String> = ["error_type", "error", "reason", "error_message", "message"]
        .iter()
        .filter_map(|k| payload[k].as_str())
        .map(|s| s.to_lowercase())
        .collect();
    if fields.iter().any(|s| is_limit_text(s)) {
        return true;
    }
    let err_kind = payload["error_type"]
        .as_str()
        .or_else(|| payload["error"].as_str())
        .unwrap_or("")
        .to_lowercase();
    if err_kind.is_empty() || err_kind == "unknown" {
        if let Some(path) = payload["transcript_path"].as_str().filter(|p| !p.is_empty()) {
            return prepare::limit_reply_file(Path::new(path));
        }
    }
    false
}

fn is_limit_text(s: &str) -> bool {
    [
        "rate_limit",
        "rate-limit",
        "429",
        "usage_limit",
        "usage limit",
        "usage_credits",
        "usage credits",
        "billing_error",
        "credit_balance",
        "model_requires_usage_credits",
        "usage_limit_reached",
        "out of usage credits",
        "hit your ",
        "reached your ",
    ]
    .iter()
    .any(|kw| s.contains(kw))
}

fn spawn_react(session: &str, handle: &str) {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let exe = std::env::current_exe().unwrap_or_else(|_| home.join(".local/bin/limit-resume"));
    let log_file = std::fs::OpenOptions::new().create(true).append(true).open(home.join("Library/Logs/limit-resume.log"));
    let (out, err) = match log_file.and_then(|f| Ok((f.try_clone()?, f))) {
        Ok((out, err)) => (Stdio::from(out), Stdio::from(err)),
        Err(_) => (Stdio::null(), Stdio::null()),
    };
    let _ = Command::new(exe)
        .args(["react", "--session", session, "--handle", handle])
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .process_group(0)
        .spawn();
}

/// Entry point for `limit-resume react --session ID --handle H`.
pub fn run(args: &[String]) -> Result<()> {
    let usage = "usage: limit-resume react --session <id> --handle <terminal handle>";
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
    let id = arg("--session").context(usage)?;
    let handle = arg("--handle").context(usage)?;
    let started = Instant::now();
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();

    let settled = match wait_settled(&home, id, handle, started)? {
        Some(found) => found,
        None => return Ok(()),
    };
    let (s, view, sessions) = (settled.session, settled.view, settled.sessions);

    if !view.prompt_empty && !crate::suggestion::empty(handle, &view, false) {
        log(&format!("react: {} in {handle} is blocked on {}, but prompt holds a draft", s.id, s.config.display()));
        return Ok(());
    }

    let Some(_switching) = crate::session_lock(&s.id) else {
        log(&format!("react: another switch of {} is in flight, left to it", s.id));
        return Ok(());
    };
    if crate::ready::marked(&crate::ready::marker_dir(), &s.id, handle).is_some() {
        return Ok(());
    }
    if crate::newer_transcript(&home, &s).is_some() {
        return Ok(());
    }

    let list = orca(&["terminal", "list", "--limit", "1000", "--json"])?;
    let terminals = list["result"]["terminals"].as_array().cloned().unwrap_or_default();
    let Some(t) = terminals.iter().find(|t| t["handle"] == handle.as_str()) else {
        return Ok(());
    };
    let title = t["title"].as_str().unwrap_or_default();
    let limit_model = view.limit_model.or_else(|| prepare::limit_model(&s.config, &s.id));

    let dir = react_dir();
    let now = now_ms();
    let plan = plan_move(&home, &dir, &s, &sessions, limit_model, now)?;
    match plan {
        Plan::Skip(why) => {
            log(&format!("{title}: react skipped {}: {why}", s.id));
            Ok(())
        }
        Plan::Claude { target, switch, moved_prev } => {
            let res = crate::move_session(t, &s, &target, &sessions, false, switch);
            let _ = std::fs::remove_file(claims_dir(&dir).join(format!("{}.json", s.id)));
            let done_at = now_ms();
            let mut history = crate::recent_moves(&moved_prev, done_at);
            history.push(done_at);
            match res {
                Ok(new_handle) => {
                    let on_model = switch.map_or(String::new(), |m| format!(" on {m}"));
                    log(&format!(
                        "{title}: react moved {} from {} to {}{on_model} in {new_handle} ({:.1} s)",
                        s.id,
                        s.config.display(),
                        target.display(),
                        started.elapsed().as_secs_f64()
                    ));
                    let entry = json!({ "at": done_at, "from": s.config, "to": target, "title": title, "history": history, "model": switch });
                    let _ = write_marker(&moved_dir(&dir), &s.id, &entry);
                }
                Err(e) => {
                    log(&format!("{title}: react move of {} failed: {e:#}", s.id));
                    let entry = json!({ "at": done_at, "from": s.config, "to": target, "title": title, "history": history, "failed": true });
                    let _ = write_marker(&moved_dir(&dir), &s.id, &entry);
                }
            }
            Ok(())
        }
        Plan::Fallback { launch } => {
            match ag1::hand_over(t, &s, &sessions, &launch) {
                Ok((new_handle, brief)) => {
                    let done_at = now_ms();
                    log(&format!(
                        "{title}: react handed {} from {} to {} in {new_handle} ({:.1} s)",
                        s.id,
                        s.config.display(),
                        launch.label,
                        started.elapsed().as_secs_f64()
                    ));
                    let _ = write_marker(&ag1_dir(&dir), &s.id, &ag1::entry(done_at, title, &s.config, &new_handle, &brief));
                }
                Err(e) => log(&format!("{title}: react {} handover of {} failed: {e:#}", launch.label, s.id)),
            }
            Ok(())
        }
    }
}

struct Settled {
    session: Session,
    view: Footer,
    sessions: HashMap<String, Session>,
}

/// Polls until the terminal shows a stopped limit state (dismissing a limit menu if shown), or
/// returns `None` if the session recovered, is gone, or is still running past `WAIT`.
fn wait_settled(home: &Path, id: &str, handle: &str, started: Instant) -> Result<Option<Settled>> {
    let mut dismissed_menu = false;
    loop {
        let sessions = crate::sessions_by_handle(home);
        let Some(s) = sessions.get(handle).filter(|s| s.id == id) else {
            if started.elapsed() > WAIT {
                return Ok(None);
            }
            std::thread::sleep(POLL);
            continue;
        };
        let screen = orca(&["terminal", "read", "--terminal", handle, "--screen", "--json"]).ok();
        let mut lines = screen.as_ref().map(screen_lines).unwrap_or_default();
        if !dismissed_menu && crate::limit_menu(&lines) {
            let _ = orca(&["terminal", "send", "--terminal", handle, "--text", "\x1b", "--json"]);
            dismissed_menu = true;
            std::thread::sleep(Duration::from_secs(1));
            if let Ok(v) = orca(&["terminal", "read", "--terminal", handle, "--screen", "--json"]) {
                lines = screen_lines(&v);
            }
        }
        if let Some(view) = Footer::parse(&lines) {
            if !view.running {
                let transcript_blocked = prepare::limit_reply(&s.config, &s.id);
                if view.blocked || transcript_blocked {
                    let session = Session {
                        pid: s.pid,
                        handle: s.handle.clone(),
                        id: s.id.clone(),
                        cwd: s.cwd.clone(),
                        config: s.config.clone(),
                    };
                    return Ok(Some(Settled { session, view, sessions }));
                }
                log(&format!("react: {id} in {handle} settled without a limit stop, skipped"));
                return Ok(None);
            }
        }
        if started.elapsed() > WAIT {
            log(&format!("react: {id} in {handle} did not settle within {} s, left to the pass", WAIT.as_secs()));
            return Ok(None);
        }
        std::thread::sleep(POLL);
    }
}

enum Plan {
    Skip(String),
    Claude {
        target: PathBuf,
        switch: Option<&'static str>,
        moved_prev: Value,
    },
    Fallback {
        launch: ag1::Launch,
    },
}

/// Serializes only the fast quota/load/claim decision across concurrent `react` calls so parallel
/// 429s spread over distinct accounts and immediately share `modelOut`.
fn plan_move(home: &Path, dir: &Path, s: &Session, sessions: &HashMap<String, Session>, limit_model: Option<&'static str>, now: i64) -> Result<Plan> {
    let _lock = react_lock(dir)?;
    let state: Value = std::fs::read(crate::state_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| json!({}));

    let mut moved = state["moved"].as_object().cloned().unwrap_or_default();
    absorb_map(&moved_dir(dir), &mut moved, now);
    let moved_prev = moved.get(&s.id).cloned().unwrap_or(Value::Null);
    if !crate::may_move(&moved_prev, now) {
        return Ok(Plan::Skip("cooldown or daily move limit reached".into()));
    }

    let mut ag1_handed = state["ag1"].as_object().cloned().unwrap_or_default();
    absorb_map(&ag1_dir(dir), &mut ag1_handed, now);

    let mut model_out = state["modelOut"].clone();
    absorb_model_out(&model_out_dir(dir), &mut model_out, now);
    let mut model_seen = state["modelSeen"].clone();
    let mut quota = state["quota"].clone();

    let mut accounts = crate::probe_accounts(home, &mut quota, now);
    model::carry(&mut accounts, &mut model_seen, now);
    if let Some(family) = limit_model {
        let spent = vec![(s.config.clone(), family)];
        model::remember(&accounts, &spent, &mut model_out, now);
        let _ = write_model_out_marker(&model_out_dir(dir), &s.config, &model_out, now);
    }
    model::mark(&mut accounts, &model_out, now);

    let mut load = prepare::planned(prepare::load(sessions), &state["prepare"], sessions);
    let mut blocked_configs = Vec::new();
    if limit_model.is_none() {
        blocked_configs.push(s.config.clone());
    }
    for c in active_claims(&claims_dir(dir), now) {
        if c.id == s.id {
            continue;
        }
        if let Some(to) = c.to {
            *load.entry(to).or_insert(0) += 1;
        }
        if c.account_blocked && !blocked_configs.contains(&c.from) {
            blocked_configs.push(c.from);
        }
    }

    let family = prepare::model_of(&s.config, &s.id);
    let mut ranked = Vec::new();
    let mut target = None;
    for (i, tier) in route::tiers(family).iter().enumerate() {
        let exclude = route::excluded(tier, &s.config, limit_model.is_some(), &blocked_configs);
        let tier_ranked = route::rank_on(&accounts, &exclude, now, route::Work::Resume, tier.family);
        let found = match crate::pinned_target(home, &accounts) {
            Some(p) => (!exclude.contains(&p)).then_some(p),
            None => route::pick(&tier_ranked, &load).map(|a| a.home.clone()),
        };
        if i == 0 {
            ranked = tier_ranked;
        }
        if let Some(config) = found {
            target = Some((config, tier.switch));
            break;
        }
    }

    if let Some((target, switch)) = target {
        let claim = json!({
            "id": s.id,
            "from": s.config,
            "to": target,
            "accountBlocked": limit_model.is_none(),
            "at": now,
        });
        write_marker(&claims_dir(dir), &s.id, &claim)?;
        return Ok(Plan::Claude { target, switch, moved_prev });
    }

    let ag1_prev = ag1_handed.get(&s.id).cloned().unwrap_or(Value::Null);
    if !ag1::handed_recently(&ag1_prev, now) {
        if let Some(launch) = crate::fallback_launch(home, &ranked) {
            return Ok(Plan::Fallback { launch });
        }
    }
    Ok(Plan::Skip("no other account has quota left".into()))
}

struct Claim {
    id: String,
    from: PathBuf,
    to: Option<PathBuf>,
    account_blocked: bool,
}

fn active_claims(dir: &Path, now: i64) -> Vec<Claim> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for path in entries.flatten().map(|e| e.path()) {
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Some(v) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        let at = v["at"].as_i64().unwrap_or(0);
        if now - at >= CLAIM_TTL_MS {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let (Some(id), Some(from)) = (v["id"].as_str(), v["from"].as_str()) else { continue };
        out.push(Claim {
            id: id.to_string(),
            from: PathBuf::from(from),
            to: v["to"].as_str().map(PathBuf::from),
            account_blocked: v["accountBlocked"] == true,
        });
    }
    out
}

/// True when a `react` claim for `id` is currently in flight, so the 120 s pass does not race it.
pub fn in_flight(id: &str, now: i64) -> bool {
    let path = claims_dir(&react_dir()).join(format!("{id}.json"));
    let Some(v) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
        return false;
    };
    v["at"].as_i64().is_some_and(|at| now - at < CLAIM_TTL_MS)
}

/// Adopts `react` markers (`moved`, `ag1`, `modelOut`) into the pass's state maps at pass start.
pub fn absorb(moved: &mut Value, ag1_handed: &mut Value, model_out: &mut Value, now: i64) {
    let dir = react_dir();
    if let Some(m) = moved.as_object_mut() {
        absorb_map(&moved_dir(&dir), m, now);
    }
    if let Some(m) = ag1_handed.as_object_mut() {
        absorb_map(&ag1_dir(&dir), m, now);
    }
    absorb_model_out(&model_out_dir(&dir), model_out, now);
}

fn absorb_map(dir: &Path, state: &mut Map<String, Value>, now: i64) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for path in entries.flatten().map(|e| e.path()) {
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Some(id) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")) else { continue };
        let Some(marker) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        let at = marker["at"].as_i64().unwrap_or(0);
        let known = state.get(id).and_then(|e| e["at"].as_i64()).is_some_and(|have| have >= at);
        if known || now - at >= MARKER_KEEP_MS {
            let _ = std::fs::remove_file(&path);
        } else {
            state.insert(id.to_string(), marker);
        }
    }
}

fn absorb_model_out(dir: &Path, model_out: &mut Value, now: i64) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    if !model_out.is_object() {
        *model_out = json!({});
    }
    for path in entries.flatten().map(|e| e.path()) {
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Some(v) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        let at = v["at"].as_i64().unwrap_or(0);
        let (Some(config), Some(families)) = (v["config"].as_str(), v["families"].as_object()) else {
            let _ = std::fs::remove_file(&path);
            continue;
        };
        let mut kept_any = false;
        for (fam, until) in families {
            if let Some(u) = until.as_i64().filter(|u| *u > now) {
                kept_any = true;
                let existing = model_out[config][fam].as_i64().unwrap_or(0);
                if u > existing {
                    model_out[config][fam] = json!(u);
                }
            }
        }
        if !kept_any || now - at >= MARKER_KEEP_MS {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn write_model_out_marker(dir: &Path, config: &Path, model_out: &Value, now: i64) -> Result<()> {
    let key = config.to_string_lossy();
    let Some(families) = model_out[key.as_ref()].as_object() else { return Ok(()) };
    let hash = format!("{:x}", md5_like_hash(key.as_bytes()));
    write_marker(dir, &hash, &json!({ "at": now, "config": key, "families": families }))
}

fn md5_like_hash(bytes: &[u8]) -> u64 {
    // Stable FNV-1a 64-bit hash for marker filenames (one file per config directory).
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn write_marker(dir: &Path, id: &str, entry: &Value) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{id}.json.tmp"));
    std::fs::write(&tmp, serde_json::to_vec(entry)?)?;
    std::fs::rename(&tmp, dir.join(format!("{id}.json")))?;
    Ok(())
}

fn react_lock(dir: &Path) -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    std::fs::create_dir_all(dir)?;
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("react.lock"))?;
    let start = Instant::now();
    loop {
        // SAFETY: flock on an owned descriptor; released when `f` drops.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(f);
        }
        if start.elapsed() > Duration::from_secs(30) {
            anyhow::bail!("react lock held for > 30 s");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn react_dir() -> PathBuf {
    crate::state_path().with_file_name("react")
}
fn claims_dir(dir: &Path) -> PathBuf {
    dir.join("claims")
}
fn moved_dir(dir: &Path) -> PathBuf {
    dir.join("moved")
}
fn ag1_dir(dir: &Path) -> PathBuf {
    dir.join("ag1")
}
fn model_out_dir(dir: &Path) -> PathBuf {
    dir.join("model-out")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("limit-resume-react-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn should_react_filters_limit_and_429_failures_only() {
        assert!(should_react(&json!({ "hook_event_name": "StopFailure", "error_type": "rate_limit" })));
        assert!(should_react(&json!({ "hook_event_name": "StopFailure", "error": "429", "error_message": "Rate limit exceeded" })));
        assert!(should_react(&json!({ "hook_event_name": "StopFailure", "error_type": "billing_error" })));
        assert!(should_react(&json!({ "hook_event_name": "StopFailure", "error_type": "unknown", "error_message": "You're out of usage credits." })));
        assert!(!should_react(&json!({ "hook_event_name": "StopFailure", "error_type": "server_error", "error_message": "Connection lost" })));
        assert!(!should_react(&json!({ "hook_event_name": "StopFailure", "error_type": "overloaded" })));
        assert!(!should_react(&json!({ "hook_event_name": "StopFailure" })));

        let d = dir("transcript");
        std::fs::create_dir_all(&d).unwrap();
        let t = d.join("t.jsonl");
        std::fs::write(&t, r#"{"type":"assistant","apiError":"usage_limit_reached","message":{"model":"<synthetic>","content":[]}}"#).unwrap();
        assert!(should_react(&json!({ "hook_event_name": "StopFailure", "error_type": "unknown", "transcript_path": t })));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn active_claims_expire_and_markers_absorb_once() {
        let d = dir("markers");
        let claims = claims_dir(&d);
        write_marker(&claims, "s1", &json!({ "id": "s1", "from": "/h/cc3", "to": "/h/cc6", "accountBlocked": true, "at": 190_000 })).unwrap();
        write_marker(&claims, "old", &json!({ "id": "old", "from": "/h/cc3", "to": "/h/cc2", "accountBlocked": true, "at": 1_000 })).unwrap();
        let active = active_claims(&claims, 200_000);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, "s1");
        assert!(!claims.join("old.json").exists(), "expired claim removed");

        let moved_d = moved_dir(&d);
        write_marker(&moved_d, "s1", &json!({ "at": 5_000, "from": "/h/cc3", "to": "/h/cc6" })).unwrap();
        let mut state = Map::new();
        absorb_map(&moved_d, &mut state, 6_000);
        assert_eq!(state["s1"]["to"], "/h/cc6");
        assert!(moved_d.join("s1.json").exists(), "kept until next pass writes state");
        absorb_map(&moved_d, &mut state, 7_000);
        assert!(!moved_d.join("s1.json").exists(), "removed once state already holds it");

        let mut model_out = Value::Null;
        let mo_d = model_out_dir(&d);
        write_model_out_marker(&mo_d, Path::new("/h/cc3"), &json!({ "/h/cc3": { "fable": 50_000 } }), 6_000).unwrap();
        absorb_model_out(&mo_d, &mut model_out, 7_000);
        assert_eq!(model_out["/h/cc3"]["fable"], 50_000);
        absorb_model_out(&mo_d, &mut model_out, 60_000);
        assert!(!mo_d.exists() || std::fs::read_dir(&mo_d).unwrap().count() == 0);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
