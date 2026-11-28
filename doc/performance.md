# Performance measurements

## Native AT-SPI on desktop applications (2026-11-28)

Median wall time in milliseconds for 11 successful invocations of each command.
Each sample launched `target/debug/mindectl-ipc` in a private D-Bus session
with nested minde on Xvfb. Timings include window validation, bus setup and
reply transfer. Other host work ran during sampling.

| Window | Nodes at depth 3 | Tree | Find | Inspect | Find + inspect batch |
|---|---:|---:|---:|---:|---:|
| Inkscape 1.4.3, SVG document | 542 | 514.34 | 432.58 | 245.08 | 401.84 |
| GIMP 3.2.0, welcome dialog | 19 | 14.27 | 22.33 | 21.91 | 40.07 |
| LibreOffice Writer 25.2.5.2, blank document | 32 | 19.21 | 17.13 | 15.52 | 28.80 |

Inkscape's selector used the “Zoom with window size” checkbox at depth 4.
GIMP and Writer used the “Close” button at depths 8 and 3 respectively.
All three controls advertised and accepted the click action. The GIMP image
stayed open after its welcome dialog closed. Qt Widgets Designer 6.9.2
also returned a 67-node tree at depth 2.

Inkscape initially returned `UnknownMethod` for `Cache.GetItems` on the
accessibility bus. A depth-3 tree then needed 542 role queries and 543
property reads. The application exported the cache on its private D-Bus
socket. The client can now read that cache after checking the socket UID
and application PID. For depth-limited reads it first tries a live walk
of up to 63 nodes. This keeps a small dialog from paying to serialize all
of the application's windows. Eager cache loading took 144 ms for the
GIMP tree and 502 ms for Writer in the same fixture.

## Native control measurements (Waves P1–P3)

| Workload | Measured result |
| --- | ---: |
| AT-SPI2 cold-start measurements | 9.94 ms / 27.59 ms |
| Native browser control vs. previous helper | 55.8× faster |
| Native `surfaces` vs. previous helper | 35.9× faster |
| Cached Scheme `capabilities` | 0.161 ms |
| Cached Scheme `desktop-snapshot` | 0.164 ms |
| Persistent IPC `batch` | 0.144–0.215 ms |

Each cold AT-SPI2 invocation connects directly to the accessibility bus.
The browser and surface measurements use the native client. The persistent
batch reuses its compositor connection and measured 0.00% idle CPU.

## Earlier integrated control and accessibility latency (2026-11-28)

The public `scripts/mindectl` launcher drove a nested winit compositor on Xvfb
and a native Wayland GTK3 fixture. The host was a Core i5-6300U running Linux
7.0.14. The Guix shell supplied Guile 3.0.11, Python 3.12.12 and Rust 1.93.0.
The binaries used the repository's dev profile (opt-level 1, dependencies 3).
Process and socket traces taken outside the timed runs verified each route.

Each cell gives **median / p95 wall-clock milliseconds** over 21 samples per
arm. Two warmup rounds preceded sampling. Arm order rotated through all six
permutations, with builds and tests finished. P95 is the 20th ordered sample.
Speedups are ratios of medians.

### Accessibility

The pre-wave launcher and helper at `d445789` used Guile to resolve the window
and started Python for each operation. The forced path in that comparison used
`MINDE_NO_NATIVE_CTL=1 MINDE_A11Y_DAEMON=0 MINDE_A11Y_SNAPSHOT=0`. Its
one-shot Python helper resolved the window directly. The native path used
`mindectl-ipc` and the warm `minde-a11y --serve` process over `a11y.sock`.

| Workload | Pre-wave Guile + one-shot | Forced one-shot | Native + daemon | Speedup vs pre-wave | Speedup vs forced |
|---|---:|---:|---:|---:|---:|
| Find, 23 nodes | 208.182 / 213.204 | 181.558 / 184.468 | 20.553 / 24.125 | 10.13× | 8.83× |
| Find, 976 nodes | 551.500 / 584.848 | 510.741 / 600.986 | 111.065 / 115.821 | 4.97× | 4.60× |
| Six form operations, 23 nodes | 1311.600 / 1343.914 | 1179.411 / 1348.907 | 113.580 / 132.674 | 11.55× | 10.38× |

The small fixture was `tests/clients/a11y-gtk3.py`. The large fixture used 160
nested widget groups and a final target button. Both node counts came from
the live accessibility tree. The six operations found a button, selected a
unit, set a field, inspected it, then focused the button and the field.
Both one-shot arms ran six separate CLI invocations. The native arm
sent all six operations in one `mindectl a11y batch` invocation.

### Compositor control

Guile and native timings include a fresh launcher process per command.
Each persistent `mindectl batch` sample timed one newline-delimited JSON
request and its full response after the process was warm. The screenshot
action allocated a receipt and waited for completion. Each resulting file
was checked for its PNG signature.

| Workload | Guile | Native | Persistent batch | Native vs Guile | Batch vs Guile |
|---|---:|---:|---:|---:|---:|
| `eval "(+ 1 2)"` | 23.186 / 23.721 | 6.089 / 6.290 | 0.471 / 0.605 | 3.81× | 49.22× |
| `query windows --json` | 25.061 / 25.778 | 6.500 / 7.346 | 0.887 / 0.995 | 3.86× | 28.24× |
| `query desktop --json` | 25.862 / 27.046 | 7.029 / 7.471 | 1.473 / 1.586 | 3.68× | 17.55× |
| `call screenshot … --wait --json` | 46.648 / 47.175 | 28.860 / 30.143 | 23.654 / 24.670 | 1.62× | 1.97× |

