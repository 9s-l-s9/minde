#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 16-browser-context-inline-edit.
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
  if .context_menu_used != true then "context menu not used"
  elif .escalated_id != "INC-408" then "wrong escalated row: \(.escalated_id // "")"
  elif .dblclick_used != true then "inline double-click edit not used"
  elif .inline_row_id != "INC-408" then "wrong edited row: \(.inline_row_id // "")"
  elif .inline_tag != "REL-2026-Q4" then "wrong release tag: \(.inline_tag // "")"
  elif .confirmed != true then "confirmation bar not confirmed"
  else "ok" end
' "$sub" 2>/dev/null || printf 'invalid JSON submission')

if [ "$verdict" = ok ]; then
    jq -cn '{reward:1, detail:"right-click escalate, double-click inline tag edit and confirm commit verified"}' >"$out"
else
    jq -cn --arg detail "$verdict" '{reward:0, detail:$detail}' >"$out"
fi
