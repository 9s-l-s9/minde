# Guidance

## Try it in a nested session

From the checkout, run `guix shell -m manifest.scm -- scripts/run-nested`.
In the new window press Ctrl+t, release both keys, press Return and
launch `foot`. Run the following from the checkout **inside that terminal**
so the commands reach the nested session. The first two only read state.
The third draws a draft. Press Escape to discard it.

```sh
scripts/minde-agent teach group:follow --text --scheme
scripts/mindectl query desktop --json
scripts/mindectl guide preview '("main-stack")' --json
```

| What you want to do | Where to start |
|---|---|
| Put an arrow and a label over a client | [Point at a visible window](#point-at-a-visible-window) |
| Tell two matching editors apart | [Choose a window by number](agent-control.md#choose-between-two-editors) |
| See the frames and stacks before a layout change | [Preview a preset](#preview-a-preset) |
| Find a button in a decorated GTK window | [Point at a widget](#point-at-a-widget) |
| Give the second window two thirds of the screen | [Point at two windows](#point-at-two-windows) |
| Decide whether the helper may act | [Choose a mode and stop the helper](agent-control.md#choose-how-the-helper-can-act) |
| Find a live binding or add a palette command | [Learn a shortcut](agent-control.md#learn-a-shortcut) |
| Use a transcript to widen a frame or undo a step | [Local voice commands](agent-control.md#local-voice-commands) |

These features work locally. A helper can send final text from a
dictation tool. Minde itself does not listen to the microphone.

To finish, press Ctrl+t, then s, then q. Check that the logout prompt
appears **inside the nested window**. Type `yes` and press Return there.
Escape cancels the prompt.

### From a host terminal

If the host intercepts Ctrl+t, press Escape to dismiss its prompt.
Open a second terminal on the host in this checkout. Check the path
printed by `scripts/run-nested`. Each command below uses that directory
for one invocation only.

Read the nested desktop, then start a terminal there.

```sh
XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}/minde-nested" \
  scripts/mindectl query desktop --json
XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}/minde-nested" \
  scripts/mindectl eval '(wm-spawn "foot")'
```

When finished, request the logout prompt from the same host terminal.
Confirm only in the nested window.

```sh
XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}/minde-nested" \
  scripts/mindectl eval '(logout!)'
```

## Point at a visible window

To try an arrow without finding coordinates, run this in the nested
terminal. You have three seconds to move the pointer over a visible
part of an application. Hold it there without clicking.

```sh
sleep 3 &&
scripts/mindectl eval '(let ((p (wm-pointed-window)))
  (and p
       (wm-show-hints
        (list (list (car p) (- (cadr p) 14) (- (caddr p) 14)
                    28 28 "Click here"))
        10000)))'
```

`wm-pointed-window` reads the window ID and pointer position together.
The arrow stays at that spot for ten seconds even if you move the
pointer away. A number identifies the hint. If you get `#f`, try again
away from a panel, a gap or a window edge. The whole 28 by 28 square
must fit on the visible client.

### Supply a known rectangle

Use the Scheme REPL or `mindectl eval` in an unlocked session. This example
marks a 60 by 40 area near the top left of the focused window for ten seconds.
Choose coordinates inside the client. A window ID can be zero.

```scheme
(define id (focused-window-id))
(define box (wm-window-geometry id))
(define target (list id (+ 80 (car box)) (+ 90 (cadr box)) 60 40))
(define step
  (wm-show-hints (list (append target '("Ctrl+click the sun"))) 10000))
```

The compositor draws the arrow, label and outline above the application.
You can click, type and use touch as usual. The caller supplies the target.
No application plug-in, screen reader or network service is involved.

Each row contains a window ID, global logical x and y, width, height and a
single line of text (up to 256 UTF-8 bytes). Output origins can be negative.
Do not multiply coordinates by the screen scale. Each side must be at
least three logical pixels long to show the outline. The rectangle must fit
on a single active output and in the window. Rows can name different
windows and outputs. A row starting with `#f` draws a proposed frame with
a turquoise outline and no arrow. It does not identify a window.

```scheme
(when (and step (wm-hints-active? step))
  (let ((next (wm-show-hints (list (append target '("Now click again")))
                             5000 step)))
    (when next (set! step next))))
(wm-dismiss-hints step)
```

A successful call returns a fresh handle. Passing an existing handle
replaces that whole batch. A stale handle, invalid row or excessive request
returns `#f` without replacing a valid batch. At most 32 marks can be live
at once. The timeout must be between 1 and 60000 milliseconds. Separate
handles let callers dismiss steps independently of each other and of
`wm-clear-overlays`, which still clears ordinary text overlays.

A batch disappears if a target moves, changes size, is hidden, loses its
output or is no longer the client under the target. Locking clears all
batches. A change to content inside a window, such as scrolling, may leave
its geometry intact. Use short timeouts and resolve the target again after
such changes.

## Point at a widget

For applications supporting accessibility, first look up the widget.
Use the panel name to distinguish two buttons with the same label.

```sh
scripts/mindectl a11y locate 7 --within-name General --role push-button --name Duplicate
```

Only if the [mapping](api.md#accessible-widgets) is `verified`, use the
returned logical rectangle in a short-lived hint. For example, for
`x=5, y=110, width=103, height=34` on window 7, use
`(wm-show-hints '((7 5 110 103 34 "Copy this entry")) 3000)`. Look it
up again after moving the window or scrolling. If mapping is unavailable,
describe the widget by name and omit the arrow.

## Preview a preset

On the current output of a manual group, try the following command.

```sh
scripts/mindectl guide preview '("main-stack")' --json
```

Turquoise outlines mark the proposed frames. The gold border still shows
the current focus. Each label names the frame, the window ID prefixed by
`#`, the title and any windows stacked behind it. The JSON reply includes
every ID. For each frame, `geometry` is the split rectangle, `outline`
accounts for gaps, and `client` is the requested window rectangle after
borders. A client can negotiate a different final size. An empty frame has
no client. Floats and other outputs keep their placements.

Press Enter on the empty prompt to accept, or Escape to cancel. A preview
expires after 30 seconds. A new focus, changed layout definition, closed
window or lock invalidates it. The preview uses the same frame-zero priority
as the typed `apply-layout!` action. A direct Scheme call prioritizes the
current frame instead.

To replace a proposal from a helper, pass its session and token. Substitute
the values in the reply for the examples below. A replacement returns its
own token and requires fresh confirmation.

```sh
scripts/mindectl guide preview '("main-side" "session" 14)' --json
scripts/mindectl guide answer '("session" 15)' --json
scripts/mindectl guide cancel '("session" 15)' --json
```

The answer is `waiting` until the user accepts or dismisses the proposal.
An accepted preset returns the typed action's status and request ID.
`wm-hints-shown?` distinguishes a live handle from one that has reached
each output. The compositor checks it again before accepting Enter.

## Point at two windows

Start on the active output of a manual group. The optional helper only
needs two pointing events and text. Dictation and audio capture stay
outside Minde.

```sh
scripts/mindectl guide point-start '()' --json
```

1. Move the pointer over an editor and press F8. Move it over a browser
   and press F8 again. The numbered arrows mark the two window IDs.
   F8 has this meaning only while collecting the pair. A panel, a gap,
   another output or a repeated ID leaves the selection unchanged.
2. Enter `2` at the prompt for a larger second window, `1` for a larger
   first window or `=` for equal widths. Press Enter to **preview**.
   A helper can send the transcript below instead.
3. Check both rectangles and the IDs stacked behind the selected pair.
   Press Enter on the empty confirmation prompt to apply or Escape to
   discard the draft. A selected floating window joins the tiles on
   confirmation. Other floats keep their placement.

Use the session and token from `point-start` for the two events. A helper
can call `point` at each gesture in place of F8. The window comes from
the compositor's hit test at that moment. Query `answer` to see the
ordered `targets`. The pointer can now be over an unrelated window.

```sh
scripts/mindectl guide point '("session" 21)' --json
scripts/mindectl guide point '("session" 21)' --json
scripts/mindectl guide answer '("session" 21)' --json
scripts/mindectl guide arrange '("session" 21 "Das hier neben das da. Zwei Drittel für den Browser.")' --json
```

The supported German phrases also include “Das hier neben das da”,
“Gleich breit”, “Zwei Drittel für das erste” and “Zwei Drittel für das
zweite”. “Zwei Drittel für den Browser” needs exactly one recognized
browser application ID in the pair. When the request is unclear, the
reply is `clarify` and the numbered prompt stays open. Use the fresh
token from a successful preview for a correction.

```sh
scripts/mindectl guide arrange '("session" 24 "andersrum")' --json
```

You can also type `andersrum` and press Enter in the preview prompt.
This swaps left and right and keeps the larger share with its window.
Only the new draft can be confirmed. Collection and each preview expire
after 30 seconds. A group change, closed target or lock requires a fresh
start. An accepted preview returns the receipt for `arrange-pair!`.
