#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# The application records actual seat delivery. xdotool drives only Xvfb.
set -eu
cd "$(dirname "$0")/.."
. tests/lib/nested-compositor.sh
nested_output_directory "${MINDE_GUIDANCE_OUT:-}" assist-e2e
native='' agent=''
cleanup() {
    [ -z "$native" ] || kill "$native" 2>/dev/null || true
    [ -z "$agent" ] || kill "$agent" 2>/dev/null || true
    nested_stop
}
nested_install_cleanup cleanup
nested_start "$OUT" "${MINDE_ASSIST_DISPLAY:-:286}"
wm() { scripts/mindectl eval "$1"; }
helper() { scripts/minde-agent "$@"; }
# shellcheck disable=SC2016
reader='stty raw -echo; cat >"$1"'
nested_wayland_exec foot -o resize-by-cells=no -o resize-keep-grid=no \
    --title Input --app-id editor sh -c "$reader" sh "$OUT/keys" >"$OUT/foot.log" 2>&1 &
native=$!
nested_wait_for_window_after 0 15
xdotool search --name Smithay windowfocus
sleep 0.4
type_text() {
    helper assist type --mode control --window 0 --value "$1" --take-over --execute --allow type
}
start() {
    before=$(wc -c <"$OUT/keys")
    type_text abcdefghijklmnopqrstuvwxyz >"$OUT/typing" 2>"$OUT/typing.log" &
    agent=$!
    n=0
    until [ "$(wc -c <"$OUT/keys")" -gt "$before" ]; do
        n=$((n + 1))
        if [ "$n" -ge 100 ] || ! kill -0 "$agent" 2>/dev/null; then
            cat "$OUT/typing" "$OUT/typing.log" >&2
            exit 1
        fi
        sleep 0.02
    done
}
stopped() {
    wait "$agent" || { cat "$OUT/typing" >&2; exit 1; }
    agent=''
    jq -e '.status == "stopped"' "$OUT/typing" >/dev/null
    helper status | jq -e '.status == "idle"' >/dev/null
    after=$(wc -c <"$OUT/keys")
    [ "$after" -lt $((before + 26)) ]
    sleep 0.45
    [ "$after" -eq "$(wc -c <"$OUT/keys")" ]
}
helper assist type --mode control --window 0 --value inert --take-over |
    jq -e '.status == "dry-run"' >/dev/null
if helper assist type --mode control --window 0 --value unsafe --execute --allow type; then exit 1; fi
if helper assist type --mode control --window 0 --value unsafe --take-over --execute --allow click; then exit 1; fi
[ ! -s "$OUT/keys" ]
type_text ok | jq -e '.status == "done"' >/dev/null
[ "$(cat "$OUT/keys")" = ok ]
echo 'ok - dry run, explicit takeover, allowlist and self-generated input'

# The stop gesture works during the indicator period before the first key.
type_text unwanted >"$OUT/before-input" &
agent=$!
for _ in $(seq 1 50); do
    if [ "$(wm "(equal? (assq-ref (guidance! \"assist-status\" '()) 'mode) \"control\")")" = '#t' ]; then
        break
    fi
    sleep 0.02
done
xdotool key x
wait "$agent"
agent=''
jq -e '.status == "stopped"' "$OUT/before-input" >/dev/null
[ "$(cat "$OUT/keys")" = okx ]
start
xdotool key z
stopped
[ "$(tail -c 1 "$OUT/keys")" = z ]
start
xdotool mousemove 250 150
stopped
start
xdotool click 1
stopped
echo 'ok - physical key delivered, motion and button each stop the queue'
start
helper status | jq -e '.mode == "control" and .target == 0 and .status == "running"' >/dev/null
nested_wayland grim "$OUT/control.png"
helper stop | jq -e '.status == "stopped"' >/dev/null
stopped
start
wm '(clear-current-frame!)' >/dev/null
stopped
echo 'ok - explicit stop and loss of focus cancel delayed input'
