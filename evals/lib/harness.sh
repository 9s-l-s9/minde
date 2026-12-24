#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Isolated nested Minde lifecycle and black-box agent environment for evals.

# Reuse Minde's shared nested compositor driver.
# shellcheck source=tests/lib/nested-compositor.sh
. "$REPO_ROOT/tests/lib/nested-compositor.sh"

EVAL_TASK_PIDS=''
EVAL_DISPLAY_BASE=${MINDE_EVAL_DISPLAY_BASE:-210}
export EVAL_DISPLAY_BASE

eval_track_pid() {
    EVAL_TASK_PIDS="$EVAL_TASK_PIDS $1"
}

eval_stop_task_pids() {
    for pid in $EVAL_TASK_PIDS; do
        [ -n "$pid" ] || continue
        kill -TERM "-$pid" 2>/dev/null || kill "$pid" 2>/dev/null || true
    done
    sleep 0.2
    for pid in $EVAL_TASK_PIDS; do
        [ -n "$pid" ] || continue
        kill -KILL "-$pid" 2>/dev/null || kill -KILL "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    done
    EVAL_TASK_PIDS=''
}

eval_cleanup() {
    eval_stop_task_pids
    nested_stop
}

# Prebuild debug binaries once so each task does not invoke cargo build.
eval_ensure_built() {
    if [ -n "${MINDE_NESTED_PACKAGE:-}" ]; then
        return 0
    fi
    if [ "${MINDE_EVAL_NO_BUILD:-0}" = 1 ] &&
       [ -x "$REPO_ROOT/target/debug/minde" ] &&
       [ -x "$REPO_ROOT/target/debug/mindectl-ipc" ]; then
        return 0
    fi
    (cd "$REPO_ROOT" && cargo build --bin minde --bin mindectl-ipc)
}

# Start a fresh nested Minde session for one task run.
# Exports:
#   RUN_DIR, RUN_WORKSPACE, RUN_STATE, RUN_TASK_STATE, RUN_BIN, TRACE_FILE
eval_session_start() {
    RUN_DIR=$1
    EVAL_DISPLAY=$2

    RUN_WORKSPACE="$RUN_DIR/workspace"
    RUN_STATE="$RUN_DIR/state"
    RUN_TASK_STATE="$RUN_DIR/task-state"
    RUN_BIN="$RUN_DIR/bin"
    TRACE_FILE="$RUN_STATE/minde/trace.jsonl"

    mkdir -p "$RUN_DIR/compositor" "$RUN_WORKSPACE" "$RUN_STATE/minde" \
        "$RUN_TASK_STATE" "$RUN_BIN"
    install -Dm600 /dev/null "$TRACE_FILE"

    # Keep LD_LIBRARY_PATH and Guile load paths intact when running against a
    # checkout build; clear any inherited MINDE_SCREENSHOT_DIR from the host or
    # a previous task run so the new compositor derives its own directory under
    # NESTED_RT.
    unset MINDE_SCREENSHOT_DIR
    nested_start "$RUN_DIR/compositor" "$EVAL_DISPLAY"

    # Make screenshots work in a deterministic private dir inside NESTED_RT.
    MINDE_SCREENSHOT_DIR="$NESTED_RT/minde/screenshots"
    mkdir -p "$MINDE_SCREENSHOT_DIR"
    chmod 700 "$MINDE_SCREENSHOT_DIR"
    export MINDE_SCREENSHOT_DIR

    # Create black-box CLI shims in RUN_BIN bound strictly to this nested session
    # and this run's trace.jsonl.
    cat >"$RUN_BIN/mindectl" <<EOF
#!/bin/sh
set -eu
export XDG_RUNTIME_DIR='$NESTED_RT'
export XDG_STATE_HOME='$RUN_STATE'
export WAYLAND_DISPLAY='$NESTED_WAYLAND_DISPLAY'
export MINDE_SCREENSHOT_DIR='$MINDE_SCREENSHOT_DIR'
exec '$REPO_ROOT/scripts/mindectl' "\$@"
EOF
    chmod +x "$RUN_BIN/mindectl"

    cat >"$RUN_BIN/minde-agent" <<EOF
#!/bin/sh
set -eu
export XDG_RUNTIME_DIR='$NESTED_RT'
export XDG_STATE_HOME='$RUN_STATE'
export WAYLAND_DISPLAY='$NESTED_WAYLAND_DISPLAY'
export MINDE_SCREENSHOT_DIR='$MINDE_SCREENSHOT_DIR'
exec '$REPO_ROOT/scripts/minde-agent' "\$@"
EOF
    chmod +x "$RUN_BIN/minde-agent"

    # Focus the nested Smithay host window so keyboard events route cleanly.
    if command -v xdotool >/dev/null 2>&1; then
        DISPLAY="$EVAL_DISPLAY" timeout 5 xdotool search --sync --name Smithay windowfocus >/dev/null 2>&1 || true
    fi

    export RUN_DIR RUN_WORKSPACE RUN_STATE RUN_TASK_STATE RUN_BIN TRACE_FILE \
        NESTED_RT NESTED_WAYLAND_DISPLAY NESTED_DISPLAY
}

# Invoke mindectl against the active nested session WITHOUT recording setup or
# verifier calls into the agent's trace.jsonl.
eval_host_mindectl() {
    env XDG_RUNTIME_DIR="$NESTED_RT" \
        XDG_STATE_HOME="$RUN_DIR/host-state" \
        WAYLAND_DISPLAY="$NESTED_WAYLAND_DISPLAY" \
        MINDE_SCREENSHOT_DIR="$MINDE_SCREENSHOT_DIR" \
        "$REPO_ROOT/scripts/mindectl" "$@"
}

# Launch a background Wayland client in the isolated nested session.
eval_spawn_wayland() {
    env DISPLAY= WAYLAND_DISPLAY="$NESTED_WAYLAND_DISPLAY" \
        XDG_RUNTIME_DIR="$NESTED_RT" \
        HOME="$NESTED_RT/home" \
        XDG_CACHE_HOME="$NESTED_RT/cache" \
        XDG_CONFIG_HOME="$NESTED_RT/config" \
        XDG_STATE_HOME="$NESTED_RT/state" \
        setsid "$@" &
    eval_track_pid "$!"
}

eval_wait_windows() {
    expected=$1
    limit=${2:-20}
    wait_attempt=0
    while [ "$wait_attempt" -lt "$limit" ]; do
        count=$(eval_host_mindectl query state --json 2>/dev/null |
            jq '[.groups[].window_count] | add // 0' 2>/dev/null || printf '0')
        if [ "$count" -ge "$expected" ]; then
            return 0
        fi
        kill -0 "$NESTED_WM_PID" 2>/dev/null || return 1
        wait_attempt=$((wait_attempt + 1))
        sleep 0.5
    done
    return 1
}
