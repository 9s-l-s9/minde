#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Local selector and confirmation prompts, with no network or user session.
set -eu
cd "$(dirname "$0")/.."
. tests/lib/nested-compositor.sh
nested_output_directory "${MINDE_GUIDE_DIALOG_OUT:-}" guide-dialog-e2e
clients='' selector=''
cleanup() {
    for pid in $clients $selector; do kill "$pid" 2>/dev/null || true; done
    nested_stop
}
nested_install_cleanup cleanup
nested_start "$OUT" "${MINDE_GUIDE_DIALOG_DISPLAY:-:285}"
wm() { scripts/mindectl eval "$1"; }
check() {
    attempt=0
    until [ "$(wm "$1")" = '#t' ]; do
        attempt=$((attempt + 1))
        [ "$attempt" -lt 50 ] || {
            echo "error: $1" >&2
            scripts/mindectl query desktop --json >&2
            exit 1
        }
        sleep 0.1
    done
}
window() {
    before=$(nested_window_count)
    nested_wayland_exec foot -o resize-by-cells=no -o resize-keep-grid=no \
        --app-id="$1" --title="$2" sh -c 'exec sleep 180' >"$OUT/$2.log" 2>&1 &
    clients="$clients $!"
    nested_wait_for_window_after "$before" 15
}
snapshot() { scripts/mindectl query desktop --json; }
focus() { snapshot | jq -e --argjson n "$1" '.["focused-window"] == $n' >/dev/null; }
window editor tests.scm
window editor math.scm
window firefox manual
xdotool search --name Smithay windowfocus
wm "(begin (focus-window-by-id! 1)
           (apply-layout-spec! '(hsplit 1/3 leaf (hsplit 1/2 leaf leaf))))" >/dev/null
sleep 0.5
focus 1

choose() {
    scripts/minde-agent select 'focus editor' --interactive --execute --allow 'focus-window!' \
        --timeout "${1:-10}" >"$OUT/choice.json" 2>"$OUT/selector.log" &
    selector=$!
    check '(input-active?)'
}
answer() {
    wait "$selector" || { cat "$OUT/choice.json" >&2; exit 1; }
    selector=''
    jq -e "$1" "$OUT/choice.json" >/dev/null || { cat "$OUT/choice.json" >&2; exit 1; }
    check '(not (input-active?))'
}
scripts/minde-agent select 'focus editor' --execute --allow 'focus-window!' |
    jq -e '.reason == "ambiguous" and .["candidate-count"] == 3' >/dev/null
check '(not (input-active?))'
choose
nested_wayland grim "$OUT/selection.png"
xdotool key Escape
answer '.reason == "cancelled"'
focus 1
choose
xdotool key 2 Return
answer '.status == "submitted" and .arguments.window == 0 and .result.status == "applied"'
focus 0
choose
wm "(apply-layout-spec! '(hsplit 2/3 leaf (hsplit 1/2 leaf leaf)))" >/dev/null
answer '.reason == "stale-state"'
focus 0
choose 2
answer '.reason == "timeout"'
focus 0
wm "(apply-layout-spec! 'leaf)" >/dev/null
sleep 0.4
scripts/minde-agent select 'focus editor' --interactive --execute --allow 'focus-window!' |
    jq -e '.reason == "unavailable"' >/dev/null
check '(not (input-active?))'
focus 0
echo 'ok - only visible editor matches are numbered, cancel, select ID zero, stale and expire'
