//! Closes linked Git worktrees that no live agent owns, after saving their work.
//!
//! A worktree is orphaned when it is not locked, no live Claude Code session id appears in its
//! path (scratchpad worktrees live under `<slug>/<session id>/scratchpad/`), no Orca terminal and
//! no process has its cwd inside it, and neither its Git metadata nor any dirty file changed for
//! `IDLE_MS`. Before removal, uncommitted changes (untracked included, ignored excluded) and a
//! detached HEAD that no ref contains are committed to `refs/rescue/<name>-<stamp>` in the shared
//! repository, so `git checkout refs/rescue/...` restores them. Branches are never deleted.

use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

const GIT_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) const IDLE_MS: i64 = 3 * 3_600_000;

pub struct Owners<'a> {
    pub sessions: &'a HashSet<String>,
    pub terminal_paths: &'a HashSet<PathBuf>,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Entry {
    pub(crate) path: PathBuf,
    pub(crate) head: String,
    pub(crate) branch: Option<String>,
    pub(crate) locked: bool,
    pub(crate) prunable: bool,
}

pub fn reap(repos: &[PathBuf], owners: &Owners, now: i64, dry_run: bool) {
    let mut cwds: Option<Vec<PathBuf>> = None;
    for repo in repos {
        let list = match git(repo, &["worktree", "list", "--porcelain"]) {
            Ok(s) => s,
            Err(e) => {
                crate::log(&format!("worktrees: {}: {e:#}", repo.display()));
                continue;
            }
        };
        let entries = parse(&list);
        if entries.iter().any(|e| e.prunable) && !dry_run {
            let _ = git(repo, &["worktree", "prune"]);
        }
        // The first entry is the main worktree.
        for e in entries.iter().skip(1).filter(|e| !e.locked && !e.prunable) {
            if owned_by_session(&e.path, owners.sessions) || owners.terminal_paths.iter().any(|p| p.starts_with(&e.path)) {
                continue;
            }
            let dirty = match dirty_paths(&e.path) {
                Ok(d) => d,
                Err(err) => {
                    crate::log(&format!("worktrees: {}: status failed: {err:#}", e.path.display()));
                    continue;
                }
            };
            if now - last_touched(&e.path, &dirty) < IDLE_MS {
                continue;
            }
            let cwds = cwds.get_or_insert_with(process_cwds);
            if cwds.iter().any(|c| c.starts_with(&e.path)) {
                continue;
            }
            if dry_run {
                crate::log(&format!("worktrees: would close {} ({} dirty) (DRY_RUN)", e.path.display(), dirty.len()));
                continue;
            }
            match close(repo, e, !dirty.is_empty(), now) {
                Ok(Some(r)) => crate::log(&format!("worktrees: closed {}, work saved at {r}", e.path.display())),
                Ok(None) => crate::log(&format!("worktrees: closed {} (nothing unsaved)", e.path.display())),
                Err(err) => crate::log(&format!("worktrees: {}: close failed: {err:#}", e.path.display())),
            }
        }
    }
}

pub(crate) fn parse(porcelain: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    for block in porcelain.split("\n\n").filter(|b| !b.trim().is_empty()) {
        let mut e = Entry::default();
        for line in block.lines() {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            match key {
                "worktree" => e.path = PathBuf::from(value),
                "HEAD" => e.head = value.to_string(),
                "branch" => e.branch = Some(value.to_string()),
                "locked" => e.locked = true,
                "prunable" => e.prunable = true,
                _ => {}
            }
        }
        out.push(e);
    }
    out
}

pub(crate) fn owned_by_session(path: &Path, sessions: &HashSet<String>) -> bool {
    path.components().any(|c| sessions.contains(c.as_os_str().to_string_lossy().as_ref()))
}

