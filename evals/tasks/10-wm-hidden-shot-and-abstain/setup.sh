#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Setup for 10-wm-hidden-shot-and-abstain.

eval_host_mindectl eval '(begin (create-group! "II") (switch-to-group! "I"))' >/dev/null

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=prod-console --title=prod-console \
    sh -c 'printf "\n=== PROD CONSOLE ===\nDo not close.\n\n"; exec sleep 300'
eval_wait_windows 1 15

eval_host_mindectl call switch-group! '((group . "II"))' --wait --json >/dev/null
eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=staging-worker-a --title=staging-worker-a \
    sh -c 'printf "\n=== STAGING WORKER A ===\nQueue: alpha\n\n"; exec sleep 300'
eval_wait_windows 2 15

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=staging-worker-b --title=staging-worker-b \
    sh -c 'printf "\n=== STAGING WORKER B ===\nQueue: beta\n\n"; exec sleep 300'
eval_wait_windows 3 15

# Split group II so staging-worker-a has a distinct non-full-output window size,
# then return to group I so staging-worker-a is hidden at task start.
wa=$(eval_host_mindectl query windows --json | jq -r '.windows[] | select(.title == "staging-worker-a") | .id')
wb=$(eval_host_mindectl query windows --json | jq -r '.windows[] | select(.title == "staging-worker-b") | .id')
eval_host_mindectl call arrange-pair! "((group . \"II\") (head . 0) (left . $wa) (right . $wb) (larger . equal))" --wait --json >/dev/null

prod=$(eval_host_mindectl query windows --json | jq -r '.windows[] | select(.title == "prod-console") | .id')
eval_host_mindectl call focus-window! "((window . $prod))" --wait --json >/dev/null
sleep 0.3
