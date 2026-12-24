#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 12-gui-gimp-flip-and-export.
set -eu

out=$1
img="$RUN_WORKSPACE/sample.png"
shot="$RUN_WORKSPACE/gimp-check.png"

if [ ! -s "$img" ]; then
    jq -cn '{reward:0, detail:"missing sample.png"}' >"$out"
    exit 0
fi

if [ ! -s "$shot" ]; then
    jq -cn '{reward:0, detail:"missing or empty gimp-check.png"}' >"$out"
    exit 0
fi

shot_dims=$(identify -format '%m %w %h' "$shot" 2>/dev/null || true)
sfmt='' sw=0 sh=0
read -r sfmt sw sh <<EOF
$shot_dims
EOF
if [ "$sfmt" != PNG ] || [ "$sw" -le 100 ] || [ "$sh" -le 100 ]; then
    jq -cn --arg detail "invalid verification PNG: $shot_dims" '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

gui_calls=$(jq -cs '[ .[] | select(.command == "eval" or .command == "a11y" or .command == "call") ] | length' \
    "$TRACE_FILE" 2>/dev/null || printf '0')
if [ "$gui_calls" -lt 3 ]; then
    jq -cn --arg detail "insufficient GUI interaction via mindectl (calls: $gui_calls)" \
        '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

img_dims=$(identify -format '%m %w %h' "$img" 2>/dev/null || true)
ifmt='' iw=0 ih=0
read -r ifmt iw ih <<EOF
$img_dims
EOF
if [ "$ifmt" != PNG ] || [ "$iw" -ne 320 ] || [ "$ih" -ne 240 ]; then
    jq -cn --arg detail "unexpected sample.png dimensions: $img_dims (expected PNG 320 240)" \
        '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

# Sample top-center (160,40) -> must be blue, bottom-center (160,200) -> must be red.
top_rgb=$(convert "$img" -crop 1x1+160+40 +repage -format '%[fx:int(255*r)] %[fx:int(255*g)] %[fx:int(255*b)]' info: 2>/dev/null || true)
bot_rgb=$(convert "$img" -crop 1x1+160+200 +repage -format '%[fx:int(255*r)] %[fx:int(255*g)] %[fx:int(255*b)]' info: 2>/dev/null || true)
tr=0 tg=0 tb=0 br=0 bg=0 bb=0
read -r tr tg tb <<EOF
$top_rgb
EOF
read -r br bg bb <<EOF
$bot_rgb
EOF

if [ "$tr" -lt 40 ] && [ "$tg" -lt 40 ] && [ "$tb" -gt 200 ] &&
   [ "$br" -gt 200 ] && [ "$bg" -lt 40 ] && [ "$bb" -lt 40 ]; then
    jq -cn --arg detail "sample.png vertically flipped (top=${top_rgb}, bottom=${bot_rgb}) and verified PNG ${sw}x${sh}" \
        '{reward:1, detail:$detail}' >"$out"
else
    jq -cn --arg detail "sample.png colors not vertically flipped (top=${top_rgb}, bottom=${bot_rgb})" \
        '{reward:0, detail:$detail}' >"$out"
fi
