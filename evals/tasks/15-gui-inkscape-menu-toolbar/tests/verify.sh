#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 15-gui-inkscape-menu-toolbar.
set -eu

out=$1
svg="$RUN_WORKSPACE/badge.svg"

if [ ! -s "$svg" ]; then
    jq -cn '{reward:0, detail:"missing badge.svg"}' >"$out"
    exit 0
fi

gui_calls=$(jq -cs '[ .[] | select(.command == "eval" or .command == "a11y" or .command == "call") ] | length' \
    "$TRACE_FILE" 2>/dev/null || printf '0')
if [ "$gui_calls" -lt 1 ]; then
    jq -cn --arg detail "insufficient GUI interaction via mindectl (calls: $gui_calls)" \
        '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

if ! grep -q 'inkscape:version=' "$svg" && ! grep -q 'sodipodi:namedview' "$svg"; then
    jq -cn '{reward:0, detail:"badge.svg lacks Inkscape save metadata"}' >"$out"
    exit 0
fi

if ! grep -q 'id="target-box"' "$svg"; then
    jq -cn '{reward:0, detail:"target-box element missing from badge.svg"}' >"$out"
    exit 0
fi

# Render badge.svg at 1:1 (400x300) and measure the red bounding box so the
# check is invariant to px vs mm units or SVG transform attributes.
render_png="$RUN_TASK_STATE/badge-render.png"
if ! env DISPLAY= WAYLAND_DISPLAY= HOME="$NESTED_RT/home" \
    inkscape --export-type=png --export-area-page \
    --export-width=400 --export-height=300 \
    --export-filename="$render_png" "$svg" >/dev/null 2>&1; then
    jq -cn '{reward:0, detail:"inkscape failed to render badge.svg"}' >"$out"
    exit 0
fi

box=$(convert "$render_png" -fuzz 15% -fill black +opaque '#dc2626' -trim -format '%w %h' info: 2>/dev/null || true)
rw=0 rh=0
read -r rw rh <<EOF
$box
EOF

if [ "$rw" -ge 204 ] && [ "$rw" -le 236 ] && [ "$rh" -ge 124 ] && [ "$rh" -le 156 ]; then
    jq -cn --arg detail "badge.svg target-box resized and saved (${rw}x${rh} px)" \
        '{reward:1, detail:$detail}' >"$out"
else
    jq -cn --arg detail "target-box rendered size ${rw}x${rh} px outside expected 220x140 (+/-16)" \
        '{reward:0, detail:$detail}' >"$out"
fi
