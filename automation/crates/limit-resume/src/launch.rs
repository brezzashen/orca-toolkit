//! `limit-resume launch`: starts a new agent session for a dispatched task in an Orca tab, under the
//! account `route` ranks first, and checks the session runs there.
//!
//! `orca agent launch --agent claude` starts every Claude chat under Orca's fixed
//! `agentDefaultEnv.claude.CLAUDE_CONFIG_DIR` setting and reads no quota. On 2026-10-22 that put a
//! dispatched task on cc3 with 7% of its weekly window left, so `script-guard` refuses it and points
//! here. A Claude target runs `claude --dangerously-skip-permissions PROMPT` with its config
//! directory; with no Claude account left, AG1 or Codex takes the prompt (`ag1` launch commands).
//! A multi-line or long prompt goes through a file and `"$(cat …)"`, so the shell Orca types the
//! command into never sees a continuation prompt.
//!
//!   limit-resume launch --prompt TEXT | --prompt-file PATH [--title T] [--cwd DIR]
//!                       [--account cc2|work] [--model ID | --lead fable] [--remote-control NAME] [--no-wait] [--json]
//!   DRY_RUN=1 limit-resume launch …   print the choice and the command, open nothing
//!
//! `--lead fable` is for a task that model must lead (maintainer 2026-11-10: crash retros, system
//! high-usage retros and the SEO daily retro): it starts on Fable on a Claude account with room in
//! its Fable window, else on the fallback model (Opus 5.5) on a Claude account, else under AG1 or
//! Codex, and the receipt's `lead` names what was wanted and what runs. `--model ID` stays strict:
//! that model or another agent, never the fallback.
//!
//! Without `--cwd` a prompt that belongs to another registered repository (a C4D task launched
//! from my-repo) starts in that repository (`launch_route.rs`).

use crate::{ag1, route, sh_quote};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const INLINE_PROMPT_CHARS: usize = 1_500;
const SESSION_WAIT: Duration = Duration::from_secs(90);
const TITLE_CHARS: usize = 24;

#[derive(Debug, Default, PartialEq)]
struct Args {
    prompt: Option<String>,
    prompt_file: Option<PathBuf>,
    title: Option<String>,
    cwd: Option<PathBuf>,
    account: Option<String>,
    /// The model the task starts on instead of the account's default (`claude-fable-5-2`).
    model: Option<String>,
    /// The model family that must lead the task, with its fallback when no account has room (`fable`).
    lead: Option<String>,
    remote_control: Option<String>,
    no_wait: bool,
    json: bool,
}

fn parse_args(raw: &[String]) -> Result<Args> {
    let mut a = Args::default();
    let mut it = raw.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().with_context(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--prompt" => a.prompt = Some(value()?),
            "--prompt-file" => a.prompt_file = Some(PathBuf::from(value()?)),
            "--title" => a.title = Some(value()?),
            "--cwd" => a.cwd = Some(PathBuf::from(value()?)),
            "--account" => a.account = Some(value()?),
            "--model" => a.model = Some(value()?),
            "--lead" => a.lead = Some(value()?),
            "--remote-control" => a.remote_control = Some(value()?),
            "--no-wait" => a.no_wait = true,
            "--json" => a.json = true,
            other => bail!("unknown launch argument {other}"),
        }
    }
    if a.prompt.is_some() == a.prompt_file.is_some() {
        bail!("usage: limit-resume launch --prompt TEXT | --prompt-file PATH [--title T] [--cwd DIR] [--account A] [--model ID | --lead fable] [--remote-control NAME] [--no-wait] [--json]");
    }
    if a.model.is_some() && a.lead.is_some() {
        bail!("--model names one model and never changes it; --lead falls back when no account has room: give one of them");
    }
    Ok(a)
}

