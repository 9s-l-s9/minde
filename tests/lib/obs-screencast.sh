#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Invoked by the isolated screencast driver. Only record synthetic nested
# sources, with no microphone, desktop audio or stream destination.
set -eu
[ -n "${MINDE_PRIVATE_PORTAL_TEST:-}" ]
[ "$XDG_RUNTIME_DIR" = "$MINDE_PRIVATE_PORTAL_TEST" ]
[ "$WAYLAND_DISPLAY" = "$TEST_SOCKET" ]
[ "$XDG_CONFIG_HOME" = "$XDG_RUNTIME_DIR/config" ]

mode=${MINDE_PORTAL_OBS:-1}
width=640 height=400 fps=10
if [ "${MINDE_SCREENCAST_DMABUF:-0}" = 1 ]; then
    width=1280 height=800 fps=30
    before_blits=$(grep -c 'DMA-BUF blit' "$TEST_LOG/compositor.log" || true)
fi
pattern=$1 slide=$2
plugin=pipewire-window-capture-source
case $mode in
    1) match='Window: Minde portal pattern (' ;;
    frame) match='Window: Minde Frame (live) (' ;;
    monitor) match='Monitor: '; plugin=pipewire-screen-capture-source ;;
    *) exit 2 ;;
esac
printf '%s\n' "$match" >"$XDG_RUNTIME_DIR/source"
base="$XDG_CONFIG_HOME/obs-studio"
mkdir -p "$base/basic/profiles/Portal" "$base/basic/scenes" "$TEST_LOG/video"
cat >"$base/global.ini" <<'INI'
[General]
FirstRun=false
LastVersion=536870916
EnableAutoUpdates=false
BrowserHWAccel=false
[Basic]
Profile=Portal
ProfileDir=Portal
SceneCollection=Portal
SceneCollectionFile=Portal
[BasicWindow]
PreviewEnabled=false
INI
cp "$base/global.ini" "$base/user.ini"
cat >"$base/basic/profiles/Portal/basic.ini" <<INI
[General]
Name=Portal
[Video]
BaseCX=$width
BaseCY=$height
OutputCX=$width
OutputCY=$height
FPSCommon=$fps
ColorFormat=I420
[Output]
Mode=Simple
[SimpleOutput]
FilePath=$TEST_LOG/video
RecFormat2=mkv
RecQuality=Stream
StreamEncoder=x264
Preset=ultrafast
UseAdvanced=true
x264Settings=threads=1
[Hotkeys]
OBSBasic.StartRecording={"bindings":[{"key":"OBS_KEY_F9"}]}
OBSBasic.StopRecording={"bindings":[{"key":"OBS_KEY_F10"}]}
INI
# Fit the whole source into the output. Setting an explicit scale_filter
# here forces OBS 32 to render a full-size intermediate texture.
cat >"$base/basic/scenes/Portal.json" <<JSON
{
  "name":"Portal","current_scene":"Test","current_program_scene":"Test",
  "scene_order":[{"name":"Test"}],
  "sources":[
{"name":"Fixture","id":"$plugin","settings":{"ShowCursor":false}},
{"name":"Test","id":"scene","settings":{"items":[{"name":"Fixture","visible":true,"id":1,
 "bounds_type":2,"bounds":{"x":$width.0,"y":$height.0}}]}}
  ]
}
JSON
# The disposable profile starts with a cold shader cache. Reduce llvmpipe
# compilation work on first use, scoped to OBS when using software rendering.
GALLIVM_PERF=nopt PULSE_SERVER="unix:$XDG_RUNTIME_DIR/no-pulse" QT_QPA_PLATFORM=wayland \
    HTTPS_PROXY=http://127.0.0.1:1 https_proxy=http://127.0.0.1:1 \
    obs --multi --disable-updater --disable-shutdown-check --profile Portal \
    --collection Portal >"$TEST_LOG/obs.log" 2>&1 &
pid=$!
# A failed source can leave OBS recording behind a confirmation dialog.
# Only this driver's private child is eligible for forced shutdown.
close_obs() {
    [ -n "$pid" ] || return 0
    kill "$pid" 2>/dev/null || true
    attempts=0
    while kill -0 "$pid" 2>/dev/null; do
        if [ "$attempts" -ge 20 ]; then
            kill -KILL "$pid" 2>/dev/null || true
            break
        fi
        attempts=$((attempts+1))
        sleep .1
    done
    wait "$pid" 2>/dev/null || true
}
trap close_obs EXIT