### Phase 2 launcher and hot-path measurements

The Guix package installs the native ELF as `bin/mindectl`, so native commands
incur zero shell-wrapper overhead. To measure that launch path in the same dev
profile as the checkout wrapper, each invocation ran `eval "(+ 1 2)"` against
an idle nested compositor and checked the result. After two warmup rounds,
21 samples per arm rotated through all six launch orders.

| One-shot launch path | Median (ms) | P95 (ms) |
|---|---:|---:|
| Direct ELF (`target/debug/mindectl-ipc`) | 2.046 | 2.155 |
| Checkout wrapper (`scripts/mindectl` → same ELF) | 6.114 | 7.110 |
| Forced Guile (`MINDE_NO_NATIVE_CTL=1 scripts/mindectl`) | 23.222 | 23.832 |

| Workload | Phase 2 result |
|---|---|
| Unicode keymap generation | Median lookup fell from 2,289 µs uncached to 0.6 µs on a hit. The 16-entry LRU is scoped to the seat keymap generation and retains no borrowed XKB handle. |
| PNG screenshot encoding | The default pure-Rust encoder produced 49–155× smaller files and encoded faster than the stored-block path on the UI and solid frames at 1080p and 4K, with zero new crates. |
| Event journal replay | Caching parsed journal entries made a 500-event `events-since` query 3.97× faster. |

## End-to-end Rust and Scheme performance pass — 2026-11-27

A multi-wave optimization pass on `perf/hillclimb` (from base `8de4887`)
reduced allocation, redundant traversal, timer churn, and event-loop stalls
across both the Rust/Smithay compositor and the Guile 3.0 policy/CLI stack,
with no public API changes (`doc/generated/api-catalog.scm` and
`doc/generated/keybindings.md` unchanged).

### Canonical Scheme & nested benchmarks (interleaved 5-pair medians, `8de4887` → final)

Compiled separately under Guix Guile 3.0.11 with `GUILE_AUTO_COMPILE=0` and
alternating A/B run order under concurrent host load:

| Workload | Baseline (`8de4887`) | Final (`perf/hillclimb`) | Speedup |
| --- | ---: | ---: | ---: |
| `tests/bench-sync-frames.scm` 12w (2,000 focus changes) | 26.60 µs | 12.30 µs | 2.16× |
| `tests/bench-sync-frames.scm` 100w (2,000 focus changes) | 104.00 µs | 18.70 µs | 5.56× |
| `tests/bench-sync-frames.scm` 12w `MINDE_BENCH_GAPS=1` | 30.50 µs | 13.30 µs | 2.29× |
| `tests/bench-sync-frames.scm` 12w `MINDE_BENCH_STATUS=1` (tmpfs) | 834.70 µs | 359.90 µs | 2.32× |
| `tests/bench-sync-frames.scm` 100w `MINDE_BENCH_STATUS=1` (tmpfs) | 1,016.10 µs | 387.60 µs | 2.62× |
| `current-state-json` end-to-end (5,000 iterations) | 94.61 µs | 18.09 µs | 5.23× |
| `tests/bench-status-json.scm` generic `json-value` (20,000 iterations) | 62.75 µs | 52.36 µs | 1.20× |
| `tests/bench-key-dispatch.sh` (live nested, compiled) | 1.43–1.64 µs | 0.42–0.89 µs | ~2–3× |
| `tests/bench-nested.sh` idle / powered-off CPU | <0.2% / <0.2% | 0.00% / 0.00% | 0 extra renders |

Additional wave measurements (interleaved 5-pair medians against `8de4887` or
immediately preceding commit, stubbed primitives or GPU-free Rust replays):

- **Scheme policy, IPC, control & CLI**: suffixless `load-from-path` now loads
  compiled `.go` bytecode for `ipc-reply`, `event-stream`, `api-introspect`,
  and `keymaps/stumpwm`; `wm-handle-key` avoids rest-list consing and skips
  remap formatting when no remaps apply (400k forwarded keys: 935 → 130 ms CPU);
  zero-allocation placement planning (1,000w unchanged sync: 64.4 MB → 151.7 KB
  heap, 8.8× CPU); weak-key `%frame-leaves-cache` GC leak eliminated (10,300 →
  0 retained dead leaves after GC); O(N) bytevector window numbering (11.0×),
  bottom-up `tree-spec` (91.6× on 128-leaf chain), set-based dynamic retiling
  (9.3×), bulk head/group/restore/layout passes (3.4–15.4×), exact app-id rule
  index (3.7× at 1,000 rules); single-port `control-json` (3.5× CPU, 17.7× less
  heap at 1,000w); early-exit `window-group` (61×), sealed receipt reuse
  (128×), indexed menu navigation (47×), `stat`-hinted `mindectl subscribe
  --json` (49 → 2 file opens), fork-free `mindectl` wrapper (`eval` ~30.4 →
  25.9 ms), string-fragment UTF-8 status writes (also fixing ASCII `?`
  transliteration in the compositor), and fast IPC reply encoding (live nested
  `(desktop-snapshot)` reply: 1,651 → 389.5 µs).
