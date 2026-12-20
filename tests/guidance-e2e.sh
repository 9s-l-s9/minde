#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Each client reports its own button events without an accessibility API.
set -eu
cd "$(dirname "$0")/.."
. tests/lib/nested-compositor.sh
nested_output_directory "${MINDE_GUIDANCE_OUT:-}" guidance-e2e
native='' x11=''
cleanup() {
    [ -z "$native" ] || kill "$native" 2>/dev/null || true
    [ -z "$x11" ] || kill "$x11" 2>/dev/null || true
    nested_stop
}
nested_install_cleanup cleanup
nested_start "$OUT" "${MINDE_GUIDANCE_DISPLAY:-:284}"
wm() { scripts/mindectl eval "$1"; }
check() {
    actual=$(wm "$1")
    [ "$actual" = '#t' ] || {
        echo "error: $1 returned $actual" >&2
        wm '(list (focused-window-id) (map wm-window-geometry (all-window-ids)))' >&2
        exit 1
    }
}
pixel() {
    convert "$OUT/$1.png" -format "%[hex:p{$2,$3}]" info:
}
picture() { nested_wayland timeout 10 grim "$OUT/$1.png"; }
# shellcheck disable=SC2016
reader='stty raw -echo; printf "\033[?1000h\033[?1006h"; cat >"$1"'
nested_wayland_exec foot -o resize-by-cells=no -o resize-keep-grid=no \
    --title tests.scm --app-id editor sh -c "$reader" sh "$OUT/native" \
    >"$OUT/foot.log" 2>&1 &
native=$!
nested_wait_for_window_after 0 15
xd=$(wm '(caddr (wm-runtime-info))')
# shellcheck disable=SC2046
gcc -Wall -Wextra -Werror tests/clients/x11-fullscreen.c \
    $(pkg-config --cflags --libs x11) -o "$OUT/x11-client"
mkfifo "$NESTED_RT/commands"
exec 3<>"$NESTED_RT/commands"
env DISPLAY=":$xd" "$OUT/x11-client" normal math.scm <&3 >"$OUT/x11" 2>&1 &
x11=$!
nested_wait_for_window_after 1 15
xdotool search --name Smithay windowfocus
wm "(apply-layout-spec! '(hsplit 1/2 leaf leaf))" >/dev/null
sleep 0.5
check '(begin
  (define (target id text)
    (let ((g (wm-window-geometry id)))
      (list id (+ 140 (car g)) (+ 150 (cadr g)) 100 50 text)))
  (define (seat) (list (focused-window-id) (wm-pointer-position)))
  (define seat-before (seat))
  (define native-mark (target 0 "Select the sun"))
  (define x11-mark (target 1 "Choose yellow"))
  (define a (wm-show-hints (list native-mark) 20000))
  (define b (wm-show-hints (list x11-mark) 20000))
  (and a b (equal? seat-before (seat)) (not (= a b))))'
nx=$(wm '(cadr native-mark)') ny=$(wm '(caddr native-mark)')
xx=$(wm '(cadr x11-mark)') xy=$(wm '(caddr x11-mark)')
picture both
[ "$(pixel both "$nx" "$ny")" = FFCA3E ]
[ "$(pixel both "$xx" "$xy")" = FFCA3E ]
check '(and (not (wm-show-hints (list native-mark (target 1 "")) 2000 a))
            (not (wm-show-hints (list native-mark) 0))
            (not (wm-show-hints (list native-mark) 60001))
            (not (wm-show-hints (list (cons 1 (cdr native-mark))) 500))
            (not (wm-show-hints (list (target 1 99)) 500))
            (not (wm-show-hints (circular-list native-mark) 500))
            (wm-hints-active? a) (wm-hints-active? b)
            (equal? seat-before (seat)))'
[ ! -s "$OUT/native" ]
if grep -q '^click ' "$OUT/x11"; then exit 1; fi
# Click directly on the painted line. The application must see the same
# button and cell with and without the mark.
reports() {
    if [ "$1" = native ]; then
        grep -aoE '\[<0;[0-9]+;[0-9]+M' "$OUT/native" || :
    else
        grep '^click 1 ' "$OUT/x11" || :
    fi
}
click() {
    # Cross the surface boundary, then move inside it. A single XTest warp
    # can leave Xwayland at the previous global position until local motion.
    xdotool mousemove "$(($1 + 40))" "$2" sleep 0.1 mousemove "$1" "$2" sleep 0.1 click 1
    attempt=0
    until [ "$(reports "$3" | wc -l)" -eq "$5" ]; do
        attempt=$((attempt + 1))
        [ "$attempt" -lt 30 ] || { echo "error: missing $3 click" >&2; exit 1; }
        sleep 0.1
    done
    check "(eqv? (focused-window-id) $4)"
}
click "$nx" "$ny" native 0 1
click "$xx" "$xy" x11 1 1
check '(begin (define after-click (seat))
  (and (wm-dismiss-hints a) (not (wm-dismiss-hints a))
       (wm-hints-active? b) (equal? after-click (seat))))'
