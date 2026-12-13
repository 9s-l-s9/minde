# minde

*Lojban · [/ˈminde/](https://www.lojban.org/publications/reference_grammar/chapter3.html.en) · [to command](https://vlasisku.lojban.org/minde)*

A tiling Wayland compositor you can program live in GNU Guile Scheme.

[![CI](https://img.shields.io/github/actions/workflow/status/9s-l-s9/minde/ci.yml?branch=main&label=CI)](https://github.com/9s-l-s9/minde/actions/workflows/ci.yml)
[![Guix build](https://img.shields.io/github/actions/workflow/status/9s-l-s9/minde/guix-binary.yml?branch=main&label=Guix)](https://github.com/9s-l-s9/minde/actions/workflows/guix-binary.yml)
[![GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue)](COPYING)

## Why Minde?

- **Explore and extend Minde live.** Try `(describe-api "focus")` in
  [`mindectl repl`](doc/tutorial.md#pair-two-windows). Combine the Guile
  procedures behind your shortcuts and bind a new command on the spot.
- **Keep your layout.** Split the screen into [StumpWM-style frames](doc/concepts.md).
  Switch windows in a frame like switching buffers in Emacs. The splits stay put.
- **Give agents precise control.** [Scripts and agents](doc/agent-control.md#call-an-action-and-check-its-result)
  can discover actions, focus a window by ID and verify the result.
  Include the desktop revision to reject requests based on stale state.

## Demo

[![GNU Emacs showing the pair! command beside Minde’s live Scheme prompt](site/assets/pair.png)](https://9s-l-s9.github.io/minde/#demo)

[Watch the 19-second demo](https://9s-l-s9.github.io/minde/#demo) or
[try the Scheme example](doc/tutorial.md#pair-two-windows). One custom
shortcut, `C-t b`, brings a hidden terminal alongside Emacs.

## Getting started

With Git and GNU Guix installed, try Minde in a window on your current
Wayland or X11 desktop.

```sh
git clone --recurse-submodules https://github.com/9s-l-s9/minde
cd minde
guix shell -m manifest.scm -- scripts/run-nested
```

Focus the empty window. Press **Ctrl+t**, release both keys, then press
**Return**. Type `foot` and press Return to open a terminal. Use `C-t ?`
for help or `C-t s q` to quit.

[First session](doc/tutorial.md) · [Keybindings](doc/generated/keybindings.md) ·
[Configuration](doc/configuration.md) · [Manual](doc/index.md)

## Development

Development version: `1.0.0-rc1`. Xwayland support is experimental.
See the [capability matrix](doc/capability-matrix.md) before switching sessions.

Read the [contributor guide](CONTRIBUTING.md) and run
`guix shell -m manifest.scm -- ./check` before committing.
