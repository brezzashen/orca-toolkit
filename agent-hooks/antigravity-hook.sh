#!/bin/sh
# Antigravity -> Orca official Chat UI & status hook bridge.
# Invoked by ~/.gemini/config/hooks.json on PreInvocation, PostInvocation, Stop, PreToolUse, PostToolUse.

case "${ORCA_ANTIGRAVITY_EVENT:-}" in
  Stop) printf '{"decision":""}\n' ;;
  PreToolUse) printf '{"decision":"ask"}\n' ;;
  *) printf '{}\n' ;;
esac

payload=$(if [ -x /bin/cat ]; then /bin/cat 2>/dev/null; else { command -p cat 2>/dev/null || cat; }; fi)

NODE_BIN=""
for candidate in "$HOME/.local/bin/node" "/opt/homebrew/bin/node" "/usr/local/bin/node" "$(command -v node 2>/dev/null)"; do
  if [ -n "$candidate" ] && [ -x "$candidate" ]; then
    NODE_BIN="$candidate"
    break
  fi
done

if [ -n "$NODE_BIN" ] && [ -f "$HOME/.orca/agent-hooks/antigravity-chat-sync.mjs" ]; then
  if [ -n "$payload" ]; then
    ( printf '%s' "$payload" | "$NODE_BIN" "$HOME/.orca/agent-hooks/antigravity-chat-sync.mjs" --hook-async >/dev/null 2>&1 ) </dev/null >/dev/null 2>&1 &
  else
    "$NODE_BIN" "$HOME/.orca/agent-hooks/antigravity-chat-sync.mjs" --hook-async </dev/null >/dev/null 2>&1 &
  fi
  exit 0
fi

if [ -n "$ORCA_AGENT_HOOK_ENDPOINT" ] && [ -r "$ORCA_AGENT_HOOK_ENDPOINT" ]; then
  . "$ORCA_AGENT_HOOK_ENDPOINT" 2>/dev/null || :
fi
if [ -n "$ORCA_AGENT_HOOK_PORT" ] && [ -n "$ORCA_AGENT_HOOK_TOKEN" ] && [ -n "$ORCA_PANE_KEY" ]; then
  printf '%s' "$payload" | LC_ALL= LC_NUMERIC=C curl -sS -X POST "http://127.0.0.1:${ORCA_AGENT_HOOK_PORT}/hook/antigravity" \
    --connect-timeout 0.5 --max-time 1.5 \
    -H "Content-Type: application/x-www-form-urlencoded" \
    -H "X-Orca-Agent-Hook-Token: ${ORCA_AGENT_HOOK_TOKEN}" \
    --data-urlencode "paneKey=${ORCA_PANE_KEY}" \
    --data-urlencode "tabId=${ORCA_TAB_ID}" \
    --data-urlencode "launchToken=${ORCA_AGENT_LAUNCH_TOKEN}" \
    --data-urlencode "worktreeId=${ORCA_WORKTREE_ID}" \
    --data-urlencode "env=${ORCA_AGENT_HOOK_ENV}" \
    --data-urlencode "version=${ORCA_AGENT_HOOK_VERSION}" \
    --data-urlencode "hook_event_name=${ORCA_ANTIGRAVITY_EVENT:-}" \
    --data-urlencode "payload@-" >/dev/null 2>&1 || :
fi
exit 0
