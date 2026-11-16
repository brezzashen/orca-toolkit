//! Quota readings for `route`, taken from the token dashboard (`~/token`, `GET /api/usage`) so the
//! ranking shows the numbers the dashboard shows. Account directories and switch commands come from
//! the remaining-range registry (`remaining-range accounts --dry-run --json`, which makes no quota request).
//!
//! When the dashboard is unreachable or its last refresh is stale, Claude and Codex accounts are
//! probed directly with `remaining-range accounts --agent both --json` and AG1 reads as unavailable. Either way
//! every routed account appears in the report, with its reason when it has no reading.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

const REMAINING_RANGE: &str = ".local/bin/remaining-range";
const USAGE_URL: &str = "http://127.0.0.1:8047/api/usage";
const AG1_LAUNCHER: &str = ".local/bin/ag1";

/// One normalized report: `{ source, accounts: [{ alias, agent, profile, home, switchCommand,
/// status, error, observedAt, weekly, session }] }`, the shape `route::parse` reads.
pub fn probe(home: &Path) -> Result<Value> {
    let registry = accounts_ts(home, &["--dry-run", "--json"])?;
    match dashboard() {
        Ok(usage) => Ok(normalize(&usage, &registry, &home.join(AG1_LAUNCHER))),
        Err(e) => {
            let direct = accounts_ts(home, &["--agent", "both", "--json"])?;
            Ok(fallback(&direct, &format!("{e:#}"), &home.join(AG1_LAUNCHER)))
        }
    }
}

fn accounts_ts(home: &Path, args: &[&str]) -> Result<Value> {
    let binary = std::env::var_os("LIMIT_RESUME_ACCOUNTS").map(PathBuf::from).unwrap_or_else(|| home.join(REMAINING_RANGE));
    let out = Command::new(&binary)
        .arg("accounts")
        .args(args)
        .output()
        .with_context(|| format!("spawn {}", binary.display()))?;
    // `remaining-range accounts` exits 1 when every account is unavailable but still prints its report.
    serde_json::from_slice(&out.stdout)
        .with_context(|| format!("remaining-range accounts {} exited {}: {}", args.join(" "), out.status, String::from_utf8_lossy(&out.stderr).trim()))
}

fn dashboard() -> Result<Value> {
    let url = std::env::var("LIMIT_RESUME_USAGE_URL").unwrap_or_else(|_| USAGE_URL.into());
    let out = Command::new("curl").args(["-sf", "--max-time", "20", &url]).output().context("spawn curl")?;
    if !out.status.success() {
        bail!("token dashboard {url} unreachable ({})", out.status);
    }
    let usage: Value = serde_json::from_slice(&out.stdout).context("token dashboard answered non-JSON")?;
    if usage["stale"] == true || usage["completedAt"].is_null() {
        bail!("token dashboard {url} has no recent refresh (completedAt {})", usage["completedAt"]);
    }
    Ok(usage)
}

/// The routed accounts: every registered Claude and Codex profile, plus AG1.
fn routed(registry: &Value, ag1: &Path) -> Vec<Value> {
    let mut out: Vec<Value> = registry["accounts"]
        .as_array()
        .map(|a| a.iter().filter(|a| a["agent"] == "claude" || a["agent"] == "codex").cloned().collect())
        .unwrap_or_default();
    out.push(json!({ "alias": "ag1", "agent": "ag1", "profile": "ultra", "home": ag1, "switchCommand": null }));
    out
}

fn window(windows: &Value, minutes: i64) -> Value {
    windows
        .as_array()
        .and_then(|w| w.iter().find(|w| w["minutes"] == minutes && w["scoped"] != true && w["remainingPercent"].is_number()))
        .map_or(Value::Null, |w| json!({ "remainingPercent": w["remainingPercent"], "resetsAt": w["resetsAt"] }))
}

/// The model-scoped weekly windows of a dashboard row (`model: "Fable"`), as `route::Scoped` reads them.
fn model_windows(windows: &Value) -> Value {
    let scoped = |w: &&Value| w["minutes"] == 10_080 && w["scoped"] == true && w["model"].is_string() && w["remainingPercent"].is_number();
    windows
        .as_array()
        .map(|a| a.iter().filter(scoped).map(|w| json!({ "model": w["model"], "remainingPercent": w["remainingPercent"], "resetsAt": w["resetsAt"] })).collect())
        .unwrap_or_default()
}

/// The same windows from a direct `remaining-range accounts` row (`scoped[].modelScope`).
fn direct_model_windows(scoped: &Value) -> Value {
    let window = |w: &Value| {
        let model = w["modelScope"]["label"].as_str().or(w["modelScope"]["id"].as_str())?;
        (w["windowMinutes"] == 10_080.0).then(|| json!({ "model": model, "remainingPercent": w["remainingPercent"], "resetsAt": w["resetsAt"] }))
    };
    scoped.as_array().map(|a| a.iter().filter_map(window).collect()).unwrap_or_default()
}

pub(crate) fn normalize(usage: &Value, registry: &Value, ag1: &Path) -> Value {
    let rows = usage["accounts"].as_array().cloned().unwrap_or_default();
    let accounts: Vec<Value> = routed(registry, ag1)
        .into_iter()
        .map(|mut a| {
            let row = rows.iter().find(|r| r["alias"] == a["alias"]);
            let weekly = row.map_or(Value::Null, |r| window(&r["windows"], 10_080));
            let issue = match row {
                None => Some("not in the token dashboard".to_string()),
                Some(r) if r["issue"].is_string() => r["issue"].as_str().map(str::to_string),
                Some(_) if weekly.is_null() => Some("no weekly window reported".to_string()),
                Some(_) => None,
            };
            if let Some(r) = row {
                a["observedAt"] = r["quotaObservedAt"].as_str().or(r["capturedAt"].as_str()).map_or(Value::Null, Value::from);
                a["session"] = window(&r["windows"], 300);
                a["scoped"] = model_windows(&r["windows"]);
            }
            a["weekly"] = weekly;
            a["status"] = if issue.is_some() { "unavailable" } else { "observed" }.into();
            a["error"] = issue.map_or(Value::Null, Value::from);
            a
        })
        .collect();
    json!({ "source": "token dashboard", "accounts": accounts })
}

