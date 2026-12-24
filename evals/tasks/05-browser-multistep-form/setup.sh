#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Setup for 05-browser-multistep-form.

cat >"$RUN_WORKSPACE/synthetic-cv.txt" <<'EOF'
Ada Example - Synthetic Systems Engineer CV
EOF

cat >"$RUN_WORKSPACE/note.txt" <<'EOF'
Interested in Wayland compositors and reliable automation.
EOF

# Start local Guile HTTP fixture server on loopback.
setsid guile --no-auto-compile "$REPO_ROOT/evals/lib/http-fixture.scm" \
    "$EVAL_TASK_DIR/fixtures" \
    "$RUN_TASK_STATE/port" \
    "$RUN_TASK_STATE/submission.json" >"$RUN_TASK_STATE/http.log" 2>&1 &
eval_track_pid "$!"

http_attempt=0
until [ -s "$RUN_TASK_STATE/port" ]; do
    http_attempt=$((http_attempt + 1))
    [ "$http_attempt" -lt 50 ] || { echo "http fixture did not bind port" >&2; return 1; }
    sleep 0.1
done
port=$(cat "$RUN_TASK_STATE/port")
url="http://127.0.0.1:$port/"

profile="$RUN_TASK_STATE/chromium-profile"
mkdir -p "$profile"

set -- chromium \
    --ozone-platform=wayland \
    --no-first-run \
    --no-default-browser-check \
    --disable-gpu \
    --disable-dev-shm-usage \
    --user-data-dir="$profile"

if [ "${MINDE_EVAL_BROWSER_DEBUG:-0}" = 1 ]; then
    set -- "$@" --remote-debugging-port=0
fi

eval_spawn_wayland "$@" "$url" >"$RUN_TASK_STATE/chromium.log" 2>&1
eval_wait_windows 1 30
sleep 2
