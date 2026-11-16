//! Which checkout a launched task starts in when `--cwd` is not given. A session's model input
//! should hold only its own repository: a C4D task started in my-repo got my-repo's skills,
//! unrelated memory notes and other sessions' Swift edits (2026-10-31, session 8ba02b3c). `skill-recall
//! route` ranks the prompt against every repository's skills; when the launcher's directory is a
//! registered repository and the best match is another registered repository's skill, the task
//! starts there. A host-wide directory (`~`, `~/automation`) is never moved.
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Routed {
    pub dir: PathBuf,
    /// Why, for the launch output: "c4d → studio-repo".
    pub reason: String,
}

fn parse(out: &str) -> Option<Routed> {
    let v: Value = serde_json::from_str(out.trim()).ok()?;
    let dir = PathBuf::from(v["reroute"].as_str()?);
    let reason = format!("{} → {}", v["foreign"]["skill"].as_str().unwrap_or("?"), v["foreign"]["repo"].as_str().unwrap_or("?"));
    Some(Routed { dir, reason })
}

/// The checkout `prompt` belongs in, when it is not `here`'s; `None` keeps `here` (also when
/// skill-recall is missing or its index is cold).
pub fn route(home: &Path, here: &Path, prompt: &str) -> Option<Routed> {
    let bin = home.join(".local/bin/skill-recall");
    let out = Command::new(bin).arg("route").arg("--cwd").arg(here).arg("--").arg(prompt).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse(&String::from_utf8_lossy(&out.stdout)).filter(|r| r.dir.is_dir() && r.dir != here)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_reroute_moves_the_task() {
        let r = parse(r#"{"session_repo":"my-repo","foreign":{"skill":"c4d","repo":"studio-repo","score":1.9},"reroute":"/x/studio-repo"}"#).unwrap();
        assert_eq!(r.dir, PathBuf::from("/x/studio-repo"));
        assert_eq!(r.reason, "c4d → studio-repo");
        assert!(parse(r#"{"session_repo":"my-repo","foreign":null,"reroute":null}"#).is_none());
        assert!(parse("not json").is_none());
    }
}
