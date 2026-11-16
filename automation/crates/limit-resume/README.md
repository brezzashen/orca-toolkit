# limit-resume

Keeps Claude Code sessions in Orca running when an account runs out of quota: the session moves to
another account in a new Orca tab and continues the same conversation, with its transcript and
prompt cache intact.

It drives the native `claude` CLI in a real terminal (`claude --resume <id>` under the target
account's `CLAUDE_CONFIG_DIR`); it does not proxy or reverse-engineer any API.

## What it does

1. **Planned handoff.** When an account runs low, the session is asked to stop at its next safe
   point and end its turn on `HANDOFF-PENDING`. The Stop hook starts `limit-resume ready`, which
   copies the transcript into the roomiest account, opens a new tab running `claude --resume`, checks
   the new process took the prompt, and only then closes the old tab.
2. **Fallback pass.** A launchd job runs one pass every two minutes: it reads every `claude`
   terminal's screen, finds sessions blocked on a usage limit, and moves them the same way.
3. **Model kept.** A move keeps the session's model (the prompt cache is shared across accounts but
   not across models); it falls back to another model only when no account can serve it.
4. **Housekeeping.** Each pass also closes orphaned worktrees (unsaved work goes to
   `refs/rescue/` first) and reclaims temp directories of ended sessions.

The full behaviour and every subcommand are documented at the top of [`src/main.rs`](src/main.rs).

## Requirements

- macOS with [Orca](https://github.com/stablyai/orca) and its CLI at
  `/Applications/Orca.app/Contents/Resources/bin/orca`.
- One Claude Code config directory per account: `~/.claude` and `~/.claude-profiles/<name>`.
- Optional: a quota source for ranking accounts (`LIMIT_RESUME_USAGE_URL`, default
  `http://127.0.0.1:8047/api/usage`); without it, pin the target with
  `LIMIT_RESUME_TARGET=<alias|profile>`.

## Install

```bash
cd automation && cargo build --release -p limit-resume
cp target/release/limit-resume ~/.local/bin/
```

Register the hook in each profile's `settings.json`:

```json
{ "hooks": { "StopFailure": [ { "hooks": [ { "type": "command", "command": "\"$HOME/.local/bin/limit-resume\" hook", "timeout": 5 } ] } ] } }
```

Run `limit-resume` from a launchd agent every 120 s for the fallback pass, and try
`DRY_RUN=1 limit-resume` first: it reports decisions without sending anything.

## Tests

```bash
cd automation && cargo test -p limit-resume
```
