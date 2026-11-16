//! Backstop over the backstops: `limit-resume takeover`, run every ten minutes by
//! `~/Library/LaunchAgents/com.example.takeover-watch.plist`. It checks three outcomes that the
//! regular pass, `worktrees` and the repository's residue-watch sweep should already have settled,
//! and hands whatever is still open to a new Orca tab on `TAKEOVER_ACCOUNT` (default `work`,
//! cc2; the top-ranked account from `route` when that one has no quota left) started with
//! `--remote-control`, so claude.ai/code lists the takeover too:
//!
//! 1. push: a checkout of an Orca repo (main or linked) whose HEAD carries commits on no remote,
//!    the newest committed more than `PUSH_STALE_MS` ago.
//! 2. worktrees: a linked worktree no live agent owns (the `worktrees` ownership test), idle for
//!    `WORKTREE_STALE_MS`, an hour past the reaper's own threshold.
//! 3. limits: a terminal the regular pass has listed as blocked on a usage limit for
//!    `LIMIT_STALE_MS`. Its session moves to the takeover account through `move_session`, with
//!    Remote Control on. A stale `state.json` (the regular pass stopped running) is reported.
//!
//! Push and worktree findings of one repository share one takeover tab. A repository gets a new
//! tab only when its previous takeover tab is gone, and then only for a changed finding set or
//! after `RESPAWN_MS`, at most `MAX_REPO_TAKEOVERS` a day. A session moves here at most
//! `MAX_LIMIT_TAKEOVERS` a day. Anything that cannot be handed over (the takeover account itself
//! is limited, a draft in the prompt) is logged and shown as a notification once per finding.
//!
//! The pass holds the regular pass's lock, so a move never races it, and skips the my-repo
//! repository while a residue-watch sweep is running there. `TAKEOVER_SKIP_REPOS` (colon-separated paths)
//! leaves repositories out; `DRY_RUN=1` reports without acting.

use crate::{log, orca, route, sh_quote, worktrees, Footer};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const PUSH_STALE_MS: i64 = 60 * 60_000;
const WORKTREE_STALE_MS: i64 = worktrees::IDLE_MS + 60 * 60_000;
const LIMIT_STALE_MS: i64 = 20 * 60_000;
const PASS_STALE_MS: i64 = 15 * 60_000;
const RESPAWN_MS: i64 = 6 * 3_600_000;
const DAY_MS: i64 = 86_400_000;
const MAX_REPO_TAKEOVERS: usize = 4;
const MAX_LIMIT_TAKEOVERS: usize = 2;
const DEFAULT_ACCOUNT: &str = "work";

