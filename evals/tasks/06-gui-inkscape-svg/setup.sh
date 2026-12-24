#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Setup for 06-gui-inkscape-svg.

# Pre-create an empty starter SVG so Ctrl+S saves directly to drawing.svg
# without requiring fragile file-dialog navigation on the very first GUI task.
cat >"$RUN_WORKSPACE/drawing.svg" <<'EOF'
<?xml version="1.0" encoding="UTF-8" standalone="no"?>
<svg xmlns="http://www.w3.org/2000/svg"
     xmlns:inkscape="http://www.inkscape.org/namespaces/inkscape"
     width="400" height="300" viewBox="0 0 400 300">
  <g inkscape:label="Layer 1" inkscape:groupmode="layer" id="layer1"/>
</svg>
EOF

# Skip Inkscape's first-run welcome dialog in the fresh temporary XDG_CONFIG_HOME.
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
    inkscape "$RUN_WORKSPACE/drawing.svg"

# Wait until Inkscape's main document window (titled drawing.svg) is mapped.
ink_attempt=0
while [ "$ink_attempt" -lt 40 ]; do
    if eval_host_mindectl query windows --json 2>/dev/null |
        jq -e '.windows[] | select((.title // "") | contains("drawing.svg"))' >/dev/null 2>&1; then
        break
    fi
    ink_attempt=$((ink_attempt + 1))
    sleep 0.5
done
sleep 1