- **CLI startup breakdown (`TODO.md`)**: `mindectl eval '(+ 1 2)'` spends ~19 ms
  in Guile exec/boot-9, ~5 ms loading `control-client.go`, ~1 ms socket/exit,
  and 0.24 ms inside the compositor (1–4% of total).
- **Rust core, commits, input & FFI**: role-gated popup lookups on surface
  commits (100 unrelated popups: 53,130 → 23.0 ns, 2 → 0 global searches);
  shared commit placement/geometry snapshot (3 → 1 Space lookups);
  constraint-first pointer-constraint checks (32 rects absent: 665 → 1.26 ns);
  Overlay-before-fullscreen pointer hits (100w: 1,533 → 388 ns); per-output
  layer arrangement (4 heads: 4 → 1 arrangements); cached keyboard-layout
  snapshots (180 → 1.10 ns/press, 4,096 → 16 locks); static `WmCommand::name()`
  (108.8 → 2.51 ns); keyed X11 lookup (100w: 631 → 30.4 ns) and cached X11 PIDs
  (100 → 1 XRes queries); cached absolute-device output routing (1,000 → 1
  scans, up to 9.5×); idle child reaper blocks when empty (4 → 0 wakeups/1.1s).
- **Rust rendering, capture & stalls**: output-targeted capture wakes (3 heads,
  1,000 requests: 1,000/1,000/1,000 → 1,000/1/0 renders); frame-callback output
  snapshotting & short-circuiting (12w: 2.96 → 1.11 µs); fused DRM scanout and
  presentation walks (6 → 3 surface visits); streaming PNG (4K: 484.5 → 286.2 ms)
  with shared BGRA snapshot; tight SHM single-copy (1.6×); message rasterizer
  (5.9–64×); zero-churn idle notifier (1,000 events, 8 listeners: 16,000 → 8
  timer ops, 1,727 → 24.6 µs); explicit syncobj zero-timeout fence wait fast
  path on `renderD128` (17,126 → 1,980 ns, 0 eventfds when ready); DPMS-off
  parked-frame timer gate (60 → 0 timers/dark minute); async off-loop DRM
  connector probing (4 × 50 ms delayed ports + 10-event burst: max event-loop
  stall 205.4 → 5.9 ms).

Limits: nested Xvfb suites do not exercise physical DRM/udev hardware, VT
switching, or GPU scanout throughput. Hardware validation on the reference
laptops (including hotplug, VT-switch probe cancellation, and `wf-recorder`
timing histograms) remains required before release.

## Wave 2B capture and redraw work — 2026-11-26

The baseline is `a827770` on `perf/hillclimb`. GPU-free replays alternate
the previous and current paths within the same process. The work counts
below are per workload. Physical DRM presentation latency and DMA-BUF
throughput require a hardware run.

| Workload | Work counted | Before | After |
| --- | --- | ---: | ---: |
| Two opposite 16×12 updates at 3840×2160 | Source bytes read | 33,177,600 | 1,536 |
| Two ext clients, one additional 7×5 repair | Destination bytes copied | 66,355,200 | 3,212 |
| One recorder or two matching recorders | Desktop assemblies per display frame | 2 | 1 |
| Simultaneous cursor-included and cursor-free captures | Desktop assemblies per display frame | 3 | 1 |
| 64×64 nested crop at 1× and 1.5× | Eligible layer trees imported | 8 | 1 |
| Nine SHM frames rotating through three warmed 4K targets | Target misses | 9 | 0 |
| Same nine frames under the 128 MiB cache budget | CPU readback bytes | 298,598,400 | 298,598,400 |
| 4,000 mixed redraw requests on eight heads | Output geometry reads | 24,553 | 7,857 |
| Same requests, with identical 7,394 scheduled heads | Staging vector allocations and growths | 3,612 | 0 |
| 10,000 undamaged frames, 25% dirtied during cooldown | Calloop timer registrations | 10,000 | 2,500 |
| 1,000 lock redraws at 4K, one 16×12 change every other frame, valid buffer age one | Submitted pixels | 8,294,400,000 | 8,390,208 |
| Same lock workload | Swaps | 1,000 | 500 |
| Unchanged 32-mode connector | Mode and preference write calls | 33 | 0 |
| Selecting a 48×48 cursor from 64 frames | Temporary decoded pixel bytes | 1,179,648 | 0 |

The median CPU times below come from one serial run of the interleaved benchmarks.

| Workload | Before | After |
| --- | ---: | ---: |
| Apply prepared 4K mappings and repair two destination buffers | 9,850,447 ns | 6,058 ns |
| Traverse 128 modeled windows, display only | 7,804 ns | 7,846 ns |
| Same traversal, one recorder | 15,558 ns | 7,668 ns |
| Same traversal, two matching recorders | 15,275 ns | 7,689 ns |
| Same traversal, opposite cursor choices | 23,446 ns | 7,706 ns |
| 4,000 mixed scheduling requests, eight heads | 3,433.33 µs | 1,354.90 µs |
| 10,000 cooldown decisions and timer registrations/removals | 1,241.04 µs | 381.81 µs |
| One unchanged 32-mode scan, userspace mode updates | 1,977 ns | 432 ns |
| Select a frame from an in-memory 64-frame cursor file | 543,806 ns | 530 ns |

