# Agent control and the remote Scheme REPL

Minde exposes a Scheme interface for **discover → inspect → act → verify**.
`mindectl` uses the compositor's supported control socket; all window-policy
changes run on the compositor thread. Arbitrary Scheme evaluation remains
available alongside typed actions with explicit targets and receipts.

Use installed `mindectl`, or `scripts/mindectl` from a checkout. The socket
location and ownership rules are described in [IPC and Eww](ipc-eww.md).
The implementation decisions and validation milestones live in the
[agent API plan](agent-api-plan.md).

## Agent skill and MCP setup

Minde ships an installable agent skill at
[`skills/minde-control/SKILL.md`](../skills/minde-control/SKILL.md) (installed
by GNU Guix to `$PROFILE/share/minde/skills/minde-control/SKILL.md`).

Link or copy it into your harness's skill directory:

```sh
# From a checkout (adjust destination for Claude Code: ~/.claude/skills)
mkdir -p ~/.agents/skills
ln -s /path/to/minde/skills/minde-control ~/.agents/skills/minde-control

# From a GNU Guix profile (or ~/.guix-home/profile with Guix Home)
ln -s "${GUIX_PROFILE:-$HOME/.guix-home/profile}/share/minde/skills/minde-control" \
  ~/.agents/skills/minde-control
```

With GNU Guix Home you can also wire it declaratively via
`home-files-service-type` (linking `~/.claude/skills/minde-control` the same
way if you use Claude Code):

```scheme
(simple-service 'minde-agent-skill
                home-files-service-type
                `((".agents/skills/minde-control"
                   ,(file-append minde "/share/minde/skills/minde-control"))))
