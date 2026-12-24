#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 01-wm-focus-and-move.
set -eu

budget_id=$(mindectl query windows --json | jq -r '.windows[] | select(.title == "budget.txt") | .id')
mindectl call move-window-to-group! "((window . $budget_id) (group . \"II\"))" --wait --json >/dev/null
mindectl call focus-window! "((window . $budget_id))" --wait --json >/dev/null
