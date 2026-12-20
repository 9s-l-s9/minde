# minde

*Lojban · [/ˈminde/](https://www.lojban.org/publications/reference_grammar/chapter3.html.en) · [to command](https://vlasisku.lojban.org/minde)*

A self-documenting, programmable Wayland desktop for humans and agents.

[![CI](https://img.shields.io/github/actions/workflow/status/9s-l-s9/minde/ci.yml?branch=main&label=CI)](https://github.com/9s-l-s9/minde/actions/workflows/ci.yml)
[![Guix build](https://img.shields.io/github/actions/workflow/status/9s-l-s9/minde/guix-binary.yml?branch=main&label=Guix)](https://github.com/9s-l-s9/minde/actions/workflows/guix-binary.yml)
[![GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue)](COPYING)

Minde is a tiling window manager for Linux. You can program the running
desktop in GNU Guile Scheme much as you would extend Emacs in Lisp.

## Why Minde?

### Edit the layout from inside Emacs

Change `1/2` to `2/3` in a Scheme expression and evaluate it.
The window you’re typing in grows to fill two thirds of the screen.
Change `hsplit` to `vsplit` to put the terminal underneath.

<a href="https://9s-l-s9.github.io/minde/#demo-layout">
  <picture>
    <source media="(prefers-reduced-motion: no-preference)" srcset="site/assets/layout.webp">
    <img src="site/assets/layout.png" alt="Emacs grows from half to two thirds of the screen and the terminal moves below it.">
  </picture>
</a>

*Fig. 1.* [Watch the layout change (13 s)](https://9s-l-s9.github.io/minde/#demo-layout) · [Try it](doc/tutorial.md#edit-a-live-layout)

### Teach Minde a command

Define `solo!` to hide the other windows and leave a margin around
your editor. It appears immediately in the command palette with the
description you wrote. Scripts can read it too, through `mindectl help`.

<a href="https://9s-l-s9.github.io/minde/#demo-solo">
  <picture>
    <source media="(prefers-reduced-motion: no-preference)" srcset="site/assets/solo.webp">
    <img src="site/assets/solo.png" alt="The new solo! command appears in the palette with the same description shown by mindectl.">
  </picture>
</a>

*Fig. 2.* [Watch a command appear (13 s)](https://9s-l-s9.github.io/minde/#demo-solo) · [Define it](doc/tutorial.md#add-a-command-to-the-palette)

### Choose what an agent can do

Agents can query Minde for windows, available actions and their results.
Here `minde-agent` may only change focus. Two windows match “focus editor”,
so it leaves both alone. “Focus tests.scm” brings the right editor forward.

<a href="https://9s-l-s9.github.io/minde/#demo-agent">
  <picture>
    <source media="(prefers-reduced-motion: no-preference)" srcset="site/assets/agent.webp">
    <img src="site/assets/agent.png" alt="minde-agent declines an ambiguous request and then focuses tests.scm.">
  </picture>
</a>

*Fig. 3.* [Watch the agent choose a window (12 s)](https://9s-l-s9.github.io/minde/#demo-agent) · [Run the example](doc/agent-control.md#choose-between-two-editors)

Want to decide on screen? [Number the matching windows](doc/agent-control.md#choose-between-two-editors)
or [point at two windows and preview a split](doc/guidance.md#point-at-two-windows).
Enter accepts the displayed choice. Escape cancels it.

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
for help. To quit, press `C-t s q`. Check that the logout question is
inside the nested window, type `yes` and press Return. If the host
intercepts Ctrl+t, press Escape and use the
[nested session commands](doc/guidance.md#from-a-host-terminal).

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
