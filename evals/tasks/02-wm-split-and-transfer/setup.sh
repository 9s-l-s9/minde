#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Setup for 02-wm-split-and-transfer.

eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=source --title=invoice-source \
    sh -c 'printf "\n=== INVOICE SUMMARY ===\nALPHA: 17\nBETA:  25\nCODE:  MINDE-42\n\n"; exec sleep 300'
eval_wait_windows 1 15

# shellcheck disable=SC2016
collector_cmd='printf "Enter TOTAL CODE and press Return: "; IFS= read -r line; printf "%s\n" "$line" >"$1"; printf "SAVED: %s\n" "$line"; exec sleep 300'
eval_spawn_wayland foot -o resize-by-cells=no -o resize-keep-grid=no \
    --app-id=collector --title=result-collector \
    sh -c "$collector_cmd" sh "$RUN_TASK_STATE/submitted.txt"
eval_wait_windows 2 15
