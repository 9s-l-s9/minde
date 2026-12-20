# What Skydive-style guidance could add to Minde

Research note, 2026-12-20. The code references use Minde `628cdb9d5593`.
These proposals draw on scripted experiments with local test data.
Desktop trials used isolated winit sessions with one output at scale 1.
The Inkscape, GTK geometry and layout trials were repeated on the
baseline. The two-editor and background trials used a development build.

For the implementation that followed these experiments, see the
[guidance walkthrough](guidance.md) and [helper modes](agent-control.md#choose-how-the-helper-can-act).
The observations below describe the earlier experiments.

**Start with a short instruction next to a live target.** In Inkscape,
“Ctrl+click the sun” explains how to select one shape inside a group.
A ring shows which shape. A second arrow points at the yellow swatch.
The user can follow both steps while the application keeps the keyboard
and pointer. This is a small, useful part of [Epic H](../PLAN.md).

## What to borrow

The comparison draws on published documentation, code and tests. The
trials exercised Minde with sample applications.

| Source | Useful behavior | Decision for Minde |
| --- | --- | --- |
| [OpenAI Skydive](https://openai.com/index/meet-skydive/) and its [user guide](https://help.openai.com/en/articles/20001745-using-skydive-on-mac-and-windows) | Draw over the current app, answer follow-ups and let the user dismiss a hint. | Let a follow-up replace one hint. Make stopping explicit and discard pending steps on cancellation. |
| [Freefall by colonelpanic8](https://github.com/colonelpanic8/freefall/blob/307976d87f968b4bf3e6aa1940c431041d6465f7/src/overlay.rs#L555-L583) | This Skydive client draws on a Wayland layer with an empty input region and no keyboard interaction. | Keep hints transparent to input. Test the click in the underlying app. |
| [Freefall by walidboulanouar](https://github.com/walidboulanouar/freefall/blob/67d375713405aab12cea4bc5eadab121d822af71/app/Tests/FreefallClientTests/GuideTests.swift#L38-L62) | The independent macOS project tests that Guide mode rejects commands that act, including opening an app. | Give a guide only drawing and inspection operations. Following a hint must never trigger execution by the guide. |
| [OpenDive](https://github.com/elreco/opendive/blob/e906001c747a635c430ae7d325a230c026ed6c64/README.md#L61-L66) | Drop stale coordinates, cancel pending work on correction and stop if a window cannot accept background input. | Re-resolve the target when the UI changes. Never fall back to global input during background work. |
| [Open Skydive](https://github.com/Valen-Team/open-skydive/blob/7e0f3ff63978e42520df7154c38ac2f290187e26/desktop/capture.mjs#L371-L393) | Hide the pointer overlay before capturing evidence. | Check application state directly where possible. Keep clean captures for verification and annotated ones for people. |

## Suggested order and evidence

The first two changes can ship independently. The third lets a guide
aim at a named widget. The fourth uses the drawing primitives to
preview a desktop operation.

### 1. Draw a hint over a visible window [#186](https://github.com/9s-l-s9/minde/issues/186)

[Positioned text](../src/guile/mod.rs) already works. The current
[frame labels](../scheme/minde/compositor/frames.scm) share a global
clear operation. Give each set of marks a handle so one step can expire
without erasing frame selection or a newer instruction. Remove stale
marks on target loss, geometry changes or lock.

In a nested 1280 × 800 session, a separate Wayland client drew arrows,
outlines and text over Inkscape. A normal click selected the group.
With Ctrl held, the same click selected the sun. Clicking the swatch
through the layer changed the sun from orange to yellow. Undo restored
orange and Inkscape kept focus. The script supplied both positions and
advanced the steps. A palette resize during startup made an earlier
position invalid. This tested input routing at scale 1, with no automatic
recognition of objects on the canvas.

### 2. Ask which window the user meant [#187](https://github.com/9s-l-s9/minde/issues/187)

The [two-editor example](agent-control.md#choose-between-two-editors)
returns `ambiguous` for `focus editor`. A script labeled the two visible
matches, one per frame. Escape preserved focus. Selecting 2 focused
window ID 0. Changing the split invalidated the previous revision and
a guarded call returned `stale-state`.

In a second trial, two editors and an unrelated terminal produced a
candidate count of three. One editor was hidden. Use the actual matches
from the [local selector](../scheme/minde/agent.scm). Offer a list with
title and group if any match is hidden. Bind each key to the observed
session, revision and window ID. Make the prompt opt-in and preserve
the default dry run and abstention. Existing text labels suffice here.

### 3. Locate a widget before pointing at it [#189](https://github.com/9s-l-s9/minde/issues/189)

The [GTK3 fixture](../tests/clients/a11y-gtk3.py) has two `Duplicate`
buttons. Scope [the widget query](api.md#accessible-widgets) to
`General` for the upper one. Adding the reported center to the window
position landed on the lower button in all three trials.

| Native Wayland, scale 1 | Window origin | Simple sum | Center on upper button |
| --- | --- | --- | --- |
| Tiled | 3, 3 | 76, 147 | 56, 127 |
| Floating | 290, 205 | 369, 352 | 343, 329 |
| Moved and resized | 450, 85 | 529, 232 | 503, 209 |

The difference matched the origin in this client's
[`xdg_surface.set_window_geometry`](https://wayland.app/protocols/xdg-shell#xdg_surface:request:set_window_geometry)
requests. It was `(20, 20)` when tiled and `(26, 23)` when floating.
Use a verified mapping or omit the mark. The scoped accessibility
action activated the upper button each time.

### 4. Preview the actual layout action [#188](https://github.com/9s-l-s9/minde/issues/188)

[Use case 06](../use-cases/06-proposed-layout.md) needs both geometry and
window assignments. With the [Scheme test stubs](../tests/control-test.scm),
two frames held stacks `((2 1) (0))` with focus on the right. Applying
`main-stack` directly put windows `0, 2, 1` in the left, upper-right and
lower-right frames. The [typed action](../scheme/minde/control.scm)
selected frame 0 first and produced `2, 1, 0` in identical rectangles.

A nested trial drew the computed frame bounds over two visible windows.
The script supplied the labels for this known starting order. Escape left
the layout, focus and revision unchanged. On confirmation, the typed
action produced the predicted frames and IDs. A second request with the
old revision failed. Share the placement calculation between preview and
execution, and recheck the target and preset on confirmation.

## What to keep in the client

A separate test set `Capacity` to 17 in a hidden GTK window and read it
back while another group kept focus. Both the desktop revision and event
sequence stayed unchanged. Verify edits in the app. If a capture is
needed for a fixed target, [share that window](screen-sharing.md#sharing).
A frame can switch to a different window. A guide's operation list is
a client policy within [Minde's trust model](security.md).

None of these decisions needed a model or a live video feed. Keep
speech and provider selection in clients. Defer freehand reporting to
[use case 05](../use-cases/05-annotate-report.md).
