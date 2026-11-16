//! What a helper tab opened by `api_watch` runs: it continues one Claude session that stopped on a
//! transient API error, in that session's own tab, and closes itself once the model answers.
//!
//! 1. The session must still run in `--target` and its transcript still end on an API error;
//!    otherwise someone already continued it and the helper just closes.
//! 2. A draft in the target's prompt box means a person is typing there, so the helper leaves it.
//! 3. It sends `PROMPT` and waits for real model output (`api_error::outcome`). A turn that ends on
//!    another API error is sent again after `BACKOFF_S`, at most `ATTEMPTS` sends in all.
//! 4. Success or a no-op closes the helper tab. A failure leaves it open with the reason, so the
//!    stalled task is not dropped silently.
//!
//! The result goes to `api-jobs/<error uuid>.json`, which `api_watch` reads.

use crate::api_error::{self, Outcome};
use crate::{log, now_ms, orca, screen_lines, Footer};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const PROMPT: &str = "继续完成上一条因 API 连接中断而停止的任务";
const ATTEMPTS: usize = 3;
const BACKOFF_S: [u64; 2] = [30, 120];
const TAKE_WAIT: Duration = Duration::from_secs(30);
const ANSWER_WAIT: Duration = Duration::from_secs(10 * 60);

struct Args {
    target: String,
    session: String,
    error: String,
}

fn parse(raw: &[String]) -> Result<Args> {
    let value = |flag: &str| raw.iter().position(|a| a == flag).and_then(|i| raw.get(i + 1)).cloned();
    let usage = "usage: limit-resume api-continue --target <handle> --session <id> --error <uuid>";
    Ok(Args {
        target: value("--target").context(usage)?,
        session: value("--session").context(usage)?,
        error: value("--error").context(usage)?,
    })
}

pub fn run(raw: &[String]) -> Result<()> {
    let a = parse(raw)?;
    let me = std::env::var("ORCA_TERMINAL_HANDLE").ok();
    let base = json!({ "helper": me, "target": a.target, "session": a.session, "pid": std::process::id() });
    write_job(&a.error, &base, "running", "");
    let result = continue_session(&a);
    let (state, detail) = match &result {
        Ok(d) => ("done", d.clone()),
        Err(e) => ("failed", format!("{e:#}")),
    };
    log(&format!("api-continue {}: {state}: {detail}", a.target));
    write_job(&a.error, &base, state, &detail);
    match (result, me) {
        (Ok(_), Some(handle)) => {
            // Closing the tab ends this process, so it is the last step.
            let _ = orca(&["terminal", "close", "--terminal", &handle, "--tab", "--json"]);
            Ok(())
        }
        (Ok(_), None) => Ok(()),
        (Err(e), _) => {
            println!("\nThis tab stays open so the failure is visible; close it when done.");
            Err(e)
        }
    }
}

/// Sends `PROMPT` until the model answers; returns what happened.
fn continue_session(a: &Args) -> Result<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    for attempt in 1..=ATTEMPTS {
        let s = crate::live_sessions(&home)
            .into_iter()
            .find(|s| s.id == a.session && s.handle.as_deref() == Some(a.target.as_str()))
            .with_context(|| format!("no live Claude process runs {} in {}", a.session, a.target))?;
        let transcript = crate::transcript_paths(&s.config, &s.id)
            .into_iter()
            .find(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .context("the session has no transcript")?;
        if api_error::stall(&transcript).is_none() {
            return Ok(format!("the session no longer ends on an API error (before send {attempt})"));
        }
        let screen = orca(&["terminal", "read", "--terminal", &a.target, "--screen", "--json"])?;
        let view = Footer::parse(&screen_lines(&screen)).context("no prompt box on the stalled tab")?;
        if !crate::suggestion::empty(&a.target, &view, false) {
            return Ok("the stalled tab holds a draft, left to the person typing".into());
        }
        let base = std::fs::metadata(&transcript)?.len();
        println!("send {attempt}/{ATTEMPTS}: continuing {} in {}", a.session, a.target);
        orca(&["terminal", "send", "--terminal", &a.target, "--text", PROMPT, "--enter", "--wait-submit", "10", "--json"])?;
        match wait(&transcript, base)? {
            Outcome::Answered => return Ok(format!("the model answered after send {attempt}")),
            Outcome::Pending => bail!("no model output within {} min of send {attempt}", ANSWER_WAIT.as_secs() / 60),
            Outcome::Failed(text) => {
                println!("send {attempt} ended on: {text}");
                if let Some(&s) = BACKOFF_S.get(attempt - 1) {
                    std::thread::sleep(Duration::from_secs(s));
                }
            }
        }
    }
    bail!("still stopping on API errors after {ATTEMPTS} sends")
}

/// Polls the transcript past `base` until the model answers, fails again or `ANSWER_WAIT` ends.
fn wait(transcript: &Path, base: u64) -> Result<Outcome> {
    let start = Instant::now();
    loop {
        match api_error::outcome(transcript, base) {
            Outcome::Pending => {}
            done => return Ok(done),
        }
        if start.elapsed() > TAKE_WAIT && !crate::resume_tab::took_prompt(transcript, base, PROMPT) {
            bail!("the stalled tab did not take the prompt within {} s", TAKE_WAIT.as_secs());
        }
        if start.elapsed() > ANSWER_WAIT {
            return Ok(Outcome::Pending);
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

pub fn jobs_dir() -> PathBuf {
    crate::state_path().with_file_name("api-jobs")
}

fn write_job(error: &str, base: &Value, state: &str, detail: &str) {
    let dir = jobs_dir();
    let mut v = base.clone();
    v["state"] = json!(state);
    v["detail"] = json!(detail);
    v["at"] = json!(now_ms());
    let tmp = dir.join(format!("{error}.json.tmp"));
    let written = std::fs::create_dir_all(&dir)
        .and_then(|_| std::fs::write(&tmp, v.to_string()))
        .and_then(|_| std::fs::rename(&tmp, dir.join(format!("{error}.json"))));
    if let Err(e) = written {
        log(&format!("api-continue: job {error} not written: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_need_all_three_flags() {
        let raw: Vec<String> = ["--target", "term_a", "--session", "sid", "--error", "e1"].iter().map(|s| s.to_string()).collect();
        let a = parse(&raw).unwrap();
        assert_eq!((a.target.as_str(), a.session.as_str(), a.error.as_str()), ("term_a", "sid", "e1"));
        assert!(parse(&raw[..4]).is_err());
    }
}
