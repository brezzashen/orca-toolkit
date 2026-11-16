//! Last resort for a session blocked on a usage limit while no Claude account has quota left:
//! instead of waiting hours for the reset, the task continues in a new Orca tab under the
//! Antigravity CLI (`~/.local/bin/ag1`, Google AI Ultra), or under Codex (co1/co2) when AG1's
//! quota is short too; `route::rank` picks which.
//!
//! Neither can resume a Claude transcript, so the pass writes a brief next to the other handoffs
//! (`handoff/<id>-<agent>.md`): the working directory, branch and dirty paths, the session's first
//! requests (the goal), the latest compact summary and the last turns, each clipped. Once the new
//! tab is open, the Claude pane closes while its process still runs (`stop_panes`), so two agents
//! never work one task and Orca keeps no Failed tab. The new tab runs `ag1 -i PROMPT` or `cxp <profile> && codex --no-daemon PROMPT` pointing at the brief and the
//! full transcript. A session is handed this way once per `KEEP_MS`. `LIMIT_RESUME_AG1=0` turns
//! the AG1 step off.

use crate::{orca, sh_quote, stop_panes, transcript_paths, Session};
use anyhow::{bail, Context, Result};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const LAUNCHER: &str = ".local/bin/ag1";
/// How long a session stays handed, so a reopened Claude pane never hands it twice.
pub const KEEP_MS: i64 = 7 * 86_400_000;
const GOAL_TURNS: usize = 2;
const LAST_TURNS: usize = 40;
const TURN_CHARS: usize = 3_000;
const SUMMARY_CHARS: usize = 30_000;

/// The launcher, when the fallback is on and installed.
pub fn launcher(home: &Path) -> Option<PathBuf> {
    if std::env::var("LIMIT_RESUME_AG1").is_ok_and(|v| v == "0") {
        return None;
    }
    Some(home.join(LAUNCHER)).filter(|p| p.is_file())
}

/// The agent a handover starts: its tab label and the command the prompt is appended to.
pub struct Launch {
    pub label: String,
    pub command: String,
}

pub fn ag1_launch(launcher: &Path) -> Launch {
    Launch { label: "AG1".into(), command: format!("{} -i", sh_quote(&launcher.to_string_lossy())) }
}

/// Codex under the account's profile, as its Orca account tab starts it; none without a switch command.
pub fn codex_launch(account: &crate::route::Account) -> Option<Launch> {
    let switch = account.switch.as_deref()?;
    Some(Launch { label: account.alias.to_uppercase(), command: format!("{switch} && codex --no-daemon") })
}

/// Whether `prev` (the session's `ag1` state entry) still holds a handover inside `KEEP_MS`.
pub fn handed_recently(prev: &Value, now: i64) -> bool {
    prev["at"].as_i64().is_some_and(|at| now - at < KEEP_MS)
}

