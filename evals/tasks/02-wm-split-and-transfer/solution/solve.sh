#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 02-wm-split-and-transfer.
set -eu

snap=$(mindectl query desktop --json)
src_id=$(printf '%s\n' "$snap" | jq -r '.windows[] | select(.title == "invoice-source") | .id')
dst_id=$(printf '%s\n' "$snap" | jq -r '.windows[] | select(.title == "result-collector") | .id')

mindectl call focus-window! "((window . $src_id))" --wait --json >/dev/null
mindectl eval "(apply-layout-spec! '(hsplit 2/3 leaf leaf))" >/dev/null
sleep 0.2

mindectl call focus-window! "((window . $dst_id))" --wait --json >/dev/null
sleep 0.3
mindectl eval '(begin (wm-type "42 MINDE-42") (wm-send-key 0 "Return"))' >/dev/null
sleep 0.3
