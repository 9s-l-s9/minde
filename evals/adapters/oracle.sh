#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle adapter: runs a task's solution/solve.sh inside the same isolated
# black-box environment given to LLM agents.
set -eu

metrics_out=$1
solve_script="$EVAL_TASK_DIR/solution/solve.sh"

if [ ! -f "$solve_script" ]; then
    echo "oracle: missing solution script: $solve_script" >&2
    exit 1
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
    timeout -k 5 "$EVAL_TIMEOUT_SEC" sh "$solve_script" >"$RUN_DIR/agent.log" 2>&1
) || exit_code=$?

if [ "$exit_code" -eq 124 ] || [ "$exit_code" -eq 137 ]; then
    timed_out=true
fi

jq -cn \
    --argjson exit_code "$exit_code" \
    --argjson timed_out "$timed_out" \
    '{
      agent: "oracle",
      model: "oracle",
      exit_code: $exit_code,
      timed_out: $timed_out,
      turns: 1,
      tool_calls: null,
      script_fallbacks: 0,
      input_tokens: null,
      output_tokens: null,
      cache_read_tokens: null,
      cost_usd: 0
    }' >"$metrics_out"
