#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build inside the usual Guix development shell with dbus, glib, pipewire,
# wireplumber, xdg-desktop-portal and xdg-desktop-portal-wlr also installed.
set -eu
cd "$(dirname "$0")/.."
. tests/lib/nested-compositor.sh

if [ "${1:-}" = --private ]; then
    # dbus-run-session inherited neither Wayland display nor desktop. This
    # mimics a login where the user service manager started before Minde.
    [ -n "${MINDE_PRIVATE_PORTAL_TEST:-}" ]
    [ "$XDG_RUNTIME_DIR" = "$MINDE_PRIVATE_PORTAL_TEST" ]
    export WAYLAND_DISPLAY="$TEST_SOCKET" NESTED_WAYLAND_DISPLAY="$TEST_SOCKET" XDG_CURRENT_DESKTOP=minde:wlroots
    "$NESTED_PROTOCOL_CLIENT" portal-publish
    broker='' client='' browser='' picker=''
    # shellcheck disable=SC2317 # EXIT trap
    cleanup() {
        for pid in "$picker" "$browser" "$client" "$broker"; do
            [ -z "$pid" ] || kill "$pid" 2>/dev/null || true
        done
        wait || true
    }
    trap cleanup EXIT
    # shellcheck disable=SC2016 # Expanded by the child
    timeout 6 sh -c 'until [ -S "$XDG_RUNTIME_DIR/pipewire-0" ]; do sleep .1; done'
    # Only link test streams. Do not manage the host sound card or cameras.
    wireplumber -p policy >"$TEST_LOG/wireplumber.log" 2>&1 &
    broker=$!
    "$NESTED_PROTOCOL_CLIENT" portal-pattern >"$TEST_LOG/fixture.log" 2>&1 &
    client=$!
    timeout 8 sh -c 'until mindectl query windows --json | grep -q "Minde portal pattern"; do sleep .1; done'
    windows=$(mindectl query windows --json)
    pattern=$(printf '%s' "$windows" | jq -er '.windows[] | select(.title == "Minde portal pattern" and .focused) | .id')
    slide=$(printf '%s' "$windows" | jq -er '.windows[] | select(.title == "Minde blue slide") | .id')
    mindectl eval '(share-frame!)' | grep -qx '#t'
    mindectl doctor screencast
    if [ -n "${MINDE_PORTAL_WLR:-}" ]; then
        # Verify the activated binary. The bus can have several service files.
        backend_pid=$(busctl --user call org.freedesktop.DBus /org/freedesktop/DBus \
            org.freedesktop.DBus GetConnectionUnixProcessID s org.freedesktop.impl.portal.desktop.wlr)
        backend=$(readlink -f "/proc/${backend_pid#u }/exe")
        echo "Portal backend $backend"
        [ "$backend" = "$(readlink -f "$MINDE_PORTAL_WLR/libexec/xdg-desktop-portal-wlr")" ]
    fi
    export G_DEBUG=fatal-criticals
    : >"$XDG_RUNTIME_DIR/source"
    # Fuzzel may still be loading fonts when the first request arrives.
    # Wait for this chooser's keyboard focus before sending any input.
    picker_input() {
        : >"$XDG_RUNTIME_DIR/fuzzel.log"
        (
            tries=0
            until grep -Eq 'wl_keyboard[@#][0-9]+\.enter\(' "$XDG_RUNTIME_DIR/fuzzel.log"; do
                tries=$((tries+1))
                if [ "$tries" -ge 100 ]; then
                    echo "Fuzzel did not receive keyboard focus" >&2
                    tail -n 10 "$XDG_RUNTIME_DIR/fuzzel.log" >&2
                    exit 1
                fi
                sleep .05
            done
            if [ -z "$1" ]; then
                wtype -k Escape
            else
                wtype "$1"
                sleep .3
                wtype -k Return
            fi
        ) &
        picker=$!
    }
    wait_picker() {
        if [ -n "$picker" ]; then
            wait "$picker"
            picker=''
        fi
    }
    if [ "$MINDE_PORTAL_PICKER" = fuzzel ]; then
        picker_input ""
    fi
    timeout 15 "$TEST_LOG/receiver" cancel
    wait_picker
    # Allow the portal to unpublish the stream asynchronously. Test browser
    # release before terminating the browser, which could hide leaked tracks.
    wait_video_closed() {
        retry=0
        while :; do
            timeout 3 pw-dump >"$TEST_LOG/nodes.json"
            if jq -e 'all(.[] | select(.type == "PipeWire:Interface:Node");
                       (.info.props["media.class"] // "") | contains("Video") | not)' \
                "$TEST_LOG/nodes.json" >/dev/null; then return; fi
            retry=$((retry+1))
            [ "$retry" -lt 20 ] || { echo "leaked video node" >&2; exit 1; }
            sleep .1
        done
    }
    cycle=0
    while [ "$cycle" -lt "${MINDE_PORTAL_CYCLES:-1}" ]; do
        for match in 'Monitor: ' 'Window: Minde portal pattern (' 'Window: Minde Frame (live) ('; do
            printf '%s\n' "$match" >"$XDG_RUNTIME_DIR/source"
            case $match in Monitor*) type=1 ;; *) type=2 ;; esac
            if [ "$MINDE_PORTAL_PICKER" = fuzzel ]; then
                case $match in
                    Monitor*) search=Monitor ;;
                    *pattern*) search=pattern ;;
                    *) search="Minde Frame" ;;
                esac
                picker_input "$search"
            fi
            case $match in
                *Frame*) timeout "$((20 + 10 * ${MINDE_PORTAL_RESIZES:-1} + ${MINDE_PORTAL_SOAK_SECONDS:-0}))" \
                    "$TEST_LOG/receiver" frame "$pattern" "$slide" ;;
                *) timeout 15 "$TEST_LOG/receiver" "$type" ;;
            esac
            wait_picker
            wait_video_closed
        done
        cycle=$((cycle + 1))
    done
    case ${MINDE_PORTAL_OBS:-0} in
        0) ;;
        1|frame|monitor)
            sh tests/lib/obs-screencast.sh "$pattern" "$slide"
            wait_video_closed
            ;;
        *) echo "Unsupported MINDE_PORTAL_OBS" >&2; exit 2 ;;
    esac
    if [ -n "${MINDE_PORTAL_BROWSER:-}" ]; then
        source_kind=${MINDE_PORTAL_BROWSER_SOURCE:-window}
        case $source_kind in
            window) match='Window: Minde portal pattern (' ;;
            frame) match='Window: Minde Frame (live) (' ;;
            monitor) match='Monitor: ' ;;
            *) echo "Unsupported MINDE_PORTAL_BROWSER_SOURCE" >&2; exit 2 ;;
        esac
        printf '%s\n' "$match" >"$XDG_RUNTIME_DIR/source"
        receiver_url="file://$PWD/tests/screencast.html#$source_kind"
        export XDG_SESSION_TYPE=wayland
        # A development shell may need an explicit search path for WebRTC.
        # Set the override to an empty string to test a packaged launcher
        # without either this helper or the compositor's LD_LIBRARY_PATH.
        pipewire_lib=${MINDE_PORTAL_BROWSER_LIB-"$(dirname "$(readlink -f "$(command -v pipewire)")")/../lib"}
        case $MINDE_PORTAL_BROWSER in
        chromium|google-chrome|google-chrome-beta)
            set -- --disable-gpu
            if [ "${MINDE_SCREENCAST_DMABUF:-0}" = 1 ]; then set --; fi
            LD_LIBRARY_PATH="$pipewire_lib" "$MINDE_PORTAL_BROWSER" --ozone-platform=wayland \
                --proxy-server=http://127.0.0.1:1 --user-data-dir="$XDG_RUNTIME_DIR/profile" \
                --disable-background-networking "$@" --disable-sync --no-first-run \
                --no-default-browser-check --lang=en-US --webrtc-ip-handling-policy=default \
                "$receiver_url" >"$TEST_LOG/browser.log" 2>&1 &
            ;;
        firefox|zen)
            mkdir -p "$XDG_RUNTIME_DIR/profile"
            cat >"$XDG_RUNTIME_DIR/profile/user.js" <<'PREF'