/// Writes the brief, opens the AG1 tab and then stops the blocked Claude process, closing its pane
/// while it still runs (`stop_panes`), so a failed launch leaves the old tab in place. Returns the
/// new terminal handle and the brief path.
pub fn hand_over(t: &Value, s: &Session, all: &HashMap<String, Session>, launch: &Launch) -> Result<(String, PathBuf)> {
    let handle = t["handle"].as_str().unwrap_or_default();
    let transcript = transcript_paths(&s.config, &s.id)
        .into_iter()
        .find(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .with_context(|| format!("no transcript for {} under {}", s.id, s.config.display()))?;
    let title = t["title"].as_str().unwrap_or_default().trim_start_matches(|c: char| !c.is_alphanumeric() && c != '[').trim();
    let path = crate::state_path().with_file_name("handoff").join(format!("{}-{}.md", s.id, launch.label.to_lowercase()));
    std::fs::create_dir_all(path.parent().context("handoff path has no parent")?)?;
    std::fs::write(&path, brief(&transcript, s, title)?)?;

    let worktree = t["worktreePath"].as_str().filter(|p| !p.is_empty()).unwrap_or(&s.cwd);
    let cmd = format!("cd {} && {} {}", sh_quote(&s.cwd), launch.command, sh_quote(&prompt(title, &s.id, &s.cwd, &path, &transcript)));
    let selector = format!("path:{worktree}");
    let tab = format!("{} {title}", launch.label);
    let created = orca(&["terminal", "create", "--worktree", &selector, "--title", tab.trim(), "--command", &cmd, "--json"])?;
    let new_handle = created["result"]["terminal"]["handle"].as_str().context("orca terminal create returned no handle")?.to_string();
    // AG1 and Codex never resume the transcript, so the old process only has to be gone, not first.
    stop_panes(handle, s, all, None).with_context(|| format!("opened {new_handle}, but {handle} did not stop"))?;
    Ok((new_handle, path))
}

/// One line, so the shell that Orca types the command into never sees a continuation prompt.
fn prompt(title: &str, id: &str, cwd: &str, brief: &Path, transcript: &Path) -> String {
    format!(
        "Takeover by limit-resume: the Claude Code session \"{title}\" ({id}) in {cwd} stopped on a usage limit and no Claude account has quota left, so you continue its task. \
         Read {} first: it holds the user's requests, the latest compact summary and the last turns; the full transcript (JSONL) is {} if you need more. \
         Check git status before editing, since the stopped session may have left uncommitted work, and do not redo finished steps. \
         Follow the repository's AGENTS.md, finish the unfinished task and report the result to the user in Chinese.",
        brief.display(),
        transcript.display()
    )
}

/// The Markdown brief AG1 reads first.
fn brief(transcript: &Path, s: &Session, title: &str) -> Result<String> {
    let raw = std::fs::read_to_string(transcript).with_context(|| format!("read {}", transcript.display()))?;
    let (turns, summary) = turns(&raw);
    if turns.is_empty() && summary.is_none() {
        bail!("{} holds no user or assistant text", transcript.display());
    }
    let git = |args: &[&str]| {
        Command::new("git").arg("-C").arg(&s.cwd).args(args).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
    };
    let mut out = format!(
        "# Handoff: {title}\n\nClaude Code session `{}` stopped on a usage limit with no Claude account left; AG1 continues it.\n\n\
         - Working directory: `{}`\n- Branch: `{}`\n- Transcript: `{}`\n\n## Dirty paths at handoff\n\n```\n{}\n```\n",
        s.id,
        s.cwd,
        git(&["branch", "--show-current"]),
        transcript.display(),
        clip(&git(&["status", "--short"]), TURN_CHARS)
    );
    if let Some(summary) = summary {
        out.push_str(&format!("\n## Latest compact summary\n\n{}\n", clip(&summary, SUMMARY_CHARS)));
    }
    let goal: Vec<&(String, String)> = turns.iter().filter(|(role, _)| role == "user").take(GOAL_TURNS).collect();
    out.push_str("\n## First requests (the goal)\n");
    for (_, text) in goal {
        out.push_str(&format!("\n> {}\n", clip(text, TURN_CHARS).replace('\n', "\n> ")));
    }
    out.push_str("\n## Last turns, oldest first\n");
    for (role, text) in &turns[turns.len().saturating_sub(LAST_TURNS)..] {
        out.push_str(&format!("\n**{role}:** {}\n", clip(text, TURN_CHARS)));
    }
    Ok(out)
}

/// User and assistant text of a transcript in order, without tool calls, tool results, meta
/// records or system reminders, plus the latest compact summary.
pub(crate) fn turns(raw: &str) -> (Vec<(String, String)>, Option<String>) {
    let reminder = Regex::new(r"(?s)<system-reminder>.*?</system-reminder>").unwrap();
    let mut turns = Vec::new();
    let mut summary = None;
    for line in raw.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let role = v["type"].as_str().unwrap_or_default();
        if !matches!(role, "user" | "assistant") || v["isMeta"] == true || v["isSidechain"] == true {
            continue;
        }
        let content = &v["message"]["content"];
        let text = match content {
            Value::String(s) => s.clone(),
            Value::Array(blocks) => {
                blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n")
            }
            _ => String::new(),
        };
        let text = reminder.replace_all(&text, "").trim().to_string();
        if text.is_empty() {
            continue;
        }
        if v["isCompactSummary"] == true {
            summary = Some(text);
        } else {
            turns.push((role.to_string(), text));
        }
    }
    (turns, summary)
}

pub(crate) fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// The state entry recorded for a handover.
pub fn entry(now: i64, title: &str, from: &Path, to: &str, brief: &Path) -> Value {
    json!({ "at": now, "title": title, "from": from, "to": to, "brief": brief })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_keep_text_and_drop_tools_meta_and_reminders() {
        let raw = [
            r#"{"type":"user","message":{"content":"fix the menu<system-reminder>noise</system-reminder>"}}"#,
            r#"{"type":"user","isMeta":true,"message":{"content":"meta"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"on it"},{"type":"tool_use","name":"Bash"}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#,
            r#"{"type":"user","isCompactSummary":true,"message":{"content":"summary so far"}}"#,
            r#"{"type":"attachment"}"#,
            "not json",
        ]
        .join("\n");
        let (turns, summary) = turns(&raw);
        assert_eq!(turns, vec![("user".into(), "fix the menu".into()), ("assistant".into(), "on it".into())]);
        assert_eq!(summary.as_deref(), Some("summary so far"));
    }

    #[test]
    fn clip_counts_characters_not_bytes() {
        assert_eq!(clip("额度不够", 2), "额度…");
        assert_eq!(clip("ok", 5), "ok");
    }

    #[test]
    fn prompt_is_one_line() {
        let p = prompt("t", "id", "/r", Path::new("/b.md"), Path::new("/t.jsonl"));
        assert!(!p.contains('\n'));
        assert!(p.contains("/b.md") && p.contains("/t.jsonl"));
    }

    #[test]
    fn handed_recently_expires_after_keep() {
        let now = 100 * 86_400_000;
        assert!(handed_recently(&json!({ "at": now - 1 }), now));
        assert!(!handed_recently(&json!({ "at": now - KEEP_MS }), now));
        assert!(!handed_recently(&json!({}), now));
    }
}
