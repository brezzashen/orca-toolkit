//! Hands a running Claude session to a fresh account before its own account hits the usage limit,
//! so the task moves at a safe point instead of stopping mid-step.
//!
//! 1. Warn. When the session's account drops to `PREPARE_SESSION_LEFT` percent of its five-hour
//!    window or `PREPARE_WEEKLY_LEFT` of its weekly one (a window refilling within `SOON_RESET_MS`
//!    excepted) while a turn runs, the pass queues
//!    `warning` into the session: finish the step in flight and end the turn with `PENDING` at the
//!    first safe point (no build, deploy, commit or push in flight), after telling the user the
//!    move has not happened yet. The session writes no handoff file: `note` does, at the switch.
//!    The pass also plans the account the session goes to (`plan`), so sessions warned together
//!    spread out even though their switches no longer run inside one pass.
//! 2. Switch. Once the turn ended on `PENDING` (or the legacy `HANDOFF-READY`), the transcript is
//!    copied to the planned account, or the one `route::pick` chooses among the accounts that are
//!    not low themselves, and a new tab resumes it there with `successor_prompt`. The old process
//!    stays up until the successor runs. `attempt` does this for the pass and for `ready`, which
//!    the session's Stop hook starts when the turn ends, so the switch is due within ten seconds
//!    instead of at the next pass.
//! 3. Relieve. The successor tells the user `HANDOFF OK` (the only completion signal), checks the
//!    handoff note, then runs `limit-resume relieve <old> --session
//!    <id>`, which exits the old process and closes its tab. A switch still unrelieved after
//!    `RELIEVE_GRACE_MS` is relieved by the pass itself, as long as the successor still runs.
//!
//! The session's model has its own weekly window (`route::Scoped`), which counts as low too. The
//! switch keeps the model on another account while one has room for it, and falls back to the next
//! model (Fable to Opus, `model`) only after that, on the same account when only the model ran out.
//!
//! No warning goes out while no other account has room. With no account to switch to by the time
//! the turn ends, or once the account has quota again, the session gets a one-line nudge to go on where it is; the usage-limit pass in `main` still moves it, or hands it
//! to AG1 or Codex, if it hits the limit anyway.

use crate::{accept_trust, close_old, copy_tree, log, model, orca, resume_tab, route, sh_quote, transcript_paths, Footer, Session};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PREPARE_SESSION_LEFT: f64 = 15.0;
/// Low on purpose: the weekly allowance left at its reset is lost, and the usage-limit pass in
/// `main` still resumes a session that overshoots (maintainer, 2026-11-10: use the week up).
const PREPARE_WEEKLY_LEFT: f64 = 1.0;
/// A window resetting this soon refills before a handoff would pay off.
const SOON_RESET_MS: i64 = 20 * 60_000;
/// The line a warned session ends its turn with once its handoff is written; the move is still
/// pending then, so the word never reads as "done" to the user (maintainer, 2026-10-28).
const PENDING: &str = "HANDOFF-PENDING";
/// The earlier marker, still accepted from sessions warned before the rename.
const LEGACY_PENDING: &str = "HANDOFF-READY";
const RELIEVE_GRACE_MS: i64 = 15 * 60_000;
const KEEP_MS: i64 = 86_400_000;
/// How much of a transcript's end is read for its last assistant text.
const TAIL_BYTES: u64 = 512 * 1024;

/// Live sessions per account config directory.
pub fn load(sessions: &HashMap<String, Session>) -> HashMap<PathBuf, usize> {
    let mut out = HashMap::new();
    for s in sessions.values() {
        *out.entry(s.config.clone()).or_insert(0) += 1;
    }
    out
}

/// Why `a` should hand its sessions on, or `None` while it has room or no fresh reading.
fn low(a: &route::Account, now: i64) -> Option<String> {
    if a.issue.is_some() || a.observed_ms.is_some_and(|at| now - at > route::MAX_READING_AGE_MS) {
        return None;
    }
    let short = |left: Option<f64>, reset: Option<i64>, floor: f64| match (left, reset) {
        (Some(l), Some(r)) if r > now && l <= floor => Some(l),
        _ => None,
    };
    let refills_soon = |reset: Option<i64>| reset.is_some_and(|r| r - now <= SOON_RESET_MS);
    if let Some(l) = short(a.session_left, a.session_reset_ms, PREPARE_SESSION_LEFT).filter(|_| !refills_soon(a.session_reset_ms)) {
        return Some(format!("5h window {l}% left"));
    }
    short(a.weekly_left, a.weekly_reset_ms, PREPARE_WEEKLY_LEFT)
        .filter(|_| !refills_soon(a.weekly_reset_ms))
        .map(|l| format!("weekly {l}% left"))
}

/// `low`, or the session's model running out of its own weekly window on `a`; the flag is true
/// when only that model is short, so the account can still take another model.
fn low_on(a: &route::Account, now: i64, family: Option<&str>) -> Option<(String, bool)> {
    if let Some(why) = low(a, now) {
        return Some((why, false));
    }
    if a.issue.is_some() || a.observed_ms.is_some_and(|at| now - at > route::MAX_READING_AGE_MS) {
        return None;
    }
    let w = a.model_window(family?, now)?;
    let refills_soon = w.reset_ms.is_some_and(|r| r - now <= SOON_RESET_MS);
    (w.left <= PREPARE_WEEKLY_LEFT && !refills_soon).then(|| (format!("{} weekly {}% left", w.model, w.left), true))
}