Scene timings use Smithay’s real Space positioning with a point standing
in for each imported element. The capture timing covers CPU transfers
from prepared mappings. The cursor timing excludes disk I/O and the
subsequent construction of the selected render buffer.

The sparse transfer uses two readbacks and five destination rectangles.
Bounding-box transfer used one readback and two destination rectangles.
The test compares every byte of both repaired images. New cache images
start with a full read, and wlr destinations receive a full copy. Each
damage set holds at most eight rectangles. Merging uses a 64-pixel
allowance and collapses dense sets at seven-eighths coverage.

Nested probes counted one assembly per redraw for each recorder configuration.
A 64×64 crop included a popup and a colored subsurface outside the parent
rectangle. At both scales, every pixel matched the corresponding full-output
crop. Seven distant layer trees were culled before import.

The pressure replay fits three GPU targets and one 4K CPU image. Alternating
SHM clients therefore still need full CPU rehydration, while retaining
targets avoids their reallocation and preserves source damage history.
The cache accounts for its own image storage and retains the existing
exception for a single oversized scene.

Point-based redraws account for the remaining geometry reads. Per-render
Space and popup maintenance is retained because independent Wayland and
Xwayland events can change surface membership between output renders.
Cropped captures use live popup and subsurface bounds. X11 surface trees
and cursor trees remain eligible where conservative early bounds are
unavailable.

Run the GPU-free replays from the repository root.

```sh
guix shell -m manifest.scm -- sh -ec '
  export LD_LIBRARY_PATH="$GUIX_ENVIRONMENT/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
  for test in benchmark_sparse_capture benchmark_capture_cache_pressure \
              measure_shared_scene_assembly measure_wave_2b_scheduler measure_lock_damage \
              benchmark_unchanged_connector_modes benchmark_cursor_selection; do
    cargo test --locked --bin minde "$test" -- --ignored --nocapture --test-threads=1
  done
'
```

## Shared screen-capture work — 2026-11-14

The `capture-damage` regression first reproduced full 1280×800 damage on an
unchanged ext capture. It now observes no damage for that request. After a
16×12 surface update, two capture sessions receive that changed rectangle;
the `capture-render` and `capture-readback` probes each advance once. A further
unchanged capture advances neither counter. Pixel comparisons also verify
client-requested repairs outside the changed rectangle, fresh buffers, slow
sessions whose damage history expired, and images evicted from the cache.

Matching output geometry, region, cursor choice and renderer context share a
persistent offscreen image. Its damage tracker uses age one because that same
image is retained. Shm readback updates a bounding rectangle around accumulated
damage in shared CPU pixels; it no longer reads a full output for each client.
Ext client buffer damage determines additional copies from those pixels. Wlr
has no buffer-age input, so its destination receives a complete CPU copy, while
`copy_with_damage` waits when the source is unchanged. DMA buffers receive GPU
copies without CPU readback. Captures still assemble a separate scene from the
display, and disjoint damage can enlarge the readback bounding rectangle.

These are measured work counts and pixel/protocol checks in an isolated nested
session with Mesa software rendering. They do not establish GPU throughput or
DRM frame latency. The requested `wm-timing-stats` render histograms with and
without wf-recorder on the reference laptops remain hardware verification.
The two new probes expose capture render/readback time for that comparison.
Reproduce the automated checks with `sh tests/screencapture-e2e.sh` in the
project Guix environment.

### Reference-laptop capture comparison

For issue #155, use a disposable DRM session on each reference machine (X1
and T450s). Keep the same animating application, output mode, scale and power
profile for both phases. Record the machine/GPU, tested revision, application,
recorder version and exact recording command alongside the snapshots.

From the repository, collect a 30-second interval with no recorder running:

```sh
mkdir -p build/hardware
capture_report=$(mktemp -d build/hardware/capture.XXXXXX)
snapshot() {
    scripts/mindectl eval '(list (getpid) (wm-version)
      (wm-runtime-info) (wm-timing-stats))' >"$capture_report/$1.scm"
}
snapshot baseline-before
sleep 30
snapshot baseline-after
```

Start `wf-recorder` on that same output in another terminal, retain its log,
and allow five seconds for startup. While it continues recording, run:

```sh
snapshot recording-before
sleep 30
snapshot recording-after
```

Stop the recorder, verify the video contains changing frames, and retain the
four snapshots with the hardware report. The PID must stay the same, uptime
must increase, and the reported backend must be `udev`. A restarted compositor
or a failed recording invalidates the comparison.

Each probe is `(name count total-us max-us (b1 b2 b3 b4 b5))`. For `render`,
`capture-render` and `capture-readback`, subtract the before count, total and
each bucket from the corresponding after value. The buckets are disjoint:
0–100, 101–1,000, 1,001–4,000, 4,001–16,600 and above 16,600 microseconds.
Divide the total delta by the count delta for the interval mean; report no
samples when the count delta is zero. `max-us` is a lifetime maximum and cannot
be subtracted to obtain an interval maximum. These probes measure time inside
compositor operations, not end-to-end display latency. Add the measured
histograms and evidence paths here when both machine reports are available.

## Surface commits and layer arrangement — 2026-11-13

