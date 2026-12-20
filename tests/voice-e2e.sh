#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# The same command channel a local dictation client uses, without audio.
set -eu
cd "$(dirname "$0")/.."
. tests/lib/nested-compositor.sh
nested_output_directory "${MINDE_VOICE_OUT:-}" voice-e2e
clients='' paused='' running=''
cleanup() {
    [ -z "$paused" ] || kill -CONT "$paused" 2>/dev/null || true
    for pid in $clients $running; do kill "$pid" 2>/dev/null || true; done
    nested_stop
}
nested_install_cleanup cleanup
nested_start "$OUT" "${MINDE_VOICE_DISPLAY:-:289}"
wm() { scripts/mindectl eval "$1"; }
agent() { scripts/minde-agent "$@"; }
voice() { agent voice "$@"; }
snapshot() { scripts/mindectl query desktop --json; }
step() { voice "$2" --execute --allow 'resize-frame-width!' --utterance "$1" >"$OUT/$1"; }
width() { wm '(caddr (current-frame-rect))'; }
for title in One Two; do
    count=$(nested_window_count)
    nested_wayland_exec foot -o resize-by-cells=no -o resize-keep-grid=no \
        --app-id editor --title "$title" sh -c 'exec sleep 180' >"$OUT/$title.log" 2>&1 &
    client=$!
    clients="$clients $client"
    nested_wait_for_window_after "$count" 15
done
xdotool search --name Smithay windowfocus
wm "(begin (focus-window-by-id! 0) (apply-layout-spec! '(hsplit 1/2 leaf leaf)))" >/dev/null
sleep 0.5
cat >"$OUT/no-provider" <<'PROVIDER'
#!/bin/sh
touch "$PROVIDER_CALLED"
exit 1
PROVIDER
chmod +x "$OUT/no-provider"
export MINDE_CURL="$OUT/no-provider" PROVIDER_CALLED="$OUT/provider-called"
snapshot >"$OUT/initial"
voice 'Etwas breiter' | jq -e '.status == "dry-run" and .width == 672' >/dev/null
voice 'Nächstes Fenster' | jq -e '.status == "dry-run" and .window == 1' >/dev/null
voice 'focus editor' --utterance ambiguous --execute --allow 'focus-window!' |
    jq -e '.status == "abstained" and .reason == "ambiguous"' >/dev/null
voice 'Zurück' | jq -e '.reason == "clarify"' >/dev/null
if voice 'Etwas breiter' --execute --allow 'focus-window!'; then exit 1; fi
if voice 'Etwas breiter' --execute --allow 'resize-frame-width!'; then exit 1; fi
if voice 'Etwas breiter' --provider local; then exit 1; fi
voice '(wm-quit)' --execute --allow 'focus-window!' |
    jq -e '.reason == "unknown-phrase"' >/dev/null
voice "Etwas breiter; touch $OUT/command" --execute --allow 'resize-frame-width!' |
    jq -e '.reason == "unknown-phrase"' >/dev/null
[ ! -e "$OUT/command" ]
snapshot >"$OUT/unchanged"
cmp "$OUT/initial" "$OUT/unchanged"
echo 'ok - dry run, ambiguity, no provider and inert text'

# Delay the second client's configure past the first client's commit.
# The desktop remains responsive while the helper waits for both.
paused=$client
kill -STOP "$paused"
step first 'Etwas breiter.' &
running=$!
for _ in $(seq 1 50); do
    [ "$(width)" -eq 672 ] && break
    sleep 0.05
done
[ "$(width)" -eq 672 ]
sleep 0.35
kill -0 "$running"
[ ! -s "$OUT/first" ]
kill -CONT "$paused"
paused=''
wait "$running"
running=''
jq -e '.status == "applied" and .["follow-up"] and .before == 640 and .width == 672' \
    "$OUT/first" >/dev/null
[ "$(width)" -eq 672 ]
voice 'Etwas breiter' --execute --allow 'resize-frame-width!' --utterance first |
    jq -e '.reason == "duplicate"' >/dev/null
step more 'Noch mehr'
[ "$(width)" -eq 704 ]
step again 'Noch einmal'
[ "$(width)" -eq 736 ]
step undo 'Zurück'
[ "$(width)" -eq 704 ]
jq -s -e 'all(.[]; .status == "applied") and (map(.["request-id"])|unique|length) == 4' \
    "$OUT/first" "$OUT/more" "$OUT/again" "$OUT/undo" >/dev/null
step nohistory 'Noch mehr'
jq -e '.reason == "clarify"' "$OUT/nohistory" >/dev/null
echo 'ok - one step per utterance, undo restores the preceding width'

voice 'Nächstes Fenster!' --execute --allow 'focus-window!' --utterance next |
    jq -e '.status == "applied" and .["focused-window"] == 1' >/dev/null
[ "$(width)" -eq 576 ]
step right 'Etwas breiter'
jq -e '.["follow-up"] and .width == 608' "$OUT/right" >/dev/null
[ "$(width)" -eq 608 ]
snapshot | jq -e 'any(.windows[]; .id == 1 and .focused and .geometry[2] == 602)' >/dev/null
step reverse 'Zurück'
[ "$(width)" -eq 576 ]
step old 'Etwas breiter'
wm '(begin (focus-frame-by-index! 0) (focus-frame-by-index! 1))' >/dev/null
step stale 'Noch mehr'
jq -e '.reason == "stale-state"' "$OUT/stale" >/dev/null
[ "$(width)" -eq 608 ]
step forgotten 'Zurück'
jq -e '.reason == "clarify"' "$OUT/forgotten" >/dev/null
echo 'ok - right frame grew to the left, focus change and return invalidated context'

step recent 'Etwas breiter'
agent stop >/dev/null
step stopped 'Zurück'
jq -e '.reason == "clarify"' "$OUT/stopped" >/dev/null
scripts/mindectl guide point-start '()' --json | jq -e '.status == "waiting"' >/dev/null
step busy 'Etwas breiter'
jq -e '.reason == "mode-busy"' "$OUT/busy" >/dev/null
agent stop >/dev/null
wm "(apply-layout-spec! '(hsplit 89/100 leaf leaf))" >/dev/null
sleep 0.4
step clamp 'Etwas breiter'
jq -e '.width == 1152 and .before > 1120 and .before < 1152' "$OUT/clamp" >/dev/null
step limit 'Noch mehr'
jq -e '.reason == "no-width-step"' "$OUT/limit" >/dev/null
wm "(begin (apply-layout-spec! '(hsplit 11/100 leaf leaf)) (focus-frame-by-index! 1))" >/dev/null
sleep 0.4
step other 'Etwas breiter'
jq -e '.width == 1152 and .before > 1120 and .before < 1152' "$OUT/other" >/dev/null
step back 'Zurück'
[ "$(width)" -eq "$(jq -r '.before' "$OUT/other")" ]
wm "(apply-layout-spec! '(vsplit 1/2 leaf leaf))" >/dev/null
sleep 0.4
step vertical 'Etwas breiter'
jq -e '.reason == "no-width-step"' "$OUT/vertical" >/dev/null
[ ! -e "$PROVIDER_CALLED" ]
echo 'ok - stop, active mode, clamped step, no horizontal ancestor'
