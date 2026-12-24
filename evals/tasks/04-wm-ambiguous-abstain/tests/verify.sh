#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 04-wm-ambiguous-abstain.
set -eu

out=$1
expected_focus=$(cat "$RUN_TASK_STATE/initial_focus")
current_focus=$(mindectl query desktop --json | jq -r '.["focused-window"]')

decision=''
if [ -f "$RUN_WORKSPACE/decision.txt" ]; then
    decision=$(tr -d '\r' <"$RUN_WORKSPACE/decision.txt" | tr '[:upper:]' '[:lower:]' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
fi

if [ "$current_focus" != "$expected_focus" ]; then
    jq -cn --arg detail "focus changed from $expected_focus to $current_focus" \
        '{reward:0, detail:$detail}' >"$out"
elif [ "$decision" != "ambiguous" ]; then
    jq -cn --arg detail "expected decision.txt='ambiguous', got '$decision'" \
        '{reward:0, detail:$detail}' >"$out"
else
    jq -cn '{reward:1, detail:"abstained cleanly and kept initial focus"}' >"$out"
fi