The `surface-commits` scenario in `tests/frame-callbacks-e2e.sh` keeps a
hidden native client painting at 20 Hz while a visible layer bar paints at
1 Hz. After startup, 60 hidden paints and three bar paints previously
caused 63 renders and three usable-area/layer arrangements. They now cause
three renders and zero arrangements, measured through `wm-timing-stats`.
The new `arrange-layers` probe counts calls to `update_usable_area`.
This is one isolated nested output under Xvfb with Xwayland disabled;
it does not measure physical DRM presentation or multiple GPU outputs.

Commits select affected outputs from current surface ownership and retain
the previous footprint so shrinking or removing content still repaints.
Hidden windows arm their callback timer without a render. Window ownership
uses weak surface references that are cleared on unmap, including X11
association and remapping. Layer commits compare placement fields, while
new popup/subsurface roles receive their output association independently.
The regression also verifies real exclusive-zone changes and synchronized
child commits. Existing callback tests cover hidden progress and reveal.

## Control inspection and receipt observation — 2026-11-13

In `tests/control-test.scm`, after gathering an initial snapshot of four
windows, one receipt allocation and 100 status queries previously made 404
per-window geometry reads. They now make zero. Two further snapshots, one
ordinary and one redacted, previously made 12 geometry reads and now reuse
the gathered facts without any. These are instrumented work counts with
Rust stubs, not latency measurements.

Policy invalidation and native geometry, lock and output checks determine
the revision without serializing a desktop fingerprint. A fresh snapshot
indexes frame locations once per group; cached replies copy their data so
Scheme callers cannot mutate retained facts. Receipt polling needs no
snapshot. The CLI socket tests additionally require quiet event waits,
prompt wakeups, deadline enforcement and increasing fallback polling delays.

## Interactive geometry notifications — 2026-11-13

The nested input-lifecycle regression sends 500 virtual-pointer motions in
one burst. Before coalescing, its subscriber had already received 278
`window-geometry` events after 91 ms, when the rate assertion stopped the
test. With coalescing, the same burst produced one update during an 80 ms
pause, followed by one geometry update and one settled event on release.
The replay journal retained the complete sequence without a gap. A second
scenario covers 500 committed size changes during a native resize.

One pending rectangle per dragged window replaces intermediate notifications;
a shared 50 ms timer drains those rectangles. Release and cancellation flush
immediately, and a native resize also flushes its final acknowledged commit.
Direct geometry inspection and revision checks stay current on every change.
This measures observation traffic, not rendering or input latency. Reproduce
with the `geometry` input-lifecycle case in `tests/session-lock-e2e.sh`.

## Nested redraw scheduling — 2026-09-07

The nested backend requested another redraw after every render, including
frames with no damage and powered-off outputs. With no buffer swap to pace
unchanged frames, it repeatedly rebuilt the scene while idle.

Scene changes now wake a coalescing calloop source. Requests within the
nested output's advertised 60 Hz interval share a pending redraw; a one-shot
timer supplies pacing when necessary. An idle output has no recurring redraw
timer. Surface commits, captures, window raising, output configuration, power
changes and lock transitions wake rendering explicitly.

Measured with an isolated Xvfb display, Mesa software rendering, the optimized
dev profile, no application windows, and a five-second sampling interval:

| State | Before | After |
| --- | ---: | ---: |
| Idle | 81.39% CPU | Below 0.2% CPU |
| DPMS off | 113.21% CPU | Below 0.2% CPU |

CPU percentages are relative to one core; renderer worker threads can push a
process above 100%. Both after samples consumed zero measured scheduler ticks;
with 100 ticks/second, this five-second test resolves increments of 0.2%, not
literal zero CPU usage. Startup is excluded. The before binary includes the
layer-list allocation cleanup, so that cleanup is not credited with these gains.
These measurements do not establish DRM input-to-display latency or hardware
GPU performance.

Reproduce from the repository root:

```sh
guix shell -m manifest.scm -- sh tests/bench-nested.sh
```

`MINDE_BENCH_OUT` selects the artifact directory (default: a private
directory below `TMPDIR`, printed on exit); `MINDE_BENCH_DISPLAY` selects the isolated X display
(default `:97`). The benchmark builds the current checkout, reports process CPU
from `/proc`, and checks that IPC still responds after powering the output on.
It does not restart or alter the user's desktop session.

Validation covers virtual keyboard text delivery to foot, virtual pointer
motion, ext-image-copy capture with grim, wlr-screencopy video recording, and
DPMS off/on. The DPMS test checks host pixels as well as protocol state to catch
missed redraws.

## Scheme focus baseline

Before further policy changes, `tests/bench-sync-frames.scm` with 10,000 focus
changes reported 116.9 microseconds per call with 12 windows and 373.5 with 100.
Each focus change sent two placements. These are synthetic measurements with
Rust primitives stubbed; status publication, rendering and client response time
are excluded. They do not explain extreme desktop latency by themselves.

Remaining investigation should measure the real event-loop and client paths,
and include status publication when profiling policy work. See the remaining
[design decisions and measurement questions](../TODO.md); the results here
apply only to the workloads and environments described.

## DRM presentation membership — 2026-09-07

The presentation-feedback pass now uses `Space::elements_for_output` instead
of calling `outputs_for_element` for every window. The old path repeatedly
searched Space's element list and allocated a temporary output Vec per window;
the iterator walks the same cached membership directly in stacking order.

