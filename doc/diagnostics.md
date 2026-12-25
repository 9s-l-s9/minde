# Diagnostics, status, and reports

This interface defines schema version 1 for external status consumers and diagnostic
reports. The public interfaces are `mindectl`, `(minde status)`, and the
atomic status file. Arbitrary `eval` remains available for trusted local
automation, but bars and monitoring tools should use `query` or `subscribe`.

## Status commands

```sh
scripts/mindectl query state --json
timeout 5 scripts/mindectl subscribe --json
```

`query` returns one current document. `subscribe` prints the current document
and then only changed documents, one compact JSON object per line. It watches
the atomically replaced status file while confirming that the compositor IPC
socket still exists.

The status file is mode `0600` at:

- `$MINDE_STATUS_PATH`, when nonempty;
- otherwise `$XDG_RUNTIME_DIR/minde/status.json`;
- otherwise `${TMPDIR:-/tmp}/minde-UID/status.json`.

Empty environment values are treated as unset. The fallback directory has
mode `0700` and also contains the IPC/event sockets and `minde-status`
compatibility file; `mindectl` uses the same resolution rules.

The historical `$XDG_RUNTIME_DIR/minde-status` one-line text file remains
available for existing eww configurations.

## State schema version 1

Every document contains:

| Field | Meaning |
|---|---|
| `schema_version` | Integer schema discriminator, currently `1` |
| `sequence` | Monotonic counter incremented only when published state changes |
| `generated_at_ms` | Unix timestamp in milliseconds |
| `runtime` | Backend, Xwayland state/display, and compositor uptime |
| `groups` | Ordered group names, focus, window counts, float/dynamic flags |
| `focused_group` | Current group name |
| `focused_window` | ID, title, app ID, and urgency, or `null` |
| `urgent_windows` | Ordered urgent window IDs |
| `outputs` | Stable ID, usable geometry, and connector name per output |
| `layout` | Manual layout spec or dynamic master position/ratio and head mode |

Adding optional fields does not change the schema version. Removing fields,
renaming fields, or changing their types requires a new version. Consumers
must reject unsupported versions instead of guessing.

Scheme callers can use `current-state`, `current-state-json`,
`current-status-text`, `status-file-path`, and `publish-status!` from
`(minde status)`. `current-state` is an alist; arrays are vectors.

## Logging and retained evidence

Human tracing is the default. Set `MINDE_LOG_FORMAT=json` before startup for
newline-delimited JSON containing `timestamp_ms`, `level`, `target`, and typed
event fields. `RUST_LOG` continues to select targets and levels in either
format. Non-finite floating-point fields use the strings `"NaN"`, `"inf"`
and `"-inf"`; finite values remain JSON numbers.

The packaged login wrapper retains six session generations:

- `$XDG_STATE_HOME/minde/session.log` (current);
- `$XDG_STATE_HOME/minde/session.previous.log` (previous);
- `$XDG_STATE_HOME/minde/session.previous.2.log` through
  `session.previous.5.log` (older, oldest last).

Each login shifts the generations by one and drops the oldest. Rust panics continue
to append to `crash.log`. Keybinding, configuration-reload, and IPC Scheme
errors now log a Guile backtrace before returning control to the compositor.

## Trace of mindectl calls

To learn where scripts and agents struggle, let `mindectl` record its calls.
It does so while this file exists:

```sh
install -Dm600 /dev/null "${XDG_STATE_HOME:-$HOME/.local/state}/minde/trace.jsonl"
```

Delete the file to stop. No session restart is needed. Tracing covers calls
through the native client. Local help and version requests, direct IPC
connections and calls handled entirely by the shell or Guile client bypass it.

Each call appends one JSON line:

