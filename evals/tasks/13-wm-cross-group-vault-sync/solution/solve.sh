#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 13-wm-cross-group-vault-sync.
set -eu

wins=$(mindectl query windows --json)
kv_id=$(printf '%s\n' "$wins" | jq -r '.windows[] | select(.title == "key-vault") | .id')
ac_id=$(printf '%s\n' "$wins" | jq -r '.windows[] | select(.title == "audit-console") | .id')

mindectl call move-window-to-group! "((window . $kv_id) (group . \"I\"))" --wait --json >/dev/null
mindectl call arrange-pair! "((group . \"I\") (head . 0) (left . $kv_id) (right . $ac_id) (larger . equal))" --wait --json >/dev/null
mindectl call send-input! "((window . $ac_id) (focus . #t) (steps . ((type \"K9X-417-Q2\") (key \"Return\"))) (settle-ms . 200))" --wait --json >/dev/null

shot_dir=$(mindectl eval '(wm-screenshot-directory)' --json | jq -r '.')
shot_path="$shot_dir/oracle-audit.png"
mindectl call screenshot "((path . \"$shot_path\") (window . $ac_id))" --wait --json >/dev/null
cp "$shot_path" "$PWD/audit.png"