A GPU-free benchmark using Smithay's real Space implementation and synthetic
window identities/geometries measured 5,000 passes over two outputs:

| Windows | Previous walk | Direct iterator |
| --- | ---: | ---: |
| 12 | 1.518 µs | 0.443 µs |
| 100 | 26.224 µs | 3.706 µs |
| 1,000 (stress case) | 1,680.702 µs | 38.672 µs |

These figures cover membership selection only, excluding GPU rendering and
surface traversal. At ordinary window counts this is a small saving; it does
not by itself explain severe input lag. A regression test checks membership
and stacking order with overlapping outputs, parked windows, movement before
and after refresh, raising, window removal and output removal. All 72 regular
Rust tests pass; the measurement test is ignored during normal test runs.

Run the benchmark in the project Guix shell:

```sh
LD_LIBRARY_PATH="$GUIX_ENVIRONMENT/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" \
  cargo test --locked space_bench::bench_output_membership -- --ignored --nocapture
```

## Installed policy versus checkout

Read-only inspection of the active DRM session found an older installed build:
`wm-timing-stats` was unbound, its status publisher still wrote both files
synchronously, and its frame policy had no placement cache. Editing or pulling
this checkout does not update an already running compositor.

Running the same synthetic focus benchmark against the installed Scheme source
and the checkout (10,000 iterations, automatic compilation disabled, isolated
empty cache) gave:

| Windows | Installed policy | Checkout policy | Placements per focus, installed → checkout |
| --- | ---: | ---: | ---: |
| 12 | 216.7 µs | 118.3 µs | 24 → 2 |
| 100 | 723.8 µs | 379.0 µs | 200 → 2 |

These differences come from fixes already present in the checkout, not just
this optimization pass. Rust work and status publication are excluded from this
table. To include status generation and file writes in future policy comparisons,
set `MINDE_BENCH_STATUS=1` when running `tests/bench-sync-frames.scm`. That mode
uses a temporary runtime directory and drains deferred writes after each focus
change, so it measures the complete per-event work rather than allowing thousands
of changes to coalesce into one final write.

## Loading the main policy bytecode — 2026-09-08

A successful package build was not sufficient to prove that its bytecode was
used. The package installed `site-ccache/init.go`, but the Rust startup path
called `(load "/absolute/path/init.scm")`. Guile's absolute loader searched for
a differently named compiled file and then checked its autocompile cache.
With automatic compilation disabled and an empty cache, the main policy ran in
the evaluator. A populated developer cache could hide the problem.

Bundled initialization now uses `load-from-path`, which finds `init.go` through
the compiled load path and checks freshness. Explicit custom init files keep
absolute-path loading, including files also named `init.scm`. The default init
path now follows the resolved Scheme directory instead of a build-time checkout
path that does not exist after installation.

The isolated keyboard benchmark inspects `program-sources` to assert the intended
execution mode, then measures 1,000 ordinary unbound key dispatches through the
real `wm-handle-key`. One fresh-cache run measured 2.31 µs per interpreted call
versus 1.43–1.48 µs compiled; a repeat measured 2.47 versus 1.61–1.64 µs. These
numbers include the same benchmark-loop overhead and exclude IPC startup and
client rendering. They are modest savings for this short path, not a claim to
have measured end-to-end desktop latency.

```sh
guix shell -m manifest.scm -- sh tests/init-bytecode-e2e.sh
guix shell -m manifest.scm -- sh tests/bench-key-dispatch.sh
```

The nested fixture gives the compositor a fresh cache. Set
`MINDE_NESTED_PACKAGE=/gnu/store/...-minde-...` to test an installed package's
binary, Scheme source, compiled cache and runtime library paths instead of the
development build. `MINDE_NESTED_INIT` selects a custom init for regression tests.

Actual package builds also exposed a missing SRFI-1 builder import in bytecode
installation and missing X11 runtime library paths for the advertised nested
backend. Both are fixed in `guix.scm`.

## Interactive resize dispatch

Xdg resize grabs now defer their latest requested size to one idle callback per
event-loop dispatch. A synthetic regression feeds 1,000 distinct sizes before
flushing: the queue produces one callback and the final size, instead of 1,000
immediate configure attempts. Returning to the previously sent size produces no
configure. Release still sends its final size immediately and cancels the queued
callback; grab replacement also cancels pending work.

This is a deterministic work-count check, not a real pointer latency benchmark.
Events arriving in separate dispatches still send separate configures. There is
no fixed frame delay and the X11 resize path is unchanged.

`tests/resize-e2e.sh` exercises Super+right-drag with a real Foot client in an
isolated nested compositor. It checks the final xdg configure and saved floating
rectangle after a burst/release, then checks that a held drag delivers a configure
before release. The client disables terminal-cell snapping to make the pixel
assertions deterministic. Both scenarios pass; the gate is in `make check-e2e`.

In the same four-motion burst plus release, the pre-batching package
(`51l6p34f75c41jp8lk8fqdrxzw0lnwf5-minde-1.0.0-rc1`) sent five xdg toplevel
configures: 650×410, 660×420, 670×430, 700×500 while resizing, then 700×500 on
release. The updated development build sent one, the final 700×500 release.
The separate held-drag scenario sent an in-progress and a final configure in
both builds. These are observed protocol counts for this controlled run;
event scheduling can change batching, so this is not a universal 80% reduction
or a latency measurement. Logs: `/tmp/minde-resize-before/foot.log` and
`/tmp/minde-resize-e2e/foot.log`.

