# Experimental Kitty cursor trail

The native animation is opt-in. Start a test build with
`MINDE_CARET_TRAIL=1`. The control run below starts a private Xvfb display
and a nested Minde on that display. It uses a fresh browser profile, a local
form and synthetic navigation. No session configuration is installed.

[Zen](trail.mp4) · [Zen at quarter speed](trail-slow.mp4) · [Chromium](chromium.mp4) · [Foot at one third speed](foot.mp4)

![Zen at one third speed](zen.gif)

The individual app clips from 2026-12-12 recorded eight separate bursts of trail pixels
in Zen, four in Chromium and four in Foot, with clean frames between them.
Both browser fixtures accepted an immediate edit at the destination.
The recordings show software rendering under Xvfb. Frame spacing varies.
For Zen the test used the local GTK module below. Chromium was started with
Wayland IME and text-input-v3 flags. In Chromium the second field did not
produce a trail when no new content type was supplied.

The test holds each navigation key for 85 ms on the private X display.
With `CARET_DWELL=0`, Minde injects press and release together. Zen sometimes
reports the new rectangle late in that case, even with the GTK fix. An
individual animation can then be missed or appear during a later keystroke.
The edit assertion always uses immediate injection.

## Appearance

[Interactive geometry comparison](shape.html) uses the recorded Zen and Foot
caret dimensions and 8 ms samples of the Rust motion model. It includes a
color picker and a shared-color switch to isolate changes in shape. The
MP4 and GIF recordings on this page show the earlier turquoise build.

The default trail color is soft blue (`#92aede`). To choose another color
set `MINDE_CARET_COLOR` before starting Minde, for example
`export MINDE_CARET_COLOR='#cad3f5'`. The trail uses the same color across
clients. Pass the same environment variable to the pixel check when testing
a custom color. The earlier single-application recordings show the original
turquoise color.

## Cross-window jumps

![Zen and Foot at half speed](cross.gif)

[Full speed](cross.mp4) · [Quarter speed](cross-slow.mp4)

The split test puts Zen on the left and Foot on the right, then switches
focus four times. The recorded test passed all four crossings. The checker
requires a frame spanning the divider at x=640 on each jump, the tail ending
on the focused side and clean frames separating the jumps. On busy machines
the capture can miss the brief crossing, so check the frame extents printed
by the test if a run fails.

When keyboard focus moves, the next explicitly non-sensitive text input can
continue from the previous location for up to 350 ms. A lock, an intervening
focus change without a valid target or a sensitive field cancels this.
The first position after a long gap is shown immediately. When GTK reports a
line shift before the first frame, the pending jump tracks the new line.
The animation never moves keyboard focus.

## Run the native experiment

From the repository root with Zen or Chromium on PATH, enter the development
environment and build the optional Zen fix in a private directory.

```sh
guix shell -m manifest.scm gtk+ gtk+:bin ffmpeg python
experiment=$(mktemp -d)
sh tests/caret/build-gtk.sh "$experiment"
export CARET_GTK_MODULE="$experiment/im-wayland.so"
OUT="$experiment/zen" MINDE_CARET_TRAIL=1 tests/caret/run.sh zen
python3 tests/caret/check.py "$experiment/zen"
sh tests/caret/preview.sh "$experiment/zen" zen
OUT="$experiment/chromium" MINDE_CARET_TRAIL=1 tests/caret/run.sh chromium
python3 tests/caret/check.py "$experiment/chromium"
OUT="$experiment/foot" MINDE_CARET_TRAIL=1 tests/caret/run.sh foot
python3 tests/caret/check.py "$experiment/foot"
OUT="$experiment/cross" tests/caret/run.sh cross
python3 tests/caret/check.py "$experiment/cross" --cross
sh tests/caret/preview.sh "$experiment/cross" cross
```

The browser test sends End and x together in one request. The synthetic page
changes its title only if the resulting value matches the initial value with
x appended. The test asserts that title before navigating to the next field.

Recordings are saved as `trail.mkv`. The pixel check looks for complete
bursts of trail color followed by clean frames. It does not measure input
latency. The GTK build downloads the pinned GTK 3.24.51 imwayland.c and
checks its SHA-256. For offline use, pass its absolute path through
`GTK_WAYLAND_SOURCE`. The source and its LGPL notice remain in the test
directory. The change publishes a changed rectangle immediately instead
of waiting for a later input state update. To compare marker positions
before and after this change, run the diagnostic below with and without
`CARET_GTK_MODULE`.