pub fn run() -> Result<()> {
    let Some(_lock) = crate::lock() else {
        log("takeover: a limit-resume pass holds the lock, skipped");
        return Ok(());
    };
    let dry_run = std::env::var("DRY_RUN").is_ok_and(|v| v == "1");
    let now = crate::now_ms();
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let path = state_path();
    let mut state: Value = read_json(&path).unwrap_or_else(|| json!({}));
    let mut notes = Notes { prev: state["notes"].take(), next: serde_json::Map::new() };

    let list = orca(&["terminal", "list", "--limit", "1000", "--json"])?;
    let terminals = list["result"]["terminals"].as_array().cloned().unwrap_or_default();
    let live: HashSet<&str> = terminals.iter().filter_map(|t| t["handle"].as_str()).collect();

    let key = std::env::var("TAKEOVER_ACCOUNT").ok().filter(|k| !k.is_empty()).unwrap_or_else(|| DEFAULT_ACCOUNT.into());
    let mut regular: Value = read_json(&crate::state_path()).unwrap_or_else(|| json!({}));
    let quota = regular["quota"].clone();
    // Probed once, and only when something is due for a takeover.
    let mut target: Option<Result<PathBuf, String>> = None;
    let mut resolve = |now: i64| -> Result<PathBuf, String> {
        target
            .get_or_insert_with(|| {
                let (accounts, _) = route::accounts(&home, &quota, now).map_err(|e| format!("quota probe failed: {e:#}"))?;
                let dir = crate::account_dir(&home, &accounts, &key);
                match route::find(&accounts, &key).and_then(|a| a.unusable(now, route::Work::Resume)) {
                    // The pinned account is spent: fall back to the regular pass's ranking.
                    Some(why) => match route::rank(&accounts, &[], now, route::Work::Resume).into_iter().find(|a| a.agent == route::Agent::Claude) {
                        Some(a) => {
                            log(&format!("takeover: account {key} cannot take work ({why}), using {}", a.alias));
                            Ok(a.home.clone())
                        }
                        None => Err(format!("takeover account {key} cannot take work: {why}; no other account has quota")),
                    },
                    None => Ok(dir),
                }
            })
            .clone()
    };

    // 1 + 2: pushes and worktrees, one takeover tab per repository.
    let repos = repos()?;
    // residue-watch sweeps only the my-repo repository.
    let swept = residue_sweep_running(&home).then(|| home.join("my-repo"));
    let mut repo_state = state["repos"].take();
    let mut next_repos = serde_json::Map::new();
    {
        let sessions: HashSet<String> = crate::live_sessions(&home).into_iter().map(|s| s.id).collect();
        let terminal_paths: HashSet<PathBuf> =
            terminals.iter().filter_map(|t| t["worktreePath"].as_str()).filter(|p| !p.is_empty()).map(PathBuf::from).collect();
        let cwds = worktrees::process_cwds();
        let owned = |p: &Path| {
            worktrees::owned_by_session(p, &sessions) || terminal_paths.iter().any(|t| t.starts_with(p)) || cwds.iter().any(|c| c.starts_with(p))
        };
        for repo in &repos {
            let id = repo.to_string_lossy().to_string();
            let prev = repo_state[&id].take();
            if swept.as_ref() == Some(repo) {
                log(&format!("takeover: residue-watch is sweeping {}, skipped", repo.display()));
                next_repos.insert(id, prev);
                continue;
            }
            let items = scan_repo(repo, &owned, now);
            if items.is_empty() {
                // Keep the record while the last takeover tab is open, so it is not doubled.
                if prev["handle"].as_str().is_some_and(|h| live.contains(h)) {
                    next_repos.insert(id, prev);
                }
                continue;
            }
            let fingerprint = items.join("\n");
            let history = recent(&prev["history"], now);
            let prev_open = prev["handle"].as_str().is_some_and(|h| live.contains(h));
            let mut entry = prev.clone();
            entry["history"] = json!(history);
            if !repo_due(&prev, &fingerprint, prev_open, history.len(), now) {
                if !prev_open && history.len() >= MAX_REPO_TAKEOVERS {
                    notes.note(&id, format!("{}: {} takeovers today, findings still open: {}", repo.display(), history.len(), items.join(" | ")));
                }
                next_repos.insert(id, entry);
                continue;
            }
            let target = match resolve(now) {
                Ok(t) => t,
                Err(why) => {
                    notes.note(&id, format!("{}: not taken over ({why}): {}", repo.display(), items.join(" | ")));
                    next_repos.insert(id, entry);
                    continue;
                }
            };
            if dry_run {
                log(&format!("takeover: would hand {} to {} (DRY_RUN): {}", repo.display(), target.display(), items.join(" | ")));
                next_repos.insert(id, entry);
                continue;
            }
            match spawn(&home, &target, repo, &items, now) {
                Ok(handle) => {
                    let msg = format!("{}: handed {} finding(s) to {} in {handle}", repo.display(), items.len(), target.display());
                    log(&format!("takeover: {msg}: {}", items.join(" | ")));
                    notify(&msg);
                    let mut history = history;
                    history.push(now);
                    entry = json!({ "at": now, "fingerprint": fingerprint, "handle": handle, "history": history });
                }
                Err(e) => notes.note(&id, format!("{}: takeover tab failed: {e:#}", repo.display())),
            }
            next_repos.insert(id, entry);
        }
    }

    // 3: sessions the regular pass has seen blocked too long, or the regular pass itself stopped.
    let age = std::fs::metadata(crate::state_path())
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| now - d.as_millis() as i64);
    if age.is_none_or(|a| a > PASS_STALE_MS) {
        notes.note("pass", format!("limit-resume has not written its state for {} min; check com.example.limit-resume", age.map_or(-1, |a| a / 60_000)));
    }
    let mut limit_state = state["limits"].take();
    let mut next_limits = serde_json::Map::new();
    let sessions = crate::sessions_by_handle(&home);
    let blocked: Vec<(String, i64)> = regular
        .as_object()
        .map(|m| m.iter().filter(|(k, _)| k.contains('#')).filter_map(|(k, v)| Some((k.clone(), v["firstSeen"].as_i64()?))).collect())
        .unwrap_or_default();
    let mut moved_any = false;
    for (key, first_seen) in blocked {
        if now - first_seen < LIMIT_STALE_MS {
            continue;
        }
        let handle = key.split('#').next().unwrap_or_default();
        let Some(t) = terminals.iter().find(|t| t["handle"] == handle) else { continue };
        let title = t["title"].as_str().unwrap_or(handle).to_string();
        let Some(s) = sessions.get(handle) else {
            notes.note(&key, format!("{title}: blocked {} min, no live session registered for {handle}", (now - first_seen) / 60_000));
            continue;
        };
        let history = recent(&limit_state[&s.id]["history"], now);
        next_limits.insert(s.id.clone(), json!({ "history": history }));
        if history.len() >= MAX_LIMIT_TAKEOVERS {
            notes.note(&key, format!("{title}: blocked again after {} takeovers today", history.len()));
            continue;
        }
        let target = match resolve(now) {
            Ok(t) => t,
            Err(why) => {
                notes.note(&key, format!("{title}: blocked {} min on {}, not taken over ({why})", (now - first_seen) / 60_000, s.config.display()));
                continue;
            }
        };
        if s.config == target {
            notes.note(&key, format!("{title}: blocked on the takeover account {} itself", target.display()));
            continue;
        }
        let view = orca(&["terminal", "read", "--terminal", handle, "--screen", "--json"]).ok().and_then(|v| Footer::parse(&crate::screen_lines(&v)));
        match view {
            Some(v) if v.blocked && crate::suggestion::empty(handle, &v, std::env::var("DRY_RUN").is_ok_and(|v| v == "1")) => {}
            Some(v) if v.blocked => {
                notes.note(&key, format!("{title}: blocked {} min but the prompt holds a draft, not taken over", (now - first_seen) / 60_000));
                continue;
            }
            _ => continue,
        }
        if dry_run {
            log(&format!("takeover: would move {title} ({}) from {} to {} with Remote Control (DRY_RUN)", s.id, s.config.display(), target.display()));
            continue;
        }
        match crate::move_session(t, s, &target, &sessions, true, None) {
            Ok(new_handle) => {
                let msg = format!("{title}: blocked {} min, moved {} to {} with Remote Control in {new_handle}", (now - first_seen) / 60_000, s.id, target.display());
                log(&format!("takeover: {msg}"));
                notify(&msg);
                let mut history = history;
                history.push(now);
                next_limits.insert(s.id.clone(), json!({ "history": history }));
                // The regular pass reads `moved` for its own cooldown; the lock makes this write safe.
                let mut moves = crate::recent_moves(&regular["moved"][&s.id], now);
                moves.push(now);
                regular["moved"][&s.id] = json!({ "at": now, "from": s.config, "to": target, "title": title, "history": moves });
                moved_any = true;
            }
            Err(e) => notes.note(&key, format!("{title}: takeover move of {} failed: {e:#}", s.id)),
        }
    }
    if moved_any {
        std::fs::write(crate::state_path(), serde_json::to_vec_pretty(&regular)?)?;
    }
    // Keep a session's takeover count for a day after it last blocked.
    if let Some(m) = limit_state.as_object_mut() {
        for (id, v) in m.iter() {
            if !next_limits.contains_key(id) && !recent(&v["history"], now).is_empty() {
                next_limits.insert(id.clone(), v.clone());
            }
        }
    }

    let out = json!({ "at": now, "repos": next_repos, "limits": next_limits, "notes": notes.next });
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, serde_json::to_vec_pretty(&out)?)?;
    Ok(())
}

