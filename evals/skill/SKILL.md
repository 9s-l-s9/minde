---
name: minde-control
description: Control Wayland windows, layouts, widgets and browsers in a Minde session with mindectl.
---

# minde control

Use `mindectl` to inspect and control the running Minde Wayland desktop.

## Orientation

```sh
mindectl query windows --json    # every window across groups: id, title, app-id, group, focused, visible, geometry
mindectl query desktop --json    # windows plus groups, frames, outputs, session and revision
mindectl search WORD             # find a typed action or helper tool
mindectl help NAME               # show exact arguments and examples
mindectl eval '(wm-pointer-position)'
```

`geometry` is `[x, y, w, h]` in logical desktop coordinates, or `null` when a
window is hidden.

## Choose the right tool

Prefer the highest-level structured tool that works before falling back to raw
coordinates:

1. **Windows, groups, layouts and screenshots:**
   `mindectl call ACTION '((arg . value))' --wait --json`
   Common actions: `focus-window!`, `switch-group!`, `move-window-to-group!`,
   `set-window-floating!`, `set-window-fullscreen!`, `split-frame!`,
   `resize-frame-width!`, `arrange-pair!`, `close-window!`, `screenshot`.
   Pass `--session SESSION --revision REVISION` from a snapshot when you need
   stale-state protection.
2. **Application widgets (GTK / AT-SPI):**
   `mindectl a11y tree ID --depth 4`, then `find`, `locate`, `click`,
   `set-text`, `select` with `--role` and `--name`.
3. **Browser pages (when remote debugging is enabled):**
   `mindectl browser text|find|click|fill|eval ID ...` (run `mindectl browser --help`
   for exact options).
4. **Raw input primitives** via `mindectl eval` when none of the above applies:

| Action | Scheme expression |
| --- | --- |
| Move pointer | `(wm-warp-pointer X Y)` |
| Click | `(wm-click 'left)` or `(wm-click 'left 2)`, `'right`, `'middle` |
| Drag | `(wm-drag X1 Y1 X2 Y2)` |
| Send key | `(wm-send-key MODS "keysym")` (MODS: 0 none, 1 Shift, 4 Ctrl, 8 Alt) |
| Type text | `(wm-type "text")` |
| Clipboard | `(wm-set-clipboard "text")` then `(wm-paste)` |
| Scroll | `(wm-scroll DX DY)` |
| Window geometry | `(wm-window-geometry ID)` |

## Screenshots

Screenshots can only be written as new files inside `$MINDE_SCREENSHOT_DIR` (or
`$XDG_RUNTIME_DIR/minde/screenshots/`). Capture a single visible window by
focusing it first, then:

```sh
shot="$XDG_RUNTIME_DIR/minde/screenshots/window.png"
mindectl call screenshot "((path . \"$shot\") (window . ID))" --wait --json
```

A window screenshot is 1:1 with the window's logical `geometry` `[wx, wy, w, h]`:
image pixel `(x, y)` maps to global coordinate `(wx + x, wy + y)`.

## Tips

- Check `mindectl query desktop --json` after focus or group changes before
  sending keyboard input.
- `focus-window!` switches groups and frames automatically; raw `wm-focus-window`
  only acts within the currently visible group.
- In terminals (`foot`), paste is Ctrl+Shift+V (`MODS` = 5).
- For `arrange-pair!`, inspect `mindectl help arrange-pair! --json` to get the
  exact argument names and enums (`left`, `right`, `equal`).
