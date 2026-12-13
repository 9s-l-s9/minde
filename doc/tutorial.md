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
4. Press `C-t p` to pull the hidden terminal into it. Both terminals are
   now visible. Use `C-t f o` to return to a single frame.
5. Try the [Scheme shortcut](#pair-two-windows) to repeat the
   sequence. For contextual help, press `C-t ?` or `C-t f ?`.
6. To exit, press `C-t s q` and confirm the logout prompt. For a stuck session,
   **Ctrl+Alt+BackSpace immediately ends the entire session without a save
   prompt; unsaved work may be lost.** This native emergency chord works even
   when Scheme fails, shortcuts are inhibited, or the session is locked.
   The declarative `emergency-exit` setting can rebind or disable it.

The complete table is generated from the loaded keymaps in
[`generated/keybindings.md`](generated/keybindings.md).

## Pair two windows

In the [demo](https://9s-l-s9.github.io/minde/#demo), the writer brings
field notes alongside a draft in Emacs. You can try the same shortcut
with the two terminals above. Start with both running and just one
frame visible.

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
