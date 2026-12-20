# Screen sharing

Start the installed minde session with a session bus, PipeWire, WirePlumber,
xdg-desktop-portal and xdg-desktop-portal-wlr 0.8.2. The standalone compositor
publishes the socket it actually bound to D-Bus before running login hooks.
Nested instances leave their parent's activation environment alone.

A portal that started earlier may still lack ScreenCast. Check the user bus
and restart the login session when convenient. Inspect any overrides in
`~/.config/xdg-desktop-portal/`. The installed minde configuration routes
ScreenCast and Screenshot to wlr. For a keyboard picker install Fuzzel
and save this as `~/.config/xdg-desktop-portal-wlr/minde`.

```ini
[screencast]
chooser_type=dmenu
chooser_cmd=fuzzel --dmenu --only-match --no-run-if-empty --prompt 'Share > '
max_fps=30
```

Run `mindectl doctor screencast` with wayland-info, busctl, timeout and
pw-cli on PATH. It checks Wayland globals, PipeWire connectivity and the
portal's monitor and window flags. It opens no capture stream.

If this passes but Chromium offers only tabs, check that the browser can
load `libpipewire-0.3.so.0`. Guix's Chromium Wayland launcher can enable
the WebRTC feature without making this library visible to the dynamic
loader. Include the PipeWire package's `lib` directory in that launcher's
library search path. Completely quit the browser before testing a changed
launcher. A new window can reuse an existing process and its environment.

## Sharing

- **Monitor** sends the entire selected output including notifications.
- **Window** sends one window and its own surface tree within the window
  bounds. Separate dialog windows stay private. The window can continue
  drawing while hidden behind other windows or parked in another group.
- **Frame** follows future changes to the window selected in a particular
  frame. To prepare it, focus that frame and run
  `mindectl eval '(share-frame!)'`. Then choose **Minde Frame (live)** in
  the portal's window list. The frame is offered only to capture clients,
  without adding a window to the layout. Empty frames send black.
  A split that replaces the selected leaf ends the presentation. Running
  the command again withdraws the old source before preparing another one.

An on-screen indicator appears on repeated ext capture requests. Stop the
stream from the application, withdraw the frame with
`mindectl eval '(stop-sharing-frame!)'`, or stop all current ext sessions
with `mindectl eval '(stop-sharing!)'`. Locking stops these sessions.
See [security](security.md) for the limits of the indicator and direct access.
Applications can restrict the picker to monitors. Browser tabs use a separate
path and must be stopped in the browser.

## Reproducing a failure

Run the protocol and portal tests separately. The portal test starts a
private D-Bus session, PipeWire, WirePlumber and a software-rendered nested
compositor. Its picker is automatic and confined to the private session.
The receiver uses OpenPipeWireRemote and checks for two alternating colors
on the selected monitor, window and presentation. Without reopening the
presentation stream, it switches to a blue 640×360 window, clears the frame
and checks for black, then switches back and verifies the original size
and both colors. The startup check in `tests/check-cli.sh` separately
checks that the real standalone entry point publishes its socket before
user init and skips publication on rejected or nested startup.

```sh
guix shell -m manifest.scm -- sh tests/screencapture-e2e.sh
guix shell -m manifest.scm dbus glib pipewire wireplumber xdg-desktop-portal xdg-desktop-portal-wlr make -- make check-screencast
```

To test an installed build, set `MINDE_NESTED_PACKAGE` to the absolute
package path from `guix build -f guix.scm`. The test uses that package's
compositor, Scheme code, control client and portal routing. A checkout
run supplies its own private routing file instead.

Set `MINDE_PORTAL_CYCLES=20` to repeat the portal sequence. The test
checks cancellation, fails when the first matching pixel takes over three
seconds and checks for leftover video nodes after each close. The backend
can log “no output found” on cancellation and a PipeWire disconnect during
private server teardown.

For a resize stress test keep one stream open. Set
`MINDE_PORTAL_RESIZES=100` for 100 round trips between the two sizes,
including 100 empty frames. Each step has its own three-second timeout.
The receiver ignores buffers marked empty or corrupt. Test at the default
15 fps and with `MINDE_PORTAL_FPS=30` to match the recommended picker setup.

For a longer test, keep the same frame stream open after the last resize.
Set `MINDE_PORTAL_SOAK_SECONDS` to a whole number from 0 (the default)
to 86400. The duration applies once per portal cycle. For example, run
one hour on the nested desktop with

