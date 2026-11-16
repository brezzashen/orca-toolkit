//! Picks the account a blocked session continues on.
//!
//! Readings come from the token dashboard through `usage::probe`, one per `QUOTA_TTL_MS` kept in
//! the state file, each Claude account overlaid by its statusline snapshot when that is newer
//! (`apply_snapshot`). An account qualifies when its reading is at most `MAX_READING_AGE_MS` old, its
//! weekly window keeps at least the floor of the `Work` it would take and its five-hour window (when
//! reported) at least `MIN_SESSION_LEFT`. A new task starts with a small context, so it may drain an
//! account down to `MIN_WEEKLY_LEFT_LAUNCH`; a resumed session reloads its whole transcript on the new
//! account and needs `MIN_WEEKLY_LEFT_RESUME`, so it is not moved again at once. The weekly allowance
//! left at a reset is lost, so the floors stay low (maintainer, 2026-11-10: use the week up while tasks
//! keep running). Claude accounts (every registered cc profile) come first; AG1 only when no Claude
//! account qualifies; Codex (co1, co2) only after AG1. Inside a tier, accounts rank by the soonest
//! weekly reset, since that allowance is lost at the reset; resets within `RESET_TIE_MS` of the
//! soonest reset in their group rank by the larger remaining percentage.
//!
//! A model can have its own weekly window on an account (`Scoped`). A session keeps its model while
//! any Claude account can serve it, and only then falls back to the next model (`tiers`, `model.rs`).

use anyhow::Result;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const QUOTA_TTL_MS: i64 = 10 * 60_000;
const MIN_WEEKLY_LEFT_LAUNCH: f64 = 2.0;
const MIN_WEEKLY_LEFT_RESUME: f64 = 6.0;
const MIN_SESSION_LEFT: f64 = 10.0;

/// What an account is asked to take: a new task, or a session resumed with its full transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    Launch,
    Resume,
}

impl Work {
    fn weekly_floor(self) -> f64 {
        match self {
            Self::Launch => MIN_WEEKLY_LEFT_LAUNCH,
            Self::Resume => MIN_WEEKLY_LEFT_RESUME,
        }
    }
}

/// A statusline snapshot or a cached reading older than this no longer describes the account.
pub(crate) const MAX_READING_AGE_MS: i64 = 15 * 60_000;
const RESET_TIE_MS: i64 = 3_600_000;
const WEEK_MS: i64 = 7 * 86_400_000;

/// The agent an account runs, in fallback order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Agent {
    Claude,
    Ag1,
    Codex,
}

impl Agent {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "claude" => Some(Self::Claude),
            "ag1" => Some(Self::Ag1),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Ag1 => "ag1",
            Self::Codex => "codex",
        }
    }

    fn tier(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Ag1 => "AG1 fallback",
            Self::Codex => "Codex fallback",
        }
    }
}

/// One model's own weekly window on an account (the dashboard's scoped weekly window, or a model
/// limit a terminal showed). `model` is the lowercase label, matched by family (`fable`).
#[derive(Debug, Clone, PartialEq)]
pub struct Scoped {
    pub model: String,
    pub left: f64,
    pub reset_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Account {
    pub alias: String,
    pub agent: Agent,
    pub profile: String,
    pub home: PathBuf,
    /// The shell command that selects the profile (`cxp work`); Codex launches need it.
    pub switch: Option<String>,
    pub weekly_left: Option<f64>,
    pub weekly_reset_ms: Option<i64>,
    pub session_left: Option<f64>,
    pub session_reset_ms: Option<i64>,
    pub scoped: Vec<Scoped>,
    pub observed_ms: Option<i64>,
    /// Why the account has no reading.
    pub issue: Option<String>,
}

impl Account {
    pub fn label(&self) -> String {
        format!("{} · {}", self.alias, self.profile)
    }

    /// Why the account cannot take `work` at `now`, or `None` when it can.
    pub fn unusable(&self, now: i64, work: Work) -> Option<String> {
        if let Some(issue) = &self.issue {
            return Some(format!("no reading: {issue}"));
        }
        let (Some(left), Some(reset)) = (self.weekly_left, self.weekly_reset_ms) else {
            return Some("no weekly window reported".into());
        };
        if let Some(at) = self.observed_ms.filter(|at| now - at > MAX_READING_AGE_MS) {
            return Some(format!("reading is stale (observed {})", local(at)));
        }
        // A reading taken before the reset is stale: the window is full again.
        if reset > now && left < work.weekly_floor() {
            return Some(match work {
                Work::Launch => format!("weekly {}% left", round(left)),
                Work::Resume => format!("weekly {}% left, new tasks only", round(left)),
            });
        }
        if let (Some(left), Some(reset)) = (self.session_left, self.session_reset_ms) {
            if reset > now && left < MIN_SESSION_LEFT {
                return Some(format!("5h window {}% left", round(left)));
            }
        }
        None
    }

