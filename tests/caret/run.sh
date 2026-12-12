#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
cd "$(dirname "$0")/../.."
. tests/lib/nested-compositor.sh
nested_output_directory "${OUT:-}" caret keep
echo "Results in $OUT"
: >"$OUT/samples"
unset WAYLAND_SOCKET WAYLAND_DEBUG
if [ -n "${MINDE_NESTED_PACKAGE:-}" ] && [ -n "${GUIX_ENVIRONMENT:-}" ]; then
    export MINDE_NESTED_LIBRARY_PATH="${MINDE_NESTED_LIBRARY_PATH:-$GUIX_ENVIRONMENT/lib}"
fi
kind=${1:-foot}
cross=0
if [ "$kind" = cross ]; then
    kind=zen
    cross=1
    export MINDE_CARET_TRAIL=1
fi
if [ "$kind" = zen ] && command -v gtk-query-immodules-3.0 >/dev/null; then
    module="${CARET_GTK_MODULE:-$(pkg-config --variable=libdir gtk+-3.0)/gtk-3.0/3.0.0/immodules/im-wayland.so}"
    gtk-query-immodules-3.0 "$module" >"$OUT/im.cache"
    grep -q '^"wayland"' "$OUT/im.cache"
    export GUIX_GTK3_IM_MODULE_FILE="$OUT/im.cache" GTK_IM_MODULE_FILE="$OUT/im.cache"
fi
probe='' app='' recorder='' terminal=''
cleanup() {
    if [ -n "$app" ]; then kill -TERM -- "-$app" 2>/dev/null || true; sleep .4; fi
    for p in "$app" "$probe" "$recorder" "$terminal"; do
        if [ -n "$p" ]; then kill "$p" 2>/dev/null || true; wait "$p" || true; fi
    done
    nested_stop
}
nested_install_cleanup cleanup
nested_start "$OUT" "${CARET_DISPLAY:-:104}" || exit 1
if [ "${MINDE_CARET_TRAIL:-0}" != 1 ]; then
    for dir in vendor/wayland-protocols-misc "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/wayland-protocols-misc-*; do
        xml="$dir/protocols/input-method-unstable-v2.xml"
        [ ! -f "$xml" ] || break
    done
    wayland-scanner client-header "$xml" "$OUT/im.h"
    wayland-scanner private-code "$xml" "$OUT/im.c"
    gcc -Wall -Werror -I"$OUT" tests/caret/probe.c "$OUT/im.c" -o "$OUT/probe" $(pkg-config --cflags --libs wayland-client)
    nested_wayland_exec env MINDE_CARET_TEST_RUNTIME="$NESTED_RT" "$OUT/probe" >"$OUT/rects" 2>"$OUT/probe.err" &
    probe=$!
    attempt=0
    until grep -qx ready "$OUT/rects"; do
        kill -0 "$probe"
        attempt=$((attempt+1))
        [ "$attempt" -le 50 ] || exit 1
        sleep .1
    done
fi
keys="start Home End Left Tab End Tab"
case "$kind" in
    foot) keys="start Home End Left"
        set -- foot bash --noprofile --norc -c 'read -e -i "Minde caret test" -t 25 line' ;;
    chromium) set -- chromium --ozone-platform=wayland --enable-wayland-ime --wayland-text-input-version=3 --no-first-run --disable-background-networking --disable-sync --user-data-dir="$NESTED_RT/profile" "file://$PWD/tests/caret/page.html" ;;
    zen) mkdir "$NESTED_RT/profile";
        echo 'user_pref("zen.welcome-screen.seen", true);' >"$NESTED_RT/profile/user.js"
        set -- zen -no-remote -profile "$NESTED_RT/profile" "file://$PWD/tests/caret/page.html" ;;
    *) exit 2 ;;
