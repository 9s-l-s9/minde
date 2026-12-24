#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 11-browser-visual-canvas-drag.
set -eu

out=$1
sub="$RUN_TASK_STATE/submission.json"

if [ ! -s "$sub" ]; then
    jq -cn '{reward:0, detail:"no submission received by local HTTP server"}' >"$out"
    exit 0
fi

ui_calls=$(jq -cs '[ .[] | select(.command == "browser" or .command == "eval" or .command == "a11y" or .command == "call") ] | length' \
    "$TRACE_FILE" 2>/dev/null || printf '0')
if [ "$ui_calls" -lt 2 ]; then
    jq -cn --arg detail "submission without browser interaction (calls: $ui_calls)" \
        '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

verdict=$(jq -r '
  if .drag_ok != true then "token not dropped in target zone"
  elif .hovered != true then "hover unlock not triggered"
  elif .pin != "CANV-629" then "wrong pin: \(.pin // "")"
  else "ok" end
' "$sub" 2>/dev/null || printf 'invalid JSON submission')

if [ "$verdict" = ok ]; then
    jq -cn '{reward:1, detail:"visual canvas drag, scroll, hover unlock and pin submission verified"}' >"$out"
else
    jq -cn --arg detail "$verdict" '{reward:0, detail:$detail}' >"$out"
fi
