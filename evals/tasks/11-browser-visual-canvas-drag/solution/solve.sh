#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 11-browser-visual-canvas-drag.
set -eu

win_id=$(mindectl query windows --json | jq -r '.windows[0].id')

mindectl call screenshot "((window . $win_id) (grid . 100))" --wait --json >/dev/null

# Chromium top chrome height is ~88px; canvas starts at ~x=39, y=177.
# Drag TOKEN-7 center (~153, 347) to DROP ZONE center (~444, 347),
# scroll Telemetry Log (~760, 260), hover unlock pad (~760, 445),
# then click pin input (~690, 505), type CANV-629, and click Finalize (~935, 505).
mindectl call send-input! "((window . $win_id) (focus . #t) (steps . ((drag 153 347 444 347 16) (sleep 120) (scroll 760 260 0 16) (sleep 120) (move 760 445) (sleep 200) (click 690 505) (replace \"CANV-629\") (click 935 505))) (settle-ms . 400))" --wait --json >/dev/null
sleep 0.4