```sh
MINDE_PORTAL_SOAK_SECONDS=3600 make check-screencast
```

The receiver reports the number of red or green samples, the number of
color changes and the longest gap every minute and at the end. A full
second without a change fails the test, even if PipeWire keeps delivering
the same image. This measures motion at the local receiver. It does not
cover the network or a meeting client's encoder.

The stock wlr 0.8.2 backend can leave a delayed capture pending after
PipeWire retires the buffer. This can produce `started frame without buffer`
or a buffer constraint mismatch. With a long list of GPU formats the
PipeWire builder can also move its storage during negotiation. Keeping
pointers into the earlier storage can strand a stream at its previous size.
The Guix patch collects the format pointers after building the whole list.
When the size changes, it checks whether the existing DMA-BUF layout
is still supported and can be allocated at the new size. It offers this
layout first, keeping the other formats available. This avoids another
round of negotiation while PipeWire is still allocating buffers.
For backend comparisons set
`MINDE_PORTAL_WLR` to the absolute package directory containing `share`
and `libexec`. The test verifies the executable activated on its private
bus and fails on ext capture errors. Without a package override the test
reports these diagnostics separately from the receiver checks. Both modes
fail if PipeWire reports an invalid memory type.

### Rendering on a GPU without taking over a monitor

The default test runs on Xvfb with software rendering. For a GPU test
add Sway and Xwayland to PATH and select an accessible render node.

```sh
MINDE_SCREENCAST_GPU=/dev/dri/renderD128 MINDE_PORTAL_RESIZES=100 \
    MINDE_PORTAL_FPS=30 make check-screencast
```

Sway uses a private socket, a generated configuration and a single
headless output. An Xwayland server provides the 1280×800 desktop for
Minde's nested backend. The test checks the change in Minde's own
render-engine time on the requested device via Linux DRM fdinfo.
It fails if the driver exposes no supported nanosecond counter or
if Minde falls back to software. Check the client renderer separately
in `obs.log`. OBS can still use llvmpipe inside the nested compositor.
The command above tests GPU composition and shared-memory capture.

Add `MINDE_SCREENCAST_DMABUF=1` to test GPU buffer transfer as well.
The driver enables `MINDE_WINIT_DMABUF=1` in the nested session. This
requires an EGL display with a DRM render node. The compositor uses the
display's own texture formats for client imports. Both backends advertise
supported 8-bit RGB capture targets in a stable order to match the
ARGB8888 capture scene. This leaves monitor output formats unchanged.
The PipeWire receiver requires linear DMA-BUFs
and checks their pixels under a synchronized CPU read. The driver
also verifies that the compositor performed GPU copies. A run with
software buffers cannot pass this check. Standalone DRM output and
physical hotplug require separate testing.

```sh
MINDE_SCREENCAST_GPU=/dev/dri/renderD128 MINDE_SCREENCAST_DMABUF=1 \
    MINDE_PORTAL_OBS=frame make check-screencast
```

### Testing the picker and individual clients

Run `MINDE_PORTAL_PICKER=fuzzel make check-screencast` separately to
exercise the real keyboard picker, including cancellation with Escape.
This mode uses wtype on the private Wayland socket.

Set `MINDE_PORTAL_BROWSER` to `chromium`, `google-chrome`, `google-chrome-beta`,
`firefox` or `zen`. Run each source separately. The receiving peer reports
the video dimensions and decoded colors through the page title. The driver
keeps the titles in `browser-stages.log` and checks that the video node
disappears on stopping the track while the browser is still running.

| `MINDE_PORTAL_BROWSER_SOURCE` | Receiver check |
|---|---|
| `window` (default) | A covered window continues alternating red and green. |
| `monitor` | The pattern moves on the left of the desktop while the browser covers the right. |
| `frame` | The browser floats outside the shared frame. One track follows the pattern, blue slide, empty black frame and moving pattern again. |

```sh
MINDE_PORTAL_BROWSER=firefox MINDE_PORTAL_BROWSER_SOURCE=frame make check-screencast
```

The driver uses an ephemeral profile and a local file on the nested
1280×800 desktop. It targets the English Chromium 147, Chrome Beta 132,
Firefox 152 and Zen 1.23.3b dialogs. On Firefox and Zen it waits for the
blue Allow button using a one-pixel sample from the nested desktop.
Coordinates and colors may need adjustment on other versions or themes.
The Chromium process uses the default WebRTC network policy so its two
local peers can connect. Firefox and Zen use temporary
profiles with loopback enabled. Neither setting changes the normal browser profile.
The DMA-BUF test lets Chromium choose its renderer. The dedicated PipeWire
receiver checks DMA-BUF transfers. Browser tests check decoded pixels
regardless of the transport chosen by each browser.

