//! Claude Code's prompt suggestion: after a turn it paints a predicted next prompt (often
//! `继续`) in dim text inside the empty prompt box. A screen read drops the dim attribute, so
//! `Footer::parse` reads the suggestion as a typed draft and every "the prompt holds a draft"
//! gate skips the tab. On 2026-10-29 that held two warned sessions at HANDOFF-PENDING for over
//! an hour; Ctrl+U does not clear a suggestion.
//!
//! The probe types one space: a suggestion disappears and the box reads empty, a real draft
//! keeps its text. Backspace then restores either one, so a person's draft is never lost.
use crate::{orca, screen_lines, Footer};
use std::time::Duration;

/// Time for Claude Code to repaint the box after the probe key.
const REPAINT: Duration = Duration::from_millis(800);

/// True when the prompt box is empty or holds only a suggestion. Probes the screen only when the
/// box shows text and no turn is running; a dry run never types, so it keeps the parsed reading.
pub fn empty(handle: &str, view: &Footer, dry_run: bool) -> bool {
    view.prompt_empty || (!view.running && !dry_run && only(handle))
}

/// Types a space, reads the box, then sends Backspace. A failed read counts as a draft.
fn only(handle: &str) -> bool {
    if orca(&["terminal", "send", "--terminal", handle, "--text", " ", "--json"]).is_err() {
        return false;
    }
    std::thread::sleep(REPAINT);
    let after = orca(&["terminal", "read", "--terminal", handle, "--screen", "--json"])
        .ok()
        .and_then(|v| Footer::parse(&screen_lines(&v)));
    let _ = orca(&["terminal", "send", "--terminal", handle, "--text", "\u{7f}", "--json"]);
    verdict(after.as_ref())
}

fn verdict(after: Option<&Footer>) -> bool {
    after.is_some_and(|f| f.prompt_empty)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boxed(prompt: &str) -> Vec<String> {
        ["⏺ reply", "✻ Baked for 3s · done 8:24 PM", "────────", prompt, "────────", "  footer"].iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn hidden_suggestion_reads_empty_and_kept_draft_does_not() {
        // After the probe space: a suggestion leaves `❯ ` (trailing space trimmed), a draft keeps its text.
        assert!(verdict(Footer::parse(&boxed("❯ ")).as_ref()));
        assert!(!verdict(Footer::parse(&boxed("❯ 继续 ")).as_ref()));
        assert!(!verdict(None));
    }

    #[test]
    fn empty_box_needs_no_probe() {
        let view = Footer::parse(&boxed("❯")).unwrap();
        assert!(empty("term_unused", &view, true));
        let draft = Footer::parse(&boxed("❯ 继续")).unwrap();
        assert!(!empty("term_unused", &draft, true));
    }
}
