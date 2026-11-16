//! A Claude Code session whose last turn ended on a transient API error, read from its transcript.
//!
//! Claude Code records such a failure as an assistant entry with `isApiErrorMessage: true` and an
//! `error` code ("API Error: Connection lost mid-response…" is `server_error`), then idles until
//! someone types. Any later real user entry (a prompt, a tool result, a task notification) means
//! the session moved on.

use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Codes another "continue" cannot fix. `rate_limit` is the usage-limit path in `main`.
const PERMANENT: &[&str] = &[
    "rate_limit",
    "model_not_found",
    "authentication_error",
    "permission_error",
    "invalid_request_error",
    "billing_error",
];

#[derive(Debug, PartialEq)]
pub struct Stall {
    pub uuid: String,
    /// Epoch milliseconds of the error entry.
    pub at_ms: i64,
    pub text: String,
}

/// The stall at the end of `transcript`, if its last turn entry is a transient API error.
pub fn stall(transcript: &Path) -> Option<Stall> {
    // Tool results can be megabytes per line; widen once before giving up.
    for window in [256 * 1024, 8 * 1024 * 1024] {
        let (tail, whole) = read_tail(transcript, window)?;
        if let Some(entry) = last_turn_entry(&tail) {
            return classify(&entry);
        }
        if whole {
            return None;
        }
    }
    None
}

/// What a session wrote after a continue prompt, read from the transcript bytes past `base_len`.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// No model output yet.
    Pending,
    /// The model produced real output, so the connection works again.
    Answered,
    /// The turn ended on another API error.
    Failed(String),
}

pub fn outcome(transcript: &Path, base_len: u64) -> Outcome {
    let Ok(mut f) = std::fs::File::open(transcript) else { return Outcome::Pending };
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(base_len)).is_err() || f.read_to_end(&mut buf).is_err() {
        return Outcome::Pending;
    }
    outcome_of(&String::from_utf8_lossy(&buf))
}

fn outcome_of(tail: &str) -> Outcome {
    if let Some(last) = last_turn_entry(tail) {
        if last["type"] == "assistant" && last["isApiErrorMessage"] == true {
            return Outcome::Failed(last["message"]["content"][0]["text"].as_str().unwrap_or_default().to_string());
        }
    }
    let answered = tail.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).any(|v| {
        v["type"] == "assistant" && v["isSidechain"] != true && v["isApiErrorMessage"] != true
    });
    if answered {
        Outcome::Answered
    } else {
        Outcome::Pending
    }
}

fn read_tail(path: &Path, window: u64) -> Option<(String, bool)> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(window);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    Some((String::from_utf8_lossy(&buf).into_owned(), start == 0))
}

/// The last main-thread user or assistant entry; meta and sidechain entries are skipped.
fn last_turn_entry(tail: &str) -> Option<Value> {
    tail.lines().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|v| {
        matches!(v["type"].as_str(), Some("user" | "assistant")) && v["isSidechain"] != true && v["isMeta"] != true
    })
}

fn classify(entry: &Value) -> Option<Stall> {
    if entry["type"] != "assistant" || entry["isApiErrorMessage"] != true {
        return None;
    }
    let code = entry["error"].as_str().unwrap_or_default();
    if PERMANENT.contains(&code) {
        return None;
    }
    Some(Stall {
        uuid: entry["uuid"].as_str().unwrap_or_default().to_string(),
        at_ms: parse_iso_ms(entry["timestamp"].as_str()?)?,
        text: entry["message"]["content"][0]["text"].as_str().unwrap_or_default().to_string(),
    })
}

/// `2026-10-15T15:44:36.876Z` to epoch milliseconds (UTC only, as Claude Code writes it).
fn parse_iso_ms(s: &str) -> Option<i64> {
    let s = s.strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let d: Vec<i64> = date.split('-').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let (hms, frac) = time.split_once('.').unwrap_or((time, "0"));
    let t: Vec<i64> = hms.split(':').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let (&[y, mo, da], &[h, mi, se]) = (d.as_slice(), t.as_slice()) else { return None };
    let ms: i64 = format!("{frac:0<3}")[..3].parse().ok()?;
    // Days since 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + da - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + h) * 60 + mi) * 60_000 + se * 1000 + ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ERR: &str = r#"{"type":"assistant","uuid":"e1","isSidechain":false,"isApiErrorMessage":true,"error":"server_error","timestamp":"2026-10-15T15:44:36.876Z","message":{"content":[{"type":"text","text":"API Error: Connection lost mid-response. The response above may be incomplete."}]}}"#;
    const DURATION: &str = r#"{"type":"system","subtype":"turn_duration","timestamp":"2026-10-15T15:44:36.881Z"}"#;

    fn tail(lines: &[&str]) -> Option<Stall> {
        last_turn_entry(&lines.join("\n")).and_then(|v| classify(&v))
    }

    #[test]
    fn connection_lost_then_idle_is_a_stall() {
        let s = tail(&[r#"{"type":"user","message":{"content":"go"}}"#, ERR, DURATION, r#"{"type":"file-history-snapshot"}"#]).unwrap();
        assert_eq!(s.uuid, "e1");
        assert_eq!(s.at_ms, 1_792_079_076_876);
        assert!(s.text.starts_with("API Error: Connection lost"));
    }

    #[test]
    fn a_later_prompt_clears_the_stall() {
        assert_eq!(tail(&[ERR, DURATION, r#"{"type":"user","message":{"content":"继续"}}"#]), None);
    }

    #[test]
    fn meta_and_sidechain_entries_do_not_clear_it() {
        let s = tail(&[ERR, r#"{"type":"user","isMeta":true}"#, r#"{"type":"assistant","isSidechain":true}"#]);
        assert!(s.is_some());
    }

    #[test]
    fn usage_limit_and_bad_model_are_not_transient() {
        let limit = ERR.replace("server_error", "rate_limit");
        let model = ERR.replace("server_error", "model_not_found");
        assert_eq!(tail(&[&limit]), None);
        assert_eq!(tail(&[&model]), None);
    }

    #[test]
    fn outcome_waits_for_real_output_and_sees_a_new_error() {
        let prompt = r#"{"type":"user","message":{"content":"继续"}}"#;
        let text = r#"{"type":"assistant","isSidechain":false,"message":{"content":[{"type":"text","text":"ok"}]}}"#;
        let tool = r#"{"type":"user","message":{"content":[{"type":"tool_result"}]}}"#;
        let side = r#"{"type":"assistant","isSidechain":true}"#;
        assert_eq!(outcome_of(prompt), Outcome::Pending);
        assert_eq!(outcome_of(&[prompt, side].join("\n")), Outcome::Pending);
        assert_eq!(outcome_of(&[prompt, text, tool].join("\n")), Outcome::Answered);
        assert!(matches!(outcome_of(&[prompt, ERR, DURATION].join("\n")), Outcome::Failed(t) if t.contains("Connection lost")));
    }

    #[test]
    fn partial_first_line_is_ignored() {
        assert!(tail(&["ror\":\"x\"}", ERR]).is_some());
    }
}