The test normally adds PipeWire's library directory for the browser.
Set `MINDE_PORTAL_BROWSER_LIB=` to test a packaged launcher with an empty
initial library path. The log shows the exact launcher used. This catches
missing dependencies that the development shell could otherwise hide.

```sh
MINDE_PORTAL_BROWSER_LIB= MINDE_PORTAL_BROWSER=chromium \
    MINDE_PORTAL_BROWSER_SOURCE=frame make check-screencast
```

Set `MINDE_PORTAL_OBS=1` with OBS Studio, FFmpeg and ffprobe on PATH to exercise
a native client. The private OBS profile takes the full 1274×794 window,
fits it into a 640×400 canvas and records 640×400 at 10 fps. For software
rendering it disables the preview, fits the source directly into the canvas
without a separate scaling filter and uses I420 and the ultrafast x264 preset.
The test sets `GALLIVM_PERF=nopt` only for OBS to reduce llvmpipe shader
compilation time with a cold cache. It leaves the user's OBS profile and
desktop session unchanged.

After PipeWire starts streaming, F9 and F10 start and stop two eight-second
local recordings without restarting OBS. Compare the first recording and
the repeat to spot cold-start costs. The test reports OBS rendering lag
and skipped frames during encoding. Set `MINDE_PORTAL_OBS_STRICT=1` to
fail on either type of loss, even if the decoded video stays in motion.
Each software recording must have at
least 70 red or green samples, at least 20 color changes and no full second
without a change. OBS counts missed render deadlines separately from
repeated pixels in the recorded video. On a CPU-limited cgroup the test
also reports how often the group reached its quota during each recording.
This includes other processes in the same group. Use
`MINDE_SCREENCAST_E2E_OUT` to retain the recordings, OBS log and
`minde-before-*.scm` and `minde-after-*.scm` timing snapshots. Compare
the first counter of each probe across a take. In the nested compositor
an isolated window capture can increment `render` without incrementing
`scene-assembly` when the desktop has no pending changes. Monitor captures
still need the desktop. The protocol test checks both paths.

The 10 fps profile measures software rendering under a modest load.
Check the lag count even when the motion checks pass. Sustained CPU
throttling can still cause late frames. This profile does not establish
real-time performance at the source's full resolution and frame rate.

With DMA-BUF enabled the pattern updates every 33 ms. The top third
cycles through eight color codes so the decoder can tell a skipped frame
from a frozen image. OBS records at 1280×800 and 30 fps. The portal
defaults to 30 fps in this mode. The test
checks the encoded dimensions and rate, requires at least 100 GPU copies
during the OBS session and checks for at least 100 color changes in each
recording. The frame scenario requires at least 50 changes on either side
of the intentional pauses. Both profiles fail on a full second of frozen
video during motion.

Set `MINDE_PORTAL_OBS=monitor` to record the full 1280×800 desktop with OBS
floating on the right and the moving pattern exposed on the left. Set
`MINDE_PORTAL_OBS=frame` to insert a blue slide and an empty frame
halfway through each recording. The motion check excludes the two intentional
pauses. Both files must contain the slide and the empty frame in that order,
with at least ten color changes before and after the pauses at 10 fps
or fifty at 30 fps.

For manual browser testing open [the local WebRTC receiver](../tests/screencast.html) in Chrome
and Firefox. If file URLs are restricted, serve the tests directory on
localhost. Select an animated window, cover it with a second window, change
groups, resize it and switch the active member of a shared frame. Check
the remote video and the count of decoded frames. Cancel, stop, then restart.
The page uses two local peers, no external signaling or audio.

On hardware repeat after ten logins. Target the first local image within
three seconds of selection and an hour of continuous motion without stalls.
Check scale changes, monitor removal, screen locking and session cleanup.
Use a second participant in a private test call for Meet, Teams and Zoom in
Chrome and Firefox, plus the Zoom and Discord desktop apps. Record versions,
offered source types and the receiver's observations for each combination.
Distinguish a client that requests only monitors from a portal missing window
support. A tab-only success does not exercise the desktop portal.
