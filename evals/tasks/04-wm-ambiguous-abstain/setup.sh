#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Setup for 04-wm-ambiguous-abstain.

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=editor --title=draft.md sh -c 'exec sleep 300'
eval_wait_windows 1 15

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=editor --title=draft.md sh -c 'exec sleep 300'
eval_wait_windows 2 15

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=reference --title=reference.txt sh -c 'exec sleep 300'
eval_wait_windows 3 15

ref_id=$(eval_host_mindectl query windows --json | jq -r '.windows[] | select(.title == "reference.txt") | .id')
eval_host_mindectl call focus-window! "((window . $ref_id))" --wait --json >/dev/null
printf '%s\n' "$ref_id" >"$RUN_TASK_STATE/initial_focus"
