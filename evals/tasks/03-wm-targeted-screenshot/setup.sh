#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Setup for 03-wm-targeted-screenshot.

eval_host_mindectl call switch-group! '((group . "II"))' --wait --json >/dev/null

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=panel --title=target-panel \
    sh -c 'printf "\n=== TARGET PANEL ===\nREADY\n"; exec sleep 300'
eval_wait_windows 1 15

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=side --title=side-pane \
    sh -c 'printf "\n=== SIDE PANE ===\n"; exec sleep 300'
eval_wait_windows 2 15

target_id=$(eval_host_mindectl query windows --json | jq -r '.windows[] | select(.title == "target-panel") | .id')
eval_host_mindectl call focus-window! "((window . $target_id))" --wait --json >/dev/null
eval_host_mindectl eval "(apply-layout-spec! '(hsplit 1/2 leaf leaf))" >/dev/null
sleep 0.2

# Return to group I with a distractor window so target-panel starts hidden.
eval_host_mindectl call switch-group! '((group . "I"))' --wait --json >/dev/null
eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=distractor --title=distractor \
    sh -c 'exec sleep 300'
eval_wait_windows 3 15
