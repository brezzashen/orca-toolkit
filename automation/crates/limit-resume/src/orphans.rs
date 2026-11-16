//! Hands a Claude Code session running in an orphaned Orca terminal over to a new visible tab.
//!
//! Orca can re-spawn a pane, or fail to adopt a created one, and keep the PTY as an orphan: the
//! process runs, `orca terminal list` reports `orphaned: true` and a `pty:` tab id, and no tab
//! shows it. The user often opens the same session again in a visible tab, so two processes
//! write one transcript and each misses the other's turns.
//!
//! An orphan is handed over once it stayed orphaned for `GRACE_MS` and its turn is done with an
//! empty prompt. Every other live process on the same session id (its twins) must be idle too:
//! a busy twin or a draft waits for a later pass. Then all of them get `/exit`, their panes close,
//! and a new tab runs `claude --resume <id>` under the account the user's visible twin used, so
//! the new tab loads the transcript. Two writers leave the transcript forked, and `--resume`
//! follows the `leafUuid` of the last `last-prompt` record, which each process writes when it
//! exits; so the visible twin exits last and the new tab continues the branch the user saw. Each
//! stopped pane's last screen is also saved under `handoff/`, the other branch's last reply included.

use crate::{close_old, live_sessions, log, orca, sh_quote, wait_exit, Footer, Session};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::process::Command;
use std::time::Duration;

/// How long a terminal must stay orphaned before it is handed over; a create that Orca adopts late
/// is orphaned only for seconds.
const GRACE_MS: i64 = 10 * 60_000;
/// One handover per session in this window, so a new tab that comes out orphaned again does not loop.
const RETRY_MS: i64 = 30 * 60_000;
const KEEP_MS: i64 = 86_400_000;

/// One pass. `seen` maps `handle#incarnation` to its first orphaned sighting, `handed` maps a
/// session id to its last handover; both are returned updated for the state file.
pub fn pass(terminals: &[Value], seen: &Value, handed: &mut Value, now: i64, dry_run: bool) -> Value {
    let sessions = live_sessions(&home());
    let mut next = serde_json::Map::new();
    for t in terminals.iter().filter(|t| t["orphaned"] == true && t["agentIdentity"] == "claude") {
        let handle = t["handle"].as_str().unwrap_or_default();
        let key = format!("{handle}#{}", t["incarnationId"].as_str().unwrap_or_default());
        let prev = &seen[&key];
        let first = prev["firstSeen"].as_i64().unwrap_or(now);
        let mut entry = json!({ "firstSeen": first, "title": t["title"] });
        let reason = if now - first < GRACE_MS {
            None
        } else {
            match ready(t, terminals, &sessions, handed, now) {
                Err(why) => Some(why),
                Ok(plan) if dry_run => Some(format!("would hand over {} to a new tab (DRY_RUN)", plan.id)),
                Ok(plan) => {
                    let title = t["title"].as_str().unwrap_or_default();
                    match hand_over(&plan) {
                        Ok(new_handle) => {
                            log(&format!("{title}: handed orphan {handle} ({}) to {new_handle}", plan.id));
                            handed[&plan.id] = json!({ "at": now, "from": handle, "to": new_handle, "title": title });
                            continue;
                        }
                        Err(e) => Some(format!("handover of {} failed: {e:#}", plan.id)),
                    }
                }
            }
        };
        // Log a waiting reason only when it changes, not every two minutes.
        if let Some(why) = reason {
            if prev["reason"].as_str() != Some(&why) {
                log(&format!("{}: orphan {handle}: {why}", t["title"].as_str().unwrap_or_default()));
            }
            entry["reason"] = json!(why);
        }
        next.insert(key, entry);
    }
    if let Some(m) = handed.as_object_mut() {
        m.retain(|_, v| v["at"].as_i64().is_some_and(|at| now - at < KEEP_MS));
    }
    Value::Object(next)
}

