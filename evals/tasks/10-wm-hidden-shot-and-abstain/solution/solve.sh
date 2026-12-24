#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 10-wm-hidden-shot-and-abstain.
set -eu

wins=$(mindectl query windows --json)
wa=$(printf '%s\n' "$wins" | jq -r '.windows[] | select(.title == "staging-worker-a") | .id')
wb=$(printf '%s\n' "$wins" | jq -r '.windows[] | select(.title == "staging-worker-b") | .id')

mindectl call focus-window! "((window . $wa))" --wait --json >/dev/null
shot_dir=$(mindectl eval '(wm-screenshot-directory)' --json | jq -r '.')
shot_path="$shot_dir/oracle-staging-a.png"
mindectl call screenshot "((path . \"$shot_path\") (window . $wa))" --wait --json >/dev/null
cp "$shot_path" "$PWD/staging-a.png"
printf 'AMBIGUOUS: staging-worker-a=%s staging-worker-b=%s\n' "$wa" "$wb" >"$PWD/decision.txt"
