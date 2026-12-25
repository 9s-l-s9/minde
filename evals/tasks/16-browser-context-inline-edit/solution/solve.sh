#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 16-browser-context-inline-edit.
set -eu

win_id=$(mindectl query windows --json | jq -r '.windows[0].id')

mindectl call screenshot "((window . $win_id) (grid . 100))" --wait --json >/dev/null

# Right-click INC-408 row, click "Escalate to P0", double-click Release Tag cell,
# replace with REL-2026-Q4 + Return, click Commit Triage, then Confirm Commit.
mindectl call send-input! \
    "((window . $win_id) (focus . #t) (steps . ((right-click 180 342) (sleep 200) (click 240 398) (sleep 200) (double-click 680 342) (sleep 200) (replace \"REL-2026-Q4\") (key \"Return\") (sleep 200) (click 100 452) (sleep 250) (click 760 515))) (settle-ms . 400) (screenshot . #t) (grid . 100))" \
    --wait --json >&2
sleep 0.5