| Field | Meaning |
|---|---|
| `ts_ms`, `ms` | Start as Unix time, and duration, in milliseconds |
| `callers` | Processes above the call as `name:pid`, nearest first |
| `command`, `arguments` | Subcommand and its arguments, at most 600 characters |
| `result` | `ok`, `refused` for a bare `#f`, `error`, or `delegated` to the Guile client, whose outcome is not recorded |
| `code`, `error` | Exit status and a recognized error code, `unclassified` or `no-diagnostic` |

The trace keeps recognized commands, operations, options and positional
window IDs. It masks free-form arguments, including complete Scheme expressions,
option values and unknown commands, with `…`. A command that is killed leaves
no line, and `batch` counts as one call. Recording stops at 100 MiB.

`scripts/trace-report.sql` summarizes the file with DuckDB:

```sh
guix shell duckdb -- duckdb < scripts/trace-report.sql
```

It lists calls per harness, operations with refusals and errors, and repeated
calls. The coordinate report only applies to older traces that included
Scheme expressions.

## Redacted report bundle

```sh
scripts/mindectl report --output /tmp/minde-report
```

The output directory must not already exist and is created mode `0700`.
The command fetches required state before creating that directory, so a failed
state request leaves the destination available for retry. Each IPC exchange,
including `query state --json`, has a two-second deadline. Transport failures
exit with status `3` and a short error on stderr. Optional timing and drift
requests may fail or time out while the rest of the report is still collected.
An output directory created by another process during state retrieval is
preserved and the command fails without writing into it.
It contains:

- `report.txt`: report version, minde version, kernel, redacted config path,
  seat selection, and manifest links;
- `state.json`: the redacted state view (focused ID retained; title and app ID
  omitted);
- `drm.txt`: visible DRM card and driver names;
- `recent-errors.log`: at most 200 warning/error/panic lines from the current,
  previous, and crash logs.

Recent-error collection drops lines likely to contain titles, app IDs,
clipboard data, commands, or evaluated source and replaces the home directory
with `~`. It never records clipboard contents or dumps the environment. Inspect
the bundle before sharing it because application and driver error text can
still contain information not known to minde.

## Owner verification

Run the local checks first:

```sh
make check-scheme check-api check-static
make check-rust
make check-e2e
```

In a nested or login session:

```sh
scripts/mindectl query state --json
timeout 5 scripts/mindectl subscribe --json
scripts/mindectl report --output /tmp/minde-report
```

Switch groups, focus windows, change a layout, and start/stop an application.
The subscription must emit changed documents with increasing sequence values.
Check `status.json` with a JSON parser, inspect every report file, and confirm
that no title, clipboard text, command argument, or absolute home path appears.
Then deliberately evaluate an error:

```sh
scripts/mindectl eval '(error "backtrace-check")'
```

It must fail without terminating minde, and `session.log` must contain a
Guile backtrace. After one compositor logout/login, both `session.log` and
`session.previous.log` must exist; after two, `session.previous.2.log` too. Set `MINDE_LOG_FORMAT=json` for one
nested run and confirm every emitted tracing line is valid JSON.

## Timing and mirror consistency

The report also contains `timing.txt`, the `(wm-timing-stats)` histograms
of command application, key dispatch, rendering and layer arrangement (counts at or below
100 us, 1 ms, 4 ms, 16.6 ms, and above), and `drift.txt`, the
`(mirror-drift)` list of facts whose policy-side mirror disagrees with the
compositor. An empty list `()` is the healthy state.

The histograms say how often a step was slow, not why. The compositor also
keeps the 32 most recent samples that exceeded one 60 Hz frame:

```sh
scripts/mindectl eval '(wm-timing-slow)'
```

Each entry is `(probe microseconds age-ms context)`. The context names the
bound key and its modifier bits, the command, the output with the frame's
outcome and pending captures, or the DRM device with the kind of connector
scan. It never contains typed text: a key that no binding consumed is recorded
as `unbound key`. The report does not include these samples.
Output comparisons use raw usable rectangles, before layout gaps or span
mode combine and inset them. Those layout settings do not constitute drift.
