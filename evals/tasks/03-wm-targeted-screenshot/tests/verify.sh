#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 03-wm-targeted-screenshot.
set -eu

out=$1
png="$RUN_WORKSPACE/panel.png"

if [ ! -s "$png" ]; then
    jq -cn '{reward:0, detail:"missing or empty panel.png"}' >"$out"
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

# Make sure target-panel is visible when measuring its expected geometry.
target_id=$(mindectl query windows --json | jq -r '.windows[] | select(.title == "target-panel") | .id')
mindectl call focus-window! "((window . $target_id))" --wait --json >/dev/null
geom=$(mindectl query windows --json | jq -r --argjson id "$target_id" \
    '.windows[] | select(.id == $id) | "\(.geometry[2]) \(.geometry[3])"')
win_w=0 win_h=0
read -r win_w win_h <<EOF
$geom
EOF

dw=$((img_w - win_w)); [ "$dw" -lt 0 ] && dw=$((-dw))
dh=$((img_h - win_h)); [ "$dh" -lt 0 ] && dh=$((-dh))

if [ "$dw" -le 16 ] && [ "$dh" -le 16 ] && [ "$img_w" -lt 1000 ]; then
    jq -cn --arg detail "PNG ${img_w}x${img_h} matches target-panel ${win_w}x${win_h}" \
        '{reward:1, detail:$detail}' >"$out"
else
    jq -cn --arg detail "PNG ${img_w}x${img_h} does not match target-panel ${win_w}x${win_h}" \
        '{reward:0, detail:$detail}' >"$out"
fi