## How it works

The dispatcher observes committed text-input-v3 rectangles for the focused
surface. It tracks enable, disable and content type without reading the
surrounding text. Without a bound input method the experiment supplies the
enter, leave and commit acknowledgements needed for position updates.
It does not occupy the input method slot. The original Smithay dispatch
continues to handle input methods.

When GTK reports a position ahead of a newly rendered browser frame, the
trail waits for a commit from that window. A 40 ms timeout covers clients
that already submitted the frame. Only the animation waits.

The compositor uses the mapped surface origin and logical coordinates.
A 1:2 reference cell determines the relative timing of the corners.
The real cursor dimensions interpolate separately, so a thin browser caret
and a terminal block have the same motion in opposite directions.
A timer advances four corners with 0.1 and 0.4 second exponential decay
times. For the first 65 ms of motion the step is capped at one 60 Hz
frame to preserve the stretch when frame delivery is uneven. Stale motion
is discarded after 550 ms. The shared winit and DRM scene draws the trail and leaves the target
cursor visible. Short steps cancel motion. The layer is reset on lock.
The focused window alone supplies fresh cursor positions.

Only explicitly classified, non-sensitive fields qualify. A client that
omits the content type may produce no trail. A missing or incorrect rectangle
cannot be reconstructed from the pointer theme. This remains an experiment
for controlled sessions. Real IME interaction, fractional scale, multiple
outputs and the hardware backend have not been verified.

![Zen marker check. Stock GTK above, immediate rectangle updates below](zen-fix.gif)

## Earlier popup diagnostic

This diagnostic runs a private Minde compositor on Xvfb. It exercises the
existing input-method-v2 popup path with a 3 × 16 turquoise rectangle. It
does not install a desktop service, change Minde or animate the cursor.

![Chromium above Zen, snapshots after Home, End, Left, Tab, End](compare.gif)

The GIF shows cropped snapshots of the same local page after Home, End,
Left, Tab and End, held for one second each. White is the native caret.
Turquoise is the position Minde displays for the input method popup.

### Reproduce

From the repository root with the relevant browser on PATH, run

```sh
guix shell -m manifest.scm gtk+ gtk+:bin
tests/caret/run.sh foot
tests/caret/run.sh chromium
tests/caret/run.sh zen
```

By default the nested test helper builds the checkout. To test the installed
Guix package instead, set this before starting the scripts.

```sh
export MINDE_NESTED_PACKAGE=$(dirname "$(dirname "$(readlink -f "$(command -v minde)")")")
```

The scanner uses input-method-unstable-v2.xml from the vendored
wayland-protocols-misc crate or the Cargo registry after cargo fetch.
Use CARET_DISPLAY to change the private X display from :104.
Zen needs the GTK 3 Wayland input module. The script generates a temporary
module list for Guix and standard GTK. Set CARET_GTK_MODULE to the full path
to im-wayland.so if the browser uses a different GTK build.

Each run prints a private results directory with PNG captures, rects
(surface-local logical coordinates) and samples (including the detected
marker in output pixels). The smoke check requires two distinct visible
positions. It makes no assertion about alignment or response time.

### Observations on Minde 1.0.0-rc1

- Foot with a Bash line editor reported x positions 96, 0, 96, 90 for the
  initial position, Home, End and Left. Each cell was six pixels wide.
- Chromium with Wayland text input v3 reported 87, 534, 520 for Home, End
  and Left. The first field showed a roughly six pixel horizontal offset.
- Zen 1.23.3b with the Guix GTK input module list reported the previous
  position. After End the marker remained at the start. Left moved it to
  the end. Without the module list there were no rectangles in this setup.
- A zero width is valid for a thin caret. The browser reports an area
  intended for popup placement, which can differ from the visible caret.

### Isolation and limitations

Run only through the nested harness with synthetic text. The probe occupies
the single input method slot. The protocol can deliver surrounding text.
The callback ignores it and the probe never grabs the keyboard. An empty
commit acknowledges active updates so Chromium can send further rectangles.
The probe suppresses positions flagged as hidden, sensitive, password or PIN.
Zen hid the marker on the empty password field. Chromium left it visible
without a corresponding sensitive flag in this test. Never use this probe
with private input. This experiment does not establish a safe global filter.