/// The model family the session last ran on, from its newest transcript.
pub fn model_of(config: &Path, id: &str) -> Option<&'static str> {
    model_id(config, id).as_deref().and_then(model::family)
}

/// The exact model id the session runs on, which a move passes on: the model its main thread last
/// asked for (a `/model` switch counts before any answer), else the last one that answered.
pub fn model_id(config: &Path, id: &str) -> Option<String> {
    newest_transcript(config, id).and_then(|p| tail(&p)).and_then(|t| model::requested(&t).or_else(|| model::of_transcript(&t)))
}

/// The model the limit a transcript ends on spends: the one its reply names ("You've reached your
/// Fable limit"), or the session's own model for the credits stop, which names none.
pub fn limit_model(config: &Path, id: &str) -> Option<&'static str> {
    newest_transcript(config, id).and_then(|p| tail(&p)).and_then(|t| limit_family(&t))
}

/// Only a synthetic limit reply names a family, so quoted limit text never does. The credits stop
/// spends the model the refused request asked for, which differs from the last one that answered
/// after a `/model` switch.
fn limit_family(tail: &str) -> Option<&'static str> {
    let last = tail.lines().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|v| v["type"] == "assistant")?;
    if !is_limit_assistant(&last) {
        return None;
    }
    if last["apiError"] == model::CREDITS_ERROR || last_text(tail).is_some_and(|t| model::credits_out(&t)) {
        return model::requested(tail).or_else(|| model::of_transcript(tail)).as_deref().and_then(model::family);
    }
    last_text(tail).and_then(|t| model::limited(&t))
}

fn is_limit_assistant(v: &Value) -> bool {
    v["type"] == "assistant"
        && (v["apiError"].as_str().is_some_and(|e| model::LIMIT_ERRORS.contains(&e))
            || (v["isApiErrorMessage"] == true && matches!(v["error"].as_str(), Some("rate_limit" | "billing_error"))))
}

pub fn handoff_path(id: &str) -> PathBuf {
    crate::state_path().with_file_name("handoff").join(format!("{id}-prep.md"))
}

/// Short on purpose: every sentence the session writes before `PENDING` delays the move and
/// spends the account that is running out (`note`).
fn warning(alias: &str, why: &str) -> String {
    format!(
        "[limit-resume] Account {alias} is low on quota ({why}); a fresh account takes this session over with the whole conversation. \
         Write no handoff file: limit-resume writes it from the conversation, the branch and the dirty paths when the move starts. \
         Finish the step in flight and stop at the first safe point (no build, deploy, commit or push in flight, no background task left running). \
         Then tell the user in their language, in one or two sentences, that the move to a new account has not happened yet and starts within seconds of this turn ending, \
         add only what the successor needs and the conversation does not show, \
         and end your turn with the single line {PENDING}. Never call the handoff ready, OK or complete before the successor confirms it."
    )
}

fn successor_prompt(from: &str, to: &str, old: &str, id: &str, file: &Path, switch: Option<&str>) -> String {
    let model = switch.map_or(String::new(), |m| format!(" It now runs on {m}, because no account has quota left for its previous model; say so in that sentence."));
    format!(
        "[limit-resume] Account {from} ran low on quota, so this session moved from Orca terminal {old} to account {to}. \
         Begin your first reply with the line `HANDOFF OK: {from} → {to}` and one sentence in the user's language confirming the takeover is complete.{model} \
         The handoff note {} records the branch, HEAD and dirty paths at the move; check that git status still matches it. \
         Then run `~/.local/bin/limit-resume relieve {old} --session {id}` to close the previous tab, and continue the task from where the previous turn stopped.",
        file.display()
    )
}

fn continue_prompt(why: &str) -> String {
    format!("[limit-resume] {why}; continue the task here from where the previous turn stopped.")
}

/// Who runs `attempt`: the launchd pass, its dry run, or `ready` right after the turn ended.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Mode {
    Pass,
    DryRun,
    /// Only switches. A nudge needs the pass's state file to stay unrepeated, so it is left to
    /// the pass.
    Fast,
}

/// The session's model family, why its account counts as low for it, and whether only that
/// model ran out. The transcript names the model; it is read only when that can matter.
fn standing(acct: &route::Account, s: &Session, entry: &Value, now: i64) -> (Option<&'static str>, Option<String>, bool) {
    let family = (!acct.scoped.is_empty() || low(acct, now).is_some() || entry["forced"] == true).then(|| model_of(&s.config, &s.id)).flatten();
    let low_now = low_on(acct, now, family);
    let model_only = low_now.as_ref().is_some_and(|(_, only)| *only);
    (family, low_now.map(|(why, _)| why), model_only)
}

/// `load` plus the sessions already warned and planned onto an account but not switched yet.
/// A warned entry outlives its session for a day (the limit pass may move the session first, or
/// its tab closes), so only one whose session still runs on the warned account counts.
pub(crate) fn planned(mut load: HashMap<PathBuf, usize>, state: &Value, sessions: &HashMap<String, Session>) -> HashMap<PathBuf, usize> {
    for (id, e) in state.as_object().into_iter().flatten().filter(|(_, e)| e["phase"] == "warned") {
        let waiting = sessions.values().any(|s| &s.id == id && e["config"].as_str() == Some(&*s.config.to_string_lossy()));
        if let Some(to) = e["plan"].as_str().filter(|_| waiting) {
            *load.entry(PathBuf::from(to)).or_insert(0) += 1;
        }
    }
    load
}