/// One line per open finding of `repo`; empty when it is settled.
fn scan_repo(repo: &Path, owned: &dyn Fn(&Path) -> bool, now: i64) -> Vec<String> {
    let porcelain = match worktrees::git(repo, &["worktree", "list", "--porcelain"]) {
        Ok(s) => s,
        Err(e) => {
            log(&format!("takeover: {}: {e:#}", repo.display()));
            return Vec::new();
        }
    };
    let has_remote = worktrees::git(repo, &["remote"]).is_ok_and(|r| !r.trim().is_empty());
    let mut items = Vec::new();
    for (i, e) in worktrees::parse(&porcelain).iter().enumerate() {
        if e.locked || e.prunable || !e.path.is_dir() {
            continue;
        }
        let branch = e.branch.as_deref().map_or("detached HEAD", |b| b.trim_start_matches("refs/heads/"));
        if has_remote {
            if let Some(line) = unpushed(&e.path, branch, now) {
                items.push(line);
            }
        }
        // The first entry is the main worktree.
        if i == 0 || owned(&e.path) {
            continue;
        }
        let Ok(dirty) = worktrees::dirty_paths(&e.path) else { continue };
        let touched = worktrees::last_touched(&e.path, &dirty);
        if now - touched >= WORKTREE_STALE_MS {
            items.push(format!(
                "worktree: {} ({branch}) has no live owner and has been idle since {}, {} dirty path(s)",
                e.path.display(),
                route::local(touched),
                dirty.len()
            ));
        }
    }
    items
}