```

To expose Minde over the Model Context Protocol (MCP) stdio transport so
authorized screenshots arrive inline as PNG image blocks alongside receipts,
register `mindectl mcp` as a stdio MCP server in your agent harness:

```json
{
  "mcpServers": {
    "minde": {
      "command": "mindectl",
      "args": ["mcp"]
    }
  }
}
```

`mindectl mcp` runs one-shot commands (`query`, `help`, `call`, `eval`,
`surfaces`, `a11y`, `browser`) through the same native dispatcher as the CLI
and rejects streaming or nested commands (`watch`, `subscribe`, `repl`,
`batch`, `mcp`, `browser broker`). MCP child commands have no stdin, so
`a11y batch` and `browser batch` are also rejected. Failed calls set
`isError` and include diagnostic text. If both output streams are empty,
the text gives the exit status.

The native helper handles both `batch` and `mcp`. Set `MINDE_NO_NATIVE_CTL=1`
to run the individual control commands through Guile. The stream format,
local help and bridge commands stay the same.

An applied receipt from `call screenshot`, `call send-input!` or `wait` can
include an inline PNG of up to 8 MiB from the authorized screenshot
directory. Delivery is best effort and requires an unlocked session.
Check the receipt even when no image arrives.

## Discover and inspect

Use `mindectl COMMAND -h` or `--help` for local usage without connecting.
`mindectl help` queries the running compositor. The default output of
`eval`, `query desktop`, `query windows` and `help` is intended for people.

An option that requires a value accepts either `--option VALUE` or
`--option=VALUE`. The next word is the value even if it is `-h` or `--help`.
Switches such as `--json`, `--wait` and `--live` take no value. Use `--` to
end option processing. Every word after it is an operand, including help
flags. This also applies to `a11y` and `browser`.

```sh
mindectl eval -- -h
mindectl search -- --help
mindectl call ACTION -- -h
mindectl browser eval 42 -- '-1'
```

The separator affects parsing only. The expression, action arguments or
selector still have to make sense to the command.

Start with `mindectl surfaces 42` to inspect one window, or omit the ID to
inspect all windows. Each row has one `command` argument array. When `ready`
is false, read `reason`. The first ready method after native has
`recommended: true`. The visual command focuses the window and captures a
PNG with a 100-pixel grid. Check the target before running the command.

```sh
mindectl capabilities --scheme
mindectl search button --json
mindectl help a11y --json
mindectl search focus --scheme
mindectl help focus-window! --scheme
mindectl query desktop --scheme
mindectl query windows --json
```

For a task inside an application, look at the `tools` field in capabilities.
The `mindectl-a11y` entry gives the command to list windows, the first widget
query and local help. Substitute a window ID from the first command into the
second. Search also finds this tool by task terms such as `button`, `dropdown`
and `GTK`. A result with `kind: cli-tool` runs via the displayed shell command.
Use `mindectl call` for typed entries in `actions`.

Capabilities and search return concise summaries. Help returns a complete
contract: named parameters, types, required flags, defaults, constraints,
target scope, result schema, effects, completion, retry behavior, and Scheme
examples. Untyped commands have `typed?` false, `parameters` false, and
`unknown` for undeclared behavior. Call them through their procedures or
`invoke-command`. Controlled dispatch requires typed metadata.

The equivalent Scheme calls are:

```scheme
(capabilities)
(search-actions "focus")
(describe-action 'focus-window!)
(desktop-snapshot)
```

`describe-api` remains available for the complete command, procedure,
primitive, and hook catalog. Its optional substring filter still works.
Registered user commands appear in the same discovery interfaces.

The desktop snapshot includes all groups and their windows, frame/head
relationships, geometry, visibility, focus, floating/fullscreen/urgent
state, outputs, and named layouts. `session` identifies this compositor
instance; `revision` describes the observed desktop version. `event-sequence`
is the handoff cursor for event observation. Unavailable facts use the
Scheme symbol `null`; known false values use `#f`. Collections are vectors
and records are alists.

Window `geometry` uses committed client bounds, which may differ from a
requested resize. `float-geometry` records the policy's floating placement.
Native `window-geometry` journal notifications prompt a refresh after client
commits. During move/resize grabs, they are combined at 50 ms intervals;
`window-geometry-settled` marks release, cancellation or the final native
resize commit. Geometry queries and the revision counter remain current
between notifications, including changes later reversed. See
[geometry event delivery](ipc-eww.md#event-subscription-push) for the details.

Locking forces redaction of window titles and app IDs. These fields are
omitted in redacted snapshots, and `redacted` is true. Scheme callers can
also request `(desktop-snapshot #:redact? #t)`.

Desktop facts are cached until a policy change, committed geometry change,
lock transition or output change. Each group is traversed once to index its
windows' frame locations. Replies contain detached data: editing a returned
Scheme datum cannot alter the cache. Receipt allocation and status checks
update revisions without gathering desktop facts. Extensions that directly
modify private policy records must call `note-desktop-change!`; the supported
policy operations invalidate their own changes.

For GTK dialogs and other applications that expose an accessibility tree,
use the window ID from `mindectl query desktop --json` with
`mindectl a11y tree ID`. The [widget commands](api.md#accessible-widgets)
can select a named option, edit a specific field and press a dialog button.

## Call an action and check its result

```sh
mindectl call focus-window! '((window . 42))' --scheme
mindectl call set-window-fullscreen! '((window . 42) (enabled . #t))' --scheme
mindectl call move-window-to-group! '((window . 42) (group . "work"))' --scheme
```

Substitute IDs and exact group names from your snapshot. Arguments are one
quoted Scheme datum containing an alist; their order does not matter. They
are read as data. The CLI constructs the invocation, and the registry checks
all arguments before calling the action procedure.

Without `--request-id`, `mindectl call` first allocates a receipt and fills
in any omitted session and revision from that allocation. The client checks
for unique fields, a nonempty session, a nonnegative integer revision and a
canonical `SESSION:COUNTER` request ID. The counter is a positive decimal
integer without leading zeros. A malformed allocation returns `invalid-reply`
and the client sends no action.

For a decision based on an earlier snapshot, pass its session and revision
to guard against changes.

```sh
mindectl call focus-window! '((window . 42))' \
  --session=SESSION --revision=REVISION --json
```

Replace `SESSION` and `REVISION` with the observed values. A changed
revision produces `stale-state`; it does not silently select a replacement
target. Window IDs are meaningful only within their compositor session.

The initial typed actions are:

| Action | Named arguments | Completion |
|---|---|---|
| `desktop-snapshot`, `windows` | None | Immediate inspection |
| `focus-window!` | `window` | Focused window checked, across groups and heads |
| `switch-group!` | `group` | Selected group checked |
| `move-window-to-group!` | `window`, `group` | Membership checked; does not follow the window |
| `set-window-floating!` | `window`, `enabled` | State checked; changing it focuses the target |
| `set-window-fullscreen!` | `window`, `enabled` | State checked in the target's group; enabling a changed state focuses the target |
| `split-frame!` | `group`, `head`, `frame`, `direction` | Explicit manual frame split |
| `resize-frame-width!` | `group`, `head`, `frame`, `width` | Set the selected manual frame to an absolute width within 32 logical pixels of its current width |
| `apply-layout!` | `group`, `head`, `layout` | Named layout applied to a manual group head |
| `arrange-pair!` | `group`, `head`, `left`, `right`, `larger` | Tile the chosen pair in the current group, with two thirds for the larger side or equal widths |
| `close-window!` | `window` | Pending until the window disappears |
| `screenshot` | Optional `path`, `window`, `focus`, `grid`, `rect`, `zoom` | Pending until capture succeeds or fails |
| `send-input!` | `window`, `steps`, optional `focus`, `settle-ms`, `wait-quiet`, `screenshot`, `grid` | Pending until the steps and any trailing capture finish |

Use help for exact enums and constraints. Frame indices come from the
snapshot and must be used with its revision. `resize-frame-width!` checks
the group, head, frame and manual layout before making changes. A validation
error has `effects-may-have-occurred` set to false. Operations also recheck
targets after user hooks, so an execution failure can follow earlier effects
such as a group switch.

Group arguments ignore surrounding whitespace: `"II"` selects the stored
`" II "` group. Responses return the stored name used by snapshots. Matching
remains case-sensitive.

Fullscreen ownership is independent in each group, including hidden groups.
The snapshot reports that ownership even when the window is not visible.
Enabling fullscreen replaces only the target group's previous owner and
focuses the target when its state changes. Disabling fullscreen preserves
the active group and focus. Repeating an already satisfied setting leaves
the desktop unchanged.

An action returns an alist inside the existing `(ok VALUE)` IPC envelope.
For example, the payload can look like:

```scheme
((schema-version . 1)
 (session . "session-from-snapshot")
 (request-id . "session-from-snapshot:1")
 (status . applied)
 (revision . 82)
 (value . ((focused-window . 42))))
```

`applied` means the operation established its documented completion
condition. `unchanged` means a supported setter found its state already
satisfied. `pending` means completion still needs observation. `error`
carries `code`, `stage`, `effects-may-have-occurred`, and structured details.
An allocated but unsubmitted receipt has status `ready`.

`call` and `wait` check each receipt against the original request ID and
session. A validation error such as `session-mismatch` can identify the
rejecting compositor's new session. An unreadable or inconsistent receipt
returns `invalid-reply` and exit 3. A pending reply cannot redirect
observation to another ID.

Built-in control and argument-validation errors use a flat association list
for `details`, such as `((window . 999))` or `((expected . 3) (actual . 4))`.
JSON exposes the named fields and also preserves the Scheme datum in
`$scheme`.

Failures such as `unknown-window`, `unknown-group`, `invalid-argument`, and
`stale-state` are useful recovery signals. Check the failure stage before
assuming that nothing changed. There is no rollback of arbitrary hooks or
application effects.

## Receipts, retries, and asynchronous work

Allocate explicitly when you need to record the receipt before transmitting
a mutation:

```sh
mindectl request --json
mindectl call focus-window! '((window . 42))' \
  --session SESSION --revision REVISION --request-id REQUEST-ID --json
mindectl wait REQUEST-ID --session SESSION --json
```

In Scheme, allocation is `(new-action-request)` and observation is
`(action-status request-id #:session session)`. A complete guarded call is:

```scheme
(define observed (desktop-snapshot))
(define receipt (new-action-request))
(perform-action! 'focus-window!
                 '((window . 42))
                 #:session (assq-ref observed 'session)
                 #:if-revision (assq-ref observed 'revision)
                 #:request-id (assq-ref receipt 'request-id))
```

Use the server-issued request ID unchanged. Alternate spellings, including
zero-padded numbers, fail with `invalid-request-id` at stage `validation`,
before executing the action or reserving the legitimate receipt. The same
rule applies when querying a receipt, including an expired one.

Once a receipt is bound to a submitted action, repeating that same action,
normalized arguments, and revision returns the recorded result or current
pending status. It does not run the action again. A conflicting reuse fails
with `request-id-conflict`.

Argument, stale-state, and target rejections are terminal receipts too.
If a request cannot fit the bounded fingerprint encoder, its receipt records
the rejection and every retransmission conflicts; inspect `action-status`.

Minde retains the **last 256 receipt allocations**, including unused ones.
Older IDs remain recognizable as expired and return `outcome-unknown`; they
cannot execute again. Restarting changes the session, so old session-bound
requests fail with `session-mismatch`. A lost asynchronous token can also
make the outcome unknown. Receipts are not durable across restarts and do
not provide exactly-once semantics for arbitrary `eval`.

```sh
mindectl call screenshot '((window . 42) (focus . #t) (grid . 100))' --wait --json
mindectl call send-input! '((window . 42) (steps . ((key "Return")))
  (wait-quiet . #t) (screenshot . focused) (grid . 100))' --wait --json
```

Omit the screenshot path to let Minde choose a new file name. Copy
`value.path` from the applied receipt for either operation. With
`send-input!`, `screenshot` set to `#t` captures the original target.
`focused` requests the eligible window focused after the steps settle.
A grid requires a screenshot. Set `grid` to `#t` for a 100-pixel interval
or to an integer from 25 through 400. A grid with `screenshot` set to `#f`
is an `invalid-argument` validation error.

Screenshot paths must be below `MINDE_SCREENSHOT_DIR`, which defaults to
`minde/screenshots` inside the private runtime directory. The default directory
is created when needed. A configured directory must be absolute; directories
within it must already exist. Parent traversal, symlinks in any path component,
and existing destination entries are rejected. Files have mode 0600 and appear
only after the complete PNG is written. Concurrent captures cannot overwrite
one another. An unavailable destination rejects the request; a write or
capture failure after queuing is reported by the receipt.

When you specify a path, use an absolute path. A `destination-exists`
error identifies the conflicting file in `error.details.path`.

Without `--wait`, use the original receipt to observe a pending action.

```sh
mindectl wait REQUEST-ID --session=SESSION --timeout-ms=10000 --json
```

The client rechecks the receipt immediately and uses event notifications
to wake early. Polling backs off from 50 ms to one second to cover missed
notifications or an unavailable event socket. The compositor stays free to
process other requests. The default deadline for `wait` and `call --wait`
is 10 seconds. An ordinary call has a two-second deadline. `--timeout-ms`
overrides the deadline and covers allocation, submission and any observation.
Temporary socket errors, interrupted waits and a full connection queue are
handled within that same deadline. An error before any request bytes are sent
has outcome `not-started`; a failure after a partial write has outcome `unknown`.
A client timeout **does not cancel an action**. If a reply is lost or
incomplete after transmission, retain its request ID, inspect its receipt,
and report uncertainty if observation cannot establish the outcome. Never
automatically repeat raw `eval` or allocate a replacement mutation merely
because the reply was lost.

An untargeted capture uses the output
under the pointer. A window capture uses the output with greatest overlap
and the window rectangle at that output's scale; it does not stitch multiple
outputs. Controlled calls reject known offscreen targets before queueing;
capture or file-writing failures remain observable asynchronously. A completed
close receipt establishes that the window disappeared, not that the client
saved its documents or exited.

## Watch changes and recover from gaps

```sh
mindectl watch --json
mindectl watch --scheme --count 3
mindectl events-since SEQUENCE --session SESSION --json
```

`watch` first emits a desktop snapshot and the journal page after its cursor,
then waits for event-socket activity before fetching more pages. A two-second
safety check covers missed notifications. Without an event socket, polling
backs off from 200 ms to one second. JSON records have `{"type":"desktop","data":...}` or
`{"type":"events","data":...}`. Scheme records use
`(ok ((type . desktop) (data . ...)))` and the corresponding `events` form.
`--count` limits emitted records, including empty event pages; it does not
count individual events.

The journal retains at most **128 events and 16 KiB**, whichever bound is
reached first. Sequence numbers advance even without subscribers. Start
with the snapshot's `event-sequence`, then query events after that cursor.
Advance to every returned page's `sequence`, including empty pages after
privacy filtering. This avoids losing changes between snapshot and watch
startup.

A journal gap, future cursor, or different session requires a fresh
snapshot. `watch` does this automatically and also reconnects with a new
snapshot after transport failures. Treat events as notifications to refresh
relevant facts. A journal page covers changes since its cursor.
`mindectl subscribe --events` streams unsequenced hook payloads without
journal recovery. `mindectl subscribe --json` streams status updates for
bars and scripts.

## Scheme, JSON, and exit codes

`--scheme` and `--machine` preserve the entire `(ok ...)` or `(error ...)`
envelope on stdout. Default human output unwraps success on stdout and
writes IPC errors and typed action receipts with `status` equal to `error`
to stderr. `--backtrace` includes the IPC backtrace when available.

`--json` projects a known schema and emits the successful payload directly.
Snapshots and action descriptions have explicit object and array mappings;
schema symbols such as an action status become strings, known `null` becomes
JSON `null`, and booleans remain booleans. Unknown or arbitrary Scheme data
uses `{"$scheme":"canonical Scheme datum"}`. Action `value` and
`error.details` association lists expose unique named fields alongside that
tag. Read tagged data if needed. Never evaluate it.

A controlled action failure is a successful IPC exchange whose payload has
`"status":"error"`. An outer IPC failure instead has
`{"error":{"code":...,"arguments":...,"message":...,"metadata":...}}`.
Machine output keeps both forms on stdout. Exit codes are `0` for success,
`1` for an operation error, `2` for invalid CLI usage, and `3` for transport
failure, an invalid reply or an observation timeout. A switch with an
attached value, such as `--json=true`, is a usage error on stderr. Other
control argument errors use the selected output mode.

Raw evaluation normalizes unspecified values to `(unspecified)`, accepts
readable strings containing `#<`, and rejects unsupported objects, cycles,
and oversized results with bounded, readable errors. Failure metadata
distinguishes validation, execution, and result encoding. A result-encoding
failure means evaluation completed and effects may already have occurred.

## Interactive REPL and custom actions

```sh
mindectl repl
```

The client supports multiline forms, comments, `,help`, `,help ACTION`, and
`,quit`. With Guile Readline available, Tab completion uses the command
registry and interactive history is saved to
`$XDG_STATE_HOME/minde/repl-history`, falling back to
`~/.local/state/minde/repl-history`. The history file is mode `0600`; newly
created parent directories are mode `0700`. Noninteractive use does not
persist history. Evaluation still runs on the compositor thread: long loops
and blocking I/O there block desktop progress. Keep waits and inference in
external processes.

Register a custom typed action through `(minde commands)`:

```scheme
(register-command!
 'show-note!
 (lambda (text) (wm-message text) #t)
 #:parameters '(((name . text) (type . string)
                  (min-length . 1) (max-length . 200)))
 #:category 'custom
 #:summary "Display a short note."
 #:result-schema 'boolean
 #:scope 'desktop
 #:effects '(overlay)
 #:completion 'immediate
 #:retry 'receipt
 #:examples '((perform-action! 'show-note! '((text . "Hello")))))
```

Primitive parameter types include `any`, `boolean`, exact `integer`, finite
real `number`, `string`, `symbol`, `list`, and `alist`. Constructors include
`(enum VALUE ...)`, `(maybe TYPE)`, and `(list-of TYPE)`. Optional parameters
need a valid `default`; discovery fills in their `required` flags. Parameter
schemas and defaults are checked at registration. `invoke-command/named`
validates named data; `perform-action!` additionally provides the session,
revision, context, and receipt contract. Your procedure remains responsible
for domain-specific target checks and truthful completion semantics.
An `automation` completion requires a positive signed-64-bit `token` in the
returned alist; `window-disappeared` requires a nonnegative integer `window`.
Malformed completion data becomes a terminal `invalid-result` receipt.

## Choose between two editors

The [agent demo](https://9s-l-s9.github.io/minde/#demo-agent) gives
`minde-agent` permission to run just one action, `focus-window!`. Its
default selector runs locally and matches the request against the
current window titles and application IDs.

To try it inside a [nested session](tutorial.md), run these commands
from the checkout. The recording uses Emacs in two foot terminals.
Both have the application ID `editor` and each has a different title.
Any two long-running terminal programs work for this exercise.

```sh
foot --app-id=editor --title=tests.scm emacs -Q -nw tests.scm &
foot --app-id=editor --title=math.scm emacs -Q -nw math.scm &
```

From a third terminal inside Minde, try the two requests below. Omit
`--execute` for a dry run. The first request returns `ambiguous` and
leaves focus alone. The second matches the window titled `tests.scm`.

```sh
scripts/minde-agent select 'focus editor' --execute --allow 'focus-window!'
scripts/minde-agent select 'focus tests.scm' --execute --allow 'focus-window!'
```

The terminal in the recording uses a small shell loop to display the
agent’s JSON replies. It shows the reason for abstaining or the action
and its result. To check the outcome yourself, compare the selected
`.arguments.window` with the focused ID in a fresh desktop snapshot.

```sh
scripts/mindectl query desktop --json | jq '.["focused-window"]'
```

The allowlist applies to this invocation of `minde-agent`. It does
not restrict other clients with access to the compositor socket.

To answer an ambiguous request on screen, put the two editors side by
side. Run the following in a third terminal or via a key binding.

```sh
scripts/minde-agent select 'focus editor' --interactive --execute --allow 'focus-window!'
```

Type the number on the desired editor and press Enter. Escape cancels.
Only matching windows receive a number. The JSON `candidate-count` still
counts all offered choices. If a matching window is hidden, the desktop
changes, a prompt is busy or the timeout expires (default ten seconds),
the selector abstains. A choice refers to the original window ID. The
normal session, revision and receipt checks run before focus changes.
The interactive option requires a live deterministic focus request and
explicit execution permission. Classifiers cannot start a prompt.

## Learn a shortcut

Ask for the current keys from a running session. Use `--text` for a
readable answer. Omit it for JSON. Add `--scheme` to see the expression.

```sh
minde-agent teach 'Wie verschiebe ich dieses Fenster in die nächste Gruppe?' --text
minde-agent teach group:stay --scheme
minde-agent teach group:follow --scheme
minde-agent teach 'focus-next-window!' --text
```

The question has two answers. `group:stay` sends the active window to
the next group and leaves you here. The portable configuration has no
shortcut for this variant. `group:follow` takes you with the window.
Its portable shortcut is `C-t g m`. Press Ctrl and t together, release
them, then press g and m in sequence. Both operations require another
group and a focused window.

The helper reads the current prefix, nested maps and global bindings
without pressing keys or invoking a command. You can also give it the
exact name of a registered zero-argument command. The JSON `keys` list
contains only matches by procedure identity. `entry-hooks` lists paths
that also run a command on the way into a keymap. `opens-map` lists
sequences that leave a keymap active. `binding` is `unbound`
when no binding exists, or `unknown` when an opaque custom procedure or
an incomplete map traversal prevents a definite answer. Similar help
text never counts as a match.

### Use the palette later

```sh
minde-agent palette group:follow
minde-agent palette group:stay --name send-on
minde-agent palette group:stay --name send-on --execute --allow 'register-command!'
```

An existing palette command is returned by name. For an operation without
an entry, the second example previews a new name in the terminal. The
third opens a confirmation prompt. Enter adds the entry for this session
only. Escape, an intervening change, or a timeout discards the proposal.
An existing name is never overwritten. Nothing edits the configuration.
Open the palette (`C-t space` by default), type `send-on` and press Enter.
It moves whichever window has focus when you invoke the command.

## Choose how the helper can act

Start with `minde-agent assist`. The default is a dry run in Guide mode.
Each live request needs a window ID, `--execute` and an explicit
`--allow` for the requested operation. The helper uses local code only.
`minde-agent status` reports the mode, target and action.
`minde-agent stop` cancels the active request, including a layout preview.

| Mode | Allowed request | What happens |
|---|---|---|
| `guide` | `click` | Describe the button for the user. Point at it when its position is verified. |
| `preview` | `click` | Show the named button. Enter authorizes one activation. Escape cancels. |
| `background` | `click`, `set-text` | Use the window's accessibility interface, even in a hidden group. Read back the edited field. |
| `control` | `click`, `move`, `type` | Require `--take-over`, the focused window and a visible indicator. The first physical input stops the helper. |

For example, replace 7 with the ID of a GTK dialog. Each command below
is a separate choice. Only run one at a time.

```sh
minde-agent assist click --window 7 --within-name General --name Duplicate
minde-agent assist click --window 7 --within-name General --name Duplicate \
  --mode guide --execute --allow click
minde-agent assist click --window 7 --within-name General --name Duplicate \
  --mode preview --execute --allow click
minde-agent assist set-text --window 7 --name Capacity --value 17 \
  --mode background --execute --allow set-text
minde-agent assist move --window 7 --role push-button --within-name General --name Duplicate \
  --mode control --take-over --execute --allow move
```

`click` targets a named push button. Add `--within-name` for a unique
ancestor when two buttons have the same label. The helper spends a
single-use permit for the same window, operation, scope, role, name and
value just before calling AT-SPI. `accepted` means the application
accepted the click. Check its effect before continuing. `verified` for
`set-text` means the text field matched the requested value on readback.
A missing target or unsupported interface ends the operation. Background
mode never synthesizes input, switches groups or uses the clipboard.
An application can itself open a dialog or request focus on activation.

`move` needs a [verified widget position](api.md#accessible-widgets).
It moves the pointer once and leaves the click to the user. All helper
clicks use the named interface. For a focused text editor, use
`minde-agent assist type --window 9 --mode control --take-over --value hello --execute --allow type`.
The helper accepts up to 64 printable characters from the current keyboard
layout. Type only when the intended text area has focus.

The indicator must reach the display before dispatch. During takeover
any physical key, button, motion or other input first cancels queued steps
and releases helper-held keys. The original user event continues through
normal input handling. The result is `stopped` on interruption. Input
already delivered or an application call already sent cannot be recalled.
Confirmation waits up to 15 seconds. Guide and control indicators expire
after at most 20 seconds. Switching modes, stopping or locking revokes
pending work. These are checks on this helper within Minde's
[control socket trust model](security.md#control-socket). Other trusted
clients retain their own direct Scheme and AT-SPI interfaces.

## Local voice commands

Send a **final transcript** to `minde-agent voice` on a separate command
shortcut. Leave ordinary dictation attached to your text editor. Your
dictation tool owns the microphone and speech recognition. The local
selector normalizes case and trailing punctuation, looks up a fixed
intent, and sends only that intent and the authorization data to Minde.
No provider, shell command or Scheme expression is selected by the text.

| Transcript | Effect | Allow |
|---|---|---|
| Nächstes Fenster | Focus the next window in this group | `focus-window!` |
| Etwas breiter | Widen the selected frame by up to 32 logical pixels | `resize-frame-width!` |
| Noch mehr, Noch einmal | Widen the same frame once more | `resize-frame-width!` |
| Zurück | Restore the width before the last step | `resize-frame-width!` |
| Editor fokussieren, focus editor | Focus a unique editor, abstain on multiple matches | `focus-window!` |

Try a dry run first. In a side-by-side split, use a distinct utterance
ID for each new command. Reuse its ID if the same recording is delivered
twice. The examples below use one recorder run called `mic7`.

```sh
minde-agent voice 'Etwas breiter'
minde-agent voice 'Etwas breiter' --utterance mic7-1 --execute --allow 'resize-frame-width!'
minde-agent voice 'Noch mehr' --utterance mic7-2 --execute --allow 'resize-frame-width!'
minde-agent voice 'Zurück' --utterance mic7-3 --execute --allow 'resize-frame-width!'
minde-agent voice 'Nächstes Fenster' --utterance mic7-4 --execute --allow 'focus-window!'
```

Execution requires an utterance ID, `--execute` and the matching
`--allow`. Use a unique prefix when restarting a recorder. Minde
remembers the last 256 delivered IDs in this session. Every execution
gets a separate action receipt. If a reply is lost, inspect its
`request-id` with `mindectl wait`. Never resend with a new utterance ID
to guess whether an action ran.

The divider moves toward the neighboring frame on either side. The
nearest horizontal split must leave at least a tenth of the span to
each side, with pixel rounding. The reported width includes the space
for borders and gaps. After a successful resize the client observes
committed window sizes for up to two seconds. Only `follow-up: true`
allows another step. `settled-revision` includes those commits.

Context lasts at most 20 seconds. A new selection, a layout change,
another helper mode, a lock or `minde-agent stop` invalidates it. Undo
reverses one successful step. If Minde returns `clarify` or `stale-state`,
inspect the selection and give a fresh explicit command. For two editors,
use the [interactive selector](#choose-between-two-editors).

## Optional classifier adapter

`minde-agent` is a Guile Scheme client, with curl for optional HTTP providers.
Its default selector is a deterministic baseline, and its default behavior
is a dry run:

```sh
minde-agent select 'focus my browser'
minde-agent select 'switch to group work'
minde-agent select 'focus my browser' --execute --allow 'focus-window!'
```

It discovers typed schemas and creates finite candidates for `focus-window!`
and `switch-group!` from the snapshot. A selector returns an opaque choice
ID; local code supplies the action name and arguments. `none`, `ambiguous`,
provider failure, and low confidence produce no mutation. Execution requires
an explicit action allowlist, a fresh server-issued receipt, and the original
snapshot's session and revision. Results distinguish a submitted request
from its nested observed outcome. There are no mutation retries.

Long window titles, app IDs, and group names remain valid descriptions.
Local matching and action arguments retain their full values. Descriptions
sent to a provider are limited to 512 characters for titles and 128 for app
IDs and group names, including a trailing ellipsis when shortened. Invalid
field types still fail validation, and the overall input and provider-request
size limits still apply.

Malformed HTTP status lines, empty replies, and truncated response bodies
produce a `provider-unavailable` JSON error and exit status 1 for `select`.
`evaluate` records each failed case and continues, writing the complete
report to stdout and any `--output` file; any case error makes it exit 1.

The optional Jev provider uses `TYPESAFE_API_KEY`, pins `jev-1.13.0` by
default, and requires a caller-supplied `--threshold`. Choosing this provider
sends the request and selected window IDs, titles, app IDs, and group names externally.
Window titles remain descriptive, untrusted data. Candidate sets include
two abstention options and must fit the provider's 255-option limit; the
adapter rejects overflow rather than hide potentially ambiguous targets.
See TypeSafe's [API](https://docs.typesafe.ai/api),
[models](https://docs.typesafe.ai/models),
[confidence](https://docs.typesafe.ai/confidence), and
[limitations](https://docs.typesafe.ai/model-jaggedness/jev-1.13).

Live Jev evaluation was explicitly deferred. The included evidence consists
of offline provider stubs and a synthetic deterministic-selector corpus:

```sh
guile --no-auto-compile -L scheme tests/control-agent-test.scm
scripts/minde-agent evaluate \
  --corpus tests/fixtures/control-agent/corpus.json \
  --output /tmp/minde-agent-metrics.json
```

The [recorded baseline](../tests/fixtures/control-agent/baseline-metrics.json)
has ten expected results: five selections and five abstentions, with no wrong
target. Its timings measure the local selector on synthetic inputs, not
desktop end-to-end performance or model quality. Thresholds remain caller
policy; no threshold has been established as safe by a live model benchmark.

### Local models

Two candidates can run locally after a separate library and model install:

| Candidate | Role | Size and hardware evidence |
|---|---|---|
| [GLiClass-small-v1.0](https://huggingface.co/knowledgator/gliclass-small-v1.0) | Zero-shot classification; a useful first candidate for bounded intent/action selection | 144M parameters; roughly 576 MB for FP32 weights alone. Its [official pipeline](https://github.com/Knowledgator/GLiClass/blob/main/gliclass/pipeline.py) supports CPU operation. |
| [GLiNER2-base-v1](https://huggingface.co/fastino/gliner2-base-v1) | Classification plus structured target/entity extraction | 205M parameters; roughly 820 MB for FP32 weights alone. Its model card explicitly supports CPU inference without a GPU. |

These weight sizes are arithmetic estimates, not measured total RAM
requirements. Runtime libraries, tokenizers, activations, and input size add
memory. Neither local latency nor desktop selection quality has been measured
here, and these models have not demonstrated parity with Jev on Minde tasks.
Both linked model cards use Apache-2.0 licenses. Their English checkpoints
also need separate evaluation for German requests.

Run a separately managed model service if you want local inference. Model
installation, dependencies and weights remain outside the Minde project.

Minde's adapter provides a **loopback transport**, not a turnkey server for
either library:

```sh
minde-agent select 'focus my browser' --provider local \
  --endpoint http://127.0.0.1:8123/select \
  --model YOUR-EVALUATED-MODEL --threshold YOUR-EVALUATED-THRESHOLD
```

A separately implemented local service must map the candidates into its
classifier and return this Choice-shaped protocol. Requests contain
`model`, `state.user_request`, and `questions.selection` with `type`,
`instructions`, and `criteria`. Each criterion key is an opaque candidate ID
or `none`/`ambiguous`; candidate descriptions are untrusted data. Responses
must contain the exact model identifier and
`answers.selection.{type,choice,probabilities,confidence}`. Probabilities
must cover every offered option and sum to one; the selected option must
have maximal probability. Ties abstain. No provider-supplied program or
arguments are evaluated.

Only loopback HTTP endpoints are accepted. Local requests carry no API key,
disable HTTP proxies, and reject redirects. Keep the service loaded outside
the compositor and evaluate its own confidence policy; scores from different
models are not interchangeable. The source and checked links are recorded
in [research.json](../tests/fixtures/control-agent/research.json).