/// One proactive pass over the terminals not blocked on a limit (`live`). Returns the new
/// `prepare` state, keyed by session id.
pub fn pass(live: &[(&Value, Footer)], terminals: &[Value], sessions: &HashMap<String, Session>, accounts: &[route::Account], prev: &Value, now: i64, dry_run: bool) -> Value {
    let mut state = prev.as_object().cloned().unwrap_or_default();
    state.retain(|_, e| e["at"].as_i64().is_some_and(|at| now - at < KEEP_MS));
    // Switches `ready` made since the last pass wrote the state file.
    crate::ready::absorb(&crate::ready::marker_dir(), &mut state, now);
    let mut load = planned(load(sessions), &Value::Object(state.clone()), sessions);
    let mode = if dry_run { Mode::DryRun } else { Mode::Pass };
    for (t, view) in live {
        let handle = t["handle"].as_str().unwrap_or_default();
        let title = t["title"].as_str().unwrap_or_default();
        let Some(s) = sessions.get(handle) else { continue };
        let Some(acct) = accounts.iter().find(|a| a.home == s.config) else { continue };
        let entry = state.get(&s.id).cloned().unwrap_or(Value::Null);
        if entry["phase"] == "switched" {
            continue;
        }
        if view.running && view.prompt_empty {
            let (family, why, model_only) = standing(acct, s, &entry, now);
            let Some(why) = why else { continue };
            if entry["config"].as_str() == Some(&*s.config.to_string_lossy()) {
                continue;
            }
            // With nowhere to go, a handoff only costs a turn; the limit pass hands the session to
            // AG1 or Codex if it runs out.
            let Some((target, to_model)) = roomy(accounts, s, &load, now, family, model_only, None) else { continue };
            if dry_run {
                log(&format!("{title}: would warn {} on {} ({why}) (DRY_RUN)", s.id, acct.alias));
                continue;
            }
            match type_line(handle, &warning(&acct.alias, &why)) {
                Ok(()) => {
                    log(&format!("{title}: {} is low ({why}), asked {} to prepare a handoff", acct.alias, s.id));
                    let mut warned = json!({ "phase": "warned", "at": now, "config": s.config, "handle": handle, "title": title });
                    // Planned here, inside the serialized pass, so sessions warned together spread
                    // over the accounts; `ready` switches each one on its own later. A model
                    // fallback is decided at the switch, when the quota is read again.
                    if to_model.is_none() {
                        warned["plan"] = json!(target.home);
                        *load.entry(target.home.clone()).or_insert(0) += 1;
                    }
                    state.insert(s.id.clone(), warned);
                }
                Err(e) => log(&format!("{title}: warning {} failed: {e:#}", s.id)),
            }
            continue;
        }
        if let Some(next) = attempt(t, view, s, acct, accounts, &mut load, &entry, now, mode) {
            state.insert(s.id.clone(), next);
        }
    }
    backstop(&mut state, terminals, now, dry_run);
    Value::Object(state)
}