/// `remaining-range accounts --agent both` readings in the same shape; AG1 has no direct reader.
pub(crate) fn fallback(direct: &Value, why: &str, ag1: &Path) -> Value {
    let mut accounts: Vec<Value> = direct["accounts"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|a| a["agent"] == "claude" || a["agent"] == "codex")
                .map(|a| {
                    let mut a = a.clone();
                    a["observedAt"] = a["capturedAt"].clone();
                    a["scoped"] = direct_model_windows(&a["scoped"]);
                    a
                })
                .collect()
        })
        .unwrap_or_default();
    accounts.push(json!({ "alias": "ag1", "agent": "ag1", "profile": "ultra", "home": ag1, "status": "unavailable",
        "error": "token dashboard unreachable, AG1 quota unknown", "weekly": null, "session": null }));
    json!({ "source": format!("remaining-range accounts ({why})"), "accounts": accounts })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_routed_account_is_listed_with_its_reading_or_reason() {
        let registry = json!({ "accounts": [
            { "alias": "cc1", "agent": "claude", "profile": "admin", "home": "/h/c1", "switchCommand": "ccp admin" },
            { "alias": "cc6", "agent": "claude", "profile": "team4", "home": "/h/c6", "switchCommand": "ccp team4" },
            { "alias": "co2", "agent": "codex", "profile": "work", "home": "/h/o2", "switchCommand": "cxp work" },
            { "alias": "grok", "agent": "grok", "profile": "main", "home": "/h/g", "switchCommand": "grok login" }
        ]});
        let usage = json!({ "accounts": [
            { "alias": "cc1", "issue": null, "quotaObservedAt": "2026-10-20T11:34:53.000Z", "capturedAt": "2026-10-22T15:43:49.729Z",
              "windows": [{ "minutes": 10080, "scoped": false, "remainingPercent": 7, "resetsAt": "2026-10-24T19:00:00.000Z" },
                { "minutes": 10080, "model": "Fable", "scoped": true, "remainingPercent": 31, "resetsAt": "2026-10-24T19:00:00.000Z" }] },
            { "alias": "co2", "issue": null, "quotaObservedAt": null, "capturedAt": "2026-10-22T15:43:54.236Z",
              "windows": [{ "minutes": 10080, "scoped": false, "remainingPercent": 52, "resetsAt": "2026-10-27T06:32:03.000Z" }] },
            { "alias": "ag1", "issue": null, "quotaObservedAt": "2026-10-22T15:40:49.628Z", "windows": [
              { "minutes": 10080, "scoped": false, "remainingPercent": 65.4, "resetsAt": "2026-10-24T03:39:39.000Z" },
              { "minutes": 300, "scoped": false, "remainingPercent": 98.2, "resetsAt": "2026-10-22T20:10:50.000Z" },
              { "minutes": 300, "scoped": true, "remainingPercent": 100, "resetsAt": "2026-10-22T20:40:54.000Z" }] },
            { "alias": "grok", "issue": "login unavailable", "windows": [] }
        ]});
        let report = normalize(&usage, &registry, Path::new("/u/.local/bin/ag1"));
        let a = report["accounts"].as_array().unwrap();
        let aliases: Vec<&str> = a.iter().map(|a| a["alias"].as_str().unwrap()).collect();
        assert_eq!(aliases, ["cc1", "cc6", "co2", "ag1"]);
        assert_eq!(a[0]["observedAt"], "2026-10-20T11:34:53.000Z");
        assert_eq!(a[0]["weekly"]["remainingPercent"], 7, "the account-wide window, not the model one");
        assert_eq!(a[0]["scoped"], json!([{ "model": "Fable", "remainingPercent": 31, "resetsAt": "2026-10-24T19:00:00.000Z" }]));
        assert_eq!(a[3]["scoped"], json!([]), "AG1's third-party window is not weekly-scoped by a Claude model");
        assert_eq!(a[1]["error"], "not in the token dashboard");
        assert_eq!(a[2]["observedAt"], "2026-10-22T15:43:54.236Z");
        assert_eq!(a[3]["session"]["remainingPercent"], 98.2);
        assert_eq!(a[3]["home"], "/u/.local/bin/ag1");
    }

    #[test]
    fn fallback_keeps_claude_and_codex_and_reports_ag1_unknown() {
        let direct = json!({ "accounts": [
            { "alias": "cc5", "agent": "claude", "status": "observed", "capturedAt": "2026-10-22T15:46:39.254Z", "scoped": [
              { "windowMinutes": 10080.0, "remainingPercent": 95, "resetsAt": "2026-10-27T06:00:00.000Z", "modelScope": { "id": null, "label": "Fable" } }] },
            { "alias": "grok", "agent": "grok", "status": "unavailable" }
        ]});
        let report = fallback(&direct, "curl failed", Path::new("/u/ag1"));
        let a = report["accounts"].as_array().unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a[0]["observedAt"], "2026-10-22T15:46:39.254Z");
        assert_eq!(a[0]["scoped"][0]["model"], "Fable");
        assert_eq!(a[1]["status"], "unavailable");
    }
}