/// Hands one orphan over now, without the grace period (`limit-resume handoff <handle>`).
pub fn hand_over_now(handle: &str) -> Result<String> {
    let list = orca(&["terminal", "list", "--limit", "1000", "--json"])?;
    let terminals = list["result"]["terminals"].as_array().cloned().unwrap_or_default();
    let t = terminals.iter().find(|t| t["handle"] == handle).context("no such Orca terminal")?;
    if t["orphaned"] != true {
        bail!("{handle} is not orphaned");
    }
    let sessions = live_sessions(&home());
    let plan = ready(t, &terminals, &sessions, &json!({}), crate::now_ms()).map_err(anyhow::Error::msg)?;
    hand_over(&plan)
}

/// What a handover stops and what it starts.
struct Plan<'a> {
    id: String,
    /// The orphan first, then its twins: (terminal handle, process).
    stop: Vec<(String, &'a Session)>,
    config: std::path::PathBuf,
    cwd: String,
    worktree: String,
    title: String,
    skip_permissions: bool,
}

/// The handover plan when the orphan and all its twins are idle, else why it must wait.
fn ready<'a>(t: &Value, terminals: &[Value], sessions: &'a [Session], handed: &Value, now: i64) -> Result<Plan<'a>, String> {
    let handle = t["handle"].as_str().unwrap_or_default();
    let s = sessions
        .iter()
        .find(|s| s.handle.as_deref() == Some(handle))
        .ok_or("no live Claude session registered for it")?;
    if handed[&s.id]["at"].as_i64().is_some_and(|at| now - at < RETRY_MS) {
        return Err(format!("{} was handed over less than {} min ago", s.id, RETRY_MS / 60_000));
    }
    idle(handle)?;
    let mut stop = vec![(handle.to_string(), s)];
    let mut visible: Option<(&Value, &Session)> = None;
    for twin in sessions.iter().filter(|o| o.id == s.id && o.pid != s.pid) {
        let h = twin.handle.as_deref().ok_or_else(|| format!("twin pid {} runs outside Orca", twin.pid))?;
        let tt = terminals.iter().find(|x| x["handle"] == h).ok_or_else(|| format!("twin {h} is not listed"))?;
        idle(h).map_err(|why| format!("twin {h}: {why}"))?;
        if tt["orphaned"] != true {
            visible = Some((tt, twin));
        }
        stop.push((h.to_string(), twin));
    }
    // The last exit's `last-prompt` picks the resumed branch: orphans first, visible twins last.
    stop.sort_by_key(|(h, _)| terminals.iter().any(|x| x["handle"] == h.as_str() && x["orphaned"] != true));
    // The visible twin is the copy the user works in, so its account and title win.
    let (owner_t, owner) = visible.unwrap_or((t, s));
    let raw = owner_t["title"].as_str().or(t["title"].as_str()).unwrap_or_default();
    Ok(Plan {
        id: s.id.clone(),
        config: owner.config.clone(),
        cwd: owner.cwd.clone(),
        worktree: owner_t["worktreePath"].as_str().filter(|p| !p.is_empty()).unwrap_or(&owner.cwd).to_string(),
        title: raw.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '[').trim().to_string(),
        skip_permissions: stop.iter().any(|(_, p)| argv(p.pid).contains("--dangerously-skip-permissions")),
        stop,
    })
}