/// Switches `s` when its turn ended on `PENDING` and returns its new state entry; `None` when
/// nothing changed. The pass calls it for every idle session, `ready` for the one whose Stop hook
/// fired, so both apply the same gates: a finished turn with no background task, the marker as the
/// transcript's last assistant text, and an empty prompt box.
#[allow(clippy::too_many_arguments)]
pub(crate) fn attempt(t: &Value, view: &Footer, s: &Session, acct: &route::Account, accounts: &[route::Account], load: &mut HashMap<PathBuf, usize>, entry: &Value, now: i64, mode: Mode) -> Option<Value> {
    let handle = t["handle"].as_str().unwrap_or_default();
    let title = t["title"].as_str().unwrap_or_default();
    if !view.done {
        return None;
    }
    let transcript = newest_transcript(&s.config, &s.id)?;
    let len = transcript.metadata().map(|m| m.len()).unwrap_or(0);
    if entry["readyLen"].as_u64() == Some(len) || !last_assistant_text(&transcript).is_some_and(|t| ends_pending(&t)) {
        return None;
    }
    // Checked after the PENDING test so only a session ready to switch is probed for a suggestion.
    if !crate::suggestion::empty(handle, view, mode == Mode::DryRun) {
        return None;
    }
    let dry_run = mode == Mode::DryRun;
    let mut next = entry.as_object().cloned().unwrap_or_default();
    next.insert("readyLen".into(), json!(len));
    next.insert("at".into(), json!(now));
    let (family, why, model_only) = standing(acct, s, entry, now);
    // A handoff asked for by hand (`limit-resume prepare`) switches whatever the quota says.
    let forced = entry["forced"] == true;
    let Some(why) = why.or_else(|| forced.then(|| "handoff requested by hand".to_string())) else {
        if mode == Mode::Fast {
            return None;
        }
        nudge(handle, title, &s.id, &continue_prompt(&format!("Quota on {} is fine again", acct.alias)), dry_run);
        return Some(Value::Object(next));
    };
    let named = entry["to"].as_str().and_then(|h| accounts.iter().find(|a| a.home == Path::new(h) && a.unusable(now, route::Work::Resume).is_none()));
    let plan = entry["plan"].as_str().map(Path::new);
    let Some((target, to_model)) = named.map(|a| (a, None)).or_else(|| roomy(accounts, s, load, now, family, model_only, plan)) else {
        if mode == Mode::Fast {
            return None;
        }
        nudge(handle, title, &s.id, &continue_prompt(&format!("{} is low ({why}) but no other Claude account has room yet", acct.alias)), dry_run);
        return Some(Value::Object(next));
    };
    let on_model = to_model.map_or(String::new(), |m| format!(" on {m}"));
    if dry_run {
        log(&format!("{title}: would switch {} from {} to {}{on_model} (DRY_RUN)", s.id, acct.alias, target.alias));
        return None;
    }
    // One switch per session at a time, whichever of the pass and `ready` gets here first; the
    // other one finds the marker (or, after a crash, the successor's newer transcript in `switch`).
    let Some(_switching) = crate::session_lock(&s.id) else {
        log(&format!("{title}: another switch of {} is in flight, left to it", s.id));
        return None;
    };
    if let Some(done) = crate::ready::marked(&crate::ready::marker_dir(), &s.id, handle) {
        return (mode != Mode::Fast).then_some(done);
    }
    let started = std::time::Instant::now();
    let file = handoff_path(&s.id);
    match switch(t, s, &acct.alias, target, to_model, &file, entry["at"].as_i64()) {
        Ok(successor) if target.home == s.config => {
            // The old process stopped before the in-place resume, so nothing waits to be
            // relieved, and a later low reading on this account must warn the successor again.
            log(&format!("{title}: switched {} on {}{on_model} in {successor} ({:.1} s); {handle} is closed", s.id, acct.alias, started.elapsed().as_secs_f64()));
            next.remove("config");
            next.remove("forced");
            next.insert("phase".into(), json!("relieved"));
            next.insert("old".into(), json!(handle));
            next.insert("successor".into(), json!(successor));
        }
        Ok(successor) => {
            log(&format!(
                "{title}: switched {} from {} to {}{on_model} in {successor} ({:.1} s); {handle} waits for the successor to relieve it",
                s.id,
                acct.alias,
                target.alias,
                started.elapsed().as_secs_f64()
            ));
            if plan != Some(target.home.as_path()) {
                *load.entry(target.home.clone()).or_insert(0) += 1;
            }
            next.insert("phase".into(), json!("switched"));
            next.insert("old".into(), json!(handle));
            next.insert("successor".into(), json!(successor));
            next.insert("to".into(), json!(target.home));
        }
        Err(e) => {
            log(&format!("{title}: switch of {} to {} failed, the session stays on {}: {e:#}", s.id, target.alias, acct.alias));
            return Some(Value::Object(next));
        }
    }
    let next = Value::Object(next);
    // Recorded before the lock drops, so whoever reaches this session next adopts the switch
    // instead of repeating it: `ready` cannot write the pass's state file, and the pass writes
    // it only at its end, after a `ready` may have read the old entry.
    if let Err(e) = crate::ready::mark(&crate::ready::marker_dir(), &s.id, &next) {
        log(&format!("{title}: switch marker of {} not written: {e:#}", s.id));
    }
    if next["phase"] == "switched" {
        let successor = next["successor"].as_str().unwrap_or_default();
        match crate::notice::open(handle, tab_title(title), s.pid, &acct.alias, &target.alias, successor) {
            Ok(pane) => log(&format!("{title}: {pane} below {handle} names {successor} as the successor")),
            Err(e) => log(&format!("{title}: notice pane below {handle} failed: {e:#}")),
        }
    }
    Some(next)
}

/// The Claude account `s` would switch to and the model it changes to, if any: ranked, not low
/// itself, spread by `load`. The session's own model (`family`) is tried on every other account
/// before its fallback model, which the same account may take when only its model ran out.
/// `plan`, the account its warning chose, wins while it still has room.
fn roomy<'a>(accounts: &'a [route::Account], s: &Session, load: &HashMap<PathBuf, usize>, now: i64, family: Option<&'static str>, model_only: bool, plan: Option<&Path>) -> Option<(&'a route::Account, Option<&'static str>)> {
    route::tiers(family).into_iter().find_map(|tier| {
        let exclude = route::excluded(&tier, &s.config, model_only, &[]);
        let ranked = route::rank_on(accounts, &exclude, now, route::Work::Resume, tier.family);
        let roomy: Vec<&route::Account> = ranked.into_iter().filter(|a| low_on(a, now, tier.family).is_none()).collect();
        let planned = plan.and_then(|p| roomy.iter().copied().find(|a| a.home == p));
        planned.or_else(|| route::pick(&roomy, load)).map(|a| (a, tier.switch))
    })
}

/// Relieves switched sessions whose successor never ran `relieve`.
fn backstop(state: &mut serde_json::Map<String, Value>, terminals: &[Value], now: i64, dry_run: bool) {
    for (id, e) in state.iter_mut().filter(|(_, e)| e["phase"] == "switched") {
        let old = e["old"].as_str().unwrap_or_default().to_string();
        if !terminals.iter().any(|t| t["handle"] == old) {
            e["phase"] = json!("relieved");
            continue;
        }
        if e["at"].as_i64().is_none_or(|at| now - at < RELIEVE_GRACE_MS) || dry_run {
            continue;
        }
        match relieve(&old, id) {
            Ok(()) => {
                log(&format!("{old}: relieved {id} for its successor {}", e["successor"].as_str().unwrap_or_default()));
                e["phase"] = json!("relieved");
            }
            Err(err) => log(&format!("{old}: backstop relieve of {id} skipped: {err:#}")),
        }
    }
}

