# Minde

Minde is a Wayland compositor with an embedded Guile policy layer. It
uses StumpWM's groups/heads/frames/window model, while Smithay owns
Wayland, Xwayland, rendering, input, outputs and backends.

The project is unreleased and breaking changes remain intentional before
1.0. The current support/evidence boundary is tracked in the
[capability matrix](capability-matrix.md).

## Start here

- [First session](tutorial.md) — a walkthrough from a cold checkout to a
  running nested compositor.
- [Edit a live layout](tutorial.md#edit-a-live-layout) — try the Scheme
  expression from the first demo and bind a shortcut to arrange two windows.
- [Concepts](concepts.md) — the groups/frames/window model.
- [Configuration](configuration.md) — the Guile init file and reload;
  includes [outputs and multiple monitors](configuration.md#outputs-and-multiple-monitors).
- [Architecture](architecture.md) — the Rust/Guile boundary.

## Reference

- [Scheme API reference](generated/api-reference.md) — live module exports
  and docstrings, generated from source.
- [API browser](generated/api-browser.html) — the same reference as an
  interactive page: navigation, docs, and a source panel showing each
  binding's real source text on click, not just a link to it.
- [Default keymap](generated/keybindings.md) — loaded key tables, generated.
- [Field manual](generated/manual.html) — a single-page index of the
  reference docs plus scripted command demonstrations (video capture is
  opt-in/local; see [demonstrations](demonstrations.md)).
- [IPC and Eww](ipc-eww.md) — the schema-v1 status contract external tools
  consume.
- [Control client and REPL](agent-control.md) — inspect a session and
  call commands from scripts or agents.

## Operating it

- [Guix packages](releasing.md#package-entry-points) and [SDDM setup](guix-system.scm)
- [Screen sharing](screen-sharing.md)
- [Optional text cursor trail](../tests/caret/README.md)
- [Debugging](debugging.md)
- [Diagnostics](diagnostics.md)
- [Testing](testing.md) and [application testing](application-testing.md)
- [Hardware validation](hardware-validation.md)
- [Security model](security.md)
- [Releasing](releasing.md)
- [Reusable packages](reusable-packages.md)

## Project status

- [Release roadmap](release-roadmap.md)
- [Support](support.md)