picture one
[ "$(pixel one "$nx" "$ny")" != FFCA3E ]
[ "$(pixel one "$xx" "$xy")" = FFCA3E ]
check '(wm-dismiss-hints b)'
picture none
[ "$(pixel none "$xx" "$xy")" != FFCA3E ]
click "$nx" "$ny" native 0 2
click "$xx" "$xy" x11 1 2
for client in native x11; do
    [ "$(reports "$client" | sort -u | wc -l)" -eq 1 ]
done
echo 'ok - both clients receive the same clicks through independent hints'
# fselect keeps an independent set of generation-guarded frame labels.
# Its first label starts eight pixels inside the first frame.
check '(begin (define labels (show-frame-overlays!)) (integer? labels))'
picture labelled
label=$(pixel labelled 9 9)
[ "$label" != "$(pixel none 9 9)" ]
check '(begin
  (define old (wm-show-hints (list native-mark) 250))
  (define new (wm-show-hints (list native-mark x11-mark) 10000 old))
  (define brief (wm-show-hints (list x11-mark) 250))
  (and old new brief (not (= old new)) (not (wm-dismiss-hints old))))'
sleep 0.5
check '(and (wm-hints-active? new) (not (wm-hints-active? brief))
            (not (wm-show-hints (list native-mark) 2000 old)))'
picture replaced
[ "$(pixel replaced 9 9)" = "$label" ]
[ "$(pixel replaced "$nx" "$ny")" = FFCA3E ]
check '(begin (clear-frame-overlays! labels) (wm-hints-active? new))'
picture unlabelled
[ "$(pixel unlabelled 9 9)" = "$(pixel none 9 9)" ]
[ "$(pixel unlabelled "$nx" "$ny")" = FFCA3E ]
echo 'ok - replacing and expiring hints preserve frame labels and clearing labels preserves hints'
wm "(float-window! 1 '(100 100 540 400))" >/dev/null
sleep 0.4
check '(and (not (wm-hints-active? new))
            (integer? (wm-show-hints (list (target 1 "Floating")) 10000)))'
picture floating
[ "$(pixel floating 240 250)" = FFCA3E ]
check '(begin (define covered (wm-show-hints (list native-mark) 10000))
              (integer? covered))'
# Cover only the bottom right corner of the native target.
wm "(begin (set-float-geometry! 1 (list $((nx + 90)) $((ny + 40)) 320 340))
           (sync-frames!))" >/dev/null
sleep 0.3
check '(not (wm-hints-active? covered))'
wm '(fullscreen!)' >/dev/null
sleep 0.4
check '(begin (define full (wm-show-hints (list (target 1 "Fullscreen")) 10000))
              (and full (eqv? (fullscreen-window) 1)))'
picture fullscreen
[ "$(pixel fullscreen 140 150)" = FFCA3E ]
check '(begin (switch-to-group! 1)
              (and (not (focused-window-id))
                   (begin (switch-to-group! 0) (eqv? (focused-window-id) 1))))'
check '(not (wm-hints-active? full))'
sleep 0.4
check '(begin (define last (wm-show-hints (list (target 1 "Close")) 10000))
              (and last (not (wm-hints-active? full))))'
printf 'quit\n' >&3
wait "$x11" || true
x11=''
sleep 0.4
check '(not (wm-hints-active? last))'
echo 'ok - expiry, replacement, floating, fullscreen, group change and unmap'

# The target is global and logical. At scale 1.5 its physical extent is
# [150,300) x [120,210). Avoid the outermost pixels as grim resamples
# a fractional logical output size when stitching the capture.
wm '(collapse-to-one-frame!)' >/dev/null
sleep 0.3
check '(begin (define previous (wm-show-hints (list (target 0 "Before")) 10000))
              (integer? previous))'
nested_wayland timeout 10 wlr-randr --output winit --pos -200,120 --scale 1.5
sleep 0.5
check '(begin
  (define scaled (wm-show-hints (list (list 0 -100 200 100 60 "Scaled")) 10000))
  (and (not (wm-hints-active? previous)) (integer? scaled)))'
nested_wayland timeout 10 grim -o winit -s 1.5 "$OUT/scaled.png"
[ "$(pixel scaled 151 121)" = FFCA3E ]
[ "$(pixel scaled 298 208)" = FFCA3E ]
[ "$(pixel scaled 301 208)" != FFCA3E ]
[ "$(pixel scaled 298 211)" != FFCA3E ]
check '(and (wm-hints-shown? scaled) (wm-dismiss-hints scaled))'
echo 'ok - guidance follows the output origin and fractional scale'
