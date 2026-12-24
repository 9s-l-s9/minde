#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 03-wm-targeted-screenshot.
set -eu

target_id=$(mindectl query windows --json | jq -r '.windows[] | select(.title == "target-panel") | .id')
mindectl call focus-window! "((window . $target_id))" --wait --json >/dev/null
sleep 0.3
shot="$MINDE_SCREENSHOT_DIR/panel-capture.png"
mindectl call screenshot "((path . \"$shot\") (window . $target_id))" --wait --json >/dev/null
cp "$shot" "$PWD/panel.png"