/// Copies the transcript to `target` and resumes it there in a new tab, on `to_model` when the
/// model changes; the old pane stays. A fallback onto the session's own account resumes the
/// transcript in place instead, after the idle old process stopped (two writers fork a transcript).
/// The handoff note `file` is written while the successor starts (`note`); `warned_ms` is when the
/// session was warned.
fn switch(t: &Value, s: &Session, from: &str, target: &route::Account, to_model: Option<&'static str>, file: &Path, warned_ms: Option<i64>) -> Result<String> {
    let handle = t["handle"].as_str().unwrap_or_default();
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    // The successor of an earlier switch appends to its own copy. A switch whose record was lost
    // (a `ready` that died before its marker) must not open a second writer next to it.
    if let Some(newer) = crate::newer_transcript(&home, s) {
        bail!("{} holds a newer transcript of {}: it already runs there", newer.display(), s.id);
    }
    let session_model = model_id(&s.config, &s.id);
    let in_place = target.home == s.config;
    let mut transcript = None;
    for src in transcript_paths(&s.config, &s.id) {
        let dst = target.home.join(src.strip_prefix(&s.config)?);
        if !in_place {
            copy_tree(&src, &dst)?;
        }
        if dst.extension().is_some_and(|e| e == "jsonl") {
            transcript = Some(dst);
        }
    }
    let transcript = transcript.with_context(|| format!("no transcript for {} under {}", s.id, s.config.display()))?;
    let base_len = transcript.metadata()?.len();
    let prompt = successor_prompt(from, &target.alias, handle, &s.id, file, to_model);
    let cmd = format!(
        "{} && cd {} && command claude --dangerously-skip-permissions{} --resume {} {}",
        route::config_env(&home, &target.home),
        sh_quote(&s.cwd),
        model::flag(session_model.as_deref(), to_model, &target.home),
        s.id,
        sh_quote(&prompt)
    );
    if in_place {
        crate::retire(handle, s.pid)?;
    }
    let title = tab_title(t["title"].as_str().unwrap_or_default());
    // Written beside the resume, which takes seconds to reach its first model call: the note
    // never delays the successor, and it is on disk before the successor's first tool call.
    let note = {
        let (file, source, title, from, to) = (file.to_path_buf(), transcript.clone(), title.to_string(), from.to_string(), target.alias.clone());
        let s = Session { pid: s.pid, handle: s.handle.clone(), id: s.id.clone(), cwd: s.cwd.clone(), config: s.config.clone() };
        std::thread::spawn(move || crate::note::write(&file, &source, &s, &title, &from, &to, warned_ms))
    };
    let worktree = t["worktreePath"].as_str().filter(|p| !p.is_empty()).unwrap_or(&s.cwd);
    let resumed = resume_tab::create(&format!("path:{worktree}"), title, &cmd, &s.id).and_then(|(successor, _)| {
        accept_trust(&successor);
        match resume_tab::confirm(&successor, &s.id, &target.home, &transcript, base_len, &prompt) {
            Ok(()) => Ok(successor),
            Err(e) => {
                close_old(&successor);
                Err(e.context(format!("opened {successor}, but the resume did not take; closed it")))
            }
        }
    });
    match note.join() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => log(&format!("{title}: handoff note {} not written: {e}", file.display())),
        Err(_) => log(&format!("{title}: handoff note {} not written: its writer panicked", file.display())),
    }
    resumed
}

/// An Orca tab title without the status glyph Claude Code puts in front ("✳ title").
pub fn tab_title(raw: &str) -> &str {
    raw.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '[').trim()
}

/// `limit-resume relieve <old> --session <id>`: exits the predecessor of a switched session and
/// closes its tab, once a successor runs the same session elsewhere and the old turn is idle.
pub fn relieve(old: &str, id: &str) -> Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let sessions = crate::sessions_by_handle(&home);
    if let Some(s) = sessions.get(old) {
        if s.id != id {
            bail!("{old} runs session {}, not {id}", s.id);
        }
        if !sessions.iter().any(|(h, o)| o.id == id && h != old) {
            bail!("no successor of {id} runs yet, {old} stays");
        }
        crate::orphans::idle(old).map_err(|why| anyhow::anyhow!("{old} is not idle: {why}"))?;
        return crate::retire(old, s.pid);
    }
    close_old(old);
    Ok(())
}

/// Whether the session's newest transcript ends on Claude Code's synthetic usage-limit reply
/// (`apiError` in `model::LIMIT_ERRORS`: "You've hit your weekly limit · resets …", "You're out of usage
/// credits") with no user turn after it.
pub fn limit_reply(config: &Path, id: &str) -> bool {
    newest_transcript(config, id).is_some_and(|p| limit_reply_file(&p))
}

pub(crate) fn limit_reply_file(path: &Path) -> bool {
    tail(path).is_some_and(|t| ends_on_limit(&t))
}

fn ends_on_limit(tail: &str) -> bool {
    tail.lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["type"] == "assistant" || (v["type"] == "user" && v["isMeta"] != true))
        .is_some_and(|v| is_limit_assistant(&v))
}