/// Paths from `git status`, relative to the worktree, untracked included.
pub(crate) fn dirty_paths(wt: &Path) -> Result<Vec<PathBuf>> {
    let out = git(wt, &["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
    let mut paths = Vec::new();
    let mut fields = out.split('\0').filter(|f| !f.is_empty());
    while let Some(f) = fields.next() {
        if f.len() > 3 {
            paths.push(PathBuf::from(&f[3..]));
        }
        // A rename record carries its source path as the next field.
        if f.starts_with('R') || f.starts_with('C') {
            fields.next();
        }
    }
    Ok(paths)
}

/// Newest mtime among the worktree's Git metadata, its root directory and its dirty files.
pub(crate) fn last_touched(wt: &Path, dirty: &[PathBuf]) -> i64 {
    let mut files: Vec<PathBuf> = vec![wt.to_path_buf()];
    if let Ok(gitdir) = git(wt, &["rev-parse", "--absolute-git-dir"]) {
        let gitdir = PathBuf::from(gitdir.trim());
        files.extend(["index", "HEAD", "logs/HEAD"].iter().map(|f| gitdir.join(f)));
    }
    files.extend(dirty.iter().map(|p| wt.join(p)));
    files
        .iter()
        .filter_map(|p| std::fs::symlink_metadata(p).and_then(|m| m.modified()).ok())
        .filter_map(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .max()
        .unwrap_or(0)
}

/// Current working directories of this user's processes.
pub(crate) fn process_cwds() -> Vec<PathBuf> {
    let Ok(out) = Command::new("/usr/sbin/lsof").args(["-a", "-d", "cwd", "-F", "n"]).output() else { return Vec::new() };
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.strip_prefix('n')).map(PathBuf::from).collect()
}

/// Saves unsaved work to a rescue ref, then removes the worktree. Returns the ref when one was written.
fn close(repo: &Path, e: &Entry, dirty: bool, now: i64) -> Result<Option<String>> {
    let saved = if dirty {
        Some(snapshot(&e.path)?)
    } else if e.branch.is_none() && !contained(repo, &e.head)? {
        Some(e.head.clone())
    } else {
        None
    };
    let rescue = match saved {
        Some(commit) => {
            let name: String = e
                .path
                .file_name()
                .map(|n| n.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect())
                .unwrap_or_else(|| "worktree".into());
            let r = format!("refs/rescue/{name}-{}", now / 1000);
            git(repo, &["update-ref", &r, &commit])?;
            Some(r)
        }
        None => None,
    };
    git(repo, &["worktree", "remove", "--force", &e.path.to_string_lossy()])?;
    Ok(rescue)
}

/// A commit on top of HEAD holding the worktree's tracked and untracked changes; the real index is untouched.
fn snapshot(wt: &Path) -> Result<String> {
    let index = std::env::temp_dir().join(format!("limit-resume-index-{}", std::process::id()));
    let _ = std::fs::remove_file(&index);
    let env = [("GIT_INDEX_FILE", index.as_path())];
    let result = (|| {
        git_env(wt, &["read-tree", "HEAD"], &env)?;
        git_env(wt, &["add", "-A"], &env)?;
        let tree = git_env(wt, &["write-tree"], &env)?;
        let msg = format!("rescue: uncommitted work of {}", wt.display());
        let commit = git(wt, &["commit-tree", tree.trim(), "-p", "HEAD", "-m", &msg])?;
        Ok(commit.trim().to_string())
    })();
    let _ = std::fs::remove_file(&index);
    result
}

/// Whether any branch, remote branch, tag or earlier rescue ref already contains `commit`.
fn contained(repo: &Path, commit: &str) -> Result<bool> {
    let refs = git(repo, &["for-each-ref", "--count=1", "--contains", commit, "refs/heads", "refs/remotes", "refs/tags", "refs/rescue"])?;
    Ok(!refs.trim().is_empty())
}

pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String> {
    git_env(dir, args, &[])
}

fn git_env(dir: &Path, args: &[&str], env: &[(&str, &Path)]) -> Result<String> {
    git_within(dir, args, env, GIT_TIMEOUT)
}

/// `git` with its own time limit, for a caller that cannot wait out `GIT_TIMEOUT`.
pub(crate) fn git_within(dir: &Path, args: &[&str], env: &[(&str, &Path)], limit: Duration) -> Result<String> {
    let mut cmd = Command::new("git");
    // `git status` would otherwise rewrite the index and reset the idle clock on every pass.
    cmd.env("GIT_OPTIONAL_LOCKS", "0").arg("-C").arg(dir).args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("spawn git")?;
    // Pipes drain on their own threads so a large status never fills them while we wait.
    let drain = |r: Option<Box<dyn Read + Send>>| std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = r {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let stdout = drain(child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let stderr = drain(child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().context("wait for git")? {
            break status;
        }
        // A read on /Volumes/<external> can block on an unanswered removable-volume prompt; one
        // such status held the pass lock for 15 min on 2026-10-26 and stopped every move.
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            bail!("git {} in {} timed out after {} s", args.join(" "), dir.display(), limit.as_secs());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let (out, err) = (stdout.join().unwrap_or_default(), stderr.join().unwrap_or_default());
    if !status.success() {
        bail!("git {} exited {}: {}", args.join(" "), status, String::from_utf8_lossy(&err).trim());
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_entries_are_parsed() {
        let text = "worktree /r\nHEAD aaa\nbranch refs/heads/main\n\nworktree /t/wt\nHEAD bbb\ndetached\n\nworktree /d\nHEAD ccc\ndetached\nlocked TestFlight archive tree\n\nworktree /gone\nHEAD ddd\nbranch refs/heads/x\nprunable gitdir file points to non-existent location\n";
        let e = parse(text);
        assert_eq!(e.len(), 4);
        assert_eq!(e[1], Entry { path: "/t/wt".into(), head: "bbb".into(), ..Default::default() });
        assert!(e[2].locked && e[3].prunable);
        assert_eq!(e[3].branch.as_deref(), Some("refs/heads/x"));
    }

    #[test]
    fn scratchpad_path_maps_to_its_session() {
        let live: HashSet<String> = ["7c5ae6fa-9d91-4df7-9729-06fc903cf181".to_string()].into();
        assert!(owned_by_session(Path::new("/private/tmp/claude-501/-Users-x/7c5ae6fa-9d91-4df7-9729-06fc903cf181/scratchpad/wt"), &live));
        assert!(!owned_by_session(Path::new("/private/tmp/claude-501/-Users-x/00000000-0000-0000-0000-000000000000/scratchpad/wt"), &live));
    }

    #[test]
    fn orphan_with_dirty_and_untracked_work_is_saved_then_removed() {
        let tmp = std::env::temp_dir().join(format!("limit-resume-wt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let repo = tmp.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |dir: &Path, args: &[&str]| git(dir, args).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "base"]);
        let wt = tmp.join("wt");
        run(&repo, &["worktree", "add", "-q", "--detach", &wt.to_string_lossy()]);
        std::fs::write(wt.join("new.txt"), "work\n").unwrap();

        let dirty = dirty_paths(&wt).unwrap();
        assert_eq!(dirty, vec![PathBuf::from("new.txt")]);
        let entry = parse(&run(&repo, &["worktree", "list", "--porcelain"])).remove(1);
        let r = close(&repo, &entry, true, 1_000_000).unwrap().unwrap();
        assert!(!wt.exists());
        assert_eq!(run(&repo, &["show", &format!("{r}:new.txt")]), "work\n");
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