/// The shell word that expands to the prompt: quoted inline when short and one line, else read
/// from a file the caller gave or this launch wrote.
fn prompt_word(prompt: Option<&str>, file: Option<&Path>, spill: &Path) -> Result<String> {
    let path = match (prompt, file) {
        (_, Some(f)) => f.to_path_buf(),
        (Some(p), None) if p.contains('\n') || p.chars().count() > INLINE_PROMPT_CHARS => {
            std::fs::create_dir_all(spill.parent().context("prompt path has no parent")?)?;
            std::fs::write(spill, p)?;
            spill.to_path_buf()
        }
        (Some(p), None) => return Ok(sh_quote(p)),
        (None, None) => bail!("no prompt"),
    };
    let path = std::fs::canonicalize(&path).with_context(|| format!("prompt file {}", path.display()))?;
    Ok(format!("\"$(cat {})\"", sh_quote(&path.to_string_lossy())))
}

/// The command that starts `a` in `cwd` on the prompt, or `None` when that agent cannot start here.
/// `model` is the ` --model <id>` word of a Claude account that does not start on its profile's default.
fn command(home: &Path, a: &route::Account, cwd: &str, prompt: &str, rc: Option<&str>, model: &str) -> Option<String> {
    let start = match a.agent {
        route::Agent::Claude => {
            let rc = rc.map_or(String::new(), |n| format!(" --remote-control {}", sh_quote(n)));
            // `command claude` skips the zsh `claude` wrapper; the config variable picks the account.
            return Some(format!("{} && cd {} && command claude --dangerously-skip-permissions{model}{rc} {prompt}", route::config_env(home, &a.home), sh_quote(cwd)));
        }
        route::Agent::Ag1 => ag1::launcher(home).map(|l| ag1::ag1_launch(&l))?,
        route::Agent::Codex => ag1::codex_launch(a)?,
    };
    Some(format!("cd {} && {} {prompt}", sh_quote(cwd), start.command))
}

/// The account to start, its command and the model it changes to, if any: the named or pinned
/// Claude account, else the first ranked account that can start. A Claude account is ranked on its
/// profile's default model; when none has room for that, one starts on the fallback model
/// (`model::fallback`) before AG1 or Codex take the task. A model named with `--model` (`explicit`)
/// replaces the default and is never changed.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn choose<'a>(home: &Path, accounts: &'a [route::Account], key: Option<&str>, now: i64, word: &str, cwd: &str, rc: Option<&str>, explicit: Option<&str>) -> Result<(&'a route::Account, String, Option<&'static str>)> {
    choose_led(home, accounts, key, now, word, cwd, rc, explicit, None)
}

/// `choose` for a task the family `lead` must lead (`--lead`): every Claude account is ranked on
/// that family's window instead of its profile's default, and the same fallback order applies.
#[allow(clippy::too_many_arguments)]
fn choose_led<'a>(home: &Path, accounts: &'a [route::Account], key: Option<&str>, now: i64, word: &str, cwd: &str, rc: Option<&str>, explicit: Option<&str>, lead: Option<&'static str>) -> Result<(&'a route::Account, String, Option<&'static str>)> {
    let named = explicit.map_or(String::new(), |m| format!(" --model {}", sh_quote(m)));
    // The model word of an account that starts without a fallback: the named model, or the lead
    // family where the profile defaults to another one.
    let start = |a: &route::Account| lead.map_or_else(|| named.clone(), |f| crate::model::flag(None, Some(f), &a.home));
    if let Some(key) = key {
        let a = route::find(accounts, key).with_context(|| format!("no Claude account {key}"))?;
        return Ok((a, command(home, a, cwd, word, rc, &start(a)).context("no command for the named account")?, None));
    }
    let own = |a: &route::Account| match (lead, explicit) {
        (Some(f), _) => (a.agent == route::Agent::Claude).then_some(f),
        (None, Some(m)) => (a.agent == route::Agent::Claude).then(|| crate::model::family(m)).flatten(),
        (None, None) => route::own_model(a),
    };
    let fallback = |a: &route::Account| own(a).filter(|_| explicit.is_none()).and_then(crate::model::fallback);
    let ranked = route::rank_by(accounts, &[], now, route::Work::Launch, &own);
    let switched: Vec<&route::Account> = route::rank_by(accounts, &[], now, route::Work::Launch, &fallback).into_iter().filter(|a| fallback(a).is_some()).collect();
    let mut load = std::collections::HashMap::new();
    for s in crate::live_sessions(home) {
        *load.entry(s.config).or_insert(0) += 1;
    }
    route::pick(&ranked, &load)
        .map(|a| (a, None))
        .or_else(|| route::pick(&switched, &load).map(|a| (a, fallback(a))))
        .into_iter()
        .chain(ranked.iter().copied().map(|a| (a, None)))
        .find_map(|(a, model)| {
            let flag = model.map_or_else(|| start(a), |family| crate::model::flag(None, Some(family), &a.home));
            command(home, a, cwd, word, rc, &flag).map(|c| (a, c, model))
        })
        .with_context(|| format!("no account has quota left:\n{}", route::describe(accounts, &ranked, now, route::Work::Launch, &own).join("\n")))
}