/// `limit-resume prepare <handle> [--to <account>]`: asks that terminal's session for a handoff
/// now, whatever its quota; the next passes switch it to `--to` (else the roomiest account) once
/// it ends its turn on `PENDING`.
pub fn request_cli(args: &[String]) -> Result<()> {
    let usage = "usage: limit-resume prepare <terminal handle> [--to <account>]";
    let handle = args.first().filter(|a| !a.starts_with("--")).context(usage)?;
    let to = args.iter().position(|a| a == "--to").map(|i| args.get(i + 1).context(usage)).transpose()?;
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let sessions = crate::sessions_by_handle(&home);
    let s = sessions.get(handle.as_str()).context("no live Claude session registered for that terminal")?;
    let (_, accounts) = crate::probed(&home)?;
    let now = crate::now_ms();
    let target = match to {
        Some(key) => route::find(&accounts, key).with_context(|| format!("no Claude account {key}"))?,
        None => roomy(&accounts, s, &load(&sessions), now, model_of(&s.config, &s.id), false, None).map(|(a, _)| a).context("no other Claude account has room")?,
    };
    if target.home == s.config {
        bail!("{handle} already runs on {}", target.alias);
    }
    if let Some(why) = target.unusable(now, route::Work::Resume) {
        bail!("{} cannot take the session: {why}", target.alias);
    }
    let screen = orca(&["terminal", "read", "--terminal", handle, "--screen", "--json"])?;
    let view = Footer::parse(&crate::screen_lines(&screen)).context("no prompt box on screen")?;
    if !crate::suggestion::empty(handle, &view, false) {
        bail!("{handle}'s prompt holds a draft");
    }
    let from = accounts.iter().find(|a| a.home == s.config).map_or_else(|| s.config.display().to_string(), |a| a.alias.clone());
    let _lock = crate::lock_wait()?;
    let path = crate::state_path();
    let mut state: Value = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| json!({}));
    type_line(handle, &warning(&from, &format!("handoff to {} requested by hand", target.alias)))?;
    state["prepare"][&s.id] = json!({ "phase": "warned", "at": now, "config": s.config, "handle": handle, "forced": true, "to": target.home });
    std::fs::write(&path, serde_json::to_vec_pretty(&state)?)?;
    log(&format!("{handle}: asked {} for a handoff from {from} to {}", s.id, target.alias));
    Ok(())
}

pub fn relieve_cli(args: &[String]) -> Result<()> {
    let usage = "usage: limit-resume relieve <old terminal handle> --session <id>";
    let old = args.first().filter(|a| !a.starts_with("--")).context(usage)?;
    let id = args.iter().position(|a| a == "--session").and_then(|i| args.get(i + 1)).context(usage)?;
    relieve(old, id)?;
    log(&format!("{old}: relieved {id}"));
    Ok(())
}

fn nudge(handle: &str, title: &str, id: &str, text: &str, dry_run: bool) {
    if dry_run {
        log(&format!("{title}: would nudge {id}: {text} (DRY_RUN)"));
        return;
    }
    match type_line(handle, text) {
        Ok(()) => log(&format!("{title}: nudged {id}: {text}")),
        Err(e) => log(&format!("{title}: nudge of {id} failed: {e:#}")),
    }
}

/// Text and Enter go separately: one send has left the text unsent (see `resume_tab::confirm`).
fn type_line(handle: &str, text: &str) -> Result<()> {
    orca(&["terminal", "send", "--terminal", handle, "--text", text, "--json"])?;
    std::thread::sleep(Duration::from_millis(300));
    orca(&["terminal", "send", "--terminal", handle, "--text", "\r", "--json"])?;
    Ok(())
}

fn newest_transcript(config: &Path, id: &str) -> Option<PathBuf> {
    transcript_paths(config, id)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())
}

fn ends_pending(text: &str) -> bool {
    let t = text.trim_end();
    t.ends_with(PENDING) || t.ends_with(LEGACY_PENDING)
}

/// The text of the last assistant entry that has any, read from the transcript's end.
fn last_assistant_text(path: &Path) -> Option<String> {
    last_text(&tail(path)?)
}

