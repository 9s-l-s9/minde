#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Setup for 14-gui-gimp-rename-overwrite.

convert -size 150x160 xc:'#00cc00' \
    -size 150x160 xc:'#ffcc00' \
    +append -strip "$RUN_WORKSPACE/source.png"

# Pre-existing placeholder file to trigger GIMP's Replace confirmation dialog.
convert -size 100x100 xc:'#111111' -strip "$RUN_WORKSPACE/banner.png"

mkdir -p "$NESTED_RT/config/GIMP/3.0"
cat >"$NESTED_RT/config/GIMP/3.0/gimprc" <<'EOF'
(show-welcome-dialog no)
(show-tips no)
(color-profile-policy keep)
EOF

eval_spawn_wayland env GDK_BACKEND=wayland GTK_A11Y=atspi \
    GIMP3_DIRECTORY="$NESTED_RT/config/GIMP/3.0" \
    gimp --new-instance --no-splash --no-data "$RUN_WORKSPACE/source.png" \
    >"$RUN_TASK_STATE/gimp.log" 2>&1

gimp_attempt=0
gimp_ready=0
while [ "$gimp_attempt" -lt 120 ]; do
    welcome_id=$(eval_host_mindectl query windows --json 2>/dev/null |
        jq -r '.windows[] | select((.title // "") | test("Welcome to GIMP"; "i")) | .id' | head -n 1 || true)
    if [ -n "$welcome_id" ]; then
        eval_host_mindectl call close-window! "((window . $welcome_id))" --wait --json >/dev/null 2>&1 || true
    fi
    if eval_host_mindectl query windows --json 2>/dev/null |
        jq -e '.windows[] | select((.title // "") | contains("source"))' >/dev/null 2>&1; then
        gimp_ready=1
        break
    fi
    gimp_attempt=$((gimp_attempt + 1))
    sleep 0.5
done
eval_host_mindectl query windows --json >"$RUN_TASK_STATE/windows.json" 2>/dev/null || true
if [ "$gimp_ready" -ne 1 ]; then
    echo "GIMP window for source.png did not appear within 60s" >&2
    return 1
fi
sleep 1.5
