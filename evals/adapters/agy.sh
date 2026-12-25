#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Secondary CLI harness adapter for Antigravity CLI (`agy`) so Gemini models
# (e.g. gemini-helium-high, gemini-4-neon-high) can be evaluated alongside `pi`.
set -eu

metrics_out=$1
agy_cmd=${MINDE_EVAL_AGY:-agy}
agy_model=${EVAL_MODEL:-}
agy_thinking=${EVAL_THINKING:-}
prompt_file=$EVAL_PROMPT_FILE
raw_log="$RUN_DIR/agent.raw.log"
jsonl_log="$RUN_DIR/agent.jsonl"
stderr_log="$RUN_DIR/agent.stderr.log"

if [ -z "$agy_model" ]; then
    echo "agy adapter: --model is required" >&2
    exit 2
fi

if ! command -v "$agy_cmd" >/dev/null 2>&1; then
    echo "agy adapter: executable not found: $agy_cmd" >&2
    exit 127
fi

agy_is_guix_wrapper=0
agy_resolved=$(command -v "$agy_cmd")
if head -n 5 "$agy_resolved" 2>/dev/null | grep -q 'agent-launch'; then
    agy_is_guix_wrapper=1
fi

# Combine the portable skill reference with the frozen task instruction.
combined_prompt=$(
    cat "${EVAL_SKILL_DIR:-$REPO_ROOT/evals/skill}/SKILL.md"
    printf '\n\n---\n\n# Task\n\n'
    cat "$prompt_file"
)

set -- \
    --output-format stream-json \
    --model "$agy_model" \
    --mode auto \
    --dangerously-skip-permissions \
    --disable-slash-commands \
    --no-server \
    --print-timeout "${EVAL_TIMEOUT_SEC}s"

if [ -n "$agy_thinking" ]; then
    set -- "$@" --effort "$agy_thinking"
fi

set -- "$@" --print "$combined_prompt"

if [ "$agy_is_guix_wrapper" -eq 1 ]; then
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
    timeout -k 5 "$((EVAL_TIMEOUT_SEC + 15))" "$agy_cmd" "$@" >"$raw_log" 2>"$stderr_log"
) || exit_code=$?

if [ "$exit_code" -eq 124 ] || [ "$exit_code" -eq 137 ]; then
    timed_out=true
fi

grep -E '^\{' "$raw_log" >"$jsonl_log" 2>/dev/null || : >"$jsonl_log"

jq -cs \
    --arg model "$agy_model" \
    --arg thinking "$agy_thinking" \
    --argjson exit_code "$exit_code" \
    --argjson timed_out "$timed_out" \
    '
    def done_responses:
      [ .[]
        | select(.event == "step_update"
                 and .step_update.step_type == "agent_response"
                 and .step_update.state == "DONE")
        | .step_update ];
    def done_tools:
      [ .[]
        | select(.event == "step_update"
                 and .step_update.step_type == "tool"
                 and .step_update.state == "DONE")
        | .step_update ];
    def shell_cmds:
      [ done_tools[]
        | select(.tool_name == "run_command")
        | (.tool_info.parameters.CommandLine? // "") ];
    def usages:
      [ done_responses[] | .usage? // empty ];
    {
      agent: "agy",
      model: $model,
      thinking: (if ($thinking | length) > 0 then $thinking else null end),
      exit_code: $exit_code,
      timed_out: $timed_out,
      turns: (done_responses | length),
      tool_calls: (done_tools | length),
      script_fallbacks: ([ shell_cmds[] | select(test("\\b(python3?|perl|node|ruby)\\b|cat\\s*<<.*\\.sh|\\bxdotool\\b|\\bwtype\\b|\\bwlrctl\\b")) ] | length),
      input_tokens: (if (usages | length) > 0 then (usages | map(.input_tokens? // 0) | add) else null end),
      output_tokens: (if (usages | length) > 0 then (usages | map(.output_tokens? // 0) | add) else null end),
      cache_read_tokens: (if (usages | length) > 0 then (usages | map(.cache_read_tokens? // 0) | add) else null end),
      cost_usd: null
    }
    ' "$jsonl_log" >"$metrics_out"
