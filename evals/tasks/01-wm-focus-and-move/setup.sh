#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Setup for 01-wm-focus-and-move.

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=editor --title=notes.txt sh -c 'exec sleep 300'
eval_wait_windows 1 15

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=editor --title=budget.txt sh -c 'exec sleep 300'
eval_wait_windows 2 15

eval_host_mindectl call switch-group! '((group . "II"))' --wait --json >/dev/null

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=docs --title=manual.txt sh -c 'exec sleep 300'
eval_wait_windows 3 15
