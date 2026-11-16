//! limit-resume: fallback that restarts Claude Code sessions in Orca which stopped on a usage limit
//! or a transient API error, and closes orphaned worktrees. Run every two minutes by
//! `~/Library/LaunchAgents/com.example.limit-resume.plist`.
//!
//! Claude Code prints "Continuing automatically at <time>" when a turn hits the 5-hour limit, but
//! that resume does not always fire. Each run lists live Orca terminals, reads the rendered screen
//! of every `claude` one, and treats a footer line containing "Usage limit reached", or a limit
//! reply ("You've hit your session limit", "You've hit your weekly limit", "You're out of usage
//! credits") after the last user prompt, as blocked. A limit menu ("1. Stop and wait for limit to reset") is dismissed with Esc
//! first so the prompt box shows again.
//!
//! A blocked session hands off to another account (cc1 `~/.claude`, cc2-cc4
//! `~/.claude-profiles/<p>`) instead of waiting for its reset. `route` ranks the accounts from the
//! remaining-range quota probe: enough weekly and five-hour quota left, then the soonest weekly
//! reset first (that allowance expires), more remaining first on a tie. Accounts whose terminals
//! show the limit right now are skipped. The session is found through `<config>/sessions/<pid>.json`
//! and the process's `ORCA_TERMINAL_HANDLE`. Its transcript is copied into the chosen profile and a
//! new Orca tab runs `claude --resume <id> PROMPT` under that profile; only once that took does the
//! old pane close, while its process still runs, so Orca drops the tab instead of listing it as
//! Failed (`retire`). `resume_tab` keeps the zsh reopen hook from resuming it first, then checks
//! the process runs on that profile and took `PROMPT`. A session moves at most `MAX_MOVES` times
//! in `MOVE_WINDOW_MS`, never sooner than `MOVE_COOLDOWN_MS` after its last move, and only from
//! the account holding its newest transcript. `LIMIT_RESUME_TARGET=<alias|profile>` pins the target instead of ranking.
//!
//! A move keeps the session's model, since the prompt cache is shared across accounts but not across
//! models: a Fable session goes to another account's Fable first. Only when no account can serve
//! that model does it resume on the fallback model (Opus), which may be the same account when only
//! its Fable window ran out ("You've reached your Fable limit"); see `model`.
//!
//! With no account left, the task continues under AG1 (Antigravity CLI) in a new tab, once per
//! session (`ag1`). With AG1 off (`LIMIT_RESUME_AG1=0`), missing or already used for that session,
//! the session waits: once the parsed reset time plus `GRACE` has passed, the
//! screen still shows the limit and the prompt line is empty (no user draft), it submits `PROMPT`,
//! at most `MAX_NUDGES` times per blocked episode and `RETRY` apart. Episode state lives in
//! `~/Library/Application Support/limit-resume/`.
//!
//! A session whose transcript ends on a transient API error ("API Error: Connection lost
//! mid-response", see `api_error`) is not this pass's job: `limit-resume api-watch`, run every
//! 15 s by `com.example.api-stall-watch`, opens a helper tab that continues it (`api_watch`).
//!
//! Each pass then closes linked worktrees of Orca's repos that no live agent owns (`worktrees`),
//! saving unsaved work under `refs/rescue/` first, and reclaims Claude session temp directories
//! of ended sessions: heavy regenerable trees after 6 h idle, the rest after 3 days (`scratch`).
//!
//! Before any of that, a session whose account runs low is asked to stop at the next safe point and
//! is switched to a roomier account; the successor closes the old tab (`prepare`). Until then a
//! pane below the old tab names the successor tab and its current title (`notice`). The switch does
//! not wait for a pass: the session's Stop hook starts `limit-resume ready` the moment its turn
//! ends on `HANDOFF-PENDING` (`ready`), and this pass stays the backstop.
//!
//! A Claude session left running in an orphaned Orca terminal (no visible tab shows it), often next
//! to a visible twin on the same session id, is handed over to one new tab and the old panes close
//! once every process on that id is idle (`orphans`).
//!
//! A wrong match types a prompt into a live session, so detection only reads the footer below the
//! last prompt box and never fires on a non-empty draft; the tests below pin both.
//!
//!   limit-resume            one pass (what launchd runs)
//!   DRY_RUN=1 limit-resume  report decisions without sending
//!   limit-resume route      print the account ranking a move would use (one quota probe)
//!   limit-resume route --json  the same ranking as JSON, pinned target first, each entry with its quota
//!   limit-resume route [--json] --model fable  the ranking of a task Fable must lead: Fable on the Claude
//!                           accounts with room in its window, then Opus 5.5 on the others, then AG1 and
//!                           Codex; each JSON entry carries `model` `{family, id}` (see `route::lead_order`)
//!   limit-resume move <handle> [cc2|work] [--model opus|fable] [--remote-control]  move that terminal's session now;
//!                           `--model` alone changes its model on its own account, without touching the profile default
//!                           (ranked when omitted; Remote Control on with the flag)
//!   limit-resume launch --prompt TEXT [--title T] [--cwd DIR] [--json]  start a dispatched task in a new
//!                           tab on the ranked account and check it runs there (see `launch`)
//!   limit-resume handoff <handle>  hand that orphaned terminal's session to a new tab now
//!   limit-resume ag1 <handle>  stop that terminal's Claude session and continue it under AG1 now
//!   limit-resume prepare <handle> [--to cc1]  ask that session for a handoff now and switch it at
//!                           its next HANDOFF-PENDING, whatever the quota (see `prepare`)
//!   limit-resume ready --session ID --handle H  what the Stop hook (`bg-task-guard`) starts when a
//!                           turn ends on HANDOFF-PENDING: switch that warned session now (see `ready`)
//!   limit-resume relieve <old> --session ID  what a successor runs after a proactive switch: exit
//!                           the old process and close its tab (see `prepare`)
//!   limit-resume notice <successor> <old pid> <from> <to> <title>  what the notice pane below a
//!                           switched session's old tab runs (see `notice`)
//!   limit-resume stall <transcript.jsonl>  print the API-error stall a transcript ends on
//!   limit-resume api-watch  one API-stall pass: open a helper tab per stalled session (see `api_watch`)
//!   limit-resume api-continue --target H --session ID --error UUID  what a helper tab runs
//!   limit-resume takeover  backstop pass over pushes, worktrees and limit stops (see `takeover`)
//!   limit-resume scratch [--dry-run]  reclaim ended sessions' temp directories now (see `scratch`)

