# minde

*Lojban · [/ˈminde/](https://www.lojban.org/publications/reference_grammar/chapter3.html.en) · [to command](https://vlasisku.lojban.org/minde)*

A self-documenting, programmable Wayland desktop for humans and agents.

[![CI](https://img.shields.io/github/actions/workflow/status/9s-l-s9/minde/ci.yml?branch=main&label=CI)](https://github.com/9s-l-s9/minde/actions/workflows/ci.yml)
[![Guix build](https://img.shields.io/github/actions/workflow/status/9s-l-s9/minde/guix-binary.yml?branch=main&label=Guix)](https://github.com/9s-l-s9/minde/actions/workflows/guix-binary.yml)
[![GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue)](COPYING)

[![GNU Emacs showing pair! beside a terminal running Minde’s Scheme prompt](site/assets/pair.png)](https://9s-l-s9.github.io/minde/#demo)

[Watch the 19-second demo](https://9s-l-s9.github.io/minde/#demo).
Emacs starts alone. A custom shortcut, `C-t b`, brings a hidden terminal
alongside it.

## Why Minde?

- **Keep your layout.** Leave Emacs on the left. In the right
  [frame](doc/concepts.md), press `C-t p` to bring in a hidden window
  without moving Emacs.
- **Program Minde live.** Run `(describe-api "focus")` in `mindectl repl`.
  [Combine three GNU Guile Scheme procedures](doc/tutorial.md#pair-two-windows)
  into the shortcut from the demo.
- **Let agents inspect commands.** In the Scheme prompt, type
  `,help focus-window!`. An [agent](doc/agent-control.md#discover-and-inspect)
  can read the same arguments and effects with `mindectl help focus-window! --json`.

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

Development version: `1.0.0-rc1`. Xwayland support is experimental.
See the [capability matrix](doc/capability-matrix.md) before switching sessions.

## Contributing

Read the [contributor guide](CONTRIBUTING.md) and run
`guix shell -m manifest.scm -- ./check` before committing.

## Inspiration

Minde brings the frames and prefix keys of
[StumpWM](https://stumpwm.github.io/) to Wayland. Like buffers in [GNU Emacs](https://www.gnu.org/software/emacs/),
windows can come and go while the splits stay in place.

## Further reading

[First session](doc/tutorial.md) · [Keybindings](doc/generated/keybindings.md) ·
[Configuration](doc/configuration.md) · [Scheme API](doc/generated/api-reference.md) ·
[Manual](doc/index.md)