user_pref("browser.shell.checkDefaultBrowser",false);
user_pref("browser.aboutwelcome.enabled",false);
user_pref("browser.startup.homepage_override.mstone","ignore");
user_pref("browser.startup.firstrunSkipsHomepage",false);
user_pref("zen.welcome-screen.seen",true);
user_pref("zen.welcome-screen.enabled",false);
user_pref("datareporting.policy.dataSubmissionEnabled",false);
user_pref("toolkit.telemetry.enabled",false);
user_pref("network.captive-portal-service.enabled",false);
user_pref("app.update.auto",false);
user_pref("browser.newtabpage.enabled",false);
user_pref("browser.startup.page",0);
user_pref("media.webrtc.camera.allow-pipewire",false);
user_pref("dom.webnotifications.enabled",false);
user_pref("media.peerconnection.ice.loopback",true);
user_pref("media.peerconnection.ice.no_host",false);
user_pref("network.proxy.type",1);
user_pref("network.proxy.http","127.0.0.1");
user_pref("network.proxy.http_port",1);
user_pref("network.proxy.ssl","127.0.0.1");
user_pref("network.proxy.ssl_port",1);
PREF
            LD_LIBRARY_PATH="$pipewire_lib" MOZ_ENABLE_WAYLAND=1 MOZ_CRASHREPORTER_DISABLE=1 \
                "$MINDE_PORTAL_BROWSER" --no-remote --profile "$XDG_RUNTIME_DIR/profile" \
                "$receiver_url" >"$TEST_LOG/browser.log" 2>&1 &
            ;;
        *) echo "Unsupported MINDE_PORTAL_BROWSER" >&2; exit 2 ;;
        esac
        browser=$!
        echo "Browser launcher $(command -v "$MINDE_PORTAL_BROWSER"), test library path ${pipewire_lib:-<empty>}"
        wait_title() {
            count=0
            until mindectl query windows --json >"$TEST_LOG/windows.json" &&
                grep -Fq "$1" "$TEST_LOG/windows.json"; do
                kill -0 "$browser" || return 1
                count=$((count+1))
                if [ "$count" -gt 45 ]; then
                    mindectl query windows --json
                    grim "$TEST_LOG/nested.png"
                    return 1
                fi
                sleep .2
            done
            jq -r --arg expected "$1" '.windows[].title | select(contains($expected))' \
                "$TEST_LOG/windows.json" >>"$TEST_LOG/browser-stages.log"
        }
        wait_title 'Minde pattern ready'
        receiver_id=$(jq -er '.windows[] | select(.title | contains("Minde pattern ready")) | .id' \
            "$TEST_LOG/windows.json")
        # Keep the receiving browser out of the tiled frame being shared.
        # The picker coordinates depend on the original window geometry.
        if [ "$source_kind" = frame ]; then
            mindectl eval "(begin (float-window! $receiver_id '(3 3 1274 794))
                (focus-window-by-id! $pattern) (focus-window-by-id! $receiver_id))" | grep -qx '#t'
        fi
        sleep .8
        wtype -k Return
        if [ "$MINDE_PORTAL_BROWSER" = zen ] || [ "$MINDE_PORTAL_BROWSER" = firefox ]; then
            # The permission dialog can appear several seconds after the
            # keypress. Wait for the blue enabled Allow button on the nested
            # desktop. Sample its left padding, away from the white label.
            case $MINDE_PORTAL_BROWSER in
                firefox) allow_x=658 allow_y=211 ;;
                zen) allow_x=560 allow_y=214 ;;
            esac
            count=0
            until grim -g "$((allow_x-25)),$allow_y 1x1" -t ppm - |
                tail -c 3 | od -An -tu1 |
                awk 'NF == 3 && $3 > 100 && $3 - $1 > 65 && $3 - $2 > 35 { blue=1 }
                     END { exit !blue }'; do
                kill -0 "$browser" || exit 1
                count=$((count+1))
                if [ "$count" -gt 40 ]; then
                    echo "Browser permission button did not become ready" >&2
                    grim "$TEST_LOG/nested.png"
                    exit 1
                fi
                sleep .3
            done
            xdotool mousemove "$allow_x" "$allow_y" sleep .5 click 1
        else
            sleep 1
            # Chromium 147, English picker at the nested X server's fixed 1280x800.
            # This test is opt-in because Chromium can change the dialog layout.
            # Window and Entire Screen issue different portal type masks.
            if [ "$source_kind" = monitor ]; then tab_x=820; else tab_x=640; fi
            xdotool mousemove "$tab_x" 181 click 1
            sleep 1
            xdotool mousemove 880 583 click 1
            sleep 1
            mindectl query windows --json >"$TEST_LOG/windows.json"
            jq -e --argjson id "$receiver_id" 'any(.windows[]; .id == $id and .visible)' \
                "$TEST_LOG/windows.json" >/dev/null
        fi
        case $source_kind in
            frame)
                wait_title 'Minde frame moving'
                mindectl eval "(focus-window-by-id! $slide)" | grep -qx '#t'
                wait_title 'Minde frame blue'
                mindectl eval '(begin (clear-current-frame!) #t)' | grep -qx '#t'
                wait_title 'Minde frame empty'
                mindectl eval "(focus-window-by-id! $pattern)" | grep -qx '#t'
                ;;
            monitor)
                wait_title 'Minde monitor streaming'
                # The left part of the desktop shows the moving pattern.
                # On the right the browser itself must be visible as well.
                mindectl eval "(begin (float-window! $receiver_id '(560 40 700 700))
                    (focus-window-by-id! $pattern) (focus-window-by-id! $receiver_id))" | grep -qx '#t'
                ;;
        esac
        wait_title 'Minde pattern received'
        wait_video_closed
        echo "ok - $MINDE_PORTAL_BROWSER decoded $source_kind over WebRTC"
    fi
    exit 0
