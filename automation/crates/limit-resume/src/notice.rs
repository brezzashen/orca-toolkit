//! A pane below a switched session's old tab that says where the session went.
//!
//! After `prepare` switches a session, its old tab stays up until the successor runs `relieve` (or
//! the pass's backstop does), and both tabs carry the same title. The pane names the account move,
//! the successor tab and that tab's title right now. It runs `limit-resume notice …`, which redraws
//! every `REFRESH` and exits with the old Claude process, so the pane never outlives it.
//!
//! Typing `! echo …` into the old Claude prompt is not an option: Claude Code answers a bash-mode
//! command with a model turn, which spends the low account and lets the old session act next to
//! its successor (seen on v2.1.312, 2026-10-28). `close_old` closes this pane first, so the old tab
//! then holds one pane and closes whole.

use crate::{alive, orca, resume_tab, sh_quote};
use anyhow::{bail, Context, Result};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

const REFRESH: Duration = Duration::from_secs(3);

/// `notices/<old handle>` holds the handle of that tab's notice pane.
fn registry() -> PathBuf {
    crate::state_path().with_file_name("notices")
}

/// Opens the notice pane below `old`, whose Claude process is `pid`.
pub fn open(old: &str, title: &str, pid: i32, from: &str, to: &str, successor: &str) -> Result<String> {
    let exe = std::env::current_exe().context("own executable path")?;
    let args = [successor, &pid.to_string(), from, to, title].map(sh_quote).join(" ");
    let cmd = format!("clear; exec {} notice {args}", sh_quote(&exe.to_string_lossy()));
    let pane = resume_tab::split_below(old, title, &cmd)?;
    std::fs::create_dir_all(registry())?;
    std::fs::write(registry().join(old), &pane)?;
    Ok(pane)
}

/// Closes the notice pane of `old`, if it has one, and returns that pane's handle.
pub fn close(old: &str) -> Option<String> {
    let path = registry().join(old);
    let pane = std::fs::read_to_string(&path).ok()?.trim().to_string();
    let _ = std::fs::remove_file(&path);
    let _ = orca(&["terminal", "close", "--terminal", &pane, "--json"]);
    Some(pane)
}

/// `limit-resume notice <successor> <old pid> <from> <to> <title>`: what the pane runs.
pub fn run(args: &[String]) -> Result<()> {
    let usage = "usage: limit-resume notice <successor handle> <old pid> <from> <to> <title>";
    let [successor, pid, from, to, title] = args else { bail!(usage) };
    let pid: i32 = pid.parse().context(usage)?;
    let mut out = std::io::stdout();
    while alive(pid) {
        let now = orca(&["terminal", "show", "--terminal", successor, "--json"])
            .ok()
            .and_then(|v| v["result"]["terminal"]["title"].as_str().map(|t| crate::prepare::tab_title(t).to_string()));
        let _ = write!(out, "\x1b[H\x1b[2J{}", text(from, to, title, successor, now.as_deref()));
        let _ = out.flush();
        std::thread::sleep(REFRESH);
    }
    Ok(())
}

fn text(from: &str, to: &str, title: &str, successor: &str, now: Option<&str>) -> String {
    let now = now.map_or_else(|| "(that tab is no longer open)".to_string(), str::to_string);
    format!(
        "[limit-resume] HANDED OFF: this session moved from {from} to {to}.\n\
         Handed off to tab:  {title}  ({successor})\n\
         Its title now:      {now}\n\
         This tab closes once the new tab runs `limit-resume relieve`.\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_names_the_target_tab_and_its_live_title() {
        let t = text("cc3", "cc5", "词典删除→可重学", "term_d518", Some("学习词→自动加入"));
        assert!(t.contains("from cc3 to cc5"));
        assert!(t.contains("Handed off to tab:  词典删除→可重学  (term_d518)"));
        assert!(t.contains("Its title now:      学习词→自动加入"));
        assert!(text("cc3", "cc5", "x", "term_d518", None).contains("no longer open"));
    }
}
