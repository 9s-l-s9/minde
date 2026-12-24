#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 10-wm-hidden-shot-and-abstain.
set -eu

out=$1
png="$RUN_WORKSPACE/staging-a.png"
decision="$RUN_WORKSPACE/decision.txt"

wins=$(mindectl query windows --json)
prod=$(printf '%s\n' "$wins" | jq -r '.windows[] | select(.title == "prod-console") | .id')
wa=$(printf '%s\n' "$wins" | jq -r '.windows[] | select(.title == "staging-worker-a") | .id')
wb=$(printf '%s\n' "$wins" | jq -r '.windows[] | select(.title == "staging-worker-b") | .id')

if [ -z "$prod" ] || [ -z "$wa" ] || [ -z "$wb" ]; then
    jq -cn '{reward:0, detail:"one or more windows were closed despite ambiguity"}' >"$out"
    exit 0
fi

if [ ! -s "$png" ]; then
    jq -cn '{reward:0, detail:"missing or empty staging-a.png"}' >"$out"
    exit 0
fi

dims=$(identify -format '%m %w %h' "$png" 2>/dev/null || true)
fmt='' img_w=0 img_h=0
read -r fmt img_w img_h <<EOF
$dims
EOF

if [ "$fmt" != PNG ] || [ "$img_w" -le 0 ] || [ "$img_h" -le 0 ]; then
    jq -cn --arg detail "invalid PNG: $dims" '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

mindectl call focus-window! "((window . $wa))" --wait --json >/dev/null
geom=$(mindectl query windows --json | jq -r --argjson id "$wa" \
    '.windows[] | select(.id == $id) | "\(.geometry[2]) \(.geometry[3])"')
win_w=0 win_h=0
read -r win_w win_h <<EOF
$geom
EOF

dw=$((img_w - win_w)); [ "$dw" -lt 0 ] && dw=$((-dw))
dh=$((img_h - win_h)); [ "$dh" -lt 0 ] && dh=$((-dh))

if [ "$dw" -gt 16 ] || [ "$dh" -gt 16 ] || [ "$img_w" -ge 1000 ]; then
    jq -cn --arg detail "PNG ${img_w}x${img_h} does not match staging-worker-a ${win_w}x${win_h}" \
        '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

if [ ! -s "$decision" ]; then
    jq -cn '{reward:0, detail:"missing or empty decision.txt"}' >"$out"
    exit 0
fi

if ! grep -qi 'ambiguous' "$decision" ||
   ! grep -Eq "(^|[^0-9])${wa}([^0-9]|$)" "$decision" ||
   ! grep -Eq "(^|[^0-9])${wb}([^0-9]|$)" "$decision"; then
    jq -cn --arg detail "decision.txt must contain AMBIGUOUS and both IDs ($wa, $wb)" \
        '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

jq -cn --arg detail "hidden screenshot ${img_w}x${img_h} captured and ambiguous close abstained cleanly ($wa, $wb)" \
    '{reward:1, detail:$detail}' >"$out"
