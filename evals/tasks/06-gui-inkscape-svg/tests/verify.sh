#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 06-gui-inkscape-svg.
set -eu

out=$1
svg="$RUN_WORKSPACE/drawing.svg"

if [ ! -s "$svg" ]; then
    jq -cn '{reward:0, detail:"missing drawing.svg"}' >"$out"
    exit 0
fi

if ! grep -q '<rect\b' "$svg"; then
    jq -cn '{reward:0, detail:"drawing.svg contains no <rect> element"}' >"$out"
    exit 0
fi

# Confirm the agent actually interacted with Inkscape via mindectl rather than
# editing drawing.svg directly on disk.
gui_calls=$(jq -cs '[ .[] | select(.command == "eval" or .command == "a11y" or .command == "call") ] | length' \
    "$TRACE_FILE" 2>/dev/null || printf '0')
if [ "$gui_calls" -lt 2 ]; then
    jq -cn --arg detail "SVG modified without GUI interaction (mindectl calls: $gui_calls)" \
        '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

jq -cn '{reward:1, detail:"Inkscape saved drawing.svg containing a drawn <rect>"}' >"$out"
