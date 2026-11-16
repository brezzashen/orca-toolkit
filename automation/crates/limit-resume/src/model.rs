//! The model a moved session runs on (maintainer, 2026-11-10).
//!
//! A handoff keeps the session's model, because the prompt cache is shared across the Claude seats
//! but not across models: Fable moves to another account's Fable first. Only when no account can
//! serve that model does the session fall back to the next one (`fallback`: Fable to Opus), on any
//! account whose account-wide windows still have room, the blocked account included when only its
//! model window ran out. `LIMIT_RESUME_MODEL_FALLBACK=0` turns the fallback off.
//!
//! A model has its own weekly window per account (`route::Scoped`, the dashboard's scoped weekly
//! window). The dashboard drops it whenever it reads an account from its statusline snapshot, so
//! the last reported window is kept until its reset (`carry`), and a model limit seen on a terminal
//! is remembered until that account's weekly reset (`remember`, `mark`).
//!
//! The resumed tab gets `--model` only when the target profile's default (`settings.json` `model`)
//! is another family than the one wanted: the session's exact model id when it keeps its model, the
//! fallback id when it changes. `/model` is never typed into a session: it saves the choice as the
//! profile's default for new sessions. A fallback onto the session's own account stops the old
//! process before the resume, because two writers on one transcript fork it (`orphans`).

use crate::route::{Account, Agent, Scoped};
use regex::Regex;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Model families; a family is also the alias `claude --model` and `settings.json` take.
const FAMILIES: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];
const WEEK_MS: i64 = 7 * 86_400_000;

/// The family named in a model id, alias or quota label (`claude-fable-5-2`, `opus[1m]`, `Fable`).
pub fn family(model: &str) -> Option<&'static str> {
    let m = model.to_lowercase();
    FAMILIES.into_iter().find(|f| m.contains(f))
}

/// The family a session falls back to once no account can serve `family`.
pub fn fallback(family: &str) -> Option<&'static str> {
    if std::env::var("LIMIT_RESUME_MODEL_FALLBACK").is_ok_and(|v| v == "0") {
        return None;
    }
    match family {
        "fable" => Some("opus"),
        _ => None,
    }
}

/// The id of the last model that answered in a transcript tail; synthetic replies name none.
pub fn of_transcript(tail: &str) -> Option<String> {
    tail.lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["type"] == "assistant")
        .find_map(|v| v["message"]["model"].as_str().filter(|m| family(m).is_some()).map(str::to_string))
}

/// The model the main thread last asked for (`api-request` entries, `querySource: repl_main_thread`).
/// A session refused on its first request has no answer from a real model, only this.
pub fn requested(tail: &str) -> Option<String> {
    tail.lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["type"] == "api-request" && v["querySource"] == "repl_main_thread")
        .find_map(|v| v["params"]["model"].as_str().filter(|m| family(m).is_some()).map(str::to_string))
}

/// The model id that starts a session on `family`. The `opus` alias is not it: on this host it
/// resolves to `claude-opus-5`, while the sessions run 5.5; `LIMIT_RESUME_FALLBACK_MODEL` overrides
/// that Opus id. Every other family starts by its alias (`fable`).
pub fn start_id(family: &str) -> String {
    match family {
        "opus" => std::env::var("LIMIT_RESUME_FALLBACK_MODEL").ok().filter(|m| !m.is_empty()).unwrap_or_else(|| "claude-opus-5-5".into()),
        other => other.into(),
    }
}

/// The profile's default model family (`settings.json` `model`).
pub fn profile_default(config: &Path) -> Option<&'static str> {
    let settings: Value = serde_json::from_slice(&std::fs::read(config.join("settings.json")).ok()?).ok()?;
    settings["model"].as_str().and_then(family)
}

/// The ` --model <id>` word a session needs on `target`, empty when the profile's default already
/// is the wanted family: the fallback model on a `switch`, else the model id the session ran on.
pub fn flag(session: Option<&str>, switch: Option<&'static str>, target: &Path) -> String {
    let default = profile_default(target);
    let want = match switch {
        Some(f) => (default != Some(f)).then(|| start_id(f)),
        None => session.filter(|id| family(id).is_some() && family(id) != default).map(str::to_string),
    };
    want.map_or(String::new(), |m| format!(" --model {}", crate::sh_quote(&m)))
}

/// The synthetic replies a usage limit ends a turn on. `model_requires_usage_credits` ("You're out of
/// usage credits. /model to switch models.", rate limit type `seven_day_overage_included`) stops one
/// model only: cc3 on 2026-11-11 refused Fable from 11:05 to its weekly reset while Opus answered.
pub const LIMIT_ERRORS: [&str; 2] = ["usage_limit_reached", CREDITS_ERROR];
pub const CREDITS_ERROR: &str = "model_requires_usage_credits";

/// Whether a reply line is the credits stop. It names no model: the session's own one is spent.
/// The apostrophe in "You're" varies by build, so only the rest is matched.
pub fn credits_out(reply: &str) -> bool {
    reply.contains("out of usage credits")
}

static MODEL_LIMIT: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| Regex::new(r"(?:hit|reached) your (\w+) limit").unwrap());

