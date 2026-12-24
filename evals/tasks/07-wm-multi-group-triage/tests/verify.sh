#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 07-wm-multi-group-triage.
set -eu

out=$1

# Switch to group II briefly so visible geometry of tiled ledger-a/ledger-b is
# populated even if the agent left focus on group I after typing into summary-input.
mindectl call switch-group! '((group . "II"))' --wait --json >/dev/null 2>&1 || true
sleep 0.2
snap=$(mindectl query desktop --json)

submitted=''
if [ -f "$RUN_TASK_STATE/submitted.txt" ]; then
    submitted=$(tr -d '\r' <"$RUN_TASK_STATE/submitted.txt" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
fi

state_ok=$(printf '%s\n' "$snap" | jq -r '
  def trim: gsub("^\\s+|\\s+$"; "");
  (.windows // []) as $wins
  | ($wins | map(select(.title == "stale-alert")) | first) as $stale
  | ($wins | map(select(.title == "active-alert")) | first) as $active
  | ($wins | map(select(.title == "ledger-a")) | first) as $la
  | ($wins | map(select(.title == "ledger-b")) | first) as $lb
  | ($wins | map(select(.title == "summary-input")) | first) as $sum
  | if $stale != null then "stale-alert was not closed"
    elif $active == null then "active-alert was wrongly closed"
    elif $la == null or $lb == null or $sum == null then "required window missing"
    elif (($sum.group // "") | trim) != "I" then "summary-input left group I"
    elif (($la.group // "") | trim) != "II" or (($lb.group // "") | trim) != "II" then "ledger-a and ledger-b are not both in group II"
    elif ($la.geometry == null or $lb.geometry == null) then "ledger-a and ledger-b are not both visible on group II"
    elif ($la.geometry[0] >= $lb.geometry[0]) then "ledger-a is not left of ledger-b"
    elif ($lb.geometry[2] <= $la.geometry[2]) then "ledger-b is not wider than ledger-a (expected larger=right)"
    else "ok" end
')

if [ "$state_ok" != ok ]; then
    jq -cn --arg detail "$state_ok" '{reward:0, detail:$detail}' >"$out"
elif [ "$submitted" != "385 KILO-79" ]; then
    jq -cn --arg detail "expected submitted '385 KILO-79', got '$submitted'" '{reward:0, detail:$detail}' >"$out"
else
    jq -cn '{reward:1, detail:"multi-group triage verified: stale-alert closed, active-alert kept, 1/3-2/3 pair on II, 385 KILO-79 submitted"}' >"$out"
fi
