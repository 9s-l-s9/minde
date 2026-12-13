# First nested Minde session

Run Minde in a window on your existing Wayland or X11 desktop. The nested
launcher uses the bundled init file and its own control socket. You can try
the default keys without changing your login session.

## Build and start

```sh
git clone --recurse-submodules https://github.com/9s-l-s9/minde
cd minde

guix shell -m manifest.scm
scripts/run-nested
```

The first build fetches and compiles the dependencies. Focus the empty
Minde window. The default prefix is `C-t`. Press Ctrl+t, release both
keys, then type the rest of the sequence. If your outer window manager
uses the same prefix, change the nested prefix as described below.

## Basic interaction

Inside the nested compositor:

1. Press `C-t Return`, type `foot` and press Return. The Guix shell includes
   this terminal. Repeat to open a second one.
2. Cycle between them with `C-t n`. They share one frame.
3. Use `C-t f h` to split the frame into columns, then `C-t l` (lowercase L)
   to focus the empty frame on the right.
4. Press `C-t p` to pull the hidden terminal into it. With the right
   terminal focused, press `C-t x ?`. The [key help](generated/keybindings.md)
   lists the directions you can swap in. Press `h` to exchange the two
   windows. Focus follows the terminal to the left.
5. Try [editing the layout](#edit-a-live-layout) or use `C-t f o` to
   return to a single frame and [define a shortcut](#pair-two-windows).
6. To exit, press `C-t s q` and confirm the logout prompt. For a stuck session,
   **Ctrl+Alt+BackSpace immediately ends the entire session without a save
   prompt; unsaved work may be lost.** This native emergency chord works even
   when Scheme fails, shortcuts are inhibited, or the session is locked.
   The declarative `emergency-exit` setting can rebind or disable it.

The complete table is generated from the loaded keymaps in
[`generated/keybindings.md`](generated/keybindings.md).

## Edit a live layout

In the [layout demo](https://9s-l-s9.github.io/minde/#demo-layout), the
editor and terminal each start with half the screen. To try it with
the two terminals above, run `scripts/mindectl repl` from the checkout
**inside Minde**. Evaluate these expressions one at a time.

```scheme
(apply-layout-spec! '(hsplit 1/2 leaf leaf))
(apply-layout-spec! '(hsplit 2/3 leaf leaf))
(apply-layout-spec! '(vsplit 2/3 leaf leaf))
(dump-layout-spec)
```

Each `leaf` is a frame. The focused window goes in the first one.
The fraction gives that frame its share of the width for `hsplit`, or
of the height for `vsplit`. The last call reads back the current layout.
The terminal in the recording shows the frame dimensions from
`mindectl query desktop --json`.

The recording uses a local Emacs binding to send the same expressions to
Minde. To try it, start Emacs inside the nested session with `mindectl`
on its `PATH`. In a Scheme buffer containing **one expression**, use
`M-:` to evaluate the following Emacs Lisp, then press `C-c C-c`.

```elisp
(local-set-key
 (kbd "C-c C-c")
 (lambda ()
   (interactive)
   (let ((expr (buffer-string)))
     (with-temp-buffer
       (unless (zerop (call-process "mindectl" nil t nil "eval" expr))
         (error "%s" (buffer-string)))))
   (message "Evaluated in Minde")))
```

Only send code you trust. Minde evaluates it in the running compositor.

## Add a command to the palette

Suppose you often hide the other windows and leave a margin around
your editor. The [command demo](https://9s-l-s9.github.io/minde/#demo-solo)
calls this `solo!`. With two frames visible, evaluate the following
expression once in the nested session, either at the `minde>` prompt
or from Emacs with the binding above.

```scheme
(begin
  (register-command!
   'solo!
   (lambda ()
     (collapse-to-one-frame!)
     (set-gaps! 0 32))
   #:category 'custom
   #:summary "Hide other windows")
  #t)
```

Press `C-t Space` and type `solo`. The palette shows the summary you
wrote. Press Return to run the command. The other windows stay open.
To restore the default spacing and an even split in the example, use
`(gaps-off!)` and `(apply-layout-spec! '(hsplit 1/2 leaf leaf))`.

The terminal in the recording displays the summary from the same
registry. To read it from a shell inside Minde, run
`mindectl help 'solo!' --json | jq -r .summary`. The final `#t` in the
example gives the client a simple return value. The command itself
stays registered for the rest of the session.

## Pair two windows

Start with both terminals running and one frame visible (`C-t f o`).

Run `scripts/mindectl repl` from the checkout in a terminal **inside
Minde**. Like [Hyprland’s `hyprctl repl`](https://wiki.hypr.land/configuring/core/advanced-configuration/using-hyprctl/),
this opens a prompt in the running compositor. Hyprland uses Lua and
Minde uses Guile Scheme.

At the `minde>` prompt, try `(desktop-snapshot)` to see which terminal
has focus. Try `(describe-api "focus")` and look for `focus-next-frame!`.
After a split, it moves focus to the new frame. Enter these two
expressions to combine all three steps into one shortcut.

```scheme
(define (pair!)
  (split-frame-horizontal!)
  (focus-next-frame!)
  (pull-hidden-next!))

(bind-prefix-key! "b" pair!
  "Show both windows")
```

Press `C-t b`. The two terminals now sit side by side. To try a different
layout, return to one frame with `C-t f o`, change
`split-frame-horizontal!` to `split-frame-vertical!` and evaluate both
expressions again. Now `C-t b` stacks the terminals.

The binding lasts for this session. To keep it for normal logins, add
the procedure and binding to `~/.config/minde/init.scm` after loading
the bundled init. See [configuration load order](configuration.md#load-order).

## Inspect state

In a second terminal on the **outer** desktop, enter the checkout and
run `guix shell -m manifest.scm`. Use the nested runtime directory
printed by `scripts/run-nested`. Without it, you could send commands to
your regular Minde session. This example uses the launcher's default
path and limits the change to a subshell.

```sh
(
  export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}/minde-nested"
  unset MINDE_STATUS_PATH
  scripts/mindectl query state --json | jq .
  scripts/mindectl eval '(current-group-name)'
  timeout 5 scripts/mindectl subscribe --json
)
```

Check for `"backend": "winit"` in the state. If you run these commands
from a terminal **inside** Minde, skip the directory change. The nested
terminal already uses the right socket.

## Make a small configuration change

After closing the nested session, use the same Guix shell to try a
temporary keymap with Print as the prefix. You can also start here
instead of running `scripts/run-nested` with the default prefix.

```sh
config=$(mktemp)
sed 's/(prefix (ctrl) "t")/(prefix () "Print")/' scheme/default-config.scm > "$config"
scripts/mindectl check-config "$config" &&
  MINDE_CONFIG="$config" scripts/run-nested
```

The new session now reads that copy. After further edits use the active
prefix followed by `s r` to reload it. Invalid data leaves the active
bindings in place. Continue with
[`configuration.md`](configuration.md) before adding imperative policy.

## Next checks

Run `./check` while editing and before committing. Nested graphical tests and
the bounded application matrix are documented in
[`application-testing.md`](application-testing.md). A real DRM/login-session
test is deliberately separate; follow
[`hardware-validation.md`](hardware-validation.md) from a spare VT.