fi

nested_output_directory "${MINDE_SCREENCAST_E2E_OUT:-}" screencast-e2e
mkdir -p "$OUT"
case ${MINDE_PORTAL_RESIZES-1} in
    [1-9]|[1-9][0-9]|100) ;;
    *) echo "MINDE_PORTAL_RESIZES must be between 1 and 100" >&2; exit 2 ;;
esac
case ${MINDE_PORTAL_SOAK_SECONDS-0} in
    ''|*[!0-9]*|0?*|??????*) echo "Invalid MINDE_PORTAL_SOAK_SECONDS" >&2; exit 2 ;;
esac
if [ "${MINDE_PORTAL_SOAK_SECONDS:-0}" -gt 86400 ]; then
    echo "MINDE_PORTAL_SOAK_SECONDS must be between 0 and 86400" >&2
    exit 2
fi
pipe=''
# shellcheck disable=SC2317 # nested exit trap
stop_test() {
    if [ -n "$pipe" ]; then
        kill "$pipe" 2>/dev/null || true
        wait "$pipe" || true
    fi
    nested_stop
}
nested_install_cleanup stop_test
# shellcheck disable=SC2046
gcc -Wall -Werror tests/clients/portal.c -o "$OUT/receiver" \
    $(pkg-config --cflags --libs gio-unix-2.0 libpipewire-0.3)
