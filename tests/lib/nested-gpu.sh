#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Optional GPU host for nested tests. Keep Sway's socket outside Minde's
# socket search and give it only a headless output, never a physical seat.
nested_start_gpu() {
    case $1 in
        /dev/dri/renderD[0-9][0-9][0-9]) ;;
        *) echo "Expected a DRM render node, got $1" >&2; return 1 ;;
    esac
    [ -c "$1" ] && [ -r "$1" ] && [ -w "$1" ] || return 1
    gpu_rt=$NESTED_RT/host
    mkdir -m 700 "$gpu_rt" || return 1
    printf '%s\n' 'output * mode 1280x800' 'xwayland disable' 'default_border none' \
        >"$gpu_rt/host.conf" || return 1
    unset WAYLAND_DISPLAY WAYLAND_SOCKET DISPLAY SWAYSOCK I3SOCK
    env XDG_RUNTIME_DIR="$gpu_rt" HOME="$gpu_rt" XDG_CACHE_HOME="$gpu_rt/cache" \
        XDG_CONFIG_HOME="$gpu_rt/config" DBUS_SESSION_BUS_ADDRESS=disabled: \
        WLR_BACKENDS=headless WLR_HEADLESS_OUTPUTS=1 WLR_RENDERER=gles2 \
        WLR_RENDER_DRM_DEVICE="$1" sway -d -c "$gpu_rt/host.conf" \
        >"$NESTED_OUT/host.log" 2>&1 &
    NESTED_HOST_PID=$!
    gpu_attempt=0
    while :; do
        kill -0 "$NESTED_HOST_PID" 2>/dev/null || return 1
        for gpu_socket in "$gpu_rt"/wayland-*; do
            [ -S "$gpu_socket" ] || continue
            nested_start_xserver env XDG_RUNTIME_DIR="$gpu_rt" HOME="$gpu_rt" \
                XDG_CACHE_HOME="$gpu_rt/cache" WAYLAND_DISPLAY="${gpu_socket##*/}" \
                Xwayland "$NESTED_DISPLAY" -geometry 1280x800 -nolisten tcp
            return $?
        done
        gpu_attempt=$((gpu_attempt+1))
        [ "$gpu_attempt" -lt 150 ] || return 1
        sleep .1
    done
}

# Verify Minde's own render engine activity. A GPU-accelerated parent
# alone does not exclude a software EGL fallback in the compositor.
nested_gpu_time() {
    for gpu_fd in /proc/"$NESTED_WM_PID"/fd/*; do
        [ "$(readlink "$gpu_fd")" = "$1" ] || continue
        cat "/proc/$NESTED_WM_PID/fdinfo/${gpu_fd##*/}"
    done | awk '
        /^drm-engine-(render|gfx|3D):/ && $3 == "ns" && $2 > peak { peak=$2 }
        END { printf "%.0f\n", peak }'
}
