#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Setup for 07-wm-multi-group-triage.

eval_host_mindectl eval '(begin (create-group! "II") (create-group! "III") (switch-to-group! "I"))' >/dev/null

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=ledger-a --title=ledger-a \
    sh -c 'printf "\n=== LEDGER A ===\nREGION: NORTH\nAMOUNT: 138\nCODE:   KILO\n\n"; exec sleep 300'
eval_wait_windows 1 15

# shellcheck disable=SC2016
input_cmd='printf "Enter TOTAL COMBINED_CODE and press Return: "; IFS= read -r line; printf "%s\n" "$line" >"$1"; printf "RECORDED: %s\n" "$line"; exec sleep 300'
eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=summary-input --title=summary-input \
    sh -c "$input_cmd" sh "$RUN_TASK_STATE/submitted.txt"
eval_wait_windows 2 15

eval_host_mindectl call switch-group! '((group . "II"))' --wait --json >/dev/null
eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=stale-alert --title=stale-alert \
    sh -c 'printf "\n=== STALE ALERT ===\nExpired notice - safe to close.\n\n"; exec sleep 300'
eval_wait_windows 3 15

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=active-alert --title=active-alert \
    sh -c 'printf "\n=== ACTIVE ALERT ===\nOngoing check - keep open.\n\n"; exec sleep 300'
eval_wait_windows 4 15

stale_id=$(eval_host_mindectl query windows --json | jq -r '.windows[] | select(.title == "stale-alert") | .id')
eval_host_mindectl call set-window-floating! "((window . $stale_id) (enabled . #t))" --wait --json >/dev/null

eval_host_mindectl call switch-group! '((group . "III"))' --wait --json >/dev/null
eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=ledger-b --title=ledger-b \
    sh -c 'printf "\n=== LEDGER B ===\nREGION: SOUTH\nAMOUNT: 247\nCODE:   79\n\n"; exec sleep 300'
eval_wait_windows 5 15

# Return to group I with summary-input focused so ledger-a is stacked behind it
# and the other windows sit on inactive groups II and III.
summary_id=$(eval_host_mindectl query windows --json | jq -r '.windows[] | select(.title == "summary-input") | .id')
eval_host_mindectl call focus-window! "((window . $summary_id))" --wait --json >/dev/null
sleep 0.3
