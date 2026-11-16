//! Reclaims Claude Code session temp directories: `/private/tmp/claude-<uid>/<project>/<session>/`.
//!
//! A session directory is touched only when no live process holds its id (`live_sessions`) and its
//! newest transcript write and shallow directory change are older than a threshold:
//!   - `HEAVY_MS` (6 h): regenerable heavy trees inside `scratchpad/` go: plain checkout copies (a
//!     directory holding `my-app/web` or `my-app/ios` without `.git`), `node_modules`, `.vite`,
//!     `.next`, Xcode DerivedData trees, Cargo `target` directories, `*.logarchive`, `*.spindump`.
//!   - `DROP_MS` (3 d): the whole session directory goes, except report runs (a directory holding
//!     `spec.json`, which `report` reads back for encrypted pages) until `KEEP_REPORT_MS` (7 d).
//!
//! Git worktrees (a `.git` entry) are never entered or removed here: `worktrees` closes them after
//! saving unsaved work. Removal renames into `REAP_ROOT` and a detached `rm -rf` empties it, so a
//! pass never blocks on a tree of half a million files. Passes run at most every `EVERY_MS`.

use std::collections::HashSet;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::UNIX_EPOCH;

const HOUR_MS: i64 = 3_600_000;
pub(crate) const HEAVY_MS: i64 = 6 * HOUR_MS;
pub(crate) const DROP_MS: i64 = 72 * HOUR_MS;
pub(crate) const KEEP_REPORT_MS: i64 = 168 * HOUR_MS;
const EVERY_MS: i64 = HOUR_MS / 2;
const REAP_ROOT: &str = "/private/tmp/limit-resume-reap";
const HEAVY_NAMES: &[&str] = &["node_modules", ".vite", ".next"];
/// How deep under `scratchpad/` heavy trees are looked for.
const HEAVY_DEPTH: usize = 4;

#[derive(Debug, PartialEq)]
pub(crate) enum Action {
    /// Remove these heavy trees and keep the session directory.
    Prune(Vec<PathBuf>),
    /// Remove these entries; the session directory itself goes once they are all the content.
    Drop(Vec<PathBuf>),
}

/// One throttled pass, as the launchd run calls it.
pub fn pass(home: &Path, now: i64, dry_run: bool) {
    let stamp = home.join("Library/Application Support/limit-resume/scratch-last");
    if !dry_run && now - mtime_ms(&stamp).unwrap_or(0) < EVERY_MS {
        return;
    }
    run(home, now, dry_run);
    if !dry_run {
        let _ = std::fs::write(&stamp, now.to_string());
    }
}

/// One unthrottled pass: decides every session directory and removes (or, dry, reports) its targets.
pub fn run(home: &Path, now: i64, dry_run: bool) {
    // SAFETY: getuid has no preconditions and cannot fail.
    let root = PathBuf::from(format!("/private/tmp/claude-{}", unsafe { libc::getuid() }));
    let live: HashSet<String> = crate::live_sessions(home).into_iter().map(|s| s.id).collect();
    let configs = crate::configs(home);
    let mut moved = 0;
    for project in read_dirs(&root) {
        let slug = project.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        for session in read_dirs(&project) {
            let id = session.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if !is_uuid(&id) || live.contains(&id) {
                continue;
            }
            let idle = now - last_touched(&session, &configs, &slug, &id);
            let Some(action) = decide(&session, idle) else { continue };
            let (verb, targets) = match &action {
                Action::Prune(t) => ("prune", t),
                Action::Drop(t) => ("drop", t),
            };
            for target in targets {
                if dry_run {
                    crate::log(&format!("scratch: would {verb} {} (idle {:.1} h)", target.display(), idle as f64 / HOUR_MS as f64));
                } else if discard(target, now, moved) {
                    moved += 1;
                    crate::log(&format!("scratch: {verb} {} (idle {:.1} h)", target.display(), idle as f64 / HOUR_MS as f64));
                }
            }
            if !dry_run && matches!(action, Action::Drop(_)) {
                // Both are empty only when every entry went; a kept report run or worktree stays.
                let _ = std::fs::remove_dir(session.join("scratchpad"));
                let _ = std::fs::remove_dir(&session);
            }
        }
    }
    if !dry_run && (moved > 0 || Path::new(REAP_ROOT).exists()) {
        empty_reap_root();
    }
}

pub(crate) fn is_uuid(name: &str) -> bool {
    let groups: Vec<&str> = name.split('-').collect();
    groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12]) && groups.iter().all(|g| g.chars().all(|c| c.is_ascii_hexdigit()))
}