/// The family a limit reply blocks ("You've reached your Fable limit", "You've hit your Opus
/// limit"); `None` for an account-wide one ("… session limit", "… weekly limit").
pub fn limited(reply: &str) -> Option<&'static str> {
    MODEL_LIMIT.captures(reply).and_then(|c| family(&c[1]))
}

/// Keeps each Claude account's last reported model windows in `seen` and lays them over a reading
/// that reports none, until the window's reset. Quota only falls inside a window, so a kept reading
/// is an upper bound; a terminal that shows the limit corrects it (`mark`).
pub fn carry(accounts: &mut [Account], seen: &mut Value, now: i64) {
    if !seen.is_object() {
        *seen = json!({});
    }
    for a in accounts.iter_mut().filter(|a| a.agent == Agent::Claude) {
        let key = a.home.to_string_lossy().into_owned();
        for w in &a.scoped {
            if let (Some(f), Some(reset)) = (family(&w.model), w.reset_ms) {
                seen[key.as_str()][f] = json!({ "left": w.left, "resetMs": reset });
            }
        }
        let Some(kept) = seen[key.as_str()].as_object() else { continue };
        for (name, w) in kept {
            let (Some(f), Some(left), Some(reset)) = (family(name), w["left"].as_f64(), w["resetMs"].as_i64()) else { continue };
            if reset > now && !a.scoped.iter().any(|s| s.model.contains(f)) {
                a.scoped.push(Scoped { model: f.to_string(), left, reset_ms: Some(reset) });
            }
        }
    }
    if let Some(map) = seen.as_object_mut() {
        for families in map.values_mut().filter_map(Value::as_object_mut) {
            families.retain(|_, w| w["resetMs"].as_i64().is_some_and(|r| r > now));
        }
        map.retain(|_, families| families.as_object().is_some_and(|f| !f.is_empty()));
    }
}