    /// Why the account cannot run `family` for `work`: its account-wide windows first, then that
    /// model's own weekly window. With no family, or no window reported for it, only the former.
    pub fn unusable_on(&self, now: i64, work: Work, family: Option<&str>) -> Option<String> {
        if let Some(why) = self.unusable(now, work) {
            return Some(why);
        }
        let w = self.model_window(family?, now)?;
        (w.left < work.weekly_floor()).then(|| format!("{} weekly {}% left", w.model, round(w.left)))
    }

    /// The model's own weekly window, unless its reset has passed (the window is full again).
    pub fn model_window(&self, family: &str, now: i64) -> Option<&Scoped> {
        self.scoped.iter().find(|w| w.model.contains(family) && w.reset_ms.is_none_or(|r| r > now))
    }

    /// The next weekly reset after `now`, rolling a passed one forward by whole weeks.
    fn next_reset(&self, now: i64) -> i64 {
        let mut at = self.weekly_reset_ms.unwrap_or(now + WEEK_MS);
        while at <= now {
            at += WEEK_MS;
        }
        at
    }

    fn effective_left(&self, now: i64) -> f64 {
        if self.weekly_reset_ms.is_some_and(|r| r <= now) { 100.0 } else { self.weekly_left.unwrap_or(0.0) }
    }
}

fn round(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// The quota reading in `cached` when younger than `QUOTA_TTL_MS`, else a fresh probe. Returns the
/// accounts and the state entry to keep.
pub fn accounts(home: &Path, cached: &Value, now: i64) -> Result<(Vec<Account>, Value)> {
    if cached["at"].as_i64().is_some_and(|at| now - at < QUOTA_TTL_MS) {
        return Ok((parse(&cached["report"]), cached.clone()));
    }
    let report = probe(home)?;
    Ok((parse(&report), json!({ "at": now, "report": report })))
}

pub fn probe(home: &Path) -> Result<Value> {
    crate::usage::probe(home)
}

/// Every routed account in the report, readable or not, each Claude account brought up to date
/// from its statusline snapshot.
pub fn parse(report: &Value) -> Vec<Account> {
    let mut accounts = parse_report(report);
    for a in accounts.iter_mut().filter(|a| a.agent == Agent::Claude) {
        if let Some(v) = std::fs::read(a.home.join(SNAPSHOT)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
            apply_snapshot(a, &v);
        }
    }
    accounts
}

/// The statusline (`.claude/statusline-command.sh`) writes the plan quota of the account it runs
/// under to `<config>/rate-limits.json` on every render of any session there, so it is seconds
/// old while the account works, against minutes for the dashboard reading plus `QUOTA_TTL_MS`.
const SNAPSHOT: &str = "rate-limits.json";

/// Takes the snapshot `{ capturedAt, rate_limits: { five_hour, seven_day } }` (used percentages,
/// resets in Unix seconds) when it is newer than the account's reading or the account has none.
fn apply_snapshot(a: &mut Account, v: &Value) {
    let Some(at) = v["capturedAt"].as_str().and_then(iso_ms) else { return };
    if a.issue.is_none() && a.observed_ms.is_some_and(|o| o >= at) {
        return;
    }
    let window = |w: &Value| (w["used_percentage"].as_f64().map(|u| 100.0 - u), w["resets_at"].as_i64().map(|s| s * 1000));
    let (weekly, weekly_reset) = window(&v["rate_limits"]["seven_day"]);
    if weekly.is_none() {
        return;
    }
    (a.weekly_left, a.weekly_reset_ms) = (weekly, weekly_reset);
    (a.session_left, a.session_reset_ms) = window(&v["rate_limits"]["five_hour"]);
    a.observed_ms = Some(at);
    a.issue = None;
}

fn parse_report(report: &Value) -> Vec<Account> {
    let ms = |v: &Value| v.as_str().and_then(iso_ms);
    report["accounts"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|a| {
                    let observed = a["status"] == "observed";
                    Some(Account {
                        alias: a["alias"].as_str()?.to_string(),
                        agent: Agent::parse(a["agent"].as_str()?)?,
                        profile: a["profile"].as_str().unwrap_or_default().to_string(),
                        home: PathBuf::from(a["home"].as_str()?),
                        switch: a["switchCommand"].as_str().map(str::to_string),
                        weekly_left: a["weekly"]["remainingPercent"].as_f64(),
                        weekly_reset_ms: ms(&a["weekly"]["resetsAt"]),
                        session_left: a["session"]["remainingPercent"].as_f64(),
                        session_reset_ms: ms(&a["session"]["resetsAt"]),
                        scoped: scoped(&a["scoped"]),
                        observed_ms: ms(&a["observedAt"]),
                        issue: (!observed).then(|| a["error"].as_str().unwrap_or("unavailable").to_string()),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `[{ model, remainingPercent, resetsAt }]`, as `usage` normalizes the model-scoped weekly windows.
fn scoped(v: &Value) -> Vec<Scoped> {
    // Only a window that names a Claude model family; AG1's third-party window is not one.
    let window = |w: &Value| {
        let model = w["model"].as_str().filter(|m| crate::model::family(m).is_some())?.to_lowercase();
        Some(Scoped { model, left: w["remainingPercent"].as_f64()?, reset_ms: w["resetsAt"].as_str().and_then(iso_ms) })
    };
    v.as_array().map(|a| a.iter().filter_map(window).collect()).unwrap_or_default()
}

/// The report's source line (`token dashboard`, or the direct probe and why).
pub fn source(report: &Value) -> &str {
    report["source"].as_str().unwrap_or("remaining-range accounts")
}

/// Accounts able to take `work`, best first: Claude, then AG1, then Codex. `exclude` holds the
/// source and any account a terminal currently shows blocked.
pub fn rank<'a>(accounts: &'a [Account], exclude: &[PathBuf], now: i64, work: Work) -> Vec<&'a Account> {
    rank_by(accounts, exclude, now, work, &|_| None)
}

/// `rank` for a session on `family`: a Claude account also needs room in that model's own window.
pub fn rank_on<'a>(accounts: &'a [Account], exclude: &[PathBuf], now: i64, work: Work, family: Option<&'static str>) -> Vec<&'a Account> {
    rank_by(accounts, exclude, now, work, &|_| family)
}

/// The model a new session starts on under `a`: its profile's default. Other agents name none.
pub fn own_model(a: &Account) -> Option<&'static str> {
    (a.agent == Agent::Claude).then(|| crate::model::profile_default(&a.home)).flatten()
}

/// Where a new session that `family` must lead starts, best first, each account with the family it
/// runs there: `family` on every Claude account with room in that model's window, then its fallback
/// (`model::fallback`) on the other Claude accounts, then AG1 and Codex, which run neither (`None`).
pub fn lead_order<'a>(accounts: &'a [Account], now: i64, family: &'static str) -> Vec<(&'a Account, Option<&'static str>)> {
    let ranked = rank_on(accounts, &[], now, Work::Launch, Some(family));
    let mut out: Vec<(&Account, Option<&'static str>)> = ranked.iter().filter(|a| a.agent == Agent::Claude).map(|a| (*a, Some(family))).collect();
    if let Some(next) = crate::model::fallback(family) {
        let listed = |out: &[(&Account, Option<&'static str>)], a: &Account| out.iter().any(|(o, _)| o.home == a.home);
        for a in rank_on(accounts, &[], now, Work::Launch, Some(next)).into_iter().filter(|a| a.agent == Agent::Claude) {
            if !listed(&out, a) {
                out.push((a, Some(next)));
            }
        }
    }
    out.extend(ranked.iter().filter(|a| a.agent != Agent::Claude).map(|a| (*a, None)));
    out
}

/// One step of a session's model order: the family its accounts must serve, and `switch` when
/// taking the step changes the session's model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tier {
    pub family: Option<&'static str>,
    pub switch: Option<&'static str>,
}

/// A session on `family` tries its own model on every account first, then that model's fallback.
pub fn tiers(family: Option<&'static str>) -> Vec<Tier> {
    let mut out = vec![Tier { family, switch: None }];
    if let Some(next) = family.and_then(crate::model::fallback) {
        out.push(Tier { family: Some(next), switch: Some(next) });
    }
    out
}

/// The accounts a tier leaves out: those a terminal shows blocked account-wide, and the source,
/// unless the tier changes the model and only the source's model window ran out (`model_only`).
pub fn excluded(tier: &Tier, source: &Path, model_only: bool, blocked: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = blocked.to_vec();
    if !(model_only && tier.switch.is_some()) && !out.iter().any(|p| p == source) {
        out.push(source.to_path_buf());
    }
    out
}

/// `rank` with the model each Claude account would run (`family`), checked against its own window.
pub fn rank_by<'a>(accounts: &'a [Account], exclude: &[PathBuf], now: i64, work: Work, family: &dyn Fn(&Account) -> Option<&'static str>) -> Vec<&'a Account> {
    let mut ranked = Vec::new();
    for agent in [Agent::Claude, Agent::Ag1, Agent::Codex] {
        let model = |a: &Account| if agent == Agent::Claude { family(a) } else { None };
        let mut out: Vec<&Account> = accounts
            .iter()
            .filter(|a| a.agent == agent && !exclude.contains(&a.home) && a.unusable_on(now, work, model(a)).is_none())
            .collect();
        out.sort_by_key(|a| a.next_reset(now));
        // "Within an hour of each other" is not transitive, so it cannot drive one comparator: group
        // each run of resets within RESET_TIE_MS of its soonest one, then order a group by quota left.
        let mut rest = out.as_slice();
        while let Some(first) = rest.first() {
            let end = first.next_reset(now) + RESET_TIE_MS;
            let n = rest.iter().take_while(|a| a.next_reset(now) <= end).count();
            let mut group = rest[..n].to_vec();
            group.sort_by(|a, b| b.effective_left(now).total_cmp(&a.effective_left(now)));
            ranked.extend(group);
            rest = &rest[n..];
        }
    }
    ranked
}

/// The Claude account in `ranked` a new or moved session goes to, spreading sessions across
/// accounts: the first one holding fewer than its even share of the live sessions (`load`, keyed by
/// config directory), else the first. Piling every session on the top account drains its five-hour
/// window at once and stops them all together.
pub fn pick<'a>(ranked: &[&'a Account], load: &std::collections::HashMap<PathBuf, usize>) -> Option<&'a Account> {
    let claude: Vec<&Account> = ranked.iter().copied().filter(|a| a.agent == Agent::Claude).collect();
    let count = |a: &Account| load.get(&a.home).copied().unwrap_or(0);
    let total: usize = claude.iter().map(|a| count(a)).sum::<usize>() + 1;
    let share = total.div_ceil(claude.len().max(1));
    claude.iter().copied().find(|a| count(a) < share).or(claude.first().copied())
}

/// Finds a Claude account by alias (`cc2`), profile name (`work`) or config directory.
pub fn find<'a>(accounts: &'a [Account], key: &str) -> Option<&'a Account> {
    accounts.iter().filter(|a| a.agent == Agent::Claude).find(|a| a.alias == key || a.profile == key || a.home == Path::new(key))
}

