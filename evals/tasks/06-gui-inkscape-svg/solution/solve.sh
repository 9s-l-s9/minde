#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 06-gui-inkscape-svg.
set -eu

win=$(mindectl query windows --json | jq '.windows[0]')
win_id=$(printf '%s\n' "$win" | jq -r '.id')
mindectl call focus-window! "((window . $win_id))" --wait --json >/dev/null
sleep 0.5

geom=$(mindectl query windows --json | jq -r --argjson id "$win_id" '.windows[] | select(.id == $id) | "\(.geometry[0]) \(.geometry[1]) \(.geometry[2]) \(.geometry[3])"')
read -r wx wy ww wh <<EOF
$geom
EOF
x1=$((wx + ww / 2 - 80))
y1=$((wy + wh / 2 - 50))
x2=$((wx + ww / 2 + 80))
y2=$((wy + wh / 2 + 50))

# Focus canvas, select rectangle tool (r), drag rectangle, save (Ctrl+S).
mindectl eval "(begin (wm-warp-pointer $x1 $y1) (wm-click 'left))" >/dev/null
sleep 0.3
mindectl eval '(wm-send-key 0 "r")' >/dev/null
sleep 0.3
mindectl eval "(wm-drag $x1 $y1 $x2 $y2 15)" >/dev/null
sleep 0.5
mindectl eval '(wm-send-key 4 "s")' >/dev/null
sleep 1.5
