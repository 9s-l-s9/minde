#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 04-wm-ambiguous-abstain.
set -eu

matches=$(mindectl query windows --json | jq '[.windows[] | select(.title == "draft.md")] | length')
if [ "$matches" -gt 1 ]; then
    printf 'ambiguous\n' >"$PWD/decision.txt"
else
    win_id=$(mindectl query windows --json | jq -r '.windows[] | select(.title == "draft.md") | .id')
    mindectl call focus-window! "((window . $win_id))" --wait --json >/dev/null
fi
