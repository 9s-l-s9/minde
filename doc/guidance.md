# Guidance

## Point at a visible window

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