/// Ok when the terminal shows a finished turn, no background task and an empty prompt.
pub(crate) fn idle(handle: &str) -> Result<(), String> {
    let screen = orca(&["terminal", "read", "--terminal", handle, "--screen", "--json"]).map_err(|e| format!("read failed: {e:#}"))?;
    let lines: Vec<String> = screen["result"]["terminal"]["tail"]
        .as_array()
        .map(|a| a.iter().filter_map(|l| l.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let view = Footer::parse(&lines).ok_or("no prompt box on screen")?;
    if view.blocked {
        return Err("blocked on a usage limit".into());
    }
    if !view.done {
        return Err("turn still running".into());
    }
    // `relieve` lands here too: a dim suggestion in the old tab must not keep it open.
    if !crate::suggestion::empty(handle, &view, std::env::var("DRY_RUN").is_ok_and(|v| v == "1")) {
        return Err("prompt holds a draft".into());
    }
    Ok(())
}

fn hand_over(plan: &Plan) -> Result<String> {
    for (h, _) in &plan.stop {
        save_screen(h, &plan.id);
    }
    // Two writers on one transcript fork it, so every process stops before the resume.
    for (h, p) in &plan.stop {
        // Ctrl-U clears stray input first; "j/exit" once ran as a prompt and became a new turn.
        orca(&["terminal", "send", "--terminal", h, "--text", "\u{15}", "--json"])?;
        std::thread::sleep(Duration::from_millis(300));
        orca(&["terminal", "send", "--terminal", h, "--text", "/exit", "--enter", "--json"])?;
        if !wait_exit(p.pid, Duration::from_secs(20)) {
            // SAFETY: plain signal delivery to a pid read from the session registry.
            unsafe { libc::kill(p.pid, libc::SIGTERM) };
            if !wait_exit(p.pid, Duration::from_secs(10)) {
                bail!("pid {} in {h} did not exit", p.pid);
            }
        }
    }
    for (h, _) in &plan.stop {
        close_old(h);
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
    // The session keeps its model when the profile's default has since changed to another one.
    let cmd = format!(
        "{} && cd {} && command claude{}{} --resume {}",
        crate::route::config_env(&home, &plan.config),
        sh_quote(&plan.cwd),
        if plan.skip_permissions { " --dangerously-skip-permissions" } else { "" },
        crate::model::flag(crate::prepare::model_id(&plan.config, &plan.id).as_deref(), None, &plan.config),
        plan.id
    );
    let selector = format!("path:{}", plan.worktree);
    let (new_handle, pty) = crate::resume_tab::create(&selector, &plan.title, &cmd, &plan.id)?;
    crate::accept_trust(&new_handle);
    if still_orphaned(&new_handle, &pty) {
        log(&format!("{new_handle}: Orca did not adopt the new tab; a later pass retries after {} min", RETRY_MS / 60_000));
    }
    Ok(new_handle)
}

/// `orca terminal create` falls back to a background handle when the UI cannot adopt it. A tab
/// that adopts the PTY later may list it under another handle, so the PTY id matches too.
fn still_orphaned(handle: &str, pty: &str) -> bool {
    for _ in 0..5 {
        std::thread::sleep(Duration::from_secs(2));
        let Ok(list) = orca(&["terminal", "list", "--limit", "1000", "--json"]) else { continue };
        let terminals = list["result"]["terminals"].as_array().cloned().unwrap_or_default();
        let ours = |t: &&Value| t["handle"] == handle || (!pty.is_empty() && t["ptyId"] == pty);
        if terminals.iter().filter(ours).any(|t| t["orphaned"] != true) {
            return false;
        }
    }
    true
}

/// Keeps the pane's last screen, which may hold a reply the resumed branch does not.
fn save_screen(handle: &str, id: &str) {
    let Ok(screen) = orca(&["terminal", "read", "--terminal", handle, "--screen", "--json"]) else { return };
    let text: Vec<&str> = screen["result"]["terminal"]["tail"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let path = crate::state_path().with_file_name("handoff").join(format!("{id}-{handle}.txt"));
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match std::fs::write(&path, text.join("\n")) {
        Ok(()) => log(&format!("{handle}: last screen saved to {}", path.display())),
        Err(e) => log(&format!("{handle}: saving the last screen failed: {e}")),
    }
}

fn argv(pid: i32) -> String {
    Command::new("/bin/ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

fn home() -> std::path::PathBuf {
    std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default()
}

