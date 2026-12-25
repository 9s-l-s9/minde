#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Fixed minimal reference harness adapter using Pi (`pi`) with the
# harness-agnostic `mindectl mcp` stdio server attached directly (`exposure: direct`).
# Keeps the portable skill and task prompts 100% frozen for controlled CLI vs MCP A/B runs.
set -eu

metrics_out=$1
pi_cmd=${MINDE_EVAL_PI:-pi}
pi_tools=${MINDE_EVAL_PI_TOOLS:-read,bash,edit,write}
pi_model=${EVAL_MODEL:-}
pi_thinking=${EVAL_THINKING:-}
prompt_file=$EVAL_PROMPT_FILE
raw_log="$RUN_DIR/agent.raw.log"
jsonl_log="$RUN_DIR/agent.jsonl"
stderr_log="$RUN_DIR/agent.stderr.log"

if [ -z "$pi_model" ]; then
    echo "pi-mcp adapter: --model is required" >&2
    exit 2
fi

if ! command -v "$pi_cmd" >/dev/null 2>&1; then
    echo "pi-mcp adapter: executable not found: $pi_cmd" >&2
    exit 127
fi

pi_is_guix_wrapper=0
pi_resolved=$(command -v "$pi_cmd")
if head -n 5 "$pi_resolved" 2>/dev/null | grep -q 'agent-launch'; then
    pi_is_guix_wrapper=1
fi

# Isolated Pi agent directory with credentials linked read-only from ~/.pi/agent
# and a single per-run MCP server entry pointing at the isolated mindectl shim.
pi_agent_dir="$RUN_DIR/pi-agent-dir"
mkdir -p "$pi_agent_dir"
chmod 700 "$pi_agent_dir"
for cred in auth.json models-store.json; do
    if [ -f "$HOME/.pi/agent/$cred" ]; then
        ln -sf "$HOME/.pi/agent/$cred" "$pi_agent_dir/$cred"
    fi
done

jq -n --arg cmd "$RUN_BIN/mindectl" \
    '{
        autoEnableCodemode: false,
        mcpServers: {
            minde: {
                command: $cmd,
                args: ["mcp"],
                exposure: "direct"
            }
        }
    }' >"$pi_agent_dir/mcp.json"

case ",$pi_tools," in
    *,mcp__minde__*,*) effective_tools=$pi_tools ;;
    *) effective_tools="${pi_tools},mcp__minde__*" ;;
esac

prompt_text=$(cat "$prompt_file")

set -- \
    --agent-dir "$pi_agent_dir" \
    --print \
    --mode json \
    --no-session \
    --no-extensions \
    --extension builtin:mcp \
    --no-skills \
    --skill "${EVAL_SKILL_DIR:-$REPO_ROOT/evals/skill}" \
    --no-context-files \
    --no-prompt-templates \
    --no-themes \
    --tools "$effective_tools" \
    --model "$pi_model"

if [ -n "$pi_thinking" ]; then
    set -- "$@" --thinking "$pi_thinking"
fi

set -- "$@" -- "$prompt_text"

if [ "$pi_is_guix_wrapper" -eq 1 ]; then
    set -- -- "$@"
fi

exit_code=0
timed_out=false
(
    cd "$RUN_WORKSPACE"
    export PATH="$RUN_BIN:$PATH"
    export XDG_RUNTIME_DIR="$NESTED_RT"
    export XDG_STATE_HOME="$RUN_STATE"
    export WAYLAND_DISPLAY="$NESTED_WAYLAND_DISPLAY"
    export MINDE_SCREENSHOT_DIR="$MINDE_SCREENSHOT_DIR"
    export PI_GUIX_NO_UPDATE=1
    timeout -k 5 "$EVAL_TIMEOUT_SEC" "$pi_cmd" "$@" >"$raw_log" 2>"$stderr_log"
) || exit_code=$?

if [ "$exit_code" -eq 124 ] || [ "$exit_code" -eq 137 ]; then
    timed_out=true
fi

grep -E '^\{' "$raw_log" >"$jsonl_log" 2>/dev/null || : >"$jsonl_log"

jq -cs \
    --arg model "$pi_model" \
    --arg tools "$effective_tools" \
    --arg thinking "$pi_thinking" \
    --argjson exit_code "$exit_code" \
    --argjson timed_out "$timed_out" \
    '
    def turn_msgs:
      [ .[] | select(.type == "turn_end" and (.message.role? == "assistant")) | .message ];
    def fallback_msgs:
      [ .[] | select(.type == "message_end" and (.message.role? == "assistant")) | .message ];
    def assistant_msgs:
      if (turn_msgs | length) > 0 then turn_msgs else fallback_msgs end;
    def tool_starts:
      [ .[] | select(.type == "tool_execution_start") ];
    def bash_cmds:
      [ tool_starts[]
        | select(.toolName == "bash")
        | (.args.command? // "") ];
    def script_fallback_count:
      [ bash_cmds[]
        | select(test("\\b(python3?|perl|node|ruby)\\b|cat\\s*<<.*\\.sh|\\bxdotool\\b|\\bwtype\\b|\\bwlrctl\\b")) ]
      | length;
    (assistant_msgs) as $msgs
    | ($msgs | map(.usage? // {}) | map(select(length > 0))) as $usages
    | {
        agent: "pi-mcp",
        model: $model,
        tools: $tools,
        thinking: (if ($thinking | length) > 0 then $thinking else null end),
        exit_code: $exit_code,
        timed_out: $timed_out,
        turns: ([ .[] | select(.type == "turn_end") ] | length),
        tool_calls: (tool_starts | length),
        mcp_calls: ([ tool_starts[] | select((.toolName // "") | startswith("mcp__minde__")) ] | length),
        read_calls: ([ tool_starts[] | select(.toolName == "read") ] | length),
        script_fallbacks: script_fallback_count,
        input_tokens: (if ($usages | length) > 0 then ($usages | map(.input? // .inputTokens? // 0) | add) else null end),
        output_tokens: (if ($usages | length) > 0 then ($usages | map(.output? // .outputTokens? // 0) | add) else null end),
        cache_read_tokens: (if ($usages | length) > 0 then ($usages | map(.cacheRead? // .cacheReadTokens? // 0) | add) else null end),
        cost_usd: (if ($usages | length) > 0 then ($usages | map(.cost.total? // .cost? // 0) | add) else null end)
      }
    ' "$jsonl_log" >"$metrics_out"
