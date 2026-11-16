//! The handoff note of a proactive switch (`prepare`), written by limit-resume itself.
//!
//! A warned session used to write `handoff/<id>-prep.md` before it ended its turn. On 2026-11-10
//! that took 35 to 75 s of model output per handoff, spent on the account that was running out,
//! for a file the successor does not need: it resumes the whole transcript. The switch now writes
//! the note from what is already on disk: the repository state at the move, the first requests and
//! the last turns. It serves a person or another agent that reads the handoff later, and lets the
//! successor check that `git status` still matches.
//!
//! A note the session wrote itself after its warning (a session warned before this change) is
//! kept as it is.

use crate::{ag1, worktrees, Session};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

/// The note is written while the successor starts, so a slow `git` only delays the log line.
const GIT_LIMIT: Duration = Duration::from_secs(5);
const GOAL_TURNS: usize = 2;
const LAST_TURNS: usize = 6;
const TURN_CHARS: usize = 2_000;
const STATUS_CHARS: usize = 4_000;

/// Writes the note to `path` unless the session wrote one itself since `warned_ms`.
pub fn write(path: &Path, transcript: &Path, s: &Session, title: &str, from: &str, to: &str, warned_ms: Option<i64>) -> std::io::Result<()> {
    if own_note(path, warned_ms) {
        return Ok(());
    }
    let raw = std::fs::read_to_string(transcript)?;
    let (turns, _) = ag1::turns(&raw);
    // Only the end is trimmed: the first column of `git status --short` is significant.
    let git = |args: &[&str]| worktrees::git_within(Path::new(&s.cwd), args, &[], GIT_LIMIT).unwrap_or_default().trim_end().to_string();
    let repo = Repo {
        branch: git(&["branch", "--show-current"]),
        head: git(&["rev-parse", "--short", "HEAD"]),
        unpushed: git(&["log", "--oneline", "-n", "20", "@{upstream}..HEAD"]),
        status: git(&["status", "--short"]),
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, render(title, s, from, to, transcript, &repo, &turns))
}

/// True when `path` was modified after the warning: the session's own handoff.
fn own_note(path: &Path, warned_ms: Option<i64>) -> bool {
    let modified = path.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64);
    matches!((modified, warned_ms), (Some(at), Some(warned)) if at > warned)
}

struct Repo {
    branch: String,
    head: String,
    unpushed: String,
    status: String,
}

fn render(title: &str, s: &Session, from: &str, to: &str, transcript: &Path, repo: &Repo, turns: &[(String, String)]) -> String {
    let block = |text: &str| if text.trim().is_empty() { "(none)".to_string() } else { ag1::clip(text, STATUS_CHARS) };
    let mut out = format!(
        "# Handoff: {title}\n\nWritten by limit-resume at {} when session `{}` moved from {from} to {to}. \
         The successor resumes the whole conversation; this note records the state at the move.\n\n\
         - Working directory: `{}`\n- Branch: `{}` at `{}`\n- Transcript: `{}`\n\n\
         ## Unpushed commits\n\n```\n{}\n```\n\n## Dirty paths at the move\n\n```\n{}\n```\n",
        crate::stamp(),
        s.id,
        s.cwd,
        repo.branch,
        repo.head,
        transcript.display(),
        block(&repo.unpushed),
        block(&repo.status)
    );
    out.push_str("\n## First requests (the goal)\n");
    for (_, text) in turns.iter().filter(|(role, _)| role == "user").take(GOAL_TURNS) {
        out.push_str(&format!("\n> {}\n", ag1::clip(text, TURN_CHARS).replace('\n', "\n> ")));
    }
    out.push_str("\n## Last turns, oldest first\n");
    for (role, text) in &turns[turns.len().saturating_sub(LAST_TURNS)..] {
        out.push_str(&format!("\n**{role}:** {}\n", ag1::clip(text, TURN_CHARS)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_note_names_the_move_the_repository_state_and_the_last_turns() {
        let s = Session { pid: 1, handle: None, id: "sid".into(), cwd: "/repo".into(), config: PathBuf::from("/h/cc1") };
        let repo = Repo { branch: "main".into(), head: "abc1234".into(), unpushed: String::new(), status: " M a.rs\n?? b.rs".into() };
        let turns: Vec<(String, String)> = (0..9).map(|i| (if i % 2 == 0 { "user" } else { "assistant" }.to_string(), format!("turn {i}"))).collect();
        let note = render("Task", &s, "cc1", "cc7", Path::new("/t/sid.jsonl"), &repo, &turns);
        assert!(note.contains("session `sid` moved from cc1 to cc7"));
        assert!(note.contains("- Branch: `main` at `abc1234`"));
        assert!(note.contains("## Unpushed commits\n\n```\n(none)\n```"));
        assert!(note.contains("```\n M a.rs\n?? b.rs\n```"), "the status columns survive");
        assert!(note.contains("> turn 0") && note.contains("> turn 2") && !note.contains("> turn 4"), "two goal requests");
        assert!(note.contains("**assistant:** turn 3") && !note.contains("**user:** turn 2"), "the last six turns");
    }

    #[test]
    fn a_note_the_session_wrote_after_its_warning_is_kept() {
        let path = std::env::temp_dir().join(format!("limit-resume-note-{}.md", std::process::id()));
        std::fs::write(&path, "the session's own handoff").unwrap();
        let now = crate::now_ms();
        assert!(own_note(&path, Some(now - 60_000)), "written after the warning");
        assert!(!own_note(&path, Some(now + 60_000)), "older than the warning: a previous handoff's note");
        assert!(!own_note(&path, None));
        std::fs::remove_file(&path).unwrap();
        assert!(!own_note(&path, Some(0)));
    }
}
