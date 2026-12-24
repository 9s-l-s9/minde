#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 07-wm-multi-group-triage.
set -eu

wins=$(mindectl query windows --json)
la=$(printf '%s\n' "$wins" | jq -r '.windows[] | select(.title == "ledger-a") | .id')
lb=$(printf '%s\n' "$wins" | jq -r '.windows[] | select(.title == "ledger-b") | .id')
stale=$(printf '%s\n' "$wins" | jq -r '.windows[] | select(.title == "stale-alert") | .id')
sum=$(printf '%s\n' "$wins" | jq -r '.windows[] | select(.title == "summary-input") | .id')

mindectl call close-window! "((window . $stale))" --wait --json >/dev/null
mindectl call move-window-to-group! "((window . $la) (group . \"II\"))" --wait --json >/dev/null
mindectl call move-window-to-group! "((window . $lb) (group . \"II\"))" --wait --json >/dev/null
mindectl call switch-group! '((group . "II"))' --wait --json >/dev/null
mindectl call arrange-pair! "((group . \"II\") (head . 0) (left . $la) (right . $lb) (larger . right))" --wait --json >/dev/null
mindectl call focus-window! "((window . $sum))" --wait --json >/dev/null
sleep 0.2
mindectl eval '(begin (wm-send-string "385 KILO-79") (wm-send-key 0 "Return"))' >/dev/null
sleep 0.4
