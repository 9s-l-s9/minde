# minde

*Lojban · [/ˈminde/](https://www.lojban.org/publications/reference_grammar/chapter3.html.en) · [to command](https://vlasisku.lojban.org/minde)*

A self-documenting, programmable Wayland desktop for humans and agents.

[![CI](https://img.shields.io/github/actions/workflow/status/9s-l-s9/minde/ci.yml?branch=main&label=CI)](https://github.com/9s-l-s9/minde/actions/workflows/ci.yml)
[![Guix build](https://img.shields.io/github/actions/workflow/status/9s-l-s9/minde/guix-binary.yml?branch=main&label=Guix)](https://github.com/9s-l-s9/minde/actions/workflows/guix-binary.yml)
[![GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue)](COPYING)

Minde is a window manager for Linux. You choose how to divide the screen
and which window to show in each part.

[![A draft in GNU Emacs beside field notes identifying the bird at the bridge](site/assets/field-notes.png)](https://9s-l-s9.github.io/minde/#demo)

*Fig. 1. Checking a detail in the field notes without losing your place in
the draft.* [Watch the demo (10 s)](https://9s-l-s9.github.io/minde/#demo)

## Why Minde?

- **Keep a reference in view.** Read a paper on the left. On the right,
  switch between your notes and a browser. The paper stays put.
- **Make your own shortcuts.** If you often put a terminal next to your
  editor, [teach Minde to do it](doc/tutorial.md#pair-two-windows) in
  GNU Guile Scheme. Try the new shortcut while your programs are running.
- **Let an agent check its work.** A [script or agent](doc/agent-control.md)
  can ask Minde which windows are open, bring your browser to the front
  and check which window now has focus.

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

Minde takes its [frames](doc/concepts.md) and prefix keys from
[StumpWM](https://stumpwm.github.io/). If you use
[GNU Emacs](https://www.gnu.org/software/emacs/), switching windows in
a frame will feel like switching buffers.

## Further reading

[First session](doc/tutorial.md) · [Keybindings](doc/generated/keybindings.md) ·
[Configuration](doc/configuration.md) · [Scheme API](doc/generated/api-reference.md) ·
[Manual](doc/index.md)