unset DBUS_SESSION_BUS_ADDRESS DBUS_STARTER_ADDRESS DBUS_STARTER_BUS_TYPE XDG_CURRENT_DESKTOP \
    PIPEWIRE_REMOTE PIPEWIRE_RUNTIME_DIR PIPEWIRE_CORE WAYLAND_SOCKET MINDE_STATUS_PATH \
    XDG_DESKTOP_PORTAL_DIR XDG_DESKTOP_PORTAL_CONFIG_DIR PIPEWIRE_CONFIG_DIR \
    WIREPLUMBER_CONFIG_DIR DBUS_SESSION_BUS_PID DBUS_SESSION_BUS_WINDOWID
export GIO_USE_VFS=local MINDE_TEST_PROTOCOLS=1 LP_NUM_THREADS=1
unset MINDE_WINIT_DMABUF
case ${MINDE_SCREENCAST_DMABUF:-0} in
    0) ;;
    1)
        [ -n "${MINDE_SCREENCAST_GPU:-}" ] || {
            echo "DMA-BUF testing requires MINDE_SCREENCAST_GPU" >&2
            exit 2
        }
        export MINDE_WINIT_DMABUF=1 MINDE_NESTED_LOG_DIRECTIVES=minde::capture_transfer=trace
        export MINDE_PORTAL_FPS="${MINDE_PORTAL_FPS:-30}"
        ;;
    *) echo "Invalid MINDE_SCREENCAST_DMABUF" >&2; exit 2 ;;
esac
if [ -n "${MINDE_SCREENCAST_GPU:-}" ]; then
    unset LIBGL_ALWAYS_SOFTWARE GALLIUM_DRIVER
else
    export LIBGL_ALWAYS_SOFTWARE=1
fi
if [ -n "${GUIX_ENVIRONMENT:-}" ]; then
    export XDG_DATA_DIRS="$GUIX_ENVIRONMENT/share${XDG_DATA_DIRS:+:$XDG_DATA_DIRS}"
fi
if [ -n "${MINDE_PORTAL_WLR:-}" ]; then
    export XDG_DATA_DIRS="$MINDE_PORTAL_WLR/share${XDG_DATA_DIRS:+:$XDG_DATA_DIRS}"
fi
nested_start "$OUT" "${MINDE_SCREENCAST_E2E_DISPLAY:-:116}" "${MINDE_SCREENCAST_GPU:-}"
if [ -n "${MINDE_SCREENCAST_GPU:-}" ]; then
    gpu_before=$(nested_gpu_time "$MINDE_SCREENCAST_GPU")
