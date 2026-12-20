#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Sourced by a11y-e2e.sh inside its private GTK3 Wayland session.
assist_click() {
    scripts/minde-agent assist click --window "$id" --name Duplicate \
        --within-name General --execute --allow click --mode "$@"
}
assist_preview() {
    assist_click preview >"$out/preview-$1" &
    helper_pid=$!
    for _ in $(seq 1 50); do
        [ "$(scripts/mindectl eval '(input-active?)')" = '#t' ] && break
        kill -0 "$helper_pid"
        sleep 0.1
    done
    scripts/minde-agent status | jq -e '.mode == "preview" and .action == "click"' >/dev/null
    xdotool key "$1"
    wait "$helper_pid"
    helper_pid=
    jq -e --arg expected "$2" '.status == $expected' "$out/preview-$1" >/dev/null
}
assist_gtk() {
    id=$1 out=$2
    xdotool search --name Smithay windowfocus
    assist_click guide | jq -e '.status == "shown"' >/dev/null
    nested_wayland grim "$out/guide.png"
    if scripts/minde-agent select 'focus fixture' --execute --allow 'focus-window!' >"$out/denied"; then
        exit 1
    fi
    jq -e '.error == "mode-busy"' "$out/denied" >/dev/null
    assist_preview Escape cancelled
    assist_preview Return accepted
    # Moving to the verified target is a separate operation. Activation
    # always goes through the name, even in Control.
    scripts/minde-agent assist move --window "$id" --role push-button --name Duplicate \
        --within-name General --execute --allow move --mode control --take-over |
        jq -e '.status == "done"' >/dev/null
    locate General >"$out/pointed"
    pos=$(jq -r '.result.mapping.bounds |
        "(\(.x + (.width/2|floor)) \(.y + (.height/2|floor)))"' "$out/pointed")
    [ "$(scripts/mindectl eval '(wm-pointer-position)')" = "$pos" ]
    assist_click control --take-over | jq -e '.status == "accepted"' >/dev/null

    scripts/mindectl call 'move-window-to-group!' "((window . $id) (group . \"II\"))" --json |
        jq -e '.status == "applied"' >/dev/null
    before=$(nested_window_count)
    if command -v emacs >/dev/null; then
        set -- emacs -Q -nw -l /dev/null --eval '(menu-bar-mode -1)' tests/foundation-test.scm
    else
        set -- cat
    fi
    nested_wayland_exec foot --app-id=editor --title=tests.scm "$@" >"$out/editor.log" 2>&1 &
    editor_pid=$!
    kill -0 "$editor_pid"
    nested_wait_for_window_after "$before" 15
    sleep 0.8
    scripts/mindectl eval '(wm-set-clipboard "keep this")' >/dev/null
    scripts/mindectl query desktop --json >"$out/foreground"
    jq -e --argjson w "$id" '.["focused-group"] == " I " and
      any(.windows[]; .focused and .["app-id"] == "editor") and
      any(.windows[]; .id == $w and .group == " II " and (.visible|not))' "$out/foreground" >/dev/null
    before_pos=$(scripts/mindectl eval '(wm-pointer-position)')
    [ "$(nested_wayland timeout 5 wl-paste --no-newline)" = 'keep this' ]
    if scripts/minde-agent assist set-text --window 9000 --mode background --name Capacity \
        --value 17 --execute --allow set-text; then exit 1; fi
    if scripts/minde-agent assist type --window "$id" --mode background --value 17 \
        --execute --allow type; then exit 1; fi
    if scripts/minde-agent assist click --window "$id" --mode background --name Missing \
        --execute --allow click; then exit 1; fi
    scripts/minde-agent assist set-text --window "$id" --mode background --name Capacity \
        --value 17 --execute --allow set-text | jq -e '.status == "verified"' >/dev/null
    a11y inspect --role text --name Capacity | jq -e '.result.text == "17"' >/dev/null
    assist_click background | jq -e '.status == "accepted"' >/dev/null
    scripts/mindectl query desktop --json >"$out/foreground-after"
    cmp "$out/foreground" "$out/foreground-after"
    [ "$(scripts/mindectl eval '(wm-pointer-position)')" = "$before_pos" ]
    [ "$(nested_wayland timeout 5 wl-paste --no-newline)" = 'keep this' ]
    echo 'ok - four click modes, hidden GTK text verified, foreground seat and clipboard unchanged'
}
