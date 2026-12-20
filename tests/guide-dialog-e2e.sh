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

guide() { scripts/mindectl guide "$@" --json; }
# Compare policy and placement, excluding unrelated event journal traffic.
desktop() { snapshot | jq -S 'del(.["event-sequence"])'; }
ticket() {
    jq -r '"(" + (.session|@json) + " " + (.token|tostring) + ")"' "$1"
}
shown() {
    jq -e '.status == "waiting"' "$1" >/dev/null || { cat "$1" >&2; exit 1; }
    check "(wm-hints-shown? $(jq .token "$1"))"
}
wm "(begin (apply-layout-spec! '(hsplit 1/2 leaf leaf)) (focus-frame-by-index! 1)
           (set-gaps! 8 11))" >/dev/null
sleep 0.6
desktop >"$OUT/before"
guide preview '("main-stack")' >"$OUT/proposal"
shown "$OUT/proposal"
nested_wayland grim "$OUT/proposal.png"
key=$(ticket "$OUT/proposal")
desktop | cmp - "$OUT/before"
guide preview "(\"main-side\" ${key#(}" >"$OUT/replacement"
shown "$OUT/replacement"
desktop | cmp - "$OUT/before"
guide cancel "$key" | jq -e '.status == "stale-state"' >/dev/null
xdotool key Escape
guide answer "$(ticket "$OUT/replacement")" | jq -e '.status == "cancelled"' >/dev/null
desktop | cmp - "$OUT/before"
guide preview '("main-stack")' >"$OUT/proposal"
shown "$OUT/proposal"
key=$(ticket "$OUT/proposal")
xdotool key Return
check '(not (input-active?))'
guide answer "$key" | jq -e '.status == "applied" and .["request-id"]' >/dev/null
sleep 0.6
snapshot >"$OUT/after"
check_confirmed() {
    jq -e --argjson count "$3" --slurpfile p "$1" '
       . as $d | $p[0] as $plan |
       ($d.groups[] | select(.name == $plan.group) | .frames | map(select(.head == $plan.head))) as $frames |
       ($frames|length) == $count and ($plan.frames|length) == $count and
       all($plan.frames[];
           . as $f | $frames[$f.index] as $actual |
           $actual.geometry == $f.geometry and $actual.windows == $f.windows and
           $actual["selected-window"] == $f["selected-window"] and
           (first($d.windows[] | select(.id == $f["selected-window"])).geometry == $f.client))' \
        "$2" >/dev/null
}
check_confirmed "$OUT/proposal" "$OUT/after" 3
guide cancel "$key" | jq -e '.status == "stale-state"' >/dev/null
echo 'ok - layout preview and replacement are read-only, confirmed placements match the draft'

aim() {
    xy=$(jq -r --argjson id "$1" '
        .windows[] | select(.id == $id) | .geometry |
        "\((.[0] + .[2] / 2)|floor) \((.[1] + .[3] / 2)|floor)"' "$OUT/after")
    xdotool mousemove "${xy% *}" "${xy#* }"
    check "(eqv? $1 (car (wm-pointed-window)))"
}
point_pair() {
    guide point-start '()' >"$OUT/picking"
    shown "$OUT/picking"
    key=$(ticket "$OUT/picking")
    xdotool mousemove 1 1
    check '(not (wm-pointed-window))'
    guide point "$key" | jq -e '.status == "clarify" and .targets == []' >/dev/null
    aim 0
    xdotool key F8
    guide point "$key" | jq -e '.status == "clarify" and .targets == [0]' >/dev/null
    guide answer "$key" | jq -e '.reason == "miss"' >/dev/null
    aim 2
    xdotool key F8
    aim 1
    guide answer "$key" >"$OUT/points"
    jq -e '.targets == [0,2]' "$OUT/points" >/dev/null
    check "(wm-hints-shown? $(jq .handle "$OUT/points"))"
    nested_wayland grim "$OUT/points.png"
    desktop | cmp - "$OUT/before-pair"
    guide arrange "${key%)} \"Das hier neben das da. Zwei Drittel für den Browser.\")" >"$OUT/pair"
    shown "$OUT/pair"
    jq -e '.left == 0 and .right == 2 and
           .frames[1].geometry[2] > .frames[0].geometry[2]' "$OUT/pair" >/dev/null
    key=$(ticket "$OUT/pair")
    guide arrange "${key%)} \"andersrum\")" >"$OUT/swapped"
    shown "$OUT/swapped"
    guide cancel "$key" | jq -e '.status == "stale-state"' >/dev/null
    jq -e '.left == 2 and .right == 0 and
           (.frames | map(.["selected-window"])) == [2,0] and
           .frames[0].geometry[2] == 853' "$OUT/swapped" >/dev/null
    desktop | cmp - "$OUT/before-pair"
    key=$(ticket "$OUT/swapped")
}
desktop >"$OUT/before-pair"
point_pair
xdotool key Escape
guide answer "$key" | jq -e '.status == "cancelled"' >/dev/null
desktop | cmp - "$OUT/before-pair"
point_pair
nested_wayland grim "$OUT/swapped.png"
xdotool key Return
check '(not (input-active?))'
guide answer "$key" | jq -e '.status == "applied" and .["request-id"]' >/dev/null
sleep 0.6
snapshot >"$OUT/confirmed"
check_confirmed "$OUT/swapped" "$OUT/confirmed" 2
guide arrange "${key%)} \"andersrum\")" | jq -e '.status == "stale-state"' >/dev/null
echo 'ok - ordered F8 events, delayed transcript, swap, cancellation and exact confirmed bounds'

# The dialog covers part of window 2. A focus-based lookup would miss it.
wm "(begin (float-window! 1 '(150 130 320 250)) (focus-window-by-id! 0))" >/dev/null
sleep 0.5
guide point-start '()' >"$OUT/picking"
shown "$OUT/picking"
key=$(ticket "$OUT/picking")
xdotool mousemove 220 180
check '(eqv? 1 (car (wm-pointed-window)))'
guide point "$key" | jq -e '.targets == [1]' >/dev/null
focus 0
scripts/mindectl call 'move-window-to-group!' '((window . 1) (group . "II"))' --json |
    jq -e '.status == "applied"' >/dev/null
guide answer "$key" | jq -e '.status == "stale-state"' >/dev/null
check '(not (input-active?))'
echo 'ok - overlapping window hit, stale selection discarded after group change'
