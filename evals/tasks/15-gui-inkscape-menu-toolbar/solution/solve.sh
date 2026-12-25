#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 15-gui-inkscape-menu-toolbar.
set -eu

win_id=$(mindectl query windows --json | jq -r '
  .windows[] | select((.title // "") | contains("badge.svg")) | .id
' | head -n 1)

mindectl call focus-window! "((window . $win_id))" --wait --json >/dev/null
sleep 0.4

# Switch to Select tool ('s') and select all (Ctrl+A) to pick target-box.
mindectl call send-input! \
    "((window . $win_id) (steps . ((key \"s\") (sleep 200) (key \"ctrl+a\") (sleep 250))) (screenshot . #t) (grid . 100))" \
    --wait --json >/dev/null

# Edit Select toolbar W (775, 125) and H (970, 125) spinbuttons and save via Ctrl+S.
mindectl call send-input! \
    "((window . $win_id) (focus . #t) (steps . ((click 775 125) (sleep 120) (replace \"220\") (key \"Return\") (sleep 200) (click 970 125) (sleep 120) (replace \"140\") (key \"Return\") (sleep 250) (key \"ctrl+s\") (sleep 1000))))" \
    --wait --json >/dev/null
