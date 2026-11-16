//! The API-stall watchdog: `limit-resume api-watch`, one pass run every 15 s by
//! `~/Library/LaunchAgents/com.example.api-stall-watch.plist`.
//!
//! Claude Code ends a turn on "API Error: Connection lost mid-response" (and the other transient
//! errors in `api_error`) and then idles until someone types. Each pass reads the transcript of
//! every live Claude session. One that has ended on such an error for `GRACE_MS`, runs in an Orca
//! Claude terminal and shows an empty prompt box gets one helper tab in the same worktree, titled
//! `续接·<title>`, which runs `limit-resume api-continue` (`api_continue`): the helper continues the
//! task in the stalled tab and closes itself once the model answers.
//!
//! One helper per error, at most `MAX_PER_SESSION` per session in `WINDOW_MS`, `MAX_RUNNING` at
//! once (a network outage stalls every session together). Errors older than `MAX_AGE_MS` are left
//! alone. A helper that reported success but whose tab is still listed is closed here. State lives
//! in `api-watch.json` beside limit-resume's own state; helper results in `api-jobs/`.

use crate::api_continue::jobs_dir;
use crate::api_error::{self, Stall};
use crate::{log, now_ms, orca, screen_lines, sh_quote, Footer};
use anyhow::Result;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

const GRACE_MS: i64 = 20_000;
const MAX_AGE_MS: i64 = 30 * 60_000;
const MAX_RUNNING: usize = 3;
const MAX_PER_SESSION: usize = 6;
const WINDOW_MS: i64 = 6 * 3_600_000;
/// Longer than a helper's worst case: three sends, each waiting up to 10 min, plus backoff.
const JOB_TIMEOUT_MS: i64 = 40 * 60_000;
const KEEP_MS: i64 = 86_400_000;

/// A live session whose transcript ends on a transient API error.
struct Stalled {
    pid: i32,
    id: String,
    cwd: String,
    stall: Stall,
}

pub fn pass() -> Result<()> {
    let Some(_lock) = lock() else { return Ok(()) };
    let dry_run = std::env::var("DRY_RUN").is_ok_and(|v| v == "1");
    let now = now_ms();
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let path = crate::state_path().with_file_name("api-watch.json");
    let state: Value = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| json!({}));
    let mut jobs = state["jobs"].as_object().cloned().unwrap_or_default();
    let mut history = state["history"].as_object().cloned().unwrap_or_default();

    let stalled = find_stalled(&home, now);
    let running = jobs.values().any(|j| j["state"] == "running");
    if stalled.is_empty() && !running {
        return save(&path, jobs, history, now);
    }
    let list = orca(&["terminal", "list", "--limit", "1000", "--json"])?;
    let terminals = list["result"]["terminals"].as_array().cloned().unwrap_or_default();
    let listed = |h: &str| terminals.iter().any(|t| t["handle"] == h);
    refresh(&mut jobs, now, &listed);

    for s in stalled {
        if jobs.contains_key(&s.stall.uuid) || now - s.stall.at_ms < GRACE_MS {
            continue;
        }
        let Some(handle) = crate::env_of(s.pid, "ORCA_TERMINAL_HANDLE") else { continue };
        let Some(t) = terminals.iter().find(|t| t["handle"] == handle.as_str() && t["agentIdentity"] == "claude") else { continue };
        let title = t["title"].as_str().unwrap_or_default().to_string();
        let recent: Vec<Value> = history.get(&s.id).and_then(Value::as_array).cloned().unwrap_or_default();
        let job = |state: &str| json!({ "state": state, "session": s.id, "target": handle, "title": title, "opened": now });
        if recent.len() >= MAX_PER_SESSION {
            log(&format!("{title}: stopped on \"{}\" but had {} helpers in 6 h, left alone", s.stall.text, recent.len()));
            jobs.insert(s.stall.uuid.clone(), job("capped"));
            continue;
        }
        if jobs.values().filter(|j| j["state"] == "running").count() >= MAX_RUNNING {
            continue;
        }
        let Ok(screen) = orca(&["terminal", "read", "--terminal", &handle, "--screen", "--json"]) else { continue };
        let Some(view) = Footer::parse(&screen_lines(&screen)) else { continue };
        if view.blocked || !crate::suggestion::empty(&handle, &view, dry_run) {
            log(&format!("{title}: stopped on an API error but the prompt holds a draft or a limit, left alone"));
            jobs.insert(s.stall.uuid.clone(), job("skipped"));
            continue;
        }
        if dry_run {
            log(&format!("{title}: would open a helper tab after \"{}\" (DRY_RUN)", s.stall.text));
            jobs.insert(s.stall.uuid.clone(), job("dry-run"));
            continue;
        }
        let worktree = t["worktreePath"].as_str().filter(|p| !p.is_empty()).unwrap_or(&s.cwd);
        match open_helper(worktree, &title, &handle, &s) {
            Ok(helper) => {
                log(&format!("{title}: stopped on \"{}\", opened helper {helper}", s.stall.text));
                let mut entry = job("running");
                entry["helper"] = json!(helper);
                jobs.insert(s.stall.uuid.clone(), entry);
                let mut times = recent;
                times.push(json!(now));
                history.insert(s.id.clone(), json!(times));
            }
            Err(e) => log(&format!("{title}: helper tab not opened: {e:#}")),
        }
    }
    save(&path, jobs, history, now)
}