fi
# shellcheck disable=SC2031 # Explicitly enter the nested client environment
export HOME="$NESTED_RT/home" XDG_CACHE_HOME="$NESTED_RT/cache" XDG_CONFIG_HOME="$NESTED_RT/config"
# shellcheck disable=SC2031
export XDG_STATE_HOME="$NESTED_RT/state" XDG_DATA_HOME="$NESTED_RT/data"
export TEST_LOG="$OUT" TEST_SOCKET="$NESTED_WAYLAND_DISPLAY" MINDE_PRIVATE_PORTAL_TEST="$NESTED_RT"
mkdir -p "$XDG_CONFIG_HOME/xdg-desktop-portal" "$XDG_CONFIG_HOME/xdg-desktop-portal-wlr"
if [ -n "${MINDE_NESTED_PACKAGE:-}" ]; then
    ctl_dir=$MINDE_NESTED_PACKAGE/bin
    routes=$MINDE_NESTED_PACKAGE/share/xdg-desktop-portal/minde-portals.conf
    [ -s "$routes" ] || { echo "Missing portal routing in $MINDE_NESTED_PACKAGE" >&2; exit 1; }
    export XDG_DATA_DIRS="$MINDE_NESTED_PACKAGE/share${XDG_DATA_DIRS:+:$XDG_DATA_DIRS}"
else
    ctl_dir=$PWD/scripts
    printf '%s\n' '[preferred]' 'org.freedesktop.impl.portal.ScreenCast=wlr' \
        'org.freedesktop.impl.portal.Screenshot=wlr' >"$XDG_CONFIG_HOME/xdg-desktop-portal/minde-portals.conf"
fi
[ -x "$ctl_dir/mindectl" ] || exit 1
export PATH="$ctl_dir:$PATH"
echo "Control client $(command -v mindectl)"
export MINDE_PORTAL_PICKER="${MINDE_PORTAL_PICKER:-automatic}"
case $MINDE_PORTAL_PICKER in
    automatic)
        # shellcheck disable=SC2016 # Expanded by the portal when it runs the chooser.
        chooser='grep -F -m1 -f "$XDG_RUNTIME_DIR/source"' ;;
    fuzzel)
        if [ -n "${MINDE_PORTAL_BROWSER:-}" ] || [ "${MINDE_PORTAL_OBS:-0}" != 0 ]; then
            echo "Run the interactive picker separately from client tests" >&2
            exit 2
        fi
        chooser="WAYLAND_DEBUG=client fuzzel --dmenu --only-match --no-run-if-empty --prompt 'Freigabe > ' 2>\"\$XDG_RUNTIME_DIR/fuzzel.log\""
        ;;
    *) echo "Unsupported MINDE_PORTAL_PICKER" >&2; exit 2 ;;
esac
printf '%s\n' '[screencast]' 'chooser_type=dmenu' "chooser_cmd=$chooser" "max_fps=${MINDE_PORTAL_FPS:-15}" \
    >"$XDG_CONFIG_HOME/xdg-desktop-portal-wlr/minde"
# Keep the server up until after the private portal backend disconnects.
DBUS_SESSION_BUS_ADDRESS=disabled: pipewire >"$TEST_LOG/pipewire.log" 2>&1 &
pipe=$!
dbus-run-session -- sh tests/screencast-e2e.sh --private 2>"$OUT/portal.log" || {
    grep -F 'invalid memory type' "$OUT/pipewire.log" >&2 || true
    cat "$OUT/portal.log" >&2
    exit 1
}
if grep -F 'invalid memory type' "$OUT/pipewire.log" >&2; then
    echo "PipeWire rejected a buffer type" >&2
    exit 1
fi
if grep -F '[ERROR] - ext:' "$OUT/portal.log" >&2; then
    echo "Capture backend reported a frame error" >&2
    [ -z "${MINDE_PORTAL_WLR:-}" ] || exit 1
fi
if [ -n "${MINDE_SCREENCAST_GPU:-}" ]; then
    gpu_after=$(nested_gpu_time "$MINDE_SCREENCAST_GPU")
    echo "Minde GPU $MINDE_SCREENCAST_GPU, engine time $gpu_before -> $gpu_after ns"
    [ "$gpu_after" -gt "$gpu_before" ] || {
        echo "No GPU activity verified for the nested compositor" >&2
        exit 1
    }
fi
if [ "${MINDE_SCREENCAST_DMABUF:-0}" = 1 ]; then
    nested_log_has 'DMA-BUF blit' || { echo "Missing DMA-BUF copy" >&2; exit 1; }
fi