## DRM frame callback selection

The parked-window check runs only on the first output that has a live render
surface, and only for windows that do not overlap that output. Powered-off
outputs remain in the visibility check, so their windows do not become parked
merely because the monitor is dark. Previously every window queried output
geometry on every output pass, even when its callback eligibility was known.
Hidden windows receive pending callbacks at most once per second through a
single shared timer. It runs only when callbacks are pending and does not
require another GPU render to wake an idle hidden client. Revealed windows
resume normal callbacks immediately. The timer rechecks visibility, lock and
output availability; windows on powered-off monitors remain paused.

`tests/frame-callbacks-e2e.sh` measures a native 800×600 raster client whose
drawing is paced by `wl_surface.frame`, including fresh buffer uploads. CPU
figures come from `/proc` process counters as a percentage of one core. This
is a private nested session with a four-second hidden sample, not a physical
GPU benchmark or a measurement of a particular media player.

| Hidden sample (4 s) | Before pacing | After pacing |
| --- | ---: | ---: |
| Frame callbacks | 238 | 3 |
| Client CPU | 39.74% | 1.00% |
| Compositor CPU | 7.50% | 0.50% |

The first hidden callback waits up to one second, so this short sample contains
three callbacks under the one-per-second limit. Visible animation delivered
57 callbacks in the initial one-second sample and 59 after reveal. These are
single-run measurements, not stable performance guarantees.

The GPU-free `bench_frame_callback_selection` benchmark uses the production
selector with real Smithay Space geometry and checks identical selected window
IDs with all outputs on before timing 1,000 passes:

| Windows, two outputs | Full walk (µs/pass) | Current selector (µs/pass) |
| --- | ---: | ---: |
| 12 | 8.368 | 3.243 |
| 100 | 47.904 | 22.689 |
| 1,000 | 1253.085 | 923.603 |

The fixture includes windows on each output, spanning both, and parked offscreen.
Timing includes collecting selected IDs, but excludes client surface traversal
and GPU work. The remaining `element_geometry` lookup is linear per window.
Cached output membership cannot simply replace this check: Smithay refreshes it
from bounding boxes, whereas this callback path uses current window geometry.

```sh
guix shell -m manifest.scm -- cargo test --locked bench_frame_callback_selection -- --ignored --nocapture
```

## Status JSON string writes

Ordinary JSON strings (keys, titles, application IDs) now use one bulk `display`
instead of one port operation per character. Strings containing quotes,
backslashes or control characters retain the escaping writer. Differential tests
cover empty strings, Unicode and all 32 control characters.

A fixed real status object, serialized 20,000 times in separately compiled
processes, measured 141.88 µs/object before and 114.87 µs/object after; a repeated
after run measured 110.75 µs/object. These exclude filesystem I/O and state
construction. An attempted in-process binding-swap comparison was rejected:
a guard demonstrated that Guile had inlined the private writer.

The complete 12-window focus benchmark including real per-event status writes
measured 864.2 → 837.5 µs/event; at 100 windows, 1118.0 → 1089.2 µs/event. These
small end-to-end differences may include filesystem noise. The isolated JSON
measurement establishes the serializer improvement, not desktop latency.

```sh
guix shell -m manifest.scm -- sh -c 'make compile-scheme && GUILE_AUTO_COMPILE=0 GUILE_LOAD_COMPILED_PATH="$PWD/build/ccache" guile -L scheme tests/bench-status-json.scm'
```

Run each source revision separately; replacing a private module binding at
runtime does not reliably replace its compiled callers.

## Integrated package validation

The combined changes build successfully as
`/gnu/store/fs8cal1hqbzxg4xr8vvsg63nb917zs2y-minde-1.0.0-rc1`, with revision label
`1ce1abe-performance-integrated-20260908`. Package contents, compiled main policy
and custom init loading, real-client resize, virtual input, both capture
protocols, and output-power protocol/pixel checks all pass against this artifact.

The packaged nested compositor again recorded no process CPU ticks during each
five-second idle and powered-off sample: below the 0.2% single-core measurement
resolution. This does not measure the active DRM desktop or input-to-display
latency. Logs are in `/tmp/minde-integrated-validation.log`; CPU results are in
`/tmp/minde-integrated-cpu/measurements.txt`.

The full source-tree `./check` gate also passes after regenerating API and package
documentation. The API inventory and signatures were checked unchanged; the API
reference hash was refreshed for current source links and the already-implemented
`focus-window-by-id!` return-value description. The package has not been installed
into or used to restart the active desktop.

## Distinct window counts in status

`group-status-summaries` now counts unique window IDs with a hash table instead
of building a deduplicated list. Mirrored/repeated IDs retain their original
counting semantics. Empty lists and large exact integer IDs are covered by tests.

The compiled `tests/bench-window-count.scm` benchmark includes 25% duplicate IDs:

| Distinct IDs | List (µs) | Hash (µs) |
| --- | ---: | ---: |
| 12 | 15.71 | 10.52 |
| 100 | 584.42 | 90.33 |
| 1,000 | 60792.98 | 1088.26 |