wait_obs() {
    count=0
    until [ "$(grep -Fc "$1" "$TEST_LOG/obs.log" || true)" -ge "${2:-1}" ]; do
        if grep -Fq '[ERROR] - ext:' "$TEST_LOG/portal.log"; then
            echo "Portal capture failed while waiting for OBS" >&2
            exit 1
        fi
        if ! kill -0 "$pid" 2>/dev/null || [ "$count" -ge 80 ]; then
            tail -30 "$TEST_LOG/obs.log" >&2
            exit 1
        fi
        count=$((count+1))
        sleep .25
    done
}

wait_obs 'state: "streaming"'
grep -F 'Loading up OpenGL on adapter' "$TEST_LOG/obs.log" || true
if [ "$mode" != 1 ]; then
    # Keep OBS in front for the hotkeys. Leave the left of the desktop
    # exposed for the monitor test. A frame should also work fully covered.
    mindectl query windows --json >"$TEST_LOG/obs-windows.json"
    obs_id=$(jq -er '.windows[] | select(.focused and .["app-id"] == "com.obsproject.Studio") | .id' \
        "$TEST_LOG/obs-windows.json")
    if [ "$mode" = monitor ]; then rect='560 40 700 700'; else rect='3 3 1274 794'; fi
    mindectl eval "(begin (float-window! $obs_id '($rect))
        (focus-window-by-id! $pattern) (focus-window-by-id! $obs_id))" | grep -qx '#t'
fi
if [ "$mode" = monitor ]; then
    wait_obs 'Size: 1280x800'
else
    wait_obs 'Size: 1274x794'
fi
# A stalled software renderer may be competing with other jobs in the
# same cgroup. Keep the kernel's counters beside the per-take OBS stats.
cpu_stats="/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)/cpu.stat"
snapshot_costs() {
    mindectl eval '(wm-timing-stats)' >"$TEST_LOG/minde-$1.scm"
    if [ -r "$cpu_stats" ]; then
        cat "$cpu_stats" >"$TEST_LOG/cpu-$1"
    fi
}
# Keep the full input but scale it once into the recording canvas. Measure
# cold and repeat recordings separately, including the first shader use.
sleep 2
for take in 1 2; do
    snapshot_costs "before-$take"
    wtype -k F9
    wait_obs 'Recording Start' "$take"
    sleep 4
    if [ "$mode" = frame ]; then
        mindectl eval "(focus-window-by-id! $slide)" | grep -qx '#t'
        wait_obs 'Size: 640x360' "$take"
        sleep 1
        mindectl eval '(begin (clear-current-frame!) #t)' | grep -qx '#t'
        sleep 1
        mindectl eval "(begin (focus-window-by-id! $pattern)
            (focus-window-by-id! $obs_id))" | grep -qx '#t'
    fi
    sleep 4
    wtype -k F10
    wait_obs 'Recording Stop' "$take"
    snapshot_costs "after-$take"
    if [ -s "$TEST_LOG/cpu-before-$take" ] && [ -s "$TEST_LOG/cpu-after-$take" ]; then
        awk -v take="$take" '
            NR == FNR { start[$1] = $2; next }
            { delta[$1] = $2 - start[$1] }
            END {
                if (delta["nr_periods"])
                    printf "OBS take %d, cgroup throttled in %d of %d CPU periods\n",
                        take, delta["nr_throttled"], delta["nr_periods"]
            }
        ' "$TEST_LOG/cpu-before-$take" "$TEST_LOG/cpu-after-$take"
    fi
    sleep 1
done
wtype -M ctrl -k q -m ctrl
count=0
while kill -0 "$pid" 2>/dev/null; do
    count=$((count+1))
    [ "$count" -lt 50 ] || { echo "OBS did not close" >&2; exit 1; }
    sleep .2
