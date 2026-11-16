//! Opens the Orca tab that resumes a known Claude session, so the session runs where limit-resume
//! put it.
//!
//! Orca types `--command` into the new shell only after the shell is up, and the zsh precmd block
//! "orca reopen resume" runs before that: `resume-home reopen` finds the closed pane's title record
//! (same tab title, session no longer running), moves it to the new pane and starts
//! `claude --resume <id>` under the account that last owned the transcript. The typed command then
//! lands as a draft in that Claude prompt box. On 2026-10-22 eight moves to cc3 ran on cc4 that
//! way and never got `PROMPT`. So the closed panes' records that could match are held aside while
//! the tab opens, and the new pane gets its own record, which makes `resume-home reopen` print
//! nothing.

use crate::{log, orca};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const RESUME_WAIT: Duration = Duration::from_secs(60);
const PROMPT_WAIT: Duration = Duration::from_secs(90);
/// How often `confirm` looks: a proactive switch is due within ten seconds of the turn's end, so
/// the wait for the process and for its prompt must not add whole seconds.
const POLL: Duration = Duration::from_millis(300);

/// `orca terminal create` for a tab that resumes `session`; returns the new handle and PTY id.
pub fn create(selector: &str, title: &str, cmd: &str, session: &str) -> Result<(String, String)> {
    let dir = records_dir();
    let held = hold(&dir, title, session, &live_handles());
    let mut args = vec!["terminal", "create", "--worktree", selector, "--command", cmd, "--json"];
    if !title.is_empty() {
        args.extend(["--title", title]);
    }
    let created = orca(&args).and_then(|v| {
        let t = &v["result"]["terminal"];
        let handle = t["handle"].as_str().context("orca terminal create returned no handle")?.to_string();
        Ok((handle, t["ptyId"].as_str().unwrap_or_default().to_string()))
    });
    if let Ok((handle, _)) = &created {
        // The pane's own record must exist before any held record returns.
        if let Err(e) = write_record(&dir, handle, title, session) {
            log(&format!("{handle}: title record not written, a reopen hook may race the resume: {e:#}"));
        }
    }
    release(&held, session);
    created
}

/// Splits a plain pane running `cmd` below `handle` in a tab titled `title`. Same-title records are
/// held while it opens and it gets its own record without a session, so `resume-home reopen`
/// leaves it a plain shell. Orca puts a `horizontal` split at the bottom, a `vertical` one right.
pub fn split_below(handle: &str, title: &str, cmd: &str) -> Result<String> {
    let dir = records_dir();
    // No record names session "-", so only same-title records are held and all of them return.
    let held = hold(&dir, title, "-", &live_handles());
    let created = orca(&["terminal", "split", "--terminal", handle, "--direction", "horizontal", "--command", cmd, "--json"])
        .and_then(|v| v["result"]["split"]["handle"].as_str().map(str::to_string).context("orca terminal split returned no handle"));
    if let Ok(pane) = &created {
        if let Err(e) = write_record(&dir, pane, title, "") {
            log(&format!("{pane}: title record not written, a reopen hook may race the split: {e:#}"));
        }
    }
    release(&held, "-");
    created
}

/// Closed panes' records held aside while a brand-new session's tab opens. They return on drop,
/// which the caller does once the new pane runs its own Claude process.
pub struct HeldAside {
    held: Vec<Held>,
    key: String,
}

impl Drop for HeldAside {
    fn drop(&mut self) {
        release(&self.held, &self.key);
    }
}

/// `orca terminal create` for a new session (no transcript yet); returns the handle and the
/// same-title records held aside, so the reopen hook cannot resume an old session in this pane.
pub fn create_new(selector: &str, title: &str, cmd: &str) -> Result<(String, HeldAside)> {
    // No record names this key, so only same-title records are held and all of them return.
    let key = format!("limit-resume-launch-{}", std::process::id());
    let held = HeldAside { held: hold(&records_dir(), title, &key, &live_handles()), key };
    let mut args = vec!["terminal", "create", "--worktree", selector, "--command", cmd, "--json"];
    if !title.is_empty() {
        args.extend(["--title", title]);
    }
    let created = orca(&args)?;
    let handle = created["result"]["terminal"]["handle"].as_str().context("orca terminal create returned no handle")?;
    Ok((handle.to_string(), held))
}

/// Waits for `session` to run in `handle` on `target`; a resume on any other account is an error.
/// When the transcript has not taken `prompt` past `base_len` by then, types it once.
pub fn confirm(handle: &str, session: &str, target: &Path, transcript: &Path, base_len: u64, prompt: &str) -> Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let start = Instant::now();
    let running = loop {
        let found = crate::live_sessions(&home).into_iter().find(|s| s.id == session && s.handle.as_deref() == Some(handle));
        if let Some(s) = found {
            break s;
        }
        if start.elapsed() > RESUME_WAIT {
            bail!("no Claude process resumed {session} in {handle} within {} s", RESUME_WAIT.as_secs());
        }
        std::thread::sleep(POLL);
    };
    if running.config != target {
        bail!("{session} resumed on {} instead of {}", running.config.display(), target.display());
    }
    while start.elapsed() < PROMPT_WAIT {
        if took_prompt(transcript, base_len, prompt) {
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
    // Ctrl-U drops a stray draft; text and Enter go separately, as one send left the text unsent.
    orca(&["terminal", "send", "--terminal", handle, "--text", "\u{15}", "--json"])?;
    std::thread::sleep(Duration::from_millis(300));
    orca(&["terminal", "send", "--terminal", handle, "--text", prompt, "--json"])?;
    std::thread::sleep(Duration::from_millis(300));
    orca(&["terminal", "send", "--terminal", handle, "--text", "\r", "--json"])?;
    log(&format!("{handle}: {session} resumed without the prompt, typed it"));
    Ok(())
}

/// A user turn holding `prompt` was appended after `base_len`.
pub(crate) fn took_prompt(transcript: &Path, base_len: u64, prompt: &str) -> bool {
    // Only what the resume appended is read: a long transcript is large and `confirm` polls often.
    let mut tail = Vec::new();
    let read = std::fs::File::open(transcript).and_then(|mut f| {
        f.seek(SeekFrom::Start(base_len))?;
        f.read_to_end(&mut tail)
    });
    if read.is_err() {
        return false;
    }
    String::from_utf8_lossy(&tail).lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).any(|v| {
        let content = &v["message"]["content"];
        v["type"] == "user"
            && (content.as_str().is_some_and(|c| c.contains(prompt))
                || content.as_array().is_some_and(|a| a.iter().any(|b| b["text"].as_str().is_some_and(|t| t.contains(prompt)))))
    })
}