mod ag1;
mod api_continue;
mod api_error;
mod api_watch;
mod launch;
mod launch_route;
mod model;
mod note;
mod notice;
mod orphans;
mod prepare;
mod react;
mod ready;
mod resume_tab;
mod route;
mod scratch;
mod suggestion;
mod takeover;
mod usage;
mod worktrees;

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PROMPT: &str = "继续完成上一条因额度限制中断的任务";
const GRACE_MS: i64 = 5 * 60_000;
const RETRY_MS: i64 = 20 * 60_000;
const UNPARSED_WAIT_MS: i64 = 30 * 60_000;
const MAX_NUDGES: i64 = 3;
const MAX_MOVES: usize = 4;
const MOVE_WINDOW_MS: i64 = 86_400_000;
const MOVE_COOLDOWN_MS: i64 = 5 * 60_000;
const LOCK_WAIT: Duration = Duration::from_secs(10 * 60);
const DEFAULT_ORCA: &str = "/Applications/Orca.app/Contents/Resources/bin/orca";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("move") {
        let usage = "usage: limit-resume move <terminal handle> [account] [--model opus|fable] [--remote-control]";
        let mut rest: Vec<&str> = args[2..].iter().map(String::as_str).collect();
        let remote_control = rest.contains(&"--remote-control");
        rest.retain(|a| *a != "--remote-control");
        let model = match rest.iter().position(|a| *a == "--model") {
            Some(i) if i + 1 < rest.len() => {
                let name = rest.remove(i + 1);
                rest.remove(i);
                Some(model::family(name).with_context(|| format!("unknown model {name}"))?)
            }
            Some(_) => bail!(usage),
            None => None,
        };
        let mut positional = rest.into_iter();
        let handle = positional.next().context(usage)?;
        return move_now(handle, positional.next(), remote_control, model);
    }
    if args.get(1).map(String::as_str) == Some("route") {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let rest = &args[2..];
        // `--model fable`: the ranking of a task that family must lead (`route::lead_order`).
        let lead = match rest.iter().position(|a| a == "--model") {
            Some(i) => Some(rest.get(i + 1).and_then(|m| model::family(m)).context("usage: limit-resume route [--json] [--model fable|opus]")?),
            None => None,
        };
        let (report, accounts) = probed(&home)?;
        let now = now_ms();
        // A new task starts on its account's default model, so that model's window counts too.
        let order: Vec<(&route::Account, Option<&'static str>)> = match lead {
            Some(family) => route::lead_order(&accounts, now, family),
            None => route::rank_by(&accounts, &[], now, route::Work::Launch, &route::own_model).into_iter().map(|a| (a, None)).collect(),
        };
        let runs = |a: &route::Account| order.iter().find(|(o, _)| o.home == a.home).and_then(|(_, m)| *m);
        let own = |a: &route::Account| match lead {
            Some(family) => (a.agent == route::Agent::Claude).then_some(family),
            None => route::own_model(a),
        };
        let ranked: Vec<&route::Account> = order.iter().map(|(a, _)| *a).collect();
        if rest.iter().any(|a| a == "--json") {
            let mut homes: Vec<PathBuf> = pinned_target(&home, &accounts).into_iter().collect();
            for a in &ranked {
                if !homes.contains(&a.home) {
                    homes.push(a.home.clone());
                }
            }
            let list: Vec<Value> = homes
                .iter()
                .map(|h| {
                    let a = accounts.iter().find(|a| &a.home == h);
                    // A pinned account outside the order still starts on the lead model.
                    let family = lead.and_then(|wanted| a.filter(|a| a.agent == route::Agent::Claude).map(|a| runs(a).unwrap_or(wanted)));
                    route_entry(&home, a, h, family)
                })
                .collect();
            let skipped: Vec<Value> = accounts
                .iter()
                .filter(|a| !homes.contains(&a.home))
                .map(|a| {
                    let reason = a.unusable_on(now, route::Work::Launch, own(a)).unwrap_or_else(|| "excluded".into());
                    json!({ "alias": a.alias, "agent": a.agent.name(), "home": a.home, "reason": reason, "quota": quota_entry(Some(a)) })
                })
                .collect();
            println!("{}", json!({ "source": route::source(&report), "lead": lead, "ranked": list, "skipped": skipped }));
            return Ok(());
        }
        println!("source: {}", route::source(&report));
        for (i, line) in route::describe(&accounts, &ranked, now, route::Work::Launch, &own).into_iter().enumerate() {
            // With `--model`, each ranked account names the model the task would run there.
            match (lead, order.get(i)) {
                (Some(_), Some((_, model))) => println!("{line} → {}", model.map_or("no Claude model".to_string(), model::start_id)),
                _ => println!("{line}"),
            }
        }
        if let Some(pinned) = pinned_target(&home, &accounts) {
            println!("LIMIT_RESUME_TARGET pins every move to {}", pinned.display());
        }
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("launch") {
        return launch::run(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("handoff") {
        let handle = args.get(2).context("usage: limit-resume handoff <terminal handle>")?;
        let new_handle = orphans::hand_over_now(handle)?;
        log(&format!("{handle}: handed over to {new_handle}"));
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("ready") {
        return ready::run(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("hook") {
        return react::hook_cli();
    }
    if args.get(1).map(String::as_str) == Some("react") {
        return react::run(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("relieve") {
        return prepare::relieve_cli(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("notice") {
        return notice::run(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("prepare") {
        return prepare::request_cli(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("ag1") {
        let handle = args.get(2).context("usage: limit-resume ag1 <terminal handle>")?;
        return ag1_now(handle);
    }
    if args.get(1).map(String::as_str) == Some("scratch") {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let dry_run = args.iter().any(|a| a == "--dry-run") || std::env::var("DRY_RUN").is_ok_and(|v| v == "1");
        scratch::run(&home, now_ms(), dry_run);
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("takeover") {
        return takeover::run();
    }
    if args.get(1).map(String::as_str) == Some("stall") {
        let path = args.get(2).context("usage: limit-resume stall <transcript.jsonl>")?;
        println!("{:?}", api_error::stall(Path::new(path)));
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("model-release") {
        let home = args.get(2).context("usage: limit-resume model-release <account home>")?;
        return model_release(home);
    }
    if args.get(1).map(String::as_str) == Some("api-watch") {
        return api_watch::pass();
    }
    if args.get(1).map(String::as_str) == Some("api-continue") {
        return api_continue::run(&args[2..]);
    }
    // A move takes seconds per session; an overlapping pass would move the same session twice.
    let _lock = match lock() {
        Some(f) => f,
        None => return Ok(()),
    };
    let dry_run = std::env::var("DRY_RUN").is_ok_and(|v| v == "1");
    let now = now_ms();
    let state_path = state_path();
    let mut state: Value = std::fs::read(&state_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| json!({}));
    let mut next = serde_json::Map::new();
    let mut moved = state.get_mut("moved").map(Value::take).unwrap_or_else(|| json!({}));
    let orphans_seen = state.get_mut("orphans").map(Value::take).unwrap_or_else(|| json!({}));
    let mut handed = state.get_mut("handed").map(Value::take).unwrap_or_else(|| json!({}));
    let mut quota = state.get_mut("quota").map(Value::take).unwrap_or_else(|| json!({}));
    let mut ag1_handed = state.get_mut("ag1").map(Value::take).unwrap_or_else(|| json!({}));
    let mut model_out = state.get_mut("modelOut").map(Value::take).unwrap_or_else(|| json!({}));
    let mut model_seen = state.get_mut("modelSeen").map(Value::take).unwrap_or_else(|| json!({}));
    let prepared = state.get_mut("prepare").map(Value::take).unwrap_or_else(|| json!({}));
    react::absorb(&mut moved, &mut ag1_handed, &mut model_out, now);
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let sessions = sessions_by_handle(&home);
    let mut load = prepare::load(&sessions);

    // Every profile (cc3 = team, cc4 = team2, ...) runs as agentIdentity "claude"; a truncated
    // list would silently skip sessions, so it is an error.
    let list = orca(&["terminal", "list", "--limit", "1000", "--json"])?;
    if list["result"]["truncated"] == true {
        bail!("orca terminal list truncated at {}", list["result"]["totalCount"]);
    }
    let terminals = list["result"]["terminals"].as_array().cloned().unwrap_or_default();
    let claude: Vec<&Value> = terminals.iter().filter(|t| is_claude(t, &sessions)).collect();
    let mut blocked = Vec::new();
    let mut live = Vec::new();
    for t in &claude {
        let handle = t["handle"].as_str().unwrap_or_default();
        let title = t["title"].as_str().unwrap_or_default();
        let screen = match orca(&["terminal", "read", "--terminal", handle, "--screen", "--json"]) {
            Ok(v) => v,
            Err(e) => {
                log(&format!("{title}: read failed: {e:#}"));
                continue;
            }
        };
        let mut lines = screen_lines(&screen);
        if limit_menu(&lines) {
            if dry_run {
                log(&format!("{title}: would dismiss the limit menu (DRY_RUN)"));
            } else {
                // "Stop and wait for limit to reset" is what Esc picks; the prompt box returns.
                let _ = orca(&["terminal", "send", "--terminal", handle, "--text", "\x1b", "--json"]);
                std::thread::sleep(Duration::from_secs(1));
                if let Ok(v) = orca(&["terminal", "read", "--terminal", handle, "--screen", "--json"]) {
                    lines = screen_lines(&v);
                }
                log(&format!("{title}: dismissed the limit menu"));
            }
        }
        let Some(mut view) = Footer::parse(&lines) else {
            continue;
        };
        // Some limit screens escape the footer parser (片S09, 2026-10-26: "You've hit your weekly
        // limit" sat ten minutes unmoved); the transcript's synthetic reply never does.
        if !view.blocked && sessions.get(handle).is_some_and(|s| prepare::limit_reply(&s.config, &s.id)) {
            log(&format!("{title}: transcript ends on a usage-limit reply the screen parser missed"));
            view.blocked = true;
        }
        // The credits stop names no model on screen; the transcript says which one it spent.
        if view.blocked && view.limit_model.is_none() {
            view.limit_model = sessions.get(handle).and_then(|s| prepare::limit_model(&s.config, &s.id));
        }
        // Every blocked path below gates on an empty prompt; a dim suggestion must not count as a draft.
        if view.blocked && !view.prompt_empty && suggestion::empty(handle, &view, dry_run) {
            view.prompt_empty = true;
        }
        if view.blocked {
            blocked.push((*t, view));
        } else {
            live.push((*t, view));
        }
    }
    // A terminal showing the limit outranks a quota reading up to `QUOTA_TTL_MS` old. A model limit
    // spends that model only, so its account stays open to a session that changes model.
    let mut blocked_configs: Vec<PathBuf> = Vec::new();
    let mut spent: Vec<(PathBuf, &'static str)> = Vec::new();
    for (t, view) in &blocked {
        let Some(s) = sessions.get(t["handle"].as_str().unwrap_or_default()) else { continue };
        match view.limit_model {
            Some(family) => spent.push((s.config.clone(), family)),
            None => blocked_configs.push(s.config.clone()),
        }
    }
    // Probed on the first movable session only, so a quiet pass makes no quota request.
    let mut accounts: Option<Vec<route::Account>> = None;
    let mut probe = || {
        let mut a = probe_accounts(&home, &mut quota, now);
        model::carry(&mut a, &mut model_seen, now);
        model::remember(&a, &spent, &mut model_out, now);
        model::mark(&mut a, &model_out, now);
        a
    };

    for (t, view) in blocked {
        let handle = t["handle"].as_str().unwrap_or_default();
        let key = format!("{handle}#{}", t["incarnationId"].as_str().unwrap_or_default());
        let title = t["title"].as_str().unwrap_or_default();
        let prev = state.get_mut(&key).map(Value::take).unwrap_or_else(|| json!({}));
        let mut no_target = None;
        if let Some(s) = sessions.get(handle).filter(|s| may_move(&moved[&s.id], now) && !react::in_flight(&s.id, now)) {
            let accounts: &[route::Account] = accounts.get_or_insert_with(&mut probe);
            // The session's own model on another account first (cache hit); its fallback model only
            // once no account serves that model.
            let family = prepare::model_of(&s.config, &s.id);
            let mut ranked = Vec::new();
            let mut target = None;
            for (i, tier) in route::tiers(family).iter().enumerate() {
                let exclude = route::excluded(tier, &s.config, view.limit_model.is_some(), &blocked_configs);
                let tier_ranked = route::rank_on(accounts, &exclude, now, route::Work::Resume, tier.family);
                let found = match pinned_target(&home, accounts) {
                    Some(p) => (!exclude.contains(&p)).then_some(p),
                    None => route::pick(&tier_ranked, &load).map(|a| a.home.clone()),
                };
                if i == 0 {
                    ranked = tier_ranked;
                }
                if let Some(config) = found {
                    target = Some((config, tier.switch));
                    break;
                }
            }
            let on_model = |switch: Option<&str>| switch.map_or(String::new(), |m| format!(" on {m} (no account has {} quota left)", family.unwrap_or("its model")));
            match target {
                // No Claude account has quota left: AG1, else Codex continues the task, else the reset-wait nudge.
                None => match fallback_launch(&home, &ranked).filter(|_| !ag1::handed_recently(&ag1_handed[&s.id], now)) {
                    Some(launch) if !view.prompt_empty => {
                        log(&format!("{title}: no Claude account has quota but the prompt holds a draft, not handed to {}", launch.label));
                        continue;
                    }
                    Some(launch) if dry_run => {
                        log(&format!("{title}: would hand {} from {} to {} (DRY_RUN)", s.id, s.config.display(), launch.label));
                        continue;
                    }
                    Some(launch) => {
                        match ag1::hand_over(t, s, &sessions, &launch) {
                            Ok((new_handle, brief)) => {
                                log(&format!("{title}: no Claude account has quota, handed {} from {} to {} in {new_handle}", s.id, s.config.display(), launch.label));
                                ag1_handed[&s.id] = ag1::entry(now, title, &s.config, &new_handle, &brief);
                            }
                            Err(e) => log(&format!("{title}: {} handover of {} failed: {e:#}", launch.label, s.id)),
                        }
                        continue;
                    }
                    None => no_target = Some(s.config.display().to_string()),
                },
                Some(_) if !view.prompt_empty => {
                    log(&format!("{title}: blocked on {} but the prompt holds a draft, not moved", s.config.display()));
                    continue;
                }
                Some((target, switch)) if dry_run => {
                    log(&format!("{title}: would move {} from {} to {}{} (DRY_RUN)", s.id, s.config.display(), target.display(), on_model(switch)));
                    continue;
                }
                Some((target, switch)) => {
                    match move_session(t, s, &target, &sessions, false, switch) {
                        Ok(new_handle) => {
                            log(&format!("{title}: moved {} from {} to {}{} in {new_handle}", s.id, s.config.display(), target.display(), on_model(switch)));
                            if target != s.config {
                                *load.entry(target.clone()).or_insert(0) += 1;
                            }
                            let mut history = recent_moves(&moved[&s.id], now);
                            history.push(now);
                            moved[&s.id] = json!({ "at": now, "from": s.config, "to": target, "title": title, "history": history, "model": switch });
                        }
                        Err(e) => {
                            log(&format!("{title}: move of {} failed: {e:#}", s.id));
                            // The old pane stays up after a failed move; the attempt still counts, so
                            // the next pass waits out the cooldown instead of opening another tab.
                            let mut history = recent_moves(&moved[&s.id], now);
                            history.push(now);
                            moved[&s.id] = json!({ "at": now, "from": s.config, "to": target, "title": title, "history": history, "failed": true });
                        }
                    }
                    continue;
                }
            }
        }

        let first_seen = prev["firstSeen"].as_i64().unwrap_or(now);
        let nudges = prev["nudges"].as_i64().unwrap_or(0);
        let last_nudge = prev["lastNudge"].as_i64();
        let base = last_nudge.unwrap_or(first_seen);
        let reset = view.reset.map(|(h, m)| next_local(base, h, m)).unwrap_or(base + UNPARSED_WAIT_MS);
        let due = reset + GRACE_MS;
        let mut entry = json!({ "firstSeen": first_seen, "nudges": nudges, "lastNudge": last_nudge, "title": title });
        if let Some(from) = no_target {
            if prev["noTarget"] != true {
                log(&format!("{title}: blocked on {from} and no other account has quota left, waiting for the reset"));
            }
            entry["noTarget"] = json!(true);
        }

        let wait_retry = last_nudge.is_some_and(|l| now - l < RETRY_MS);
        if nudges >= MAX_NUDGES {
            if nudges == MAX_NUDGES {
                log(&format!("{title}: still blocked after {MAX_NUDGES} nudges, giving up"));
                entry["nudges"] = json!(nudges + 1);
            }
        } else if now < due || wait_retry {
            // Waiting for the reset.
        } else if !view.prompt_empty {
            log(&format!("{title}: reset passed but the prompt holds a draft, skipped"));
        } else if dry_run {
            log(&format!("{title}: would send resume prompt (DRY_RUN)"));
        } else {
            match orca(&["terminal", "send", "--terminal", handle, "--text", PROMPT, "--enter", "--wait-submit", "10", "--json"]) {
                Ok(_) => {
                    log(&format!("{title}: sent resume prompt (nudge {})", nudges + 1));
                    entry["nudges"] = json!(nudges + 1);
                    entry["lastNudge"] = json!(now);
                }
                Err(e) => log(&format!("{title}: send failed: {e:#}")),
            }
        }
        next.insert(key, entry);
    }

    // Keep a moved id for a week so a reopened old pane never moves it twice.
    if let Some(m) = moved.as_object_mut() {
        m.retain(|_, v| v["at"].as_i64().is_some_and(|at| now - at < 7 * 86_400_000));
    }
    if let Some(m) = ag1_handed.as_object_mut() {
        m.retain(|_, v| ag1::handed_recently(v, now));
    }
    if !next.is_empty() {
        let names: Vec<&str> = next.values().filter_map(|e| e["title"].as_str()).collect();
        log(&format!("scanned {} claude terminals, blocked {}: {}", claude.len(), next.len(), names.join(", ")));
    }

    let prepared = if live.is_empty() {
        prepared
    } else {
        let accounts = accounts.get_or_insert_with(&mut probe);
        prepare::pass(&live, &terminals, &sessions, accounts, &prepared, now, dry_run)
    };

    let orphans_seen = orphans::pass(&terminals, &orphans_seen, &mut handed, now, dry_run);

    if let Some(dir) = state_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    next.insert("moved".into(), moved);
    next.insert("orphans".into(), orphans_seen);
    next.insert("handed".into(), handed);
    next.insert("quota".into(), quota);
    next.insert("ag1".into(), ag1_handed);
    next.insert("modelOut".into(), model_out);
    next.insert("modelSeen".into(), model_seen);
    next.insert("prepare".into(), prepared);
    std::fs::write(&state_path, serde_json::to_vec_pretty(&Value::Object(next))?)?;
    // Release the pass lock before housekeeping so urgent react/ready switches do not wait on git/scratch.
    drop(_lock);

    reap_worktrees(&home, &terminals, now, dry_run);
    scratch::pass(&home, now, dry_run);
    Ok(())
}

/// A fresh quota probe for a one-off command, with the model windows and limits the pass keeps
/// (`model::carry`, `model::mark`) laid over it. Returns the report and its accounts.
fn probed(home: &Path) -> Result<(Value, Vec<route::Account>)> {
    let report = route::probe(home)?;
    let mut accounts = route::parse(&report);
    let state: Value = std::fs::read(state_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    model::carry(&mut accounts, &mut state["modelSeen"].clone(), now_ms());
    model::mark(&mut accounts, &state["modelOut"], now_ms());
    Ok((report, accounts))
}

/// Account readings for this pass: the cached reading in `quota` or a fresh probe stored back there.
fn probe_accounts(home: &Path, quota: &mut Value, now: i64) -> Vec<route::Account> {
    match route::accounts(home, quota, now) {
        Ok((a, q)) => {
            *quota = q;
            a
        }
        Err(e) => {
            log(&format!("quota probe failed: {e:#}"));
            Vec::new()
        }
    }
}

fn reap_worktrees(home: &Path, terminals: &[Value], now: i64, dry_run: bool) {
    let repos: Vec<PathBuf> = match orca(&["repo", "list", "--json"]) {
        Ok(v) => v["result"]["repos"]
            .as_array()
            .map(|a| a.iter().filter(|r| r["kind"] == "git").filter_map(|r| r["path"].as_str().map(PathBuf::from)).collect())
            .unwrap_or_default(),
        Err(e) => {
            log(&format!("worktrees: repo list failed: {e:#}"));
            return;
        }
    };
    let sessions: HashSet<String> = live_sessions(home).into_iter().map(|s| s.id).collect();
    let terminal_paths: HashSet<PathBuf> =
        terminals.iter().filter_map(|t| t["worktreePath"].as_str()).filter(|p| !p.is_empty()).map(PathBuf::from).collect();
    worktrees::reap(&repos, &worktrees::Owners { sessions: &sessions, terminal_paths: &terminal_paths }, now, dry_run);
}

/// The account `LIMIT_RESUME_TARGET` (alias, profile name or directory) pins every move to.
/// The first non-Claude account in `ranked` that can start: AG1 when its launcher is on, else Codex.
fn fallback_launch(home: &Path, ranked: &[&route::Account]) -> Option<ag1::Launch> {
    ranked.iter().find_map(|a| match a.agent {
        route::Agent::Claude => None,
        route::Agent::Ag1 => ag1::launcher(home).map(|l| ag1::ag1_launch(&l)),
        route::Agent::Codex => ag1::codex_launch(a),
    })
}

/// One `route --json` entry: how to start the account in a new tab. `family` is the model a led
/// task (`route --model`) runs there; the entry then carries `model` `{family, id}` and its
/// `launch` names that id.
fn route_entry(home: &Path, a: Option<&route::Account>, h: &Path, family: Option<&'static str>) -> Value {
    let agent = a.map_or(route::Agent::Claude, |a| a.agent);
    let id = family.map(model::start_id);
    let launch = match agent {
        route::Agent::Claude => format!("{} && claude --dangerously-skip-permissions{}", route::config_env(home, h), id.as_deref().map_or(String::new(), |m| format!(" --model {}", sh_quote(m)))),
        route::Agent::Ag1 => h.to_string_lossy().into_owned(),
        route::Agent::Codex => a.and_then(ag1::codex_launch).map_or_else(String::new, |l| l.command),
    };
    let env = (agent == route::Agent::Claude).then(|| route::config_env(home, h));
    let model = family.map(|f| json!({ "family": f, "id": id }));
    json!({ "alias": a.map(|a| a.alias.as_str()), "agent": agent.name(), "profile": a.map(|a| a.profile.as_str()), "home": h, "env": env, "launch": launch, "model": model, "quota": quota_entry(a) })
}

/// The reading behind a `route --json` entry, for displays such as the Claude statusline.
fn quota_entry(a: Option<&route::Account>) -> Value {
    let Some(a) = a else { return Value::Null };
    json!({
        "weeklyLeft": a.weekly_left,
        "weeklyResetMs": a.weekly_reset_ms,
        "sessionLeft": a.session_left,
        "sessionResetMs": a.session_reset_ms,
        "observedMs": a.observed_ms,
        "models": a.scoped.iter().map(|w| json!({ "model": w.model, "weeklyLeft": w.left, "weeklyResetMs": w.reset_ms })).collect::<Vec<Value>>(),
    })
}

fn pinned_target(home: &Path, accounts: &[route::Account]) -> Option<PathBuf> {
    let key = std::env::var("LIMIT_RESUME_TARGET").ok().filter(|k| !k.is_empty())?;
    Some(account_dir(home, accounts, &key))
}

fn account_dir(home: &Path, accounts: &[route::Account], key: &str) -> PathBuf {
    match route::find(accounts, key) {
        Some(a) => a.home.clone(),
        None if key.contains('/') => PathBuf::from(key),
        None => home.join(".claude-profiles").join(key),
    }
}

/// Move times of one session inside `MOVE_WINDOW_MS`; entries written before `history` existed
/// count their single `at`.
fn recent_moves(prev: &Value, now: i64) -> Vec<i64> {
    let all: Vec<i64> = match prev["history"].as_array() {
        Some(a) => a.iter().filter_map(Value::as_i64).collect(),
        None => prev["at"].as_i64().into_iter().collect(),
    };
    all.into_iter().filter(|at| now - at < MOVE_WINDOW_MS).collect()
}

/// A session may move again once the resumed tab had time to start, up to `MAX_MOVES` a day.
fn may_move(prev: &Value, now: i64) -> bool {
    recent_moves(prev, now).len() < MAX_MOVES && prev["at"].as_i64().is_none_or(|at| now - at >= MOVE_COOLDOWN_MS)
}

fn move_now(handle: &str, account: Option<&str>, remote_control: bool, model: Option<&'static str>) -> Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let list = orca(&["terminal", "list", "--limit", "1000", "--json"])?;
    let terminals = list["result"]["terminals"].as_array().cloned().unwrap_or_default();
    let t = terminals.iter().find(|t| t["handle"] == handle).context("no such Orca terminal")?;
    let sessions = sessions_by_handle(&home);
    let s = sessions.get(handle).context("no live Claude session registered for that terminal")?;
    let (_, accounts) = probed(&home)?;
    let now = now_ms();
    let (target, switch) = match account.map(|k| account_dir(&home, &accounts, k)).or_else(|| pinned_target(&home, &accounts)) {
        Some(p) => (p, model),
        // A model named without an account changes the session's model where it runs.
        None if model.is_some() => (s.config.clone(), model),
        None => {
            // Ranked as the pass does it: the session's model on another account, else its fallback model.
            let family = prepare::model_of(&s.config, &s.id);
            let exclude = std::slice::from_ref(&s.config);
            let found = route::tiers(family).into_iter().find_map(|tier| {
                let ranked = route::rank_on(&accounts, exclude, now, route::Work::Resume, tier.family);
                ranked.iter().find(|a| a.agent == route::Agent::Claude).map(|a| (a.home.clone(), tier.switch))
            });
            match found {
                Some(found) => found,
                None => {
                    let ranked = route::rank_on(&accounts, exclude, now, route::Work::Resume, family);
                    bail!("no other account has quota left:\n{}", route::describe(&accounts, &ranked, now, route::Work::Resume, &|_| family).join("\n"))
                }
            }
        }
    };
    if s.config == target && switch.is_none() {
        bail!("session {} already runs on {}", s.id, target.display());
    }
    let _lock = lock_wait()?;
    let new_handle = move_session(t, s, &target, &sessions, remote_control, switch)?;
    let on_model = switch.map_or(String::new(), |m| format!(" on {m}"));
    log(&format!("{}: moved {} from {} to {}{on_model} in {new_handle}", t["title"].as_str().unwrap_or_default(), s.id, s.config.display(), target.display()));
    Ok(())
}

fn ag1_now(handle: &str) -> Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let launcher = ag1::launcher(&home).context("AG1 fallback is off (LIMIT_RESUME_AG1=0) or ~/.local/bin/ag1 is missing")?;
    let list = orca(&["terminal", "list", "--limit", "1000", "--json"])?;
    let terminals = list["result"]["terminals"].as_array().cloned().unwrap_or_default();
    let t = terminals.iter().find(|t| t["handle"] == handle).context("no such Orca terminal")?;
    let sessions = sessions_by_handle(&home);
    let s = sessions.get(handle).context("no live Claude session registered for that terminal")?;
    let _lock = lock_wait()?;
    let (new_handle, brief) = ag1::hand_over(t, s, &sessions, &ag1::ag1_launch(&launcher))?;
    log(&format!("{}: handed {} from {} to AG1 in {new_handle} (brief {})", t["title"].as_str().unwrap_or_default(), s.id, s.config.display(), brief.display()));
    Ok(())
}

/// A live Claude Code process as registered in `<config>/sessions/<pid>.json`.
struct Session {
    pid: i32,
    handle: Option<String>,
    id: String,
    cwd: String,
    config: PathBuf,
}

/// Live sessions of every account, keyed by the Orca terminal handle in the process environment.
/// Orca leaves `agentIdentity` null on some Claude tabs (2026-10-29: both sessions stuck at
/// HANDOFF-PENDING were skipped by every pass), so a live Claude session whose process carries
/// the terminal's handle counts too. Another agent's identity never does.
fn is_claude(t: &Value, sessions: &HashMap<String, Session>) -> bool {
    t["agentIdentity"] == "claude" || (t["agentIdentity"].is_null() && t["handle"].as_str().is_some_and(|h| sessions.contains_key(h)))
}

fn sessions_by_handle(home: &Path) -> HashMap<String, Session> {
    live_sessions(home).into_iter().filter_map(|s| Some((s.handle.clone()?, s))).collect()
}

/// Every live session of every account, with or without an Orca terminal.
/// Every account's config directory: `~/.claude` and each `~/.claude-profiles/<p>`.
fn configs(home: &Path) -> Vec<PathBuf> {
    let mut configs = vec![home.join(".claude")];
    if let Ok(dir) = std::fs::read_dir(home.join(".claude-profiles")) {
        configs.extend(dir.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
    }
    configs
}

fn live_sessions(home: &Path) -> Vec<Session> {
    let mut out = Vec::new();
    for config in configs(home) {
        let Ok(dir) = std::fs::read_dir(config.join("sessions")) else { continue };
        for entry in dir.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let Some(v) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
            let (Some(pid), Some(id)) = (v["pid"].as_i64(), v["sessionId"].as_str()) else { continue };
            let pid = pid as i32;
            if !alive(pid) {
                continue;
            }
            out.push(Session {
                pid,
                handle: env_of(pid, "ORCA_TERMINAL_HANDLE"),
                id: id.to_string(),
                cwd: v["cwd"].as_str().unwrap_or_default().to_string(),
                config: config.clone(),
            });
        }
    }
    out
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// One variable from another process's environment, via `ps eww`.
fn env_of(pid: i32, name: &str) -> Option<String> {
    let out = Command::new("/bin/ps").args(["eww", "-o", "command=", "-p", &pid.to_string()]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let prefix = format!("{name}=");
    text.split_whitespace().find_map(|w| w.strip_prefix(&prefix).map(str::to_string))
}

/// Stops the blocked process and any duplicate of its session on another account, copies its transcript to `target` and resumes it in a new tab.
/// With `remote_control` the resumed session also registers with Remote Control, so claude.ai/code lists it.
/// `switch` names the fallback model the session resumes on; `target` may then be its own account,
/// whose transcript is resumed in place once the blocked process stopped. Returns the new terminal handle.
fn move_session(t: &Value, s: &Session, target: &Path, all: &HashMap<String, Session>, remote_control: bool, switch: Option<&'static str>) -> Result<String> {
    let handle = t["handle"].as_str().unwrap_or_default();
    let sources = transcript_paths(&s.config, &s.id);
    if sources.is_empty() {
        bail!("no transcript for {} under {}", s.id, s.config.display());
    }
    // `ready` may be switching this session right now; two resume tabs would fork its transcript.
    let _switching = session_lock(&s.id).with_context(|| format!("another switch of {} is in flight", s.id))?;
    // A session that moved before left older copies behind; copying one of those would drop the
    // turns written since, so only the account holding the newest transcript may move it.
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    if let Some(newer) = newer_transcript(&home, s) {
        bail!("{} holds a newer transcript of {}", newer.display(), s.id);
    }
    // The blocked process is idle, so its transcript is copied while it runs; it stops only once
    // the resume took (`stop_panes` below), and a failed resume leaves it where it was.
    let session_model = prepare::model_id(&s.config, &s.id);
    let family = session_model.as_deref().and_then(model::family);
    let in_place = target == s.config;
    let mut transcript = None;
    for src in &sources {
        let rel = src.strip_prefix(&s.config)?;
        if !in_place {
            copy_tree(src, &target.join(rel))?;
        }
        if src.extension().is_some_and(|e| e == "jsonl") {
            transcript = Some(target.join(rel));
        }
    }
    let transcript = transcript.context("no .jsonl among the copied transcript files")?;
    let base_len = transcript.metadata()?.len();
    let prompt = match switch {
        Some(model) => format!("{PROMPT}（本会话已从 {} 模型改用 {model} 模型继续）", family.unwrap_or("原")),
        None => PROMPT.to_string(),
    };

    let clean = t["title"].as_str().unwrap_or_default().trim_start_matches(|c: char| !c.is_alphanumeric() && c != '[').trim();
    let worktree = t["worktreePath"].as_str().filter(|p| !p.is_empty()).unwrap_or(&s.cwd);
    // `command claude` skips the zsh `claude` wrapper; the config variable keeps the pane on the target.
    let rc = if remote_control {
        let name = if clean.is_empty() { format!("takeover-{}", &s.id[..8.min(s.id.len())]) } else { clean.to_string() };
        format!(" --remote-control {}", sh_quote(&name))
    } else {
        String::new()
    };
    let cmd = format!(
        "{} && cd {} && command claude --dangerously-skip-permissions{} --resume {}{rc} {}",
        route::config_env(&home, target),
        sh_quote(&s.cwd),
        model::flag(session_model.as_deref(), switch, target),
        s.id,
        sh_quote(&prompt)
    );
    let selector = format!("path:{worktree}");
    if in_place {
        // Two writers on one transcript fork it (`orphans`), so the blocked process stops first.
        stop_panes(handle, s, all, None)?;
    }
    let (new_handle, _) = resume_tab::create(&selector, clean, &cmd, &s.id)?;
    accept_trust(&new_handle);
    if let Err(e) = resume_tab::confirm(&new_handle, &s.id, target, &transcript, base_len, &prompt) {
        if in_place {
            return Err(e.context(format!("the in-place resume in {new_handle} did not take; {handle} is already closed, so {new_handle} stays open")));
        }
        // A half-started resume must not become a second writer next to the old process.
        close_old(&new_handle);
        return Err(e.context(format!("opened {new_handle}, but the resume did not take; closed it and kept {handle}")));
    }
    if !in_place {
        if let Err(e) = stop_panes(handle, s, all, Some(target)) {
            log(&format!("{handle}: resumed in {new_handle}, but the old pane did not stop: {e:#}"));
        }
    }
    Ok(new_handle)
}

/// Exits the session's process and closes every other pane on the same session id (except one
/// already on `keep`); the caller closes `handle` itself once it no longer needs the pane.
fn stop_panes(handle: &str, s: &Session, all: &HashMap<String, Session>, keep: Option<&Path>) -> Result<()> {
    retire(handle, s.pid)?;
    // Another pane on another account resuming the same id would leave a second tab for one task.
    for (h, dup) in all.iter().filter(|(h, d)| h.as_str() != handle && d.id == s.id && Some(d.config.as_path()) != keep) {
        if let Err(e) = retire(h, dup.pid) {
            log(&format!("{h}: duplicate of {} not stopped: {e:#}", s.id));
        }
    }
    Ok(())
}

/// Stops a Claude process by closing its pane while it still runs, so Orca removes the tab.
/// Sending `/exit` first fails when the pane's command was `claude` itself: the pane's PTY ends
/// with it, the handle turns stale, `orca terminal close` answers `terminal_handle_stale`, and
/// Orca keeps the tab in its Failed group (2026-10-26, 片S02 and 片S09).
fn retire(handle: &str, pid: i32) -> Result<()> {
    close_old(handle);
    if !wait_exit(pid, Duration::from_secs(10)) {
        // SAFETY: plain signal delivery to a pid read from the session registry.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        if !wait_exit(pid, Duration::from_secs(10)) {
            bail!("pid {pid} did not exit");
        }
    }
    Ok(())
}

/// The source account already trusted `cwd`; the target may not have, and its folder-trust dialog
/// would hold the resume. Picks "Yes, I trust this folder" once, or returns when the prompt box shows.
fn accept_trust(handle: &str) {
    // Polled fast: the resume usually shows its prompt box within two seconds, and a proactive
    // switch is due within ten of the turn's end.
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(300));
        let Ok(screen) = orca(&["terminal", "read", "--terminal", handle, "--screen", "--json"]) else { continue };
        let lines: Vec<String> = screen["result"]["terminal"]["tail"]
            .as_array()
            .map(|a| a.iter().filter_map(|l| l.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if lines.iter().any(|l| l.contains("Yes, I trust this folder")) {
            let _ = orca(&["terminal", "send", "--terminal", handle, "--text", "\x1b[B", "--json"]);
            std::thread::sleep(Duration::from_millis(500));
            let _ = orca(&["terminal", "send", "--terminal", handle, "--text", "\r", "--json"]);
            return;
        }
        if Footer::parse(&lines).is_some() {
            return;
        }
    }
}

/// Removes a live pane so only the resumed tab remains. A pane close can leave the tab behind, so
/// a pane alone in its tab closes with `--tab`; a split shared with other work loses only this
/// pane. `orca terminal list` shows live panes only: a pane missing from it before the close has
/// already exited, and Orca keeps its tab (Failed) beyond the CLI's reach.
fn close_old(handle: &str) {
    let notice = notice::close(handle);
    for attempt in 0..5 {
        let Ok(list) = orca(&["terminal", "list", "--limit", "1000", "--json"]) else {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        };
        let terminals = list["result"]["terminals"].as_array().cloned().unwrap_or_default();
        let Some(old) = terminals.iter().find(|t| t["handle"] == handle) else {
            if attempt == 0 {
                log(&format!("{handle}: pane had already exited before the close; Orca may keep its tab as Failed"));
            } else {
                log(&format!("{handle}: old tab closed"));
            }
            return;
        };
        let tab = &old["tabId"];
        // The notice pane just closed may still be listed; it does not keep the tab open.
        if terminals.iter().filter(|t| &t["tabId"] == tab && notice.as_deref() != t["handle"].as_str()).count() == 1 {
            let _ = orca(&["terminal", "close", "--terminal", handle, "--tab", "--json"]);
        } else {
            let _ = orca(&["terminal", "close", "--terminal", handle, "--json"]);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    log(&format!("{handle}: old pane still listed after close"));
}

/// The pass lock for a manual command, waiting up to `LOCK_WAIT` for a running pass to finish:
/// one pass that moves several sessions holds it for minutes.
fn lock_wait() -> Result<std::fs::File> {
    let start = std::time::Instant::now();
    loop {
        if let Some(f) = lock() {
            return Ok(f);
        }
        if start.elapsed() > LOCK_WAIT {
            bail!("a limit-resume pass still holds the lock after {} s", LOCK_WAIT.as_secs());
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Exclusive non-blocking lock for one pass; `None` when another pass holds it.
fn lock() -> Option<std::fs::File> {
    use std::os::fd::AsRawFd;
    let path = state_path().with_file_name("lock");
    std::fs::create_dir_all(path.parent()?).ok()?;
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).ok()?;
    // SAFETY: flock on a descriptor we own; released when `f` drops.
    (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(f)
}

/// Exclusive non-blocking lock on one session's switch, shared by the pass, `ready` and the manual
/// commands, so only one of them opens a resume tab for it; `None` while another holds it. Each
/// id keeps its own empty file under `locks/`.
fn session_lock(id: &str) -> Option<std::fs::File> {
    use std::os::fd::AsRawFd;
    let path = state_path().with_file_name("locks").join(format!("{id}.lock"));
    std::fs::create_dir_all(path.parent()?).ok()?;
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).ok()?;
    // SAFETY: flock on a descriptor we own; released when `f` drops.
    (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(f)
}

/// Another account whose copy of `s`'s transcript is newer than the one `s` runs on: the session
/// already resumed there, so copying this one would drop those turns and fork the transcript.
fn newer_transcript(home: &Path, s: &Session) -> Option<PathBuf> {
    let modified = |config: &Path| {
        transcript_paths(config, &s.id)
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .filter_map(|p| p.metadata().and_then(|m| m.modified()).ok())
            .max()
    };
    let own = modified(&s.config);
    configs(home).into_iter().filter(|c| c != &s.config).find(|c| modified(c) > own)
}

/// `projects/<slug>/<id>.jsonl` plus its sidecar `projects/<slug>/<id>/` (subagents, tool results).
fn transcript_paths(config: &Path, id: &str) -> Vec<PathBuf> {
    let Ok(dir) = std::fs::read_dir(config.join("projects")) else { return Vec::new() };
    let mut out = Vec::new();
    for project in dir.flatten() {
        let file = project.path().join(format!("{id}.jsonl"));
        if file.is_file() {
            out.push(file);
            let side = project.path().join(id);
            if side.is_dir() {
                out.push(side);
            }
        }
    }
    out
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    if src.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)?.flatten() {
            copy_tree(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst).with_context(|| format!("copy {} -> {}", src.display(), dst.display()))?;
    }
    Ok(())
}

fn wait_exit(pid: i32, limit: Duration) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < limit {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    !alive(pid)
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The prompt box and status footer at the bottom of a Claude Code screen.
#[derive(Debug, PartialEq)]
struct Footer {
    blocked: bool,
    prompt_empty: bool,
    /// The last turn ended (`✻ … · done`) with no background task still running.
    done: bool,
    /// A turn is running: the status line shows a spinner, not `· done`.
    running: bool,
    /// Local hour (0-23) and minute from "limit resets 12am"; `None` when absent or dated.
    reset: Option<(i32, i32)>,
    /// The model family a model limit reply names ("You've reached your Fable limit"); `None` for
    /// an account-wide limit.
    limit_model: Option<&'static str>,
}

impl Footer {
    /// Splits on the two horizontal rules framing the prompt box; `None` when there is no box.
    fn parse(lines: &[String]) -> Option<Footer> {
        let rules: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.trim_start().starts_with("────"))
            .map(|(i, _)| i)
            .collect();
        let (&bottom, rest) = rules.split_last()?;
        let &top = rest.last()?;
        let prompt: String = lines[top + 1..bottom].join(" ");
        let prompt_empty = prompt.trim().trim_start_matches('❯').trim().is_empty();
        let footer = lines[bottom + 1..].join("\n");
        // Newer builds print the limit only as the reply to the last user prompt
        // ("You've hit your session limit · resets 8:50pm") and leave the footer clean.
        // It must be a `⎿` reply line, followed by the finished-turn line (`✻ … · done`) with no
        // later `⏺` output, so a transcript that merely quotes the text never matches.
        let turn_start = lines[..top].iter().rposition(|l| l.trim_start().starts_with("❯ ")).map(|i| i + 1);
        let turn = turn_start.map_or(&lines[..0], |s| &lines[s..top]);
        let limit_line = turn.iter().rposition(|l| {
            let l = l.trim_start();
            l.starts_with('⎿') && (LIMIT_REPLY.is_match(l) || l.contains("Usage limit reached") || model::credits_out(l))
        });
        let turn_blocked = limit_line.is_some_and(|i| {
            let after = &turn[i + 1..];
            !after.iter().any(|l| l.trim_start().starts_with('⏺'))
                && after.iter().any(|l| l.trim_start().starts_with('✻') && l.contains("· done"))
        });
        let blocked = footer.contains("Usage limit reached") || turn_blocked;
        let last_turn = limit_line.map(|i| turn[i].clone()).unwrap_or_default();
        let source = if footer.contains("Usage limit reached") { &footer } else { &last_turn };
        let reset = Regex::new(r"resets (\d{1,2})(?::(\d{2}))?\s*(am|pm)\b")
            .unwrap()
            .captures(source)
            .map(|c| {
                let h: i32 = c[1].parse().unwrap_or(0) % 12;
                let m: i32 = c.get(2).map_or(0, |m| m.as_str().parse().unwrap_or(0));
                (if &c[3] == "pm" { h + 12 } else { h }, m)
            });
        // The turn's status line: a spinner while it runs, `✻ Baked for 3s · done 8:24 PM` after. When
        // the prompt scrolled off the screen the whole tail counts as the turn.
        let status = lines[turn_start.unwrap_or(0)..top]
            .iter()
            .map(|l| l.trim_start())
            .rfind(|l| l.starts_with(['✻', '✽', '✶', '✳', '✢', '·', '*']));
        let done = status.is_some_and(|l| l.contains("· done") && !l.contains("still running"));
        let running = status.is_some_and(|l| !l.contains("· done"));
        let limit_model = if turn_blocked { model::limited(&last_turn) } else { None };
        Some(Footer { blocked, prompt_empty, done, running, reset, limit_model })
    }
}

/// "You've hit your limit", "… session limit", "… weekly limit", and the model limits
/// "You've hit your Opus limit", "You've reached your Fable limit" (`model::limited` names the model).
static LIMIT_REPLY: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| Regex::new(r"(?:hit|reached) your (?:\w+ )?limit").unwrap());

fn screen_lines(screen: &Value) -> Vec<String> {
    screen["result"]["terminal"]["tail"]
        .as_array()
        .map(|a| a.iter().filter_map(|l| l.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// The limit menu Claude Code shows instead of the prompt box ("1. Stop and wait for limit to
/// reset"). It must sit below every horizontal rule, so a transcript quoting it above a prompt
/// box never matches.
fn limit_menu(lines: &[String]) -> bool {
    let Some(i) = lines.iter().rposition(|l| {
        l.trim_start().trim_start_matches('❯').trim_start().starts_with("1. Stop and wait for limit to reset")
    }) else {
        return false;
    };
    !lines[i + 1..].iter().any(|l| l.trim_start().starts_with("────"))
}

/// The first local wall-clock `hour:minute` strictly after `after_ms`.
fn next_local(after_ms: i64, hour: i32, minute: i32) -> i64 {
    let secs = (after_ms / 1000) as libc::time_t;
    // SAFETY: localtime_r and mktime only read and write the provided `tm`.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm.tm_hour = hour;
        tm.tm_min = minute;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        let mut at = libc::mktime(&mut tm) as i64 * 1000;
        if at <= after_ms {
            tm.tm_mday += 1;
            tm.tm_isdst = -1;
            at = libc::mktime(&mut tm) as i64 * 1000;
        }
        at
    }
}

fn orca(args: &[&str]) -> Result<Value> {
    let bin = std::env::var("ORCA_CLI_COMMAND").unwrap_or_else(|_| DEFAULT_ORCA.to_string());
    let out = Command::new(&bin).args(args).output().with_context(|| format!("spawn {bin}"))?;
    if !out.status.success() {
        bail!("orca {} exited {}: {}", args[..2].join(" "), out.status, String::from_utf8_lossy(&out.stderr).trim());
    }
    serde_json::from_slice(&out.stdout).context("orca output is not JSON")
}

/// The state file; `LIMIT_RESUME_STATE_DIR` moves it, its lock and the handoff files for a trial run.
fn state_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("LIMIT_RESUME_STATE_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir).join("state.json");
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join("Library/Application Support/limit-resume/state.json")
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn log(msg: &str) {
    println!("{} {msg}", stamp());
}

/// The local time each log line starts with.
fn stamp() -> String {
    let secs = (now_ms() / 1000) as libc::time_t;
    let mut buf = [0u8; 32];
    // SAFETY: strftime writes at most buf.len() bytes into buf.
    let n = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        libc::strftime(buf.as_mut_ptr().cast(), buf.len(), c"%Y-%m-%d %H:%M:%S".as_ptr(), &tm)
    };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(prompt: &str, footer: &[&str]) -> Vec<String> {
        let mut v = vec!["⏺ Usage limit reached · continuing automatically at 12am".to_string()];
        v.push("────────".into());
        v.push(prompt.into());
        v.push("────────".into());
        v.extend(footer.iter().map(|s| s.to_string()));
        v
    }

    #[test]
    fn blocked_footer_with_reset_time() {
        let f = Footer::parse(&screen("❯", &["  ⚠ Usage limit reached · limit resets 12am", "    Continuing automatically at 12am"]));
        assert_eq!(f, Some(Footer { blocked: true, prompt_empty: true, done: false, running: false, reset: Some((0, 0)), limit_model: None }));
        let f = Footer::parse(&screen("❯ ", &["  ⚠ Usage limit reached · limit resets 3:30pm (Asia/Singapore)"]));
        assert_eq!(f.unwrap().reset, Some((15, 30)));
    }

    #[test]
    fn limit_text_above_the_prompt_box_is_not_blocked() {
        let f = Footer::parse(&screen("❯", &["  [Opus 5.5] | my-repo", "  ⏵⏵ bypass permissions on"])).unwrap();
        assert!(!f.blocked);
    }

    #[test]
    fn session_limit_reply_in_last_turn_is_blocked() {
        let mut v: Vec<String> = ["❯ ios 现在也不对了复用 web 逻辑修复", "  ⎿  You've hit your session limit · resets 8:50pm (Asia/Singapore)", "✻ Baked for 3s · done 8:24 PM"]
            .iter().map(|s| s.to_string()).collect();
        v.extend(["────────", "❯", "────────", "  [Opus 5.5] | my-app"].iter().map(|s| s.to_string()));
        let f = Footer::parse(&v).unwrap();
        assert!(f.blocked && f.prompt_empty);
        assert_eq!(f.reset, Some((20, 50)));
    }

    #[test]
    fn weekly_limit_reply_is_blocked_without_a_clock_reset() {
        let v: Vec<String> = ["❯ 继续完成上一条因额度限制中断的任务", "  ⎿  You've hit your weekly limit · resets Oct 20 at 1pm (Asia/Singapore)", "", "✻ Worked for 2s · done 5:59 PM", "────────", "❯", "────────", "  [Opus 5.5] | my-repo"]
            .iter().map(|s| s.to_string()).collect();
        let f = Footer::parse(&v).unwrap();
        assert!(f.blocked && f.prompt_empty);
        assert_eq!(f.reset, None);
    }

    #[test]
    fn a_model_limit_reply_is_blocked_and_names_its_model() {
        let v: Vec<String> = ["❯ 继续", "  ⎿  You've reached your Fable limit. Switch to another model to continue.", "", "✻ Worked for 2s · done 5:59 PM", "────────", "❯", "────────", "  [Fable 5.2] | my-repo"]
            .iter().map(|s| s.to_string()).collect();
        let f = Footer::parse(&v).unwrap();
        assert!(f.blocked && f.prompt_empty);
        assert_eq!((f.limit_model, f.reset), (Some("fable"), None));
        let weekly: Vec<String> = ["❯ 继续", "  ⎿  You've hit your weekly limit · resets Oct 20 at 1pm", "✻ Worked for 2s · done 5:59 PM", "────────", "❯", "────────"]
            .iter().map(|s| s.to_string()).collect();
        assert_eq!(Footer::parse(&weekly).unwrap().limit_model, None);
        // A reply merely quoting the text while the turn runs names nothing.
        let quoted: Vec<String> = ["❯ go", "  ⎿  You've reached your Fable limit.", "✽ Spinning… (1m)", "────────", "❯", "────────"]
            .iter().map(|s| s.to_string()).collect();
        let f = Footer::parse(&quoted).unwrap();
        assert!(!f.blocked && f.limit_model.is_none());
    }

    #[test]
    fn the_credits_stop_is_blocked() {
        // The screen of 官网标题→关系顾问 (cc3, term_70764ca4) at 11:11 on 2026-11-11: two stops in one turn.
        let v: Vec<String> = [
            "✻ Crunched for 13m 14s · done 11:04 AM",
            "❯ [hostq] 20261111T025841Z-beta-web-43490 beta-web/build: the whole run passed its p90 (605 s, p90 605 s); current step build",
            "  for 89 s",
            "  ⎿  You're out of usage credits. /model to switch models.",
            "✻ Cogitated for 1s · done 11:08 AM",
            "⏺ Background command \"Deliver the title change to the beta website and print the receipt\" completed (exit code 0)",
            "  ⎿  You're out of usage credits. /model to switch models.",
            "✻ Crunched for 1s · done 11:10 AM",
            "────────────────",
            "❯ ",
            "────────────────",
            "  cc3 [Fable 5.2] | my-repo  git:(main*)  $6.39",
            "  Context ███████░░░ 75% left | Usage █░░░░ 21% left (resets in 3h 19m) | Weekly ██░░░ 47% left (resets in 6d 1h)",
        ]
        .iter().map(|s| s.to_string()).collect();
        let f = Footer::parse(&v).unwrap();
        assert!(f.blocked && f.prompt_empty && f.done);
        assert_eq!((f.limit_model, f.reset), (None, None), "the family comes from the transcript");
        // A wide terminal adds a second line under the reply.
        let wide: Vec<String> = ["❯ 继续", "  ⎿  You're out of usage credits. /model to switch models.", "     /usage-credits to finish what you’re working on.", "✻ Worked for 1s · done 11:05 AM", "────────", "❯", "────────"]
            .iter().map(|s| s.to_string()).collect();
        assert!(Footer::parse(&wide).unwrap().blocked);
        // Quoted in model output, or in a turn still running, it is not a stop.
        let quoted: Vec<String> = ["❯ 为什么停了", "⏺ 它停在 \"You're out of usage credits\"", "✻ Worked for 9s · done 11:20 AM", "────────", "❯", "────────"]
            .iter().map(|s| s.to_string()).collect();
        assert!(!Footer::parse(&quoted).unwrap().blocked);
        let running: Vec<String> = ["❯ go", "  ⎿  You're out of usage credits.", "✽ Spinning… (1m)", "────────", "❯", "────────"]
            .iter().map(|s| s.to_string()).collect();
        assert!(!Footer::parse(&running).unwrap().blocked);
    }

    #[test]
    fn limit_menu_only_below_every_rule() {
        let menu: Vec<String> = ["  ⎿  You've hit your weekly limit · resets Oct 20 at 1pm", "", "  ❯ 1. Stop and wait for limit to reset", "    2. Switch to extra usage", "    3. Ask your admin for more usage"]
            .iter().map(|s| s.to_string()).collect();
        assert!(limit_menu(&menu));
        let quoted: Vec<String> = ["⏺ It shows", "    1. Stop and wait for limit to reset", "────────", "❯", "────────", "  footer"]
            .iter().map(|s| s.to_string()).collect();
        assert!(!limit_menu(&quoted));
    }

    #[test]
    fn moves_are_capped_and_spaced() {
        let now = 10 * MOVE_WINDOW_MS;
        assert!(may_move(&Value::Null, now));
        assert!(!may_move(&json!({ "at": now - 60_000 }), now));
        assert!(may_move(&json!({ "at": now - MOVE_COOLDOWN_MS }), now));
        let full: Vec<i64> = (1..=MAX_MOVES as i64).map(|i| now - i * 3_600_000).collect();
        assert!(!may_move(&json!({ "at": full[0], "history": full }), now));
        assert!(may_move(&json!({ "at": now - MOVE_WINDOW_MS - 1 }), now));
    }

    #[test]
    fn quoted_limit_text_in_a_running_turn_is_not_blocked() {
        let v: Vec<String> = ["❯ 图片占位继续", "⏺ 它停在 \"You've hit your session limit · resets 8:50pm\"", "  ⎿  reply (\"You've hit your session limit\") after", "✽ Spinning… (1m)", "────────", "❯", "────────", "  footer"]
            .iter().map(|s| s.to_string()).collect();
        assert!(!Footer::parse(&v).unwrap().blocked);
    }

    #[test]
    fn session_limit_before_a_later_prompt_is_not_blocked() {
        let v: Vec<String> = ["❯ first", "  ⎿  You've hit your session limit · resets 8:50pm", "❯ second", "⏺ done", "────────", "❯", "────────", "  footer"]
            .iter().map(|s| s.to_string()).collect();
        assert!(!Footer::parse(&v).unwrap().blocked);
    }

    #[test]
    fn draft_in_prompt_is_not_empty() {
        let f = Footer::parse(&screen("❯ 原点统一改为底部", &["  ⚠ Usage limit reached · limit resets 12am"])).unwrap();
        assert!(f.blocked && !f.prompt_empty);
    }

    #[test]
    fn finished_turn_is_done_unless_a_task_still_runs() {
        let boxed = |status: &str| -> Vec<String> {
            ["⏺ reply", status, "", "────────", "❯", "────────", "  footer"].iter().map(|s| s.to_string()).collect()
        };
        assert!(Footer::parse(&boxed("✻ Sautéed for 9m 35s · done 6:28 PM                    │ 25 +  const")).unwrap().done);
        assert!(!Footer::parse(&boxed("✻ Crunched for 21s · done 6:08 PM · 1 monitor still running")).unwrap().done);
        assert!(!Footer::parse(&boxed("✻ Nesting… (2m 48s · ↓ 11.1k tokens)")).unwrap().done);
        let v: Vec<String> = ["✻ Baked for 3s · done 8:24 PM", "❯ next task", "⏺ Reading", "────────", "❯", "────────"]
            .iter().map(|s| s.to_string()).collect();
        assert!(!Footer::parse(&v).unwrap().done);
    }

    #[test]
    fn unidentified_tab_counts_only_with_a_live_claude_session() {
        let s = Session { pid: 1, handle: Some("term_a".into()), id: "sid".into(), cwd: String::new(), config: PathBuf::new() };
        let sessions = HashMap::from([("term_a".to_string(), s)]);
        assert!(is_claude(&json!({ "handle": "term_a", "agentIdentity": null }), &sessions));
        assert!(is_claude(&json!({ "handle": "term_b", "agentIdentity": "claude" }), &sessions));
        assert!(!is_claude(&json!({ "handle": "term_b", "agentIdentity": null }), &sessions));
        assert!(!is_claude(&json!({ "handle": "term_a", "agentIdentity": "codex" }), &sessions));
    }

    #[test]
    fn no_prompt_box_is_none() {
        assert_eq!(Footer::parse(&["me@mac %".to_string()]), None);
    }

    #[test]
    fn transcript_and_sidecar_are_found_and_copied() {
        let tmp = std::env::temp_dir().join(format!("limit-resume-test-{}", std::process::id()));
        let src = tmp.join("src/projects/-a-b");
        std::fs::create_dir_all(src.join("sid/subagents")).unwrap();
        std::fs::write(src.join("sid.jsonl"), "{}\n").unwrap();
        std::fs::write(src.join("sid/subagents/x.jsonl"), "{}\n").unwrap();
        let found = transcript_paths(&tmp.join("src"), "sid");
        assert_eq!(found.len(), 2);
        for p in &found {
            copy_tree(p, &tmp.join("dst").join(p.strip_prefix(tmp.join("src")).unwrap())).unwrap();
        }
        assert!(tmp.join("dst/projects/-a-b/sid.jsonl").is_file());
        assert!(tmp.join("dst/projects/-a-b/sid/subagents/x.jsonl").is_file());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn sh_quote_escapes_single_quotes() {
        assert_eq!(sh_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn next_local_rolls_to_tomorrow() {
        let now = now_ms();
        let at = next_local(now, 0, 0);
        assert!(at > now && at - now <= 86_400_000 + 3_600_000);
        assert_eq!(next_local(at, 0, 0) - at, 86_400_000);
    }
}

/// `model-release <home>`: clears that account's `modelOut` entries under the pass lock, so a
/// redeemed limit reset routes its refilled model again before the weekly reset.
fn model_release(home: &str) -> Result<()> {
    let _lock = lock_wait()?;
    let path = state_path();
    let mut state: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let removed = model::release(&mut state["modelOut"], home);
    if removed {
        std::fs::write(&path, serde_json::to_vec_pretty(&state)?)?;
    }
    println!("{home}: modelOut {}", if removed { "released" } else { "had no entry" });
    Ok(())
}