done
status=0
wait "$pid" || status=$?
pid=''
[ "$status" = 0 ] || exit "$status"
if [ "${MINDE_SCREENCAST_DMABUF:-0}" = 1 ]; then
    blits=$(grep -c 'DMA-BUF blit' "$TEST_LOG/compositor.log" || true)
    echo "DMA-BUF copies during OBS session: $((blits - before_blits))"
    [ "$((blits - before_blits))" -ge 100 ] || {
        echo "OBS did not sustain DMA-BUF capture" >&2
        exit 1
    }
fi

# Check the encoded resolution and rate before sampling. Count repeated
# pixels in the final file, including duplicates inserted on missed frames.
set -- "$TEST_LOG"/video/*.mkv
if [ "$#" -ne 2 ] || [ ! -s "$1" ] || [ ! -s "$2" ]; then
    echo "Expected cold and repeat recordings" >&2
    exit 1
fi
[ "$(grep -c 'Total drawn frames:' "$TEST_LOG/obs.log")" -eq 2 ] || {
    echo "Missing OBS frame statistics" >&2
    exit 1
}
grep -E 'Total drawn frames|lagged frames|skipped frames due to encoding lag' "$TEST_LOG/obs.log"
failed=0
for recording do
    actual=$(ffprobe -v error -select_streams v:0 -show_entries stream=width,height,r_frame_rate \
        -of csv=p=0 "$recording")
    [ "$actual" = "$width,$height,$fps/1" ] || {
        echo "Unexpected recording format: $actual" >&2
        exit 1
    }
    ffmpeg -v error -threads 1 -i "$recording" -filter_threads 1 \
        -vf "fps=$fps,crop=2:2:iw/4:ih/4,scale=1:1,format=rgb24" -f rawvideo - >"$recording.pixels"
    od -An -v -w3 -tu1 "$recording.pixels" | awk -v mode="$mode" -v fps="$fps" '
    BEGIN { minimum = fps == 30 ? 50 : 10 }
    {
        # Ignore deliberate static slides in the motion metric, but require
        # blue, black and renewed motion in order, within the same recording.
        if (mode == "frame" && $3 > 200 && $1 < 50 && $2 < 50) {
            if (changes < minimum || black) exit 1
            blue++; run = last = 0; next
        }
        if (mode == "frame" && blue && $1 < 35 && $2 < 35 && $3 < 35) {
            if (resumed) exit 1
            black++; run = last = 0; next
        }
        color = 0
        # The GPU fixture encodes two frame-number bits in the blue channel
        # above the one-third line. Black, blue and unrelated pixels do not
        # count as motion. Require all phases so a flipped image fails too.
        phase = fps == 30 ? int(($3 + 32) / 64) : 0
        if (phase < 4 && $3 < (fps == 30 ? 224 : 50)) {
            if ($1 > 200 && $2 < 50) { color = 1 + phase * 2; red++ }
            if ($2 > 200 && $1 < 50) { color = 2 + phase * 2; green++ }
        }
        if (color) seen[color] = 1
        if (color && last && color != last) { changes++; run = 0; if (black) resumed++ }
        if (color) last = color
        if (++run > longest) longest = run
    }
    END {
        printf "OBS recorded %d red and %d green frames, %d switches, longest unchanged interval %.2f s\n",
               red, green, changes, longest / fps
        if (red + green < 7 * fps || changes < minimum * 2 || longest >= fps) exit 1
        for (i = 1; i <= (fps == 30 ? 8 : 2); i++) if (!seen[i]) exit 1
        if (mode == "frame") {
            printf "OBS frame followed %d blue and %d black images, %d switches after return\n",
                blue, black, resumed
            if (blue < .4 * fps || black < .4 * fps || resumed < minimum) exit 1
        }
    }' || failed=1
done
[ "$failed" = 0 ] || { echo "OBS recording stalled or lacked motion" >&2; exit 1; }
echo "ok - both OBS recordings stayed live and closed cleanly"
# A video can remain in motion even when OBS misses deadlines. Report both
# kinds of loss independently of the decoded pixel checks.
if grep -Eq '(lagged frames due to rendering lag/stalls|skipped frames due to encoding lag): [1-9]' "$TEST_LOG/obs.log"; then
    echo "OBS missed rendering or encoding deadlines. Check the per-take CPU counters."
    [ "${MINDE_PORTAL_OBS_STRICT:-0}" != 1 ] || exit 1
else
    echo "ok - OBS reported no rendering or encoding lag"
fi
