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
a centered label and no arrow. It does not identify a window.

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