fn default_title(prompt: Option<&str>) -> String {
    let first = prompt.and_then(|p| p.lines().map(str::trim).find(|l| !l.is_empty())).unwrap_or("派工");
    first.chars().take(TITLE_CHARS).collect()
}

/// The worktree root Orca's `path:` selector names; a plain directory when `cwd` is not in one.
fn worktree_root(cwd: &Path) -> PathBuf {
    std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
        .unwrap_or_else(|| cwd.to_path_buf())
}

/// Waits until a Claude process runs in `handle`, and fails when it runs on another account.
fn confirm_account(home: &Path, handle: &str, target: &Path) -> Result<String> {
    crate::accept_trust(handle);
    let start = Instant::now();
    loop {
        if let Some(s) = crate::live_sessions(home).into_iter().find(|s| s.handle.as_deref() == Some(handle)) {
            if s.config != target {
                bail!("{handle} runs on {} instead of {}", s.config.display(), target.display());
            }
            return Ok(s.id);
        }
        if start.elapsed() > SESSION_WAIT {
            bail!("no Claude process started in {handle} within {} s", SESSION_WAIT.as_secs());
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn append_log(home: &Path, line: &str) {
    let path = home.join("Library/Logs/limit-resume.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{} launch: {line}", crate::stamp());
    }
}

pub fn run(raw: &[String]) -> Result<()> {
    let args = parse_args(raw)?;
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    // Without --cwd the task starts in the repository its prompt belongs to (`launch_route.rs`).
    let prompt_text = args.prompt.clone().or_else(|| args.prompt_file.as_ref().and_then(|f| std::fs::read_to_string(f).ok())).unwrap_or_default();
    let (cwd, routed) = match &args.cwd {
        Some(c) => (std::fs::canonicalize(c).with_context(|| format!("--cwd {}", c.display()))?, None),
        None => {
            let here = std::env::current_dir()?;
            crate::launch_route::route(&home, &here, &prompt_text).map_or((here, None), |r| (r.dir, Some(r.reason)))
        }
    };
    let now = crate::now_ms();
    let spill = crate::state_path().with_file_name("launch").join(format!("{now}.md"));
    let word = prompt_word(args.prompt.as_deref(), args.prompt_file.as_deref(), &spill)?;
    let (report, accounts) = crate::probed(&home)?;
    let pinned = std::env::var("LIMIT_RESUME_TARGET").ok().filter(|k| !k.is_empty());
    let key = args.account.as_deref().or(pinned.as_deref());
    let cwd_text = cwd.to_string_lossy().into_owned();
    let lead = args.lead.as_deref().map(|l| crate::model::family(l).with_context(|| format!("--lead {l}: unknown model family"))).transpose()?;
    let (account, cmd, model) = choose_led(&home, &accounts, key, now, &word, &cwd_text, args.remote_control.as_deref(), args.model.as_deref(), lead)?;
    let title = args.title.clone().unwrap_or_else(|| default_title(args.prompt.as_deref()));
    let mut out = json!({ "alias": account.alias, "agent": account.agent.name(), "profile": account.profile,
        "home": account.home, "title": title, "source": route::source(&report) });
    if let Some(model) = model {
        // No Claude account has room for its default model; the task starts on the fallback model.
        out["model"] = Value::from(model);
    }
    if let Some(wanted) = lead {
        // What leads the task: the wanted family, its fallback, or `null` under AG1 or Codex.
        let runs = (account.agent == route::Agent::Claude).then(|| model.unwrap_or(wanted));
        out["lead"] = json!({ "wanted": wanted, "runs": runs });
    }
    if let Some(reason) = routed {
        out["routed"] = json!({ "cwd": cwd_text, "reason": reason });
    }
    if std::env::var("DRY_RUN").is_ok_and(|v| v == "1") {
        out["command"] = Value::from(cmd);
        return print(&out, args.json);
    }
    let selector = format!("path:{}", worktree_root(&cwd).display());
    let (handle, held) = crate::resume_tab::create_new(&selector, &title, &cmd)?;
    out["handle"] = Value::from(handle.clone());
    append_log(&home, &format!("{title}: {} in {handle} ({cwd_text})", account.label()));
    if account.agent == route::Agent::Claude && !args.no_wait {
        let session = confirm_account(&home, &handle, &account.home).with_context(|| format!("opened {handle}, but the account check failed"))?;
        out["session"] = Value::from(session);
    }
    drop(held);
    print(&out, args.json)
}

fn print(out: &Value, json: bool) -> Result<()> {
    if json {
        println!("{out}");
    } else {
        let s = |k: &str| out[k].as_str().unwrap_or("—").to_string();
        println!("{} · {} [{}] → {} ({})", s("alias"), s("profile"), s("agent"), s("handle"), s("title"));
        // The exact session to wait on: coordinators matched launched tabs by slug words, which other
        // tabs also mention, and polled in loops instead (probe R21, conversation retro 88095794513163098809).
        if let Some(lines) = wait_lines(out) {
            println!("{lines}");
        }
        if out["lead"].is_object() && out["lead"]["runs"] != out["lead"]["wanted"] {
            println!("lead: no account has room for {}; {} leads instead", s_or(&out["lead"]["wanted"], "?"), s_or(&out["lead"]["runs"], &s("agent")));
        }
        if let Some(c) = out["command"].as_str() {
            println!("command: {c}");
        }
        if let Some(r) = out["routed"].as_object() {
            println!("cwd: {} ({})", r["cwd"].as_str().unwrap_or(""), r["reason"].as_str().unwrap_or(""));
        }
    }
    Ok(())
}

fn s_or(v: &Value, other: &str) -> String {
    v.as_str().unwrap_or(other).to_string()
}

fn wait_lines(out: &Value) -> Option<String> {
    let id = out["session"].as_str().filter(|id| id.len() >= 8 && id.is_ascii())?;
    Some(format!("session: {id}\nwait: session-status {} --wait-idle 30m --answer  (blocks until its turn ends)", &id[..8]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_confirmed_claude_launch_names_its_session_and_wait_command() {
        let out = serde_json::json!({"session": "0bd200b2-720d-4035-8d25-0eafa330ef47"});
        let lines = wait_lines(&out).expect("wait lines");
        assert!(lines.starts_with("session: 0bd200b2-720d-4035-8d25-0eafa330ef47\n"));
        assert!(lines.contains("wait: session-status 0bd200b2 --wait-idle 30m --answer"));
        assert!(wait_lines(&serde_json::json!({"handle": "term_a"})).is_none());
    }

    const H: i64 = 3_600_000;

    fn acct(alias: &str, agent: route::Agent, left: f64) -> route::Account {
        route::Account {
            alias: alias.into(),
            agent,
            profile: alias.into(),
            home: PathBuf::from(format!("/u/.claude-profiles/{alias}")),
            switch: (agent == route::Agent::Codex).then(|| format!("cxp {alias}")),
            weekly_left: Some(left),
            weekly_reset_ms: Some(100 * H),
            session_left: None,
            session_reset_ms: None,
            scoped: Vec::new(),
            observed_ms: None,
            issue: None,
        }
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_exhausted_account_is_never_chosen() {
        let a = [acct("cc3", route::Agent::Claude, 1.0), acct("cc5", route::Agent::Claude, 87.0)];
        let (chosen, cmd, _) = choose(Path::new("/u"), &a, None, 0, "'go'", "/w", None, None).unwrap();
        assert_eq!(chosen.alias, "cc5");
        assert_eq!(cmd, "export CLAUDE_CONFIG_DIR='/u/.claude-profiles/cc5' && cd '/w' && command claude --dangerously-skip-permissions 'go'");
    }

    #[test]
    fn a_new_task_drains_the_account_that_resets_first() {
        let mut draining = acct("cc3", route::Agent::Claude, 4.0);
        draining.weekly_reset_ms = Some(2 * H);
        let a = [draining, acct("cc5", route::Agent::Claude, 87.0)];
        let (chosen, _, _) = choose(Path::new("/u"), &a, None, 0, "'go'", "/w", None, None).unwrap();
        assert_eq!(chosen.alias, "cc3");
    }

    #[test]
    fn a_new_task_starts_on_the_fallback_model_only_when_no_account_has_the_default() {
        let dir = std::env::temp_dir().join(format!("limit-resume-launch-model-{}", std::process::id()));
        let profile = |alias: &str, fable: f64| {
            let mut a = acct(alias, route::Agent::Claude, 60.0);
            a.home = dir.join(alias);
            std::fs::create_dir_all(&a.home).unwrap();
            std::fs::write(a.home.join("settings.json"), r#"{"model":"fable"}"#).unwrap();
            a.scoped.push(route::Scoped { model: "fable".into(), left: fable, reset_ms: Some(100 * H) });
            a
        };
        // cc5 still has Fable: the task starts there on its default model, no flag.
        let a = [profile("cc3", 0.0), profile("cc5", 30.0), acct("co2", route::Agent::Codex, 52.0)];
        let (chosen, cmd, model) = choose(Path::new("/u"), &a, None, 0, "'go'", "/w", None, None).unwrap();
        assert_eq!((chosen.alias.as_str(), model), ("cc5", None));
        assert!(!cmd.contains("--model"), "{cmd}");
        // No account has Fable: Opus on a Claude account comes before Codex.
        let a = [profile("cc3", 0.0), profile("cc5", 1.0), acct("co2", route::Agent::Codex, 52.0)];
        let (chosen, cmd, model) = choose(Path::new("/u"), &a, None, 0, "'go'", "/w", None, None).unwrap();
        assert_eq!((chosen.agent, model), (route::Agent::Claude, Some("opus")));
        assert!(cmd.ends_with("command claude --dangerously-skip-permissions --model 'claude-opus-5-5' 'go'"), "{cmd}");
        // A model named by the caller is ranked on its own window and never replaced.
        let a = [profile("cc3", 0.0), profile("cc5", 30.0)];
        let (chosen, cmd, model) = choose(Path::new("/u"), &a, None, 0, "'go'", "/w", None, Some("claude-opus-5-5")).unwrap();
        assert_eq!(model, None);
        assert!(cmd.ends_with("--model 'claude-opus-5-5' 'go'") && ["cc3", "cc5"].contains(&chosen.alias.as_str()), "{cmd}");
        let a = [profile("cc3", 0.0), acct("co2", route::Agent::Codex, 52.0)];
        let (chosen, _, model) = choose(Path::new("/u"), &a, None, 0, "'go'", "/w", None, Some("claude-fable-5-2")).unwrap();
        assert_eq!((chosen.alias.as_str(), model), ("co2", None), "a named Fable never becomes Opus");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_led_task_starts_on_its_model_whatever_the_profile_default_and_falls_back_when_it_ran_out() {
        let dir = std::env::temp_dir().join(format!("limit-resume-launch-lead-{}", std::process::id()));
        let profile = |alias: &str, fable: f64| {
            let mut a = acct(alias, route::Agent::Claude, 60.0);
            a.home = dir.join(alias);
            std::fs::create_dir_all(&a.home).unwrap();
            std::fs::write(a.home.join("settings.json"), r#"{"model":"claude-opus-5-5"}"#).unwrap();
            a.scoped.push(route::Scoped { model: "fable".into(), left: fable, reset_ms: Some(100 * H) });
            a
        };
        let led = |a: &[route::Account]| choose_led(Path::new("/u"), a, None, 0, "'go'", "/w", None, None, Some("fable")).map(|(c, cmd, m)| (c.alias.clone(), cmd, m)).unwrap();
        // The profiles default to Opus: the account with Fable left starts on Fable by flag.
        let (alias, cmd, model) = led(&[profile("cc3", 0.0), profile("cc5", 30.0), acct("co2", route::Agent::Codex, 52.0)]);
        assert_eq!((alias.as_str(), model), ("cc5", None));
        assert!(cmd.ends_with("command claude --dangerously-skip-permissions --model 'fable' 'go'"), "{cmd}");
        // No Fable anywhere: Opus on a Claude account leads before Codex takes the task.
        let (_, cmd, model) = led(&[profile("cc3", 0.0), profile("cc5", 1.0), acct("co2", route::Agent::Codex, 52.0)]);
        assert_eq!(model, Some("opus"));
        assert!(cmd.ends_with("command claude --dangerously-skip-permissions 'go'"), "the profile already defaults to the fallback: {cmd}");
        // A named account still starts on the lead model.
        let a = [profile("cc3", 0.0)];
        let (_, cmd, _) = choose_led(Path::new("/u"), &a, Some("cc3"), 0, "'go'", "/w", None, None, Some("fable")).unwrap();
        assert!(cmd.ends_with("--model 'fable' 'go'"), "{cmd}");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(parse_args(&strings(&["--prompt", "x", "--lead", "fable", "--model", "claude-opus-5-5"])).is_err());
        assert_eq!(parse_args(&strings(&["--prompt", "x", "--lead", "fable"])).unwrap().lead.as_deref(), Some("fable"));
    }

    #[test]
    fn no_claude_quota_falls_to_codex_and_none_fails() {
        let a = [acct("cc3", route::Agent::Claude, 1.5), acct("co2", route::Agent::Codex, 52.0)];
        let (chosen, cmd, _) = choose(Path::new("/u"), &a, None, 0, "'go'", "/w", None, None).unwrap();
        assert_eq!(chosen.alias, "co2");
        assert_eq!(cmd, "cd '/w' && cxp co2 && codex --no-daemon 'go'");
        let err = choose(Path::new("/u"), &a[..1], None, 0, "'go'", "/w", None, None).unwrap_err();
        assert!(format!("{err:#}").contains("cc3"), "{err:#}");
    }

    #[test]
    fn a_named_account_wins_and_remote_control_is_quoted() {
        let a = [acct("cc3", route::Agent::Claude, 50.0), acct("cc5", route::Agent::Claude, 87.0)];
        let (chosen, cmd, _) = choose(Path::new("/u"), &a, Some("cc3"), 0, "'go'", "/w", Some("a b"), None).unwrap();
        assert_eq!(chosen.alias, "cc3");
        assert!(cmd.contains("--remote-control 'a b' 'go'"), "{cmd}");
        assert!(choose(Path::new("/u"), &a, Some("co9"), 0, "'go'", "/w", None, None).is_err());
    }

    #[test]
    fn long_or_multiline_prompts_go_through_a_file() {
        let dir = std::env::temp_dir().join(format!("limit-resume-launch-{}", std::process::id()));
        let spill = dir.join("p.md");
        assert_eq!(prompt_word(Some("it's short"), None, &spill).unwrap(), "'it'\\''s short'");
        assert!(!spill.exists());
        let word = prompt_word(Some("line one\nline two"), None, &spill).unwrap();
        assert!(word.starts_with("\"$(cat '") && word.ends_with("p.md')\""), "{word}");
        assert_eq!(std::fs::read_to_string(&spill).unwrap(), "line one\nline two");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn args_need_exactly_one_prompt_source() {
        let a = parse_args(&strings(&["--prompt", "x", "--title", "T", "--json", "--no-wait"])).unwrap();
        assert_eq!((a.prompt.as_deref(), a.title.as_deref(), a.json, a.no_wait), (Some("x"), Some("T"), true, true));
        assert!(parse_args(&strings(&["--title", "T"])).is_err());
        assert!(parse_args(&strings(&["--prompt", "x", "--prompt-file", "f"])).is_err());
        assert!(parse_args(&strings(&["--prompt"])).is_err());
    }

    #[test]
    fn default_title_takes_the_first_line() {
        assert_eq!(default_title(Some("\n  Fix the login page\nmore")), "Fix the login page");
        assert_eq!(default_title(None), "派工");
    }
}
