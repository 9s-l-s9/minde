#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 08-browser-dynamic-spa-workflow (requires --browser-debug 1).
set -eu

win_id=$(mindectl query windows --json | jq -r '.windows[0].id')
mindectl call focus-window! "((window . $win_id))" --wait --json >/dev/null

# Step 1: filter and inspect rel-2026-09 using native mindectl browser primitives.
mindectl browser fill "$win_id" --selector '#filter-arch' --value 'x86_64' >/dev/null
mindectl browser fill "$win_id" --selector '#filter-status' --value 'ready' >/dev/null
mindectl browser click "$win_id" --selector 'button[data-id="rel-2026-09"]' >/dev/null
sleep 0.5
mindectl browser click "$win_id" --selector '#proceed-btn' >/dev/null

# Step 2: fill conditional form, replace pre-filled ticket_id, upload file, check box.
mindectl browser fill "$win_id" --selector '#artifact-id' --value 'rel-2026-09' >/dev/null
mindectl browser fill "$win_id" --selector '#sha-prefix' --value '9f4c2a1e' >/dev/null
mindectl browser fill "$win_id" --selector '#ticket-id' --value 'REL-409' >/dev/null
mindectl browser fill "$win_id" --selector '#channel' --value 'staging' >/dev/null
mindectl browser fill "$win_id" --selector '#approver-code' --value 'APPR-774' >/dev/null
mindectl browser upload "$win_id" --selector '#release-notes-file' --file "$PWD/release-notes.txt" >/dev/null
mindectl browser click "$win_id" --selector '#rollback-check' >/dev/null
sleep 0.2
mindectl browser click "$win_id" --selector '#open-modal-btn' >/dev/null

# Step 3: type PUBLISH into confirmation modal and click Confirm Publish.
mindectl browser fill "$win_id" --selector '#confirm-word' --value 'PUBLISH' >/dev/null
mindectl browser click "$win_id" --selector '#confirm-publish-btn' >/dev/null
sleep 0.5