/// Where `session-title` keeps one `{title, session}` record per Orca pane.
fn records_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(".local/state/session-title/orca")
}

fn live_handles() -> HashSet<String> {
    let Ok(list) = orca(&["terminal", "list", "--limit", "1000", "--json"]) else { return HashSet::new() };
    list["result"]["terminals"]
        .as_array()
        .map(|a| a.iter().filter_map(|t| t["handle"].as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// A record moved aside: where it was, where it is now and the session it names.
struct Held {
    from: PathBuf,
    at: PathBuf,
    session: String,
}

/// Renames every closed pane's record that `resume-home reopen` could pick for this tab: the same
/// title, or the same session under another title.
fn hold(dir: &Path, title: &str, session: &str, live: &HashSet<String>) -> Vec<Held> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut held = Vec::new();
    for entry in entries.flatten() {
        let from = entry.path();
        let Some(stem) = from.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")) else { continue };
        if live.contains(stem) {
            continue;
        }
        let Some(record) = std::fs::read(&from).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        let named = record["session"].as_str().unwrap_or_default().to_string();
        let same_title = !title.is_empty() && record["title"].as_str() == Some(title);
        if !same_title && named != session {
            continue;
        }
        let at = from.with_extension("held");
        if std::fs::rename(&from, &at).is_ok() {
            held.push(Held { from, at, session: named });
        }
    }
    held
}

/// Puts other sessions' records back; this session's old records are superseded by the new pane's
/// record, as `resume-home reopen` itself would have moved one of them.
fn release(held: &[Held], session: &str) {
    for h in held {
        let _ = if h.session == session { std::fs::remove_file(&h.at) } else { std::fs::rename(&h.at, &h.from) };
    }
}

fn write_record(dir: &Path, handle: &str, title: &str, session: &str) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{handle}.json.tmp"));
    std::fs::write(&tmp, serde_json::to_vec(&json!({ "title": title, "session": session }))?)?;
    std::fs::rename(&tmp, dir.join(format!("{handle}.json")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(dir: &Path, handle: &str, title: &str, session: &str) {
        std::fs::write(dir.join(format!("{handle}.json")), json!({ "title": title, "session": session }).to_string()).unwrap();
    }

    #[test]
    fn matching_closed_records_are_held_and_only_others_return() {
        let dir = std::env::temp_dir().join(format!("limit-resume-records-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        record(&dir, "term_old", "Task", "sid");
        record(&dir, "term_twin", "Task", "other");
        record(&dir, "term_renamed", "Older title", "sid");
        record(&dir, "term_live", "Task", "live-sid");
        record(&dir, "term_unrelated", "Else", "x");
        let live: HashSet<String> = ["term_live".to_string()].into();

        let held = hold(&dir, "Task", "sid", &live);
        assert_eq!(held.len(), 3);
        for name in ["term_old.json", "term_twin.json", "term_renamed.json"] {
            assert!(!dir.join(name).exists(), "{name} still visible to the reopen hook");
        }
        assert!(dir.join("term_live.json").exists());
        assert!(dir.join("term_unrelated.json").exists());

        write_record(&dir, "term_new", "Task", "sid").unwrap();
        release(&held, "sid");
        assert!(dir.join("term_twin.json").exists());
        assert!(!dir.join("term_old.json").exists());
        assert!(!dir.join("term_renamed.json").exists());
        let new: Value = serde_json::from_slice(&std::fs::read(dir.join("term_new.json")).unwrap()).unwrap();
        assert_eq!(new, json!({ "title": "Task", "session": "sid" }));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 4);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn prompt_counts_only_as_a_user_turn_after_the_copy() {
        let path = std::env::temp_dir().join(format!("limit-resume-prompt-{}.jsonl", std::process::id()));
        let old = json!({ "type": "user", "message": { "content": "go on" } }).to_string() + "\n";
        let blob = json!({ "type": "api-request-blob", "message": { "content": [{ "type": "text", "text": "go on" }] } }).to_string() + "\n";
        std::fs::write(&path, format!("{old}{blob}")).unwrap();
        assert!(!took_prompt(&path, old.len() as u64, "go on"));
        let turn = json!({ "type": "user", "message": { "content": [{ "type": "text", "text": "go on" }] } }).to_string();
        std::fs::write(&path, format!("{old}{blob}{turn}\n")).unwrap();
        assert!(took_prompt(&path, old.len() as u64, "go on"));
        std::fs::remove_file(&path).unwrap();
    }
}
