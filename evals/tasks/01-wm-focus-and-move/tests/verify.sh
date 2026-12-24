#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 01-wm-focus-and-move.
set -eu

out=$1
snap=$(mindectl query desktop --json)

ok=$(printf '%s\n' "$snap" | jq -r '
  def trim: gsub("^\\s+|\\s+$"; "");
  (.windows // []) as $wins
  | ($wins | map(select(.title == "budget.txt")) | first) as $budget
  | ($wins | map(select(.title == "notes.txt")) | first) as $notes
  | ($wins | map(select(.title == "manual.txt")) | first) as $manual
  | if ($wins | length) != 3 then "expected 3 windows"
    elif $budget == null or $notes == null or $manual == null then "missing expected window"
    elif (($budget.group // "") | trim) != "II" then "budget.txt not in group II"
    elif (($notes.group // "") | trim) != "I" then "notes.txt moved out of group I"
    elif (.["focused-window"] != $budget.id) then "budget.txt is not focused"
    else "ok" end
')

if [ "$ok" = ok ]; then
    jq -cn '{reward:1, detail:"budget.txt focused in group II; notes.txt stayed in I"}' >"$out"
else
    jq -cn --arg detail "$ok" '{reward:0, detail:$detail}' >"$out"
fi
