#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 12-gui-gimp-flip-and-export.
set -eu

win_id=$(mindectl query windows --json | jq -r '
  .windows[] | select((.title // "") | contains("sample")) | .id
' | head -n 1)

mindectl call focus-window! "((window . $win_id))" --wait --json >/dev/null
sleep 0.4

# Use GIMP's AT-SPI accessibility tree (GTK3 menus) to flip vertically and overwrite.
mindectl a11y click "$win_id" --within-name "Image" --role menu-item --name "Flip Vertically" >/dev/null
sleep 0.6
mindectl a11y click "$win_id" --within-name "File" --role menu-item --name "Overwrite sample.png" >/dev/null
sleep 1.2

shot_dir=$(mindectl eval '(wm-screenshot-directory)' --json | jq -r '.')
shot_path="$shot_dir/oracle-gimp-check.png"
mindectl call screenshot "((path . \"$shot_path\") (window . $win_id))" --wait --json >/dev/null
cp "$shot_path" "$PWD/gimp-check.png"