/// The push finding of one checkout, when its HEAD carries commits on no remote and the newest is
/// older than `PUSH_STALE_MS`.
fn unpushed(checkout: &Path, branch: &str, now: i64) -> Option<String> {
    let shas = worktrees::git(checkout, &["rev-list", "HEAD", "--not", "--remotes"]).ok()?;
    let count = shas.lines().filter(|l| !l.is_empty()).count();
    if count == 0 {
        return None;
    }
    let head = worktrees::git(checkout, &["log", "-1", "--format=%ct%x09%h%x09%s", "HEAD"]).ok()?;
    let mut parts = head.trim().splitn(3, '\t');
    let at = parts.next()?.parse::<i64>().ok()? * 1000;
    let (sha, subject) = (parts.next()?, parts.next().unwrap_or_default());
    (now - at >= PUSH_STALE_MS).then(|| {
        format!("push: {} ({branch}) holds {count} commit(s) on no remote; newest {sha} \"{subject}\" committed {}", checkout.display(), route::local(at))
    })
}

/// A repository is due when its last takeover tab is gone, it had fewer than
/// `MAX_REPO_TAKEOVERS` today, and the findings changed or `RESPAWN_MS` passed.
fn repo_due(prev: &Value, fingerprint: &str, prev_open: bool, today: usize, now: i64) -> bool {
    if prev_open || today >= MAX_REPO_TAKEOVERS {
        return false;
    }
    match prev["at"].as_i64() {
        None => true,
        Some(at) => prev["fingerprint"] != fingerprint || now - at >= RESPAWN_MS,
    }
}

fn spawn(home: &Path, target: &Path, repo: &Path, items: &[String], now: i64) -> Result<String> {
    let base = repo.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let name = format!("takeover-{base}-{}", route::local(now).replace([' ', ':'], "-"));
    let cmd = format!(
        "{} && cd {} && command claude --dangerously-skip-permissions --remote-control {} {}",
        route::config_env(home, target),
        sh_quote(&repo.to_string_lossy()),
        sh_quote(&name),
        sh_quote(&prompt(repo, items))
    );
    let selector = format!("path:{}", repo.display());
    let title = format!("兜底接管 {base}");
    let created = orca(&["terminal", "create", "--worktree", &selector, "--title", &title, "--command", &cmd, "--json"])?;
    let handle = created["result"]["terminal"]["handle"].as_str().context("orca terminal create returned no handle")?.to_string();
    crate::accept_trust(&handle);
    Ok(handle)
}

