use super::*;
use std::fs;

/// A fresh session directory with the given files (directories end in `/`).
fn session(tag: &str, paths: &[&str]) -> PathBuf {
    let root = std::env::temp_dir().join(format!("scratch-test-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    for p in paths {
        let full = root.join(p);
        if p.ends_with('/') {
            fs::create_dir_all(&full).unwrap();
        } else {
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(&full, "x").unwrap();
        }
    }
    root
}

fn names(root: &Path, action: Option<Action>) -> Vec<String> {
    let targets = match action {
        Some(Action::Prune(t)) | Some(Action::Drop(t)) => t,
        None => return Vec::new(),
    };
    let mut out: Vec<String> = targets.iter().map(|t| t.strip_prefix(root).unwrap().display().to_string()).collect();
    out.sort();
    out
}

#[test]
fn recent_sessions_are_left_alone() {
    let root = session("recent", &["scratchpad/copy/my-app/web/", "scratchpad/a/node_modules/"]);
    assert_eq!(decide(&root, HEAVY_MS - 1), None);
}

#[test]
fn idle_sessions_lose_heavy_trees_only() {
    let root = session(
        "prune",
        &[
            "scratchpad/copy/my-app/web/package.json",
            "scratchpad/my-app/ios/x.swift",
            "scratchpad/app/node_modules/m/index.js",
            "scratchpad/app/src/main.ts",
            "scratchpad/dd/ModuleCache.noindex/",
            "scratchpad/rust/target/CACHEDIR.TAG",
            "scratchpad/sb.logarchive/",
            "scratchpad/hang.spindump",
            "scratchpad/wt/.git",
            "scratchpad/wt/node_modules/",
            "scratchpad/shot.png",
            "tasks/b1.output",
        ],
    );
    assert_eq!(
        names(&root, decide(&root, HEAVY_MS)),
        [
            "scratchpad/app/node_modules",
            "scratchpad/copy",
            "scratchpad/dd",
            "scratchpad/hang.spindump",
            "scratchpad/my-app",
            "scratchpad/rust/target",
            "scratchpad/sb.logarchive",
        ]
    );
}

#[test]
fn a_plain_target_directory_is_not_a_cargo_cache() {
    let root = session("target", &["scratchpad/target/notes.txt"]);
    assert_eq!(decide(&root, HEAVY_MS), None);
}

#[test]
fn three_days_drop_all_but_worktrees_and_young_report_runs() {
    let root = session(
        "drop",
        &["scratchpad/run/spec.json", "scratchpad/wt/.git", "scratchpad/probe.txt", "tasks/b1.output"],
    );
    assert_eq!(names(&root, decide(&root, DROP_MS)), ["scratchpad/probe.txt", "tasks"]);
    assert_eq!(names(&root, decide(&root, KEEP_REPORT_MS)), ["scratchpad/probe.txt", "scratchpad/run", "tasks"]);
}

#[test]
fn only_session_ids_qualify() {
    assert!(is_uuid("c2208a55-e607-4156-b5f4-6a60ada926f8"));
    assert!(!is_uuid("cache-break-state"));
    assert!(!is_uuid("c2208a55-e607-4156-b5f4-6a60ada926fz"));
}
