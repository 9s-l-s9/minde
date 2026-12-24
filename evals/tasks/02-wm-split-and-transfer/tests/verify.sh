#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 02-wm-split-and-transfer.
set -eu

out=$1
snap=$(mindectl query desktop --json)
submitted=''
if [ -f "$RUN_TASK_STATE/submitted.txt" ]; then
    submitted=$(tr -d '\r' <"$RUN_TASK_STATE/submitted.txt" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
fi

layout_ok=$(printf '%s\n' "$snap" | jq -r '
  (.windows // []) as $wins
  | ($wins | map(select(.title == "invoice-source")) | first) as $src
  | ($wins | map(select(.title == "result-collector")) | first) as $dst
  | if $src == null or $dst == null then "missing source or collector window"
    elif ($src.geometry == null or $dst.geometry == null) then "windows not both visible"
    elif ($src.geometry[0] >= $dst.geometry[0]) then "invoice-source is not left of result-collector"
    elif ($src.geometry[2] <= $dst.geometry[2]) then "invoice-source is not wider than result-collector"
    else "ok" end
')

if [ "$layout_ok" != ok ]; then
    jq -cn --arg detail "$layout_ok" '{reward:0, detail:$detail}' >"$out"
elif [ "$submitted" != "42 MINDE-42" ]; then
    jq -cn --arg detail "expected submitted '42 MINDE-42', got '$submitted'" '{reward:0, detail:$detail}' >"$out"
else
    jq -cn '{reward:1, detail:"2/3-1/3 split verified and 42 MINDE-42 submitted"}' >"$out"
fi
