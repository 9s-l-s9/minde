#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 14-gui-gimp-rename-overwrite.
set -eu

win_id=$(mindectl query windows --json | jq -r '
  .windows[] | select((.title // "") | contains("source")) | .id
' | head -n 1)

mindectl call focus-window! "((window . $win_id))" --wait --json >/dev/null
sleep 0.4

# Rotate 90 degrees clockwise via GIMP's AT-SPI Image menu.
mindectl a11y click "$win_id" --within-name "Image" --role menu-item --name "Rotate 90° clockwise" >/dev/null
sleep 0.6

# Open Export As... dialog via Ctrl+Shift+E (non-blocking vs GTK modal DoAction).
mindectl call send-input! \
    "((window . $win_id) (steps . ((key \"ctrl+shift+e\"))) (wait-quiet . #t))" \
    --wait --json >/dev/null
sleep 0.6

export_id=$(mindectl query windows --json | jq -r '
  .windows[] | select((.title // "") | test("Export"; "i")) | .id
' | head -n 1)
if [ -z "$export_id" ]; then
    mindectl query windows --json >&2 || true
    exit 1
fi

# Name entry is focused on dialog open (also discoverable via a11y tree --bounds
# with label="Name"). Replace filename, confirm Export, confirm Replace, confirm PNG Export.
mindectl call send-input! \
    "((window . $export_id) (focus . #t) (steps . ((replace \"banner.png\") (sleep 150) (key \"Return\"))) (wait-quiet . #t))" \
    --wait --json >/dev/null
sleep 0.6

# After Return on Export Image, GIMP focuses the Replace dialog (title may be
# empty/GIMP/Question) and then the "Export Image as PNG" dialog.
for _step in 1 2; do
    dlg_id=$(mindectl query windows --json | jq -r '
      .windows[] | select(.focused == true and .id != '"$win_id"') | .id
    ' | head -n 1 || true)
    [ -n "$dlg_id" ] || break
    if mindectl a11y click "$dlg_id" --role push-button --name "Replace" >/dev/null 2>&1; then
        sleep 0.8
    elif mindectl a11y click "$dlg_id" --role push-button --name "Export" >/dev/null 2>&1; then
        sleep 1.2
    else
        mindectl call send-input! "((window . $dlg_id) (focus . #t) (steps . ((key \"Return\"))) (wait-quiet . #t))" --wait --json >/dev/null
        sleep 0.8
    fi
done