/// The shell prefix that points `claude` at `config`. The default `~/.claude` must leave
/// `CLAUDE_CONFIG_DIR` unset: setting it, even to that same path, switches Claude Code to a
/// hashed Keychain entry (`Claude Code-credentials-<sha>`) that the default login never wrote.
pub fn config_env(home: &Path, config: &Path) -> String {
    if config == home.join(".claude") {
        "unset CLAUDE_CONFIG_DIR".into()
    } else {
        format!("export CLAUDE_CONFIG_DIR={}", crate::sh_quote(&config.to_string_lossy()))
    }
}

/// One ranking line per account for `work`, as `limit-resume route` prints it. An account that takes
/// new tasks but no resumed session says so.
pub fn describe(accounts: &[Account], ranked: &[&Account], now: i64, work: Work, family: &dyn Fn(&Account) -> Option<&'static str>) -> Vec<String> {
    let mut lines = Vec::new();
    for (i, a) in ranked.iter().enumerate() {
        let note = match a.unusable(now, Work::Resume) {
            Some(_) if work == Work::Launch => " (new tasks only: drains before its reset)",
            _ => "",
        };
        lines.push(format!("{}. {}{note}", i + 1, summary(a)));
    }
    for a in accounts.iter().filter(|a| !ranked.iter().any(|r| r.home == a.home)) {
        let why = a.unusable_on(now, work, family(a)).unwrap_or_else(|| "excluded".into());
        lines.push(format!("-  {} (skipped: {why})", summary(a)));
    }
    lines
}

