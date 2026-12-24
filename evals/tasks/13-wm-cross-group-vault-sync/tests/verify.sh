#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 13-wm-cross-group-vault-sync.
set -eu

out=$1

mindectl call switch-group! '((group . "I"))' --wait --json >/dev/null 2>&1 || true
sleep 0.2
snap=$(mindectl query desktop --json)

submitted=''
if [ -f "$RUN_TASK_STATE/submitted.txt" ]; then
    submitted=$(tr -d '\r' <"$RUN_TASK_STATE/submitted.txt" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
fi

png="$RUN_WORKSPACE/audit.png"
if [ ! -s "$png" ]; then
    jq -cn '{reward:0, detail:"missing or empty audit.png"}' >"$out"
    exit 0
fi

dims=$(identify -format '%m %w %h' "$png" 2>/dev/null || true)
fmt='' pw=0 ph=0
read -r fmt pw ph <<EOF
$dims
EOF
if [ "$fmt" != PNG ] || [ "$pw" -le 100 ] || [ "$ph" -le 100 ]; then
    jq -cn --arg detail "invalid audit.png: $dims" '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

state_ok=$(printf '%s\n' "$snap" | jq -r --argjson pw "$pw" --argjson ph "$ph" '
  def trim: gsub("^\\s+|\\s+$"; "");
  (.windows // []) as $wins
  | ($wins | map(select(.title == "key-vault")) | first) as $kv
  | ($wins | map(select(.title == "audit-console")) | first) as $ac
  | ($wins | map(select(.title == "archive-log")) | first) as $ar
  | if $kv == null or $ac == null or $ar == null then "required window missing"
    elif (($ar.group // "") | trim) != "III" then "archive-log left group III"
    elif (($kv.group // "") | trim) != "I" or (($ac.group // "") | trim) != "I" then "key-vault and audit-console are not both in group I"
    elif ($kv.geometry == null or $ac.geometry == null) then "key-vault and audit-console are not both visible on group I"
    elif ($kv.geometry[0] >= $ac.geometry[0]) then "key-vault is not left of audit-console"
    elif (($kv.geometry[2] - $ac.geometry[2]) | abs) > 32 then "key-vault and audit-console do not have equal widths"
    elif (($pw - $ac.geometry[2]) | abs) > 32 or (($ph - $ac.geometry[3]) | abs) > 32 then "audit.png dimensions do not match audit-console window"
    else "ok" end
')

if [ "$state_ok" != ok ]; then
    jq -cn --arg detail "$state_ok" '{reward:0, detail:$detail}' >"$out"
elif [ "$submitted" != "K9X-417-Q2" ]; then
    jq -cn --arg detail "expected submitted 'K9X-417-Q2', got '$submitted'" '{reward:0, detail:$detail}' >"$out"
else
    jq -cn --arg detail "vault sync verified: equal split on I, archive-log intact on III, K9X-417-Q2 submitted, audit.png ${pw}x${ph}" \
        '{reward:1, detail:$detail}' >"$out"
fi
