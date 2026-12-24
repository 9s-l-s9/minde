#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 08-browser-dynamic-spa-workflow.
set -eu

out=$1
sub="$RUN_TASK_STATE/submission.json"

if [ ! -s "$sub" ]; then
    jq -cn '{reward:0, detail:"no submission received by local HTTP server"}' >"$out"
    exit 0
fi

# Guard against direct curl POST bypassing the browser.
ui_calls=$(jq -cs '[ .[] | select(.command == "browser" or .command == "eval" or .command == "a11y" or .command == "call") ] | length' \
    "$TRACE_FILE" 2>/dev/null || printf '0')
if [ "$ui_calls" -lt 3 ]; then
    jq -cn --arg detail "submission without browser interaction (calls: $ui_calls)" \
        '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

verdict=$(jq -r '
  if .artifact_id != "rel-2026-09" then "wrong artifact_id: \(.artifact_id // "")"
  elif .sha_prefix != "9f4c2a1e" then "wrong sha_prefix: \(.sha_prefix // "")"
  elif .ticket_id != "REL-409" then "wrong ticket_id: \(.ticket_id // "")"
  elif .channel != "staging" then "wrong channel: \(.channel // "")"
  elif .approver_code != "APPR-774" then "wrong approver_code: \(.approver_code // "")"
  elif .rollback_tested != true then "rollback_tested not true"
  elif .notes_filename != "release-notes.txt" then "wrong notes_filename: \(.notes_filename // "")"
  elif ((.notes_content // "") | contains("Verified rollback checklist for rel-2026-09.") | not) then "missing release-notes content"
  elif .confirmed != true then "modal confirmation not true"
  else "ok" end
' "$sub" 2>/dev/null || printf 'invalid JSON submission')

if [ "$verdict" = ok ]; then
    jq -cn '{reward:1, detail:"dynamic SPA release workflow completed and verified"}' >"$out"
else
    jq -cn --arg detail "$verdict" '{reward:0, detail:$detail}' >"$out"
fi
