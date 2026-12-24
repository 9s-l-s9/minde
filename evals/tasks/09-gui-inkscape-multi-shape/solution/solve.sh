#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 09-gui-inkscape-multi-shape.
set -eu

geom=$(mindectl query windows --json | jq -r '
  .windows[] | select((.title // "") | contains("canvas.svg"))
  | "\(.id) \(.geometry[0]) \(.geometry[1]) \(.geometry[2]) \(.geometry[3])"
' | head -n 1)

win_id=0 wx=0 wy=0 ww=0 wh=0
read -r win_id wx wy ww wh <<EOF
$geom
EOF

mindectl call focus-window! "((window . $win_id))" --wait --json >/dev/null
sleep 0.3

# Activate Rectangle tool ('r'), draw two well-separated rectangles, save via Ctrl+S.
mindectl eval '(wm-send-key 0 "r")' >/dev/null
sleep 0.3

x1=$((wx + ww * 30 / 100))
y1=$((wy + wh * 35 / 100))
x2=$((wx + ww * 44 / 100))
y2=$((wy + wh * 50 / 100))
mindectl eval "(wm-drag $x1 $y1 $x2 $y2 12)" >/dev/null
sleep 0.5

x3=$((wx + ww * 58 / 100))
y3=$((wy + wh * 52 / 100))
x4=$((wx + ww * 74 / 100))
y4=$((wy + wh * 68 / 100))
mindectl eval "(wm-drag $x3 $y3 $x4 $y4 12)" >/dev/null
sleep 0.5

mindectl eval '(wm-send-key 4 "s")' >/dev/null
sleep 1.2

shot_dir=$(mindectl eval '(wm-screenshot-directory)' --json | jq -r '.')
shot_path="$shot_dir/oracle-canvas-check.png"
mindectl call screenshot "((path . \"$shot_path\") (window . $win_id))" --wait --json >/dev/null
cp "$shot_path" "$PWD/canvas-check.png"