/// Records each `(account, family)` a terminal shows spent, until that account's next weekly reset.
pub fn remember(accounts: &[Account], spent: &[(PathBuf, &'static str)], out: &mut Value, now: i64) {
    if !out.is_object() {
        *out = json!({});
    }
    for (config, family) in spent {
        let reset = accounts.iter().find(|a| &a.home == config).and_then(|a| a.weekly_reset_ms).filter(|r| *r > now);
        out[config.to_string_lossy().as_ref()][*family] = json!(reset.unwrap_or(now + WEEK_MS));
    }
    if let Some(map) = out.as_object_mut() {
        for families in map.values_mut().filter_map(Value::as_object_mut) {
            families.retain(|_, until| until.as_i64().is_some_and(|u| u > now));
        }
        map.retain(|_, families| families.as_object().is_some_and(|f| !f.is_empty()));
    }
}

/// Forgets every spent model of one account home, after a claude.ai limit reset refilled it
/// (`cc-auth fable-reset`, maintainer 2026-11-13); returns whether an entry was removed.
pub fn release(out: &mut Value, home: &str) -> bool {
    out.as_object_mut().is_some_and(|m| m.remove(home).is_some())
}

/// Overlays the remembered spent models on the readings: a terminal that showed the limit outranks
/// a dashboard window read before it, and the statusline snapshot reports no model window at all.
pub fn mark(accounts: &mut [Account], out: &Value, now: i64) {
    for a in accounts.iter_mut() {
        let Some(families) = out[a.home.to_string_lossy().as_ref()].as_object() else { continue };
        for (name, until) in families {
            let (Some(f), Some(until)) = (family(name), until.as_i64().filter(|u| *u > now)) else { continue };
            a.scoped.retain(|w| !w.model.contains(f));
            a.scoped.push(Scoped { model: f.to_string(), left: 0.0, reset_ms: Some(until) });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::Agent;

    fn acct(alias: &str, reset: Option<i64>) -> Account {
        Account {
            alias: alias.into(),
            agent: Agent::Claude,
            profile: alias.into(),
            home: PathBuf::from(format!("/h/{alias}")),
            switch: None,
            weekly_left: Some(50.0),
            weekly_reset_ms: reset,
            session_left: None,
            session_reset_ms: None,
            scoped: Vec::new(),
            observed_ms: None,
            issue: None,
        }
    }

    #[test]
    fn families_come_from_ids_aliases_and_labels() {
        assert_eq!(family("claude-fable-5-2"), Some("fable"));
        assert_eq!(family("opus[1m]"), Some("opus"));
        assert_eq!(family("Fable"), Some("fable"));
        assert_eq!(family("<synthetic>"), None);
        assert_eq!(fallback("fable"), Some("opus"));
        assert_eq!(fallback("opus"), None);
    }

    #[test]
    fn the_last_real_model_names_the_session() {
        let tail = [
            r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[]}}"#,
            r#"{"type":"assistant","message":{"model":"claude-fable-5-2","content":[]}}"#,
            r#"{"type":"user","message":{"content":"go"}}"#,
            r#"{"type":"assistant","apiError":"usage_limit_reached","message":{"model":"<synthetic>","content":[]}}"#,
        ]
        .join("\n");
        assert_eq!(of_transcript(&tail).as_deref(), Some("claude-fable-5-2"));
        assert_eq!(of_transcript(r#"{"type":"user","message":{"content":"go"}}"#), None);
    }

    #[test]
    fn the_credits_stop_is_recognised_whatever_the_apostrophe() {
        assert!(credits_out("  ⎿  You're out of usage credits. /model to switch models."));
        assert!(credits_out("You’re out of usage credits."));
        assert!(!credits_out("You've hit your weekly limit"));
        assert_eq!(limited("You're out of usage credits. /model to switch models."), None, "the family comes from the session");
    }

    #[test]
    fn a_limit_reply_names_its_model_only_when_scoped() {
        assert_eq!(limited("You've reached your Fable limit. Switch to another model to continue."), Some("fable"));
        assert_eq!(limited("You've hit your Opus limit · resets 3pm"), Some("opus"));
        assert_eq!(limited("You've hit your weekly limit · resets Oct 20 at 1pm"), None);
        assert_eq!(limited("You've hit your session limit · resets 8:50pm"), None);
        assert_eq!(limited("You've hit your limit · resets 8:50pm"), None);
    }

    #[test]
    fn the_flag_appears_only_for_a_switch_or_another_default() {
        let dir = std::env::temp_dir().join(format!("limit-resume-model-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"model":"fable"}"#).unwrap();
        assert_eq!(flag(Some("claude-fable-5-2"), None, &dir), "", "the default already starts Fable");
        assert_eq!(flag(Some("claude-opus-5-5"), None, &dir), " --model 'claude-opus-5-5'", "an Opus session keeps its exact model");
        assert_eq!(flag(Some("claude-fable-5-2"), Some("opus"), &dir), " --model 'claude-opus-5-5'", "never the opus alias");
        assert_eq!(flag(None, None, &dir), "");
        // A profile that defaults to the fallback family needs no flag for the switch.
        std::fs::write(dir.join("settings.json"), r#"{"model":"claude-opus-5-5"}"#).unwrap();
        assert_eq!(flag(Some("claude-fable-5-2"), Some("opus"), &dir), "");
        assert_eq!(flag(Some("claude-fable-5-2"), None, &dir), " --model 'claude-fable-5-2'", "Fable stays Fable on an Opus profile");
        assert_eq!(flag(None, Some("fable"), &dir), " --model 'fable'", "a Fable-led task names Fable on an Opus profile");
        // An unreadable default is never assumed to match.
        assert_eq!(flag(Some("claude-fable-5-2"), None, &dir.join("missing")), " --model 'claude-fable-5-2'");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_model_window_the_dashboard_dropped_is_carried_until_its_reset() {
        let mut seen = Value::Null;
        let mut first = [acct("cc1", Some(5_000))];
        first[0].scoped.push(Scoped { model: "fable".into(), left: 40.0, reset_ms: Some(5_000) });
        carry(&mut first, &mut seen, 1_000);
        assert_eq!(first[0].scoped.len(), 1);
        // The next reading comes from the statusline snapshot and reports no model window.
        let mut second = [acct("cc1", Some(5_000))];
        carry(&mut second, &mut seen, 2_000);
        assert_eq!(second[0].scoped, [Scoped { model: "fable".into(), left: 40.0, reset_ms: Some(5_000) }]);
        // A newer reading replaces the kept one; past the reset nothing is carried.
        let mut third = [acct("cc1", Some(5_000))];
        third[0].scoped.push(Scoped { model: "fable".into(), left: 12.0, reset_ms: Some(5_000) });
        carry(&mut third, &mut seen, 3_000);
        assert_eq!(seen["/h/cc1"]["fable"]["left"], 12.0);
        let mut after = [acct("cc1", Some(9_000))];
        carry(&mut after, &mut seen, 6_000);
        assert!(after[0].scoped.is_empty() && seen["/h/cc1"].is_null());
    }

    #[test]
    fn a_seen_model_limit_is_kept_until_the_weekly_reset() {
        let mut accounts = [acct("cc1", Some(5_000)), acct("cc2", None)];
        accounts[0].scoped.push(Scoped { model: "fable".into(), left: 40.0, reset_ms: Some(5_000) });
        let mut out = Value::Null;
        remember(&accounts, &[(PathBuf::from("/h/cc1"), "fable"), (PathBuf::from("/h/cc2"), "fable")], &mut out, 1_000);
        assert_eq!(out["/h/cc1"]["fable"], 5_000);
        assert_eq!(out["/h/cc2"]["fable"], 1_000 + WEEK_MS);
        mark(&mut accounts, &out, 1_000);
        assert_eq!(accounts[0].scoped, [Scoped { model: "fable".into(), left: 0.0, reset_ms: Some(5_000) }]);
        // Past the reset the entry is dropped and no longer marks the account.
        remember(&accounts, &[], &mut out, 6_000);
        assert!(out["/h/cc1"].is_null() && out["/h/cc2"]["fable"].is_number());
        let mut fresh = [acct("cc1", Some(9_000))];
        mark(&mut fresh, &out, 6_000);
        assert!(fresh[0].scoped.is_empty());
    }
}