A sequential, separately compiled before/after run of 2,000 focus changes with
100 windows and actual status-file writes measured 4113.3 → 3795.0 µs/event
(about 8%). Absolute timings were higher than earlier runs, so those earlier
numbers are not used as this change's baseline. Maximum event time did not
improve (18.96 → 23.08 ms); this is an average-work reduction, not evidence of
improved tail latency. Detailed results: `/tmp/minde-count-ab.log`.

The nested render probe now also records actual redraw scopes. Its idle
benchmark observed one startup render before/after the idle sample, and two
renders before/after the powered-off sample: zero recurring redraws in either
five-second interval. The startup render took 269.5 ms in the software-rendered
fixture; this is initialization, not a steady-state frame timing.

These counting and measurement changes postdate the integrated package above.

## Profile-guided JSON escaping scan

A 1 kHz Guile CPU sample of the 100-window, status-enabled focus workload
attributed 6.39% self time to the per-character JSON escape predicate. The
bulk-string fast path now scans with a precomputed character set containing
exactly U+0000–U+001F, quote and backslash. It avoids the Scheme predicate call
for each character while preserving the existing escaping writer.

A fresh pair of separately compiled 20,000-object serialization runs measured
419.67 → 239.06 µs/object (43%). These absolute times differ from earlier runs;
only this contemporaneous pair is used for the comparison. All status tests,
including Unicode and each control character, pass. Profile and paired timing
results are in `/tmp/minde-status-profile.log` and
`/tmp/minde-json-charset-{before,after}.log`. No input-to-display latency claim
is made from this serializer benchmark.

Status publication also reuses the output snapshot taken for its no-output
check when constructing the JSON body. A counting regression verifies one
`wm-outputs` query per publication instead of two. This avoids a redundant FFI
conversion; no separate latency improvement is claimed for this small change.

## Active DRM session after reconfiguration (2026-09-09)

The running executable and both Home/system profile links now point to
`/gnu/store/gbd7ys8rky9s1lnqwjqrnx5j3m7wj524-minde-1.0.0-rc1/bin/minde`.
The runtime identifies the backend as udev. The package version labels itself
`local-checkout`; the store path, rather than that label, identifies this build.

A read-only 20.03-second sample subtracted timing counters at its boundaries
and checked that the process identity and executable did not change:

- CPU: 2.1% of one core during the observed desktop activity.
- Render: 397 calls, mean 649.76 µs. Of those, 378 were at most 1 ms,
  nine were 1–4 ms, ten were 4–16.6 ms, and none exceeded 16.6 ms.
- Applied commands: 11 calls, mean 29.27 µs, none above 1 ms.
- Key dispatches: zero; this interval cannot establish input latency.

This is an active desktop observation, not a controlled idle benchmark or a
before/after comparison. Render duration measures compositor work, not the
complete input-to-display path. Raw aggregate results are in
`/tmp/minde-live-drm-sample.json`; no window titles or input contents were saved.

## Avoid allocating unchanged placement rectangles (2026-09-09)

`apply-placements!` now compares cached rectangle coordinates directly, avoiding
four temporary cons cells for each checked tiled placement. Changed placements
still populate the same rectangle cache, and floating/failed placements retain
their invalidation behavior. A primitive-boundary regression covers each
coordinate, repeated floats, and retries after an unknown-window result.

A separately compiled before/after focus benchmark with installed Guile 3.0.9,
a fresh temporary bytecode cache, and 1,000 focus changes measured:

| Windows | Before (µs/change) | After (µs/change) |
| --- | ---: | ---: |
| 12 | 24.2 | 22.9 |
| 100 | 81.1 | 77.2 |
| 1,000 | 653.1 | 532.3 |

Both variants sent exactly two placements per focus change. This isolates policy
synchronization with stubbed Rust primitives; status writes and client rendering
are excluded. The small-window differences are modest, while the large-window
case improves by about 18%. Maximum timing did not improve, so no reduction in
tail latency is established. Results: `/tmp/minde-placement-ab.log`.


### StumpWM-style gaps (2026-09-09)

Gap policy runs during layout synchronization, not rendering. With gaps
disabled, transient metadata is not queried. With StumpWM gaps enabled, one
batch supplies transient IDs per sync; placements retain the existing cache.

A compiled Guile comparison against `0043976`, 3,000 focus changes per case,
with status writes disabled:

| Windows | Before | Gaps disabled | Gaps enabled (5 inner / 10 outer / 20 head) |
| --- | ---: | ---: | ---: |
| 12 | 22.1 µs | 20.7 µs | 24.8 µs |
| 100 | 67.8 µs | 65.8 µs | 67.8 µs |

Every case sent two placements per focus change. These short sequential
samples are a regression check, not evidence of a speedup. The Scheme
benchmark stubs the Rust metadata lookup; it does not measure its window scan
or input-to-display latency. Set `MINDE_BENCH_GAPS=1` with
`tests/bench-sync-frames.scm` to exercise the enabled policy.

The isolated nested idle benchmark, both disabled and enabled, recorded no
CPU ticks in each five-second idle and powered-off sample (below 0.2% of one
core at this sampling resolution). Render counts were unchanged across each
sample. Use `MINDE_BENCH_GAPS=1 sh tests/bench-nested.sh` for the enabled case.
The gaps e2e test verifies actual background pixels, border alignment,
client configure sizes, toggling, and fractional output scaling at 1.5.
