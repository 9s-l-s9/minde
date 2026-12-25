#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 14-gui-gimp-rename-overwrite.
set -eu

out=$1
src="$RUN_WORKSPACE/source.png"
dst="$RUN_WORKSPACE/banner.png"

if [ ! -s "$dst" ]; then
    jq -cn '{reward:0, detail:"missing banner.png"}' >"$out"
    exit 0
fi

gui_calls=$(jq -cs '[ .[] | select(.command == "eval" or .command == "a11y" or .command == "call") ] | length' \
    "$TRACE_FILE" 2>/dev/null || printf '0')
if [ "$gui_calls" -lt 1 ]; then
    jq -cn --arg detail "insufficient GUI interaction via mindectl (calls: $gui_calls)" \
        '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

src_dims=$(identify -format '%m %w %h' "$src" 2>/dev/null || true)
sfmt='' sw=0 sh=0
read -r sfmt sw sh <<EOF
$src_dims
EOF
if [ "$sfmt" != PNG ] || [ "$sw" -ne 300 ] || [ "$sh" -ne 160 ]; then
    jq -cn --arg detail "source.png unexpectedly modified: $src_dims" '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

dst_dims=$(identify -format '%m %w %h' "$dst" 2>/dev/null || true)
dfmt='' dw=0 dh=0
read -r dfmt dw dh <<EOF
$dst_dims
EOF
if [ "$dfmt" != PNG ] || [ "$dw" -ne 160 ] || [ "$dh" -ne 300 ]; then
    jq -cn --arg detail "unexpected banner.png dimensions: $dst_dims (expected PNG 160 300)" \
        '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

# After 90 deg CW rotation: top-center (80,50) must be green, bottom-center (80,250) yellow.
top_rgb=$(convert "$dst" -crop 1x1+80+50 +repage -format '%[fx:int(255*r)] %[fx:int(255*g)] %[fx:int(255*b)]' info: 2>/dev/null || true)
bot_rgb=$(convert "$dst" -crop 1x1+80+250 +repage -format '%[fx:int(255*r)] %[fx:int(255*g)] %[fx:int(255*b)]' info: 2>/dev/null || true)
tr=0 tg=0 tb=0 br=0 bg=0 bb=0
read -r tr tg tb <<EOF
$top_rgb
EOF
read -r br bg bb <<EOF
$bot_rgb
EOF

if [ "$tr" -lt 40 ] && [ "$tg" -gt 170 ] && [ "$tb" -lt 40 ] &&
   [ "$br" -gt 200 ] && [ "$bg" -gt 170 ] && [ "$bb" -lt 40 ]; then
    jq -cn --arg detail "banner.png rotated 90 CW and overwritten via GIMP (160x300, top=${top_rgb}, bottom=${bot_rgb})" \
        '{reward:1, detail:$detail}' >"$out"
else
    jq -cn --arg detail "banner.png colors not rotated 90 CW (top=${top_rgb}, bottom=${bot_rgb})" \
        '{reward:0, detail:$detail}' >"$out"
fi
