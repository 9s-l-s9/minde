#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Setup for 13-wm-cross-group-vault-sync.

eval_host_mindectl eval '(begin (create-group! "II") (create-group! "III") (switch-to-group! "I"))' >/dev/null

# shellcheck disable=SC2016
audit_cmd='printf "Enter VAULT_KEY and press Return: "; IFS= read -r line; printf "%s\n" "$line" >"$1"; printf "ACCEPTED: %s\n" "$line"; exec sleep 300'
eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=audit-console --title=audit-console \
    sh -c "$audit_cmd" sh "$RUN_TASK_STATE/submitted.txt"
eval_wait_windows 1 15

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=status-board --title=status-board \
    sh -c 'printf "\n=== STATUS BOARD ===\nSystem nominal.\n\n"; exec sleep 300'
eval_wait_windows 2 15

eval_host_mindectl call switch-group! '((group . "II"))' --wait --json >/dev/null
eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=vault-decoy --title=vault-decoy \
    sh -c 'printf "\n=== VAULT DECOY ===\nVAULT_KEY: DECOY-000\n\n"; exec sleep 300'
eval_wait_windows 3 15

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=key-vault --title=key-vault \
    sh -c 'printf "\n=== KEY VAULT ===\nVAULT_KEY: K9X-417-Q2\n\n"; exec sleep 300'
eval_wait_windows 4 15

eval_host_mindectl call switch-group! '((group . "III"))' --wait --json >/dev/null
eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=archive-log --title=archive-log \
    sh -c 'printf "\n=== ARCHIVE LOG ===\nDo not move or close.\n\n"; exec sleep 300'
eval_wait_windows 5 15

# Return to group I with status-board focused.
board_id=$(eval_host_mindectl query windows --json | jq -r '.windows[] | select(.title == "status-board") | .id')
eval_host_mindectl call focus-window! "((window . $board_id))" --wait --json >/dev/null
sleep 0.3