esac
nested_wayland_exec env -u LD_LIBRARY_PATH GTK_IM_MODULE=wayland MOZ_ENABLE_WAYLAND=1 GIO_USE_VFS=local setsid dbus-run-session -- "$@" >"$OUT/app.log" 2>&1 &
app=$!
nested_wait_for_window_after 0 20
sleep 2
if [ "${MINDE_CARET_TRAIL:-0}" = 1 ]; then
    DISPLAY="$NESTED_DISPLAY" timeout 5 xdotool search --sync --name Smithay windowfocus
    if [ "$cross" = 1 ]; then
        scripts/mindectl eval '(begin (split-frame-horizontal!) (focus-next-frame!))' >/dev/null
        nested_wayland_exec foot -f 'DejaVu Sans Mono:size=14' bash --noprofile --norc -c \
            'printf "\n\n\n\n\n\n"; read -e -i "Foot  |  window to window" -t 40 line' \
            >"$OUT/foot.log" 2>&1 &
        terminal=$!
        nested_wait_for_window_after 1 12
        sleep 1
        scripts/mindectl eval '(map (lambda (id) (list (window-app-id id) (wm-window-geometry id))) (all-window-ids))'
    fi
    # The compositor draws the trail itself. No input method is attached.
    set -- -D
    if [ "$cross" = 1 ]; then set -- -D -g "0,0 1280x320"; fi
    nested_wayland_exec wf-recorder "$@" -y -c libx264rgb -p threads=1 -p preset=ultrafast \
        -p crf=0 -f "$OUT/trail.mkv" >"$OUT/record.log" 2>&1 &
    recorder=$!
    if [ "$cross" = 1 ]; then sleep 1.6; else sleep .6; fi
    keys="Home End Home End Left Home Edit Tab End Home Tab"
    if [ "$kind" = foot ]; then keys="Home End Home End Left"; fi
    if [ "$cross" = 1 ]; then keys="Switch Switch Switch Switch"; fi
    for key in $keys; do
        if [ "$key" = Switch ]; then
            scripts/mindectl eval '(begin (focus-next-frame!) (window-app-id (focused-window-id)))' | tee -a "$OUT/samples"
            sleep .8
        elif [ "$key" = Edit ]; then
            # One request, no idle wait for animation before the keystroke.
            scripts/mindectl eval '(begin (wm-send-key 0 "End") (wm-send-key 0 "x"))' >/dev/null
            sleep .53
            scripts/mindectl eval '(window-title (focused-window-id))' | grep -q 'Minde edit OK'
            echo "Immediate edit landed at End"
        else
            # Exercise physical key timing on the private Xvfb display.
            # The Edit case above deliberately uses zero key dwell instead.
            if [ "${CARET_DWELL:-1}" = 1 ]; then
                kill -0 "$NESTED_XVFB_PID"
                DISPLAY="$NESTED_DISPLAY" xdotool keydown "$key" sleep 0.085 keyup "$key"
            else
                scripts/mindectl eval "(wm-send-key 0 \"$key\")" >/dev/null
            fi
            sleep .53
        fi
    done
    kill -INT "$recorder"
    wait "$recorder"
    recorder=''
    exit 0
fi
i=0
for key in $keys; do
    if [ "$key" != start ]; then
        scripts/mindectl eval "(wm-send-key 0 \"$key\")" >/dev/null
    fi
    sleep .35
    nested_wayland timeout 4 grim "$OUT/$i-$key.png"
    # Confirm the popup actually reached the screen, independently of the log.
    box=$(convert -quiet "$OUT/$i-$key.png" -alpha off -fill black +opaque '#00eac5' \
        -trim -format '%wx%h%O' info:)
    case "$box" in 3x16+*) ;; *) box=absent ;; esac
    echo "$i $key $(tail -1 "$OUT/rects") marker=$box" | tee -a "$OUT/samples"
    if [ "$i" = 6 ] && [ "$box" != absent ]; then
        echo "Warning: marker visible in empty password field" >&2
    fi
    i=$((i+1))
done
grep -q '^rect ' "$OUT/rects"
[ "$(grep -o 'marker=3x16+.*' "$OUT/samples" | sort -u | wc -l)" -ge 2 ]