/// One line, so the shell that Orca types the command into never sees a continuation prompt.
fn prompt(repo: &Path, items: &[String]) -> String {
    let list: Vec<String> = items.iter().enumerate().map(|(i, s)| format!("({}) {s}", i + 1)).collect();
    format!(
        "Takeover by the limit-resume takeover backstop: the sessions and fallbacks that owned this work left these findings open in {} — {}. \
         For each push finding, push the commits to their destination branch (follow this repository's git and commit skills when it has them; \
         a worker branch whose lead session is gone gets integrated the way the git skill describes; if the commits are deliberately local, say so and leave them). \
         For each worktree finding, save unsaved work first (commit it or keep it under refs/rescue/), then close the worktree (commit skill §4 when present, else git worktree remove). \
         Do not change product code beyond what landing these commits needs. Finish with one verdict and its evidence per finding.",
        repo.display(),
        list.join(" ")
    )
}

/// Orca's git repositories minus `TAKEOVER_SKIP_REPOS`.
fn repos() -> Result<Vec<PathBuf>> {
    let skip: Vec<PathBuf> = std::env::var("TAKEOVER_SKIP_REPOS").unwrap_or_default().split(':').filter(|s| !s.is_empty()).map(PathBuf::from).collect();
    let v = orca(&["repo", "list", "--json"])?;
    Ok(v["result"]["repos"]
        .as_array()
        .map(|a| a.iter().filter(|r| r["kind"] == "git").filter_map(|r| r["path"].as_str().map(PathBuf::from)).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter(|r| !skip.contains(r))
        .collect())
}

/// residue-watch writes its pid to `sweep.lock` and leaves it behind; a live pid means it is sweeping.
fn residue_sweep_running(home: &Path) -> bool {
    std::fs::read_to_string(home.join(".local/state/residue-watch/sweep.lock"))
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .is_some_and(|pid| pid > 0 && crate::alive(pid))
}

fn recent(history: &Value, now: i64) -> Vec<i64> {
    history.as_array().map(|a| a.iter().filter_map(Value::as_i64).filter(|at| now - at < DAY_MS).collect()).unwrap_or_default()
}

/// Logs and notifies a message once per key while it stays the same.
struct Notes {
    prev: Value,
    next: serde_json::Map<String, Value>,
}

impl Notes {
    fn note(&mut self, key: &str, msg: String) {
        if self.prev[key] != msg.as_str() {
            log(&format!("takeover: {msg}"));
            notify(&msg);
        }
        self.next.insert(key.to_string(), json!(msg));
    }
}

fn notify(msg: &str) {
    let script = format!("display notification {} with title \"Takeover watch\"", serde_json::to_string(msg).unwrap_or_default());
    let _ = std::process::Command::new("/usr/bin/osascript").args(["-e", &script]).output();
}

fn read_json(path: &Path) -> Option<Value> {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

fn state_path() -> PathBuf {
    crate::state_path().with_file_name("takeover.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_due_waits_for_the_open_tab_and_a_changed_finding() {
        let now = 100 * DAY_MS;
        let prev = json!({ "at": now - 60_000, "fingerprint": "a" });
        assert!(repo_due(&json!({}), "a", false, 0, now));
        assert!(!repo_due(&prev, "b", true, 1, now), "previous takeover tab still open");
        assert!(!repo_due(&prev, "a", false, 1, now), "same findings inside RESPAWN_MS");
        assert!(repo_due(&prev, "b", false, 1, now), "findings changed");
        assert!(repo_due(&json!({ "at": now - RESPAWN_MS, "fingerprint": "a" }), "a", false, 1, now));
        assert!(!repo_due(&json!({}), "a", false, MAX_REPO_TAKEOVERS, now), "daily cap");
    }

    #[test]
    fn prompt_is_one_line() {
        let p = prompt(Path::new("/r"), &["push: a".into(), "worktree: b".into()]);
        assert!(!p.contains('\n'));
        assert!(p.contains("(1) push: a (2) worktree: b"));
    }

    #[test]
    fn recent_drops_entries_older_than_a_day() {
        let now = 10 * DAY_MS;
        assert_eq!(recent(&json!([now - DAY_MS, now - DAY_MS + 1, now]), now), vec![now - DAY_MS + 1, now]);
    }
}