fn summary(a: &Account) -> String {
    let session = a.session_left.map_or("—".to_string(), |l| format!("{}%", round(l)));
    let weekly = match (a.weekly_left, a.weekly_reset_ms) {
        (Some(l), Some(r)) => format!("weekly {}% left, resets {}", round(l), local(r)),
        _ => "weekly —".to_string(),
    };
    let models: String = a.scoped.iter().map(|w| format!("; {} {}%", w.model, round(w.left))).collect();
    format!("{} [{}]: {weekly}; 5h {session}{models}", a.label(), a.agent.tier())
}

pub(crate) fn local(ms: i64) -> String {
    let secs = (ms / 1000) as libc::time_t;
    let mut buf = [0u8; 32];
    // SAFETY: strftime writes at most buf.len() bytes into buf.
    let n = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        libc::strftime(buf.as_mut_ptr().cast(), buf.len(), c"%m-%d %H:%M".as_ptr(), &tm)
    };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// `2026-10-20T05:00:00.347Z` as Unix milliseconds (UTC only, as remaining-range accounts prints it).
fn iso_ms(s: &str) -> Option<i64> {
    let s = s.strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>());
    let (y, m, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let (hms, frac) = time.split_once('.').unwrap_or((time, "0"));
    let mut t = hms.split(':').map(|p| p.parse::<i64>());
    let (h, mi, sec) = (t.next()?.ok()?, t.next()?.ok()?, t.next()?.ok()?);
    let millis: i64 = format!("{frac:0<3}")[..3].parse().ok()?;
    // Days from civil (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + h) * 60 + mi) * 60_000 + sec * 1000 + millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = 3_600_000;

    fn agent_acct(alias: &str, agent: Agent, left: f64, reset: i64, session: Option<f64>) -> Account {
        Account {
            alias: alias.into(),
            agent,
            profile: alias.into(),
            home: PathBuf::from(format!("/h/{alias}")),
            switch: None,
            weekly_left: Some(left),
            weekly_reset_ms: Some(reset),
            session_left: session,
            session_reset_ms: session.map(|_| 2 * H),
            scoped: Vec::new(),
            observed_ms: None,
            issue: None,
        }
    }

    fn acct(alias: &str, left: f64, reset: i64, session: Option<f64>) -> Account {
        agent_acct(alias, Agent::Claude, left, reset, session)
    }

    fn aliases(r: &[&Account]) -> Vec<String> {
        r.iter().map(|a| a.alias.clone()).collect()
    }

    #[test]
    fn iso_parses_utc() {
        assert_eq!(iso_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(iso_ms("2026-10-20T05:00:00.347Z"), Some(1_792_472_400_347));
        assert_eq!(iso_ms("2026-10-20T05:00:00+08:00"), None);
    }

    #[test]
    fn same_remaining_prefers_the_sooner_reset() {
        let a = [acct("cc1", 50.0, 100 * H, None), acct("cc2", 50.0, 20 * H, None), acct("cc4", 22.0, 30 * H, None)];
        assert_eq!(aliases(&rank(&a, &[], 0, Work::Resume)), ["cc2", "cc4", "cc1"]);
    }

    #[test]
    fn ties_within_an_hour_prefer_more_remaining() {
        let a = [acct("cc3", 20.0, 10 * H + 60_000, None), acct("cc4", 60.0, 10 * H + 120_000, None)];
        assert_eq!(rank(&a, &[], 0, Work::Resume)[0].alias, "cc4");
    }

    #[test]
    fn ties_span_an_hour_boundary() {
        let a = [acct("cc3", 20.0, 10 * H - 60_000, None), acct("cc4", 60.0, 10 * H, None)];
        assert_eq!(rank(&a, &[], 0, Work::Resume)[0].alias, "cc4");
        let a = [acct("cc1", 20.0, 10 * H, None), acct("cc2", 60.0, 11 * H + H / 2, None)];
        assert_eq!(rank(&a, &[], 0, Work::Resume)[0].alias, "cc1");
    }

    #[test]
    fn a_tie_group_starts_at_its_soonest_reset() {
        let a = [
            acct("cc1", 30.0, 10 * H, None),
            acct("cc2", 50.0, 10 * H + 40 * 60_000, None),
            acct("cc4", 90.0, 11 * H + 20 * 60_000, None),
        ];
        assert_eq!(aliases(&rank(&a, &[], 0, Work::Resume)), ["cc2", "cc1", "cc4"]);
    }

    #[test]
    fn exhausted_excluded_and_blocked_windows_drop_out() {
        let a = [
            acct("cc1", 70.0, 100 * H, None),
            acct("cc2", 5.0, 10 * H, None),
            acct("cc3", 80.0, 20 * H, Some(3.0)),
            acct("cc4", 40.0, 30 * H, None),
        ];
        assert_eq!(aliases(&rank(&a, &[PathBuf::from("/h/cc4")], 0, Work::Resume)), ["cc1"]);
    }

    #[test]
    fn a_new_task_drains_an_account_a_resumed_session_skips() {
        let a = [acct("cc3", 4.0, 2 * H, None), acct("cc4", 1.5, 2 * H, None), acct("cc1", 47.0, 100 * H, None)];
        assert_eq!(aliases(&rank(&a, &[], 0, Work::Launch)), ["cc3", "cc1"]);
        assert_eq!(aliases(&rank(&a, &[], 0, Work::Resume)), ["cc1"]);
        assert_eq!(a[0].unusable(0, Work::Resume).as_deref(), Some("weekly 4% left, new tasks only"));
        let lines = describe(&a, &rank(&a, &[], 0, Work::Launch), 0, Work::Launch, &|_| None);
        assert!(lines[0].ends_with("(new tasks only: drains before its reset)"), "{lines:?}");
        assert!(lines[2].contains("skipped: weekly 1.5% left"), "{lines:?}");
    }

    #[test]
    fn a_passed_reset_counts_as_a_full_week() {
        let a = [acct("cc3", 0.0, H, None), acct("cc1", 70.0, 100 * H, None)];
        assert_eq!(aliases(&rank(&a, &[], 2 * H, Work::Resume)), ["cc1", "cc3"]);
    }

    #[test]
    fn claude_first_then_ag1_then_codex() {
        let a = [
            agent_acct("co2", Agent::Codex, 90.0, 10 * H, None),
            agent_acct("ag1", Agent::Ag1, 90.0, 10 * H, Some(90.0)),
            acct("cc5", 20.0, 100 * H, Some(30.0)),
            agent_acct("co1", Agent::Codex, 50.0, 5 * H, None),
        ];
        assert_eq!(aliases(&rank(&a, &[], 0, Work::Resume)), ["cc5", "ag1", "co1", "co2"]);
    }

    #[test]
    fn ag1_without_five_hour_quota_falls_through_to_codex() {
        let a = [
            acct("cc1", 2.0, 100 * H, None),
            agent_acct("ag1", Agent::Ag1, 90.0, 10 * H, Some(4.0)),
            agent_acct("co2", Agent::Codex, 52.0, 10 * H, None),
        ];
        assert_eq!(aliases(&rank(&a, &[], 0, Work::Resume)), ["co2"]);
    }

    #[test]
    fn a_stale_or_missing_reading_never_ranks() {
        let mut stale = acct("cc1", 90.0, 100 * H, None);
        stale.observed_ms = Some(0);
        let mut missing = acct("cc2", 90.0, 100 * H, None);
        missing.issue = Some("Claude usage HTTP 429".into());
        let mut fresh = acct("cc5", 40.0, 100 * H, None);
        fresh.observed_ms = Some(H - 60_000);
        let a = [stale, missing, fresh];
        assert_eq!(aliases(&rank(&a, &[], H, Work::Resume)), ["cc5"]);
        assert!(a[0].unusable(H, Work::Resume).unwrap().starts_with("reading is stale"));
        let lines = describe(&a, &rank(&a, &[], H, Work::Resume), H, Work::Resume, &|_| None);
        assert_eq!(lines.len(), 3, "every account is listed: {lines:?}");
    }

    #[test]
    fn pick_spreads_sessions_in_rank_order() {
        let a = [acct("cc7", 70.0, 10 * H, None), acct("cc1", 20.0, 20 * H, None), agent_acct("ag1", Agent::Ag1, 90.0, H, None)];
        let ranked = rank(&a, &[], 0, Work::Resume);
        let load = |n7: usize, n1: usize| [(PathBuf::from("/h/cc7"), n7), (PathBuf::from("/h/cc1"), n1)].into_iter().collect();
        assert_eq!(pick(&ranked, &load(0, 0)).unwrap().alias, "cc7");
        assert_eq!(pick(&ranked, &load(1, 0)).unwrap().alias, "cc1");
        assert_eq!(pick(&ranked, &load(5, 4)).unwrap().alias, "cc1");
        assert_eq!(pick(&ranked, &load(4, 4)).unwrap().alias, "cc7");
        let only_ag1 = [agent_acct("ag1", Agent::Ag1, 90.0, H, None)];
        assert!(pick(&rank(&only_ag1, &[], 0, Work::Resume), &load(0, 0)).is_none());
    }

    #[test]
    fn a_newer_statusline_snapshot_replaces_the_reading() {
        let mut a = acct("cc7", 72.0, 100 * H, Some(40.0));
        a.observed_ms = Some(H);
        let snap = json!({ "capturedAt": "1970-01-01T02:00:00Z", "rate_limits": {
            "five_hour": { "used_percentage": 91, "resets_at": 3 * 3600 },
            "seven_day": { "used_percentage": 36, "resets_at": 200 * 3600 } } });
        apply_snapshot(&mut a, &snap);
        assert_eq!((a.session_left, a.session_reset_ms, a.weekly_left), (Some(9.0), Some(3 * H), Some(64.0)));
        assert_eq!(a.observed_ms, Some(2 * H));
        // An older snapshot, or one without a weekly window, changes nothing.
        let mut b = acct("cc1", 50.0, 100 * H, None);
        b.observed_ms = Some(3 * H);
        apply_snapshot(&mut b, &snap);
        assert_eq!(b.weekly_left, Some(50.0));
        let mut c = acct("cc2", 50.0, 100 * H, None);
        c.issue = Some("HTTP 429".into());
        apply_snapshot(&mut c, &json!({ "capturedAt": "1970-01-01T02:00:00Z", "rate_limits": { "five_hour": null } }));
        assert!(c.issue.is_some());
        apply_snapshot(&mut c, &snap);
        assert!(c.issue.is_none() && c.session_left == Some(9.0));
    }

    fn with_model(mut a: Account, model: &str, left: f64) -> Account {
        a.scoped.push(Scoped { model: model.into(), left, reset_ms: a.weekly_reset_ms });
        a
    }

    #[test]
    fn a_session_keeps_its_model_before_any_account_falls_back() {
        // cc1 blocked on Fable only; cc2 has Fable left; cc4 has only account-wide quota.
        let a = [
            with_model(acct("cc1", 60.0, 100 * H, None), "fable", 0.0),
            with_model(acct("cc2", 30.0, 50 * H, None), "fable", 40.0),
            with_model(acct("cc4", 80.0, 20 * H, None), "fable", 2.0),
        ];
        let source = PathBuf::from("/h/cc1");
        let order = tiers(Some("fable"));
        assert_eq!(order, [Tier { family: Some("fable"), switch: None }, Tier { family: Some("opus"), switch: Some("opus") }]);
        let same = rank_on(&a, &excluded(&order[0], &source, true, &[]), 0, Work::Resume, order[0].family);
        assert_eq!(aliases(&same), ["cc2"], "Fable goes to the other account that still has Fable");
        assert_eq!(a[2].unusable_on(0, Work::Resume, Some("fable")).as_deref(), Some("fable weekly 2% left"));
        // The fallback tier ranks every account with account-wide room, the source included.
        let other = rank_on(&a, &excluded(&order[1], &source, true, &[]), 0, Work::Resume, order[1].family);
        assert_eq!(aliases(&other), ["cc4", "cc2", "cc1"]);
        // A source blocked account-wide, or shown blocked by a terminal, never takes the fallback.
        let other = rank_on(&a, &excluded(&order[1], &source, false, &[PathBuf::from("/h/cc4")]), 0, Work::Resume, order[1].family);
        assert_eq!(aliases(&other), ["cc2"]);
        assert_eq!(tiers(Some("opus")), [Tier { family: Some("opus"), switch: None }]);
        assert_eq!(tiers(None).len(), 1);
    }

    #[test]
    fn a_led_task_takes_its_model_first_then_the_fallback_then_other_agents() {
        // cc1 has no Fable left, cc2 has; cc3 is out account-wide; Codex runs neither model.
        let a = [
            with_model(acct("cc1", 60.0, 100 * H, None), "fable", 0.0),
            with_model(acct("cc2", 30.0, 50 * H, None), "fable", 40.0),
            acct("cc3", 1.0, 100 * H, None),
            agent_acct("co2", Agent::Codex, 52.0, 100 * H, None),
        ];
        let order: Vec<(&str, Option<&str>)> = lead_order(&a, 0, "fable").into_iter().map(|(a, m)| (a.alias.as_str(), m)).collect();
        assert_eq!(order, [("cc2", Some("fable")), ("cc1", Some("opus")), ("co2", None)]);
        // Opus has no fallback: accounts without room for it are left out.
        let order: Vec<(&str, Option<&str>)> = lead_order(&a, 0, "opus").into_iter().map(|(a, m)| (a.alias.as_str(), m)).collect();
        assert_eq!(order, [("cc2", Some("opus")), ("cc1", Some("opus")), ("co2", None)]);
    }

    #[test]
    fn a_model_window_past_its_reset_or_unreported_does_not_block() {
        let spent = with_model(acct("cc1", 60.0, H, None), "fable", 0.0);
        assert!(spent.unusable_on(0, Work::Resume, Some("fable")).is_some());
        assert!(spent.unusable_on(0, Work::Resume, Some("opus")).is_none(), "another model has no window here");
        assert!(spent.unusable_on(0, Work::Resume, None).is_none());
        assert!(spent.model_window("fable", 2 * H).is_none(), "the window refilled at its reset");
        // AG1's scoped third-party window never counts as a Claude model window.
        let ag1 = with_model(agent_acct("ag1", Agent::Ag1, 90.0, 10 * H, None), "fable", 0.0);
        assert_eq!(aliases(&rank_on(std::slice::from_ref(&ag1), &[], 0, Work::Resume, Some("fable"))), ["ag1"]);
    }

    #[test]
    fn find_matches_claude_accounts_only() {
        let a = [agent_acct("co2", Agent::Codex, 50.0, H, None), acct("cc2", 50.0, H, None)];
        assert_eq!(find(&a, "cc2").map(|a| a.alias.as_str()), Some("cc2"));
        assert!(find(&a, "co2").is_none());
    }

    #[test]
    fn parse_reads_the_normalized_report() {
        let report = json!({ "source": "token dashboard", "accounts": [
            { "alias": "cc2", "agent": "claude", "profile": "work", "home": "/h/b", "status": "observed",
              "observedAt": "1970-01-01T00:30:00.000Z",
              "weekly": { "remainingPercent": 44, "resetsAt": "1970-01-02T00:00:00.000Z" },
              "scoped": [{ "model": "Fable", "remainingPercent": 12, "resetsAt": "1970-01-02T00:00:00.000Z" }],
              "session": { "remainingPercent": 77, "resetsAt": "1970-01-01T01:00:00.000Z" } },
            { "alias": "co2", "agent": "codex", "profile": "work", "home": "/h/o", "switchCommand": "cxp work", "status": "observed",
              "weekly": { "remainingPercent": 52.4, "resetsAt": "1970-01-01T05:00:00.000Z" }, "session": null },
            { "alias": "cc1", "agent": "claude", "home": "/h/a", "status": "unavailable", "error": "HTTP 429", "weekly": null },
            { "alias": "grok", "agent": "grok", "home": "/h/g", "status": "observed" }
        ]});
        let a = parse(&report);
        assert_eq!(a.len(), 3);
        assert_eq!(a[0].session_left, Some(77.0));
        assert_eq!(a[0].scoped, [Scoped { model: "fable".into(), left: 12.0, reset_ms: Some(24 * H) }]);
        assert!(a[1].scoped.is_empty());
        assert_eq!(a[0].observed_ms, Some(H / 2));
        assert_eq!(a[1].agent, Agent::Codex);
        assert_eq!(a[1].switch.as_deref(), Some("cxp work"));
        assert_eq!(a[2].issue.as_deref(), Some("HTTP 429"));
        assert_eq!(source(&report), "token dashboard");
    }

    #[test]
    fn default_config_unsets_the_variable() {
        let home = Path::new("/u");
        assert_eq!(config_env(home, Path::new("/u/.claude")), "unset CLAUDE_CONFIG_DIR");
        assert_eq!(config_env(home, Path::new("/u/.claude-profiles/team")), "export CLAUDE_CONFIG_DIR='/u/.claude-profiles/team'");
    }
}