/// Every live session of every account whose transcript ends on a fresh transient API error.
fn find_stalled(home: &Path, now: i64) -> Vec<Stalled> {
    let mut out = Vec::new();
    for config in crate::configs(home) {
        let Ok(dir) = std::fs::read_dir(config.join("sessions")) else { continue };
        for entry in dir.flatten() {
            let Some(v) = std::fs::read(entry.path()).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
            let (Some(pid), Some(id)) = (v["pid"].as_i64(), v["sessionId"].as_str()) else { continue };
            if !crate::alive(pid as i32) {
                continue;
            }
            let Some(transcript) = crate::transcript_paths(&config, id).into_iter().find(|p| p.extension().is_some_and(|e| e == "jsonl")) else { continue };
            if modified_ms(&transcript).is_none_or(|m| now - m > MAX_AGE_MS) {
                continue;
            }
            if let Some(stall) = api_error::stall(&transcript).filter(|s| now - s.at_ms < MAX_AGE_MS) {
                let cwd = v["cwd"].as_str().unwrap_or_default().to_string();
                out.push(Stalled { pid: pid as i32, id: id.to_string(), cwd, stall });
            }
        }
    }
    out
}

fn modified_ms(path: &Path) -> Option<i64> {
    let m = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(m.duration_since(UNIX_EPOCH).ok()?.as_millis() as i64)
}

/// Opens the helper tab beside the stalled one; returns its handle.
fn open_helper(worktree: &str, title: &str, target: &str, s: &Stalled) -> Result<String> {
    let exe = std::env::current_exe()?;
    let cmd = format!(
        "{} api-continue --target {} --session {} --error {}",
        sh_quote(&exe.to_string_lossy()),
        sh_quote(target),
        sh_quote(&s.id),
        sh_quote(&s.stall.uuid)
    );
    let short: String = title.chars().take(16).collect();
    let (helper, held) = crate::resume_tab::create_new(&format!("path:{worktree}"), &format!("续接·{short}"), &cmd)?;
    // Same-title records stay aside until the helper's shell is past its reopen hook.
    std::thread::sleep(Duration::from_secs(3));
    drop(held);
    Ok(helper)
}

/// Takes each running job's result from its helper and closes a finished helper's leftover tab.
fn refresh(jobs: &mut Map<String, Value>, now: i64, listed: &dyn Fn(&str) -> bool) {
    for (uuid, job) in jobs.iter_mut().filter(|(_, j)| j["state"] == "running") {
        let report: Value = std::fs::read(jobs_dir().join(format!("{uuid}.json")))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let helper = job["helper"].as_str().unwrap_or_default().to_string();
        let title = job["title"].as_str().unwrap_or_default().to_string();
        match report["state"].as_str() {
            Some(state @ ("done" | "failed")) => {
                log(&format!("{title}: helper {state}: {}", report["detail"].as_str().unwrap_or_default()));
                job["state"] = json!(state);
                if state == "done" && listed(&helper) {
                    let _ = orca(&["terminal", "close", "--terminal", &helper, "--tab", "--json"]);
                }
            }
            _ if now - job["opened"].as_i64().unwrap_or(now) > JOB_TIMEOUT_MS => {
                log(&format!("{title}: helper {helper} gave no result in {} min", JOB_TIMEOUT_MS / 60_000));
                job["state"] = json!("timeout");
            }
            _ if !listed(&helper) && report.is_null() => {
                log(&format!("{title}: helper {helper} closed before it started"));
                job["state"] = json!("lost");
            }
            _ => {}
        }
    }
}

fn save(path: &Path, mut jobs: Map<String, Value>, mut history: Map<String, Value>, now: i64) -> Result<()> {
    jobs.retain(|_, j| j["state"] == "running" || now - j["opened"].as_i64().unwrap_or(0) < KEEP_MS);
    for times in history.values_mut() {
        if let Some(a) = times.as_array_mut() {
            a.retain(|t| t.as_i64().is_some_and(|t| now - t < WINDOW_MS));
        }
    }
    history.retain(|_, t| t.as_array().is_some_and(|a| !a.is_empty()));
    if let Ok(dir) = std::fs::read_dir(jobs_dir()) {
        for f in dir.flatten() {
            if modified_ms(&f.path()).is_some_and(|m| now - m > 7 * KEEP_MS) {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&json!({ "jobs": jobs, "history": history }))?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Exclusive non-blocking lock for one pass, separate from the main pass's lock.
fn lock() -> Option<std::fs::File> {
    use std::os::fd::AsRawFd;
    let path = crate::state_path().with_file_name("api-watch.lock");
    std::fs::create_dir_all(path.parent()?).ok()?;
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).ok()?;
    // SAFETY: flock on a descriptor we own; released when `f` drops.
    (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finished_helper_is_recorded_and_a_silent_one_times_out() {
        let mut jobs = Map::new();
        let now = 10 * JOB_TIMEOUT_MS;
        jobs.insert("old".into(), json!({ "state": "running", "helper": "term_h", "opened": now - JOB_TIMEOUT_MS - 1 }));
        jobs.insert("new".into(), json!({ "state": "running", "helper": "term_n", "opened": now - 1000 }));
        jobs.insert("gone".into(), json!({ "state": "running", "helper": "term_g", "opened": now - 1000 }));
        refresh(&mut jobs, now, &|h| h != "term_g");
        assert_eq!(jobs["old"]["state"], "timeout");
        assert_eq!(jobs["new"]["state"], "running");
        assert_eq!(jobs["gone"]["state"], "lost");
    }
}