/// The last `TAIL_BYTES` of a transcript; its first line may be cut.
fn tail(path: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES))).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn last_text(tail: &str) -> Option<String> {
    tail.lines().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(|v| v["type"] == "assistant").find_map(|v| {
        let text: Vec<&str> = v["message"]["content"].as_array()?.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
        (!text.is_empty()).then(|| text.join("\n"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = 3_600_000;

    fn acct(session: Option<f64>, weekly: f64) -> route::Account {
        route::Account {
            alias: "cc1".into(),
            agent: route::Agent::Claude,
            profile: "admin".into(),
            home: PathBuf::from("/h/cc1"),
            switch: None,
            weekly_left: Some(weekly),
            weekly_reset_ms: Some(100 * H),
            session_left: session,
            session_reset_ms: session.map(|_| 2 * H),
            scoped: Vec::new(),
            observed_ms: Some(0),
            issue: None,
        }
    }

    #[test]
    fn low_reads_both_windows_and_ignores_stale_or_passed_ones() {
        assert_eq!(low(&acct(Some(12.0), 60.0), 60_000).as_deref(), Some("5h window 12% left"));
        assert_eq!(low(&acct(Some(40.0), 1.0), 60_000).as_deref(), Some("weekly 1% left"));
        assert!(low(&acct(Some(40.0), 4.0), 60_000).is_none(), "4% weekly is still worked down");
        assert!(low(&acct(Some(40.0), 30.0), 60_000).is_none());
        let mut weekly_refilling = acct(Some(40.0), 0.5);
        weekly_refilling.observed_ms = Some(100 * H - 15 * 60_000);
        assert!(low(&weekly_refilling, 100 * H - 10 * 60_000).is_none(), "the weekly window resets in 10 min");
        let mut refilling = acct(Some(9.0), 60.0);
        refilling.observed_ms = Some(2 * H - 15 * 60_000);
        assert!(low(&refilling, 2 * H - 10 * 60_000).is_none(), "the 5h window resets in 10 min");
        // The five-hour window reset at 2 h: the reading no longer applies.
        let mut passed = acct(Some(12.0), 60.0);
        passed.observed_ms = Some(3 * H - 60_000);
        assert!(low(&passed, 3 * H).is_none(), "passed reset");
        assert!(low(&acct(Some(12.0), 60.0), H).is_none(), "stale reading");
        let mut broken = acct(Some(1.0), 1.0);
        broken.issue = Some("HTTP 429".into());
        assert!(low(&broken, 60_000).is_none());
    }

    #[test]
    fn a_model_window_running_out_is_low_for_that_model_only() {
        let mut a = acct(Some(40.0), 60.0);
        a.scoped.push(route::Scoped { model: "fable".into(), left: 1.0, reset_ms: Some(100 * H) });
        assert_eq!(low_on(&a, 60_000, Some("fable")), Some(("fable weekly 1% left".into(), true)));
        assert!(low_on(&a, 60_000, Some("opus")).is_none(), "Opus has no window of its own here");
        assert!(low_on(&a, 60_000, None).is_none());
        assert_eq!(low_on(&acct(Some(12.0), 60.0), 60_000, Some("fable")), Some(("5h window 12% left".into(), false)));
        a.scoped[0].reset_ms = Some(60_000 + SOON_RESET_MS);
        assert!(low_on(&a, 60_000, Some("fable")).is_none(), "the model window refills within 20 min");
    }

    #[test]
    fn a_low_session_keeps_its_model_before_it_falls_back() {
        let s = Session { pid: 1, handle: None, id: "sid".into(), cwd: String::new(), config: PathBuf::from("/h/cc1") };
        let other = |alias: &str, fable: f64| {
            let mut a = acct(Some(40.0), 60.0);
            (a.alias, a.home) = (alias.into(), PathBuf::from(format!("/h/{alias}")));
            a.scoped.push(route::Scoped { model: "fable".into(), left: fable, reset_ms: Some(100 * H) });
            a
        };
        let load = HashMap::new();
        // cc2 still has Fable: the session moves there and keeps its model.
        let accounts = [other("cc1", 0.0), other("cc2", 50.0)];
        let (to, model) = roomy(&accounts, &s, &load, 60_000, Some("fable"), true, None).unwrap();
        assert_eq!((to.alias.as_str(), model), ("cc2", None));
        // No account has Fable: Opus, and its own account may take it since only Fable ran out.
        let accounts = [other("cc1", 0.0), other("cc2", 1.0)];
        let (to, model) = roomy(&accounts, &s, &load, 60_000, Some("fable"), true, None).unwrap();
        assert_eq!(model, Some("opus"));
        assert!(["cc1", "cc2"].contains(&to.alias.as_str()));
        // Low account-wide: the fallback never lands back on the source.
        let (to, model) = roomy(&accounts, &s, &load, 60_000, Some("fable"), false, None).unwrap();
        assert_eq!((to.alias.as_str(), model), ("cc2", Some("opus")));
    }

    #[test]
    fn last_text_skips_tool_only_entries_and_partial_lines() {
        let tail = [
            r#"ial line cut by the seek"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Wrote the handoff.\nHANDOFF-READY"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#,
            r#"{"type":"system","subtype":"turn_duration"}"#,
        ]
        .join("\n");
        assert!(ends_pending(&last_text(&tail).unwrap()), "the legacy marker still switches");
        assert!(ends_pending("Handoff written; the move has not happened yet.\nHANDOFF-PENDING\n"));
        assert!(!ends_pending("HANDOFF OK: cc5 → cc3"));
        assert!(last_text(r#"{"type":"user","message":{"content":"hi"}}"#).is_none());
    }

    #[test]
    fn a_synthetic_limit_reply_counts_until_the_next_user_turn() {
        let limit = r#"{"type":"assistant","apiError":"usage_limit_reached","message":{"model":"<synthetic>","content":[{"type":"text","text":"You've hit your weekly limit · resets Oct 31 at 7am (Asia/Singapore)"}]}}"#;
        let user = r#"{"type":"user","message":{"content":"继续"}}"#;
        let meta = r#"{"type":"user","isMeta":true,"message":{"content":"<system-reminder>"}}"#;
        let system = r#"{"type":"system","subtype":"turn_duration"}"#;
        assert!(ends_on_limit(&[user, limit, system, meta].join("\n")));
        assert!(!ends_on_limit(&[limit, user].join("\n")), "a new prompt is waiting for its reply");
        let ok = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}"#;
        assert!(!ends_on_limit(&[limit, user, ok].join("\n")));
        let raw_429 = r#"{"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","message":{"content":[{"type":"text","text":"API Error: 429"}]}}"#;
        assert!(ends_on_limit(&[user, raw_429].join("\n")));
    }

    #[test]
    fn the_credits_stop_counts_and_spends_the_session_model() {
        // Trimmed from session be682277 on cc3, 2026-11-11 11:05:30 (+08).
        let fable = r#"{"type":"assistant","isSidechain":false,"message":{"model":"claude-fable-5-2","content":[{"type":"text","text":"ok"}]}}"#;
        let user = r#"{"type":"user","message":{"content":"[hostq] beta-web/build passed"}}"#;
        let credits = r#"{"type":"assistant","isSidechain":false,"message":{"model":"<synthetic>","role":"assistant","stop_reason":"stop_sequence","content":[{"type":"text","text":"You're out of usage credits. /model to switch models."}]},"apiError":"model_requires_usage_credits","apiErrorParams":{"rate_limit_info":{"status":"rejected","resetsAt":1794891600,"rateLimitType":"seven_day_overage_included","overageStatus":"rejected","overageDisabledReason":"out_of_credits","isUsingOverage":false}},"error":"rate_limit","isApiErrorMessage":true,"apiErrorStatus":429}"#;
        let system = r#"{"type":"system","subtype":"turn_duration"}"#;
        let tail = [fable, user, credits, system].join("\n");
        assert!(ends_on_limit(&tail));
        assert_eq!(limit_family(&tail), Some("fable"));
        assert!(!ends_on_limit(&[fable, user, credits, user].join("\n")), "a new prompt is waiting for its reply");
        // An account-wide limit still names no model.
        let weekly = r#"{"type":"assistant","apiError":"usage_limit_reached","message":{"model":"<synthetic>","content":[{"type":"text","text":"You've hit your weekly limit · resets Oct 31 at 7am"}]}}"#;
        assert_eq!(limit_family(&[fable, user, weekly].join("\n")), None);
        // Refused on its first request (drill 4f093f27, cc3, 11:17): only the request names the model.
        let request = r#"{"type":"api-request","querySource":"repl_main_thread","params":{"model":"claude-fable-5-2"}}"#;
        let title = r#"{"type":"api-request","querySource":"generate_session_title","params":{"model":"claude-haiku-5-5"}}"#;
        assert_eq!(limit_family(&[user, request, title, credits, system].join("\n")), Some("fable"));
        assert_eq!(limit_family(&[user, credits, system].join("\n")), None, "no model known: account-wide");
        // An Opus session switched to Fable with /model: the refused Fable request names the family.
        let opus = r#"{"type":"assistant","isSidechain":false,"message":{"model":"claude-opus-5-5","content":[{"type":"text","text":"ok"}]}}"#;
        assert_eq!(limit_family(&[opus, user, request, credits, system].join("\n")), Some("fable"));
        // Limit text in a real answer names nothing.
        let quoted = r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[{"type":"text","text":"It said: You've reached your Fable limit."}]}}"#;
        assert_eq!(limit_family(&[user, quoted].join("\n")), None);
    }

    #[test]
    fn prompts_stay_on_one_line_and_name_the_relieve_command() {
        let p = successor_prompt("cc1", "cc7", "term_old", "abc", Path::new("/s/handoff/abc-prep.md"), None);
        assert!(!p.contains('\n') && !p.contains("now runs on"));
        let switched = successor_prompt("cc1", "cc1", "term_old", "abc", Path::new("/s/handoff/abc-prep.md"), Some("opus"));
        assert!(!switched.contains('\n') && switched.contains("It now runs on opus"));
        assert!(p.contains("limit-resume relieve term_old --session abc"));
        assert!(p.contains("`HANDOFF OK: cc1 → cc7`"));
        assert!(p.contains("handoff note /s/handoff/abc-prep.md"));
        let w = warning("cc1", "5h window 12% left");
        assert!(!w.contains('\n') && w.contains(&format!("single line {PENDING}.")));
        assert!(w.contains("has not happened yet") && !w.contains(LEGACY_PENDING));
        // The session writes nothing but its closing sentences: the note is limit-resume's.
        assert!(w.contains("Write no handoff file") && !w.contains("two minutes"));
    }

    #[test]
    fn a_planned_account_wins_while_it_has_room_and_counts_as_load() {
        let s = Session { pid: 1, handle: None, id: "sid".into(), cwd: String::new(), config: PathBuf::from("/h/cc1") };
        let other = |alias: &str, weekly: f64| {
            let mut a = acct(Some(40.0), weekly);
            (a.alias, a.home) = (alias.into(), PathBuf::from(format!("/h/{alias}")));
            a
        };
        let accounts = [other("cc1", 1.0), other("cc2", 60.0), other("cc3", 60.0)];
        let state = json!({
            "a": { "phase": "warned", "config": "/h/cc1", "plan": "/h/cc2" },
            "b": { "phase": "warned", "config": "/h/cc1", "plan": "/h/cc2" },
            "c": { "phase": "switched", "config": "/h/cc1", "plan": "/h/cc3" },
            "d": { "phase": "warned", "config": "/h/cc1" },
            "gone": { "phase": "warned", "config": "/h/cc1", "plan": "/h/cc3" },
            "moved": { "phase": "warned", "config": "/h/cc1", "plan": "/h/cc3" },
        });
        let live = |id: &str, config: &str| (format!("term_{id}"), Session { pid: 1, handle: None, id: id.into(), cwd: String::new(), config: PathBuf::from(config) });
        let sessions: HashMap<String, Session> = [live("a", "/h/cc1"), live("b", "/h/cc1"), live("c", "/h/cc1"), live("d", "/h/cc1"), live("moved", "/h/cc4")].into();
        let load = planned(HashMap::new(), &state, &sessions);
        assert_eq!(load.get(Path::new("/h/cc2")), Some(&2));
        assert_eq!(load.get(Path::new("/h/cc3")), None, "switched, ended and moved sessions leave no planned load");
        // Unplanned, the session spreads away from the account two warnings already chose.
        let (to, _) = roomy(&accounts, &s, &load, 60_000, None, false, None).unwrap();
        assert_eq!(to.alias, "cc3");
        // Its own plan holds even on the fuller account.
        let (to, _) = roomy(&accounts, &s, &load, 60_000, None, false, Some(Path::new("/h/cc2"))).unwrap();
        assert_eq!(to.alias, "cc2");
        // A plan that ran low since the warning is dropped.
        let accounts = [other("cc1", 1.0), other("cc2", 0.5), other("cc3", 60.0)];
        let (to, _) = roomy(&accounts, &s, &load, 60_000, None, false, Some(Path::new("/h/cc2"))).unwrap();
        assert_eq!(to.alias, "cc3");
    }
}
