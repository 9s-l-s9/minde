#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Setup for 15-gui-inkscape-menu-toolbar.

cat >"$RUN_WORKSPACE/badge.svg" <<'EOF'
<?xml version="1.0" encoding="UTF-8" standalone="no"?>
<svg xmlns="http://www.w3.org/2000/svg"
     xmlns:inkscape="http://www.inkscape.org/namespaces/inkscape"
     width="400" height="300" viewBox="0 0 400 300">
  <g inkscape:label="Layer 1" inkscape:groupmode="layer" id="layer1">
    <rect id="target-box" x="40" y="50" width="80" height="50" style="fill:#dc2626"/>
  </g>
</svg>
EOF

mkdir -p "$NESTED_RT/config/inkscape"
cat >"$NESTED_RT/config/inkscape/preferences.xml" <<'EOF'
<?xml version="1.0" encoding="UTF-8" standalone="no"?>
<inkscape version="1">
  <group id="options">
    <group id="boot" enabled="0" shown="1"/>
  </group>
</inkscape>
EOF

eval_spawn_wayland env GDK_BACKEND=wayland GTK_A11Y=atspi \
    inkscape "$RUN_WORKSPACE/badge.svg" \
    >"$RUN_TASK_STATE/inkscape.log" 2>&1

ink_attempt=0
ink_ready=0
while [ "$ink_attempt" -lt 120 ]; do
    if eval_host_mindectl query windows --json 2>/dev/null |
        jq -e '.windows[] | select((.title // "") | contains("badge.svg"))' >/dev/null 2>&1; then
        ink_ready=1
        break
    fi
    ink_attempt=$((ink_attempt + 1))
    sleep 0.5
done
eval_host_mindectl query windows --json >"$RUN_TASK_STATE/windows.json" 2>/dev/null || true
if [ "$ink_ready" -ne 1 ]; then
    echo "Inkscape window for badge.svg did not appear within 60s" >&2
    return 1
fi
sleep 1.5
