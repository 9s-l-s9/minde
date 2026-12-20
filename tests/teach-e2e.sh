#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Use a private configuration and invoke the new command from a real menu.
set -eu
cd "$(dirname "$0")/.."
. tests/lib/nested-compositor.sh
nested_output_directory "${MINDE_TEACH_OUT:-}" teach-e2e
clients='' helper=''
cleanup() {
    for pid in $clients $helper; do kill "$pid" 2>/dev/null || true; done
    nested_stop
}
nested_install_cleanup cleanup
cat >"$OUT/original" <<'CONFIG'
(minde-config
 (version 1) (prefix (ctrl) "y")
 (bindings ("g" #f)
           ("z" (keymap (description "group")
                 (bindings ("m" move-current-window-to-next-group-and-follow!))))))
CONFIG
export MINDE_NESTED_CONFIG="$OUT/mine.scm"
cp "$OUT/original" "$MINDE_NESTED_CONFIG"
nested_start "$OUT" "${MINDE_TEACH_DISPLAY:-:288}"
wm() { scripts/mindectl eval "$1"; }
agent() { scripts/minde-agent "$@"; }
check() {
    n=0
    until [ "$(wm "$1")" = '#t' ]; do
        n=$((n + 1))
        [ "$n" -lt 50 ] || { echo "failed $1" >&2; exit 1; }
        sleep 0.1
    done
}
for title in One Two; do
    count=$(nested_window_count)
    nested_wayland_exec foot --title="$title" sh -c 'exec sleep 180' >"$OUT/$title.log" 2>&1 &
    clients="$clients $!"
    nested_wait_for_window_after "$count" 15
done
xdotool search --name Smithay windowfocus
wm '(focus-window-by-id! 0)' >/dev/null
sleep 0.4
scripts/mindectl query desktop --json >"$OUT/before"
question='Wie verschiebe ich dieses Fenster in die nächste Gruppe?'
agent teach "$question" | jq -e '.status == "clarify" and .mode == "guide" and
  (.choices|map(.focus)) == ["stay","follow"] and
  (.choices|map(.keys)) == [[],["C-y z m"]] and all(.choices[]; has("scheme")|not)' >/dev/null
agent teach "$question" --text --scheme >"$OUT/answer"
grep -F 'C-y z m' "$OUT/answer"
grep -F 'move-window-to-next-group!' "$OUT/answer"
grep -F 'move-current-window-to-next-group-and-follow!' "$OUT/answer"
grep -F 'Keine Taste belegt' "$OUT/answer"
grep -F 'minde-agent palette group:stay --name send-on' "$OUT/answer"
agent teach 'Wie kann ich das Fenster in die nächste Gruppe verschieben?' |
    jq -e '.status == "clarify"' >/dev/null
agent palette group:follow |
    jq -e '.status == "existing" and .name == "move-current-window-to-next-group-and-follow!"' >/dev/null
agent palette group:stay --name send-on |
    jq -e '.status == "dry-run" and .name == "send-on"' >/dev/null
agent palette group:stay --name 'focus-next-window!' | jq -e '.status == "name-taken"' >/dev/null
agent palette group:stay --name '(wm-quit)' | jq -e '.status == "invalid-name"' >/dev/null
if agent teach group:stay --execute --allow 'register-command!'; then exit 1; fi
if agent palette group:stay --name send-on --execute --allow 'focus-window!'; then exit 1; fi
agent teach '(wm-quit)' | jq -e '.status == "unknown-command"' >/dev/null
scripts/mindectl query desktop --json >"$OUT/after"
cmp "$OUT/before" "$OUT/after"
echo 'ok - read-only help, matching focus behavior and nested keys'
wm "(begin
      (define mine-ran #f)
      (define (my-test!) (set! mine-ran #t))
      (register-command! 'my-test! my-test! #:category 'test #:summary \"My command\")
      (bind-prefix-key! \"j\" my-test!)
      (bind-prefix-key! \"k\" (lambda () (my-test!)) \"My command\") #t)" >/dev/null
agent teach 'my-test!' --scheme | jq -e '.keys == ["C-y j"] and .["unidentified?"]
    and .palette == "my-test!" and (.scheme | contains("invoke-command"))' >/dev/null
agent teach 'my-test!' --text | grep -F 'Some bindings could not be identified'
check '(not mine-ran)'
agent teach group:stay | jq -e '.binding == "unknown" and .keys == []' >/dev/null
offer() {
    agent palette group:stay --name send-on --execute --allow 'register-command!' >"$OUT/proposal" &
    helper=$!
    check '(input-active?)'
    agent status | jq -e '.mode == "preview" and .target == "send-on" and
                            .action == "register-command!"' >/dev/null
}
reply() {
    xdotool key "$1"
    wait "$helper"
    helper=''
    jq -e --arg wanted "$2" '.status == $wanted' "$OUT/proposal" >/dev/null
    check '(not (input-active?))'
}
offer
nested_wayland grim "$OUT/register.png"
reply Escape cancelled
check "(not (command-ref 'send-on))"
offer
reply Return registered
check "(and (command-ref 'send-on) (null? (command-arguments (command-ref 'send-on))))"
agent palette group:stay | jq -e '.status == "existing" and .name == "send-on"' >/dev/null
cmp "$OUT/original" "$MINDE_NESTED_CONFIG"
echo 'ok - cancellation, explicit approval and no configuration writes'

# Pick a different window after approval. Use the actual palette shortcut.
wm '(focus-window-by-id! 1)' >/dev/null
xdotool key ctrl+y space
check '(menu-active?)'
xdotool type --delay 25 send-on
nested_wayland grim "$OUT/entry.png"
xdotool key Return
check '(and (not (menu-active?)) (group-has-window? " II " 1) (eqv? (focused-window-id) 0))'
# Use the shortcut that the lesson reported for the other focus outcome.
xdotool key ctrl+y z m
check '(and (group-has-window? " II " 0) (eqv? (focused-window-id) 0))'
scripts/mindectl query desktop --json |
    jq -e '.["focused-group"] == " II " and all(.windows[]; .group == " II ")' >/dev/null
echo 'ok - the new entry targets the later selection, the remapped binding follows'