/// What a dead session directory idle for `idle` ms needs, if anything.
pub(crate) fn decide(session: &Path, idle: i64) -> Option<Action> {
    if idle >= DROP_MS {
        let mut targets = Vec::new();
        for entry in read_entries(session) {
            if entry.file_name().is_some_and(|n| n == "scratchpad") {
                targets.extend(read_entries(&entry).into_iter().filter(|child| !kept_on_drop(child, idle)));
            } else {
                targets.push(entry);
            }
        }
        return (!targets.is_empty()).then_some(Action::Drop(targets));
    }
    if idle >= HEAVY_MS {
        let mut targets = Vec::new();
        heavy_trees(&session.join("scratchpad"), 0, &mut targets);
        return (!targets.is_empty()).then_some(Action::Prune(targets));
    }
    None
}

/// A scratchpad child that survives the 3-day drop: a worktree, or a report run younger than 7 days.
fn kept_on_drop(child: &Path, idle: i64) -> bool {
    holds_within(child, ".git", 2) || (idle < KEEP_REPORT_MS && holds_within(child, "spec.json", 2))
}

/// Collects heavy regenerable trees under `dir` without entering worktrees or matched trees.
fn heavy_trees(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth >= HEAVY_DEPTH {
        return;
    }
    for entry in read_entries(dir) {
        let Ok(meta) = entry.symlink_metadata() else { continue };
        let name = entry.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if meta.is_file() {
            if name.ends_with(".spindump") {
                out.push(entry);
            }
            continue;
        }
        if !meta.is_dir() || entry.join(".git").exists() {
            continue;
        }
        if is_heavy(&entry, &name) {
            out.push(entry);
        } else {
            heavy_trees(&entry, depth + 1, out);
        }
    }
}

pub(crate) fn is_heavy(dir: &Path, name: &str) -> bool {
    let checkout = |d: &Path| d.join("web").is_dir() || d.join("ios").is_dir();
    HEAVY_NAMES.contains(&name)
        || name.ends_with(".logarchive")
        || (name == "target" && dir.join("CACHEDIR.TAG").exists())
        || dir.join("ModuleCache.noindex").is_dir()
        || dir.join("CompilationCache.noindex").is_dir()
        || dir.join("Build/Intermediates.noindex").is_dir()
        || checkout(&dir.join("my-app"))
        || (name == "my-app" && checkout(dir))
}

/// Newest of the session's transcript writes (every account) and its shallow directory changes.
fn last_touched(session: &Path, configs: &[PathBuf], slug: &str, id: &str) -> i64 {
    let mut newest = shallow_mtime(session, 2);
    for config in configs {
        let base = config.join("projects").join(slug);
        for path in [base.join(format!("{id}.jsonl")), base.join(id)] {
            newest = newest.max(mtime_ms(&path).unwrap_or(0));
        }
    }
    newest
}

fn shallow_mtime(dir: &Path, depth: usize) -> i64 {
    let mut newest = mtime_ms(dir).unwrap_or(0);
    if depth > 0 {
        for entry in read_entries(dir) {
            if entry.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                newest = newest.max(shallow_mtime(&entry, depth - 1));
            } else {
                newest = newest.max(mtime_ms(&entry).unwrap_or(0));
            }
        }
    }
    newest
}

fn holds_within(dir: &Path, name: &str, depth: usize) -> bool {
    if dir.join(name).exists() {
        return true;
    }
    depth > 0 && read_dirs(dir).iter().any(|d| holds_within(d, name, depth - 1))
}

/// Renames `target` into `REAP_ROOT`; true when it moved.
fn discard(target: &Path, now: i64, n: usize) -> bool {
    let reap = Path::new(REAP_ROOT);
    let dest = reap.join(format!("{now}-{n}"));
    match std::fs::create_dir_all(reap).and_then(|()| std::fs::rename(target, &dest)) {
        Ok(()) => true,
        Err(e) => {
            crate::log(&format!("scratch: cannot move {}: {e}", target.display()));
            false
        }
    }
}

/// Empties `REAP_ROOT` in its own process group, so launchd ending this job does not stop it.
fn empty_reap_root() {
    let spawned = Command::new("/bin/rm")
        .args(["-rf", REAP_ROOT])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    if let Err(e) = spawned {
        crate::log(&format!("scratch: rm of {REAP_ROOT} failed to start: {e}"));
    }
}

fn read_entries(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default()
}

fn read_dirs(dir: &Path) -> Vec<PathBuf> {
    read_entries(dir).into_iter().filter(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir())).collect()
}

fn mtime_ms(path: &Path) -> Option<i64> {
    let modified = path.symlink_metadata().ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_millis() as i64)
}

#[cfg(test)]
#[path = "scratch_tests.rs"]
mod tests;
