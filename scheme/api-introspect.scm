;;; api-introspect.scm -- runtime discoverability of the control surface.
;;;
;;; Loaded by init.scm (and by tests/api-introspect-test.scm and
;;; scripts/generate-api-catalog.scm headlessly). Kept in a plain file rather
;;; than a public module so it can be exercised in isolation and so it does not
;;; add exports to the frozen public (minde ...) module API.
;;;
;;; `describe-api' answers an agent's first question -- "what can I do here?" --
;;; in one IPC call, returning the whole control surface as plain re-readable
;;; data (symbols, strings and lists only; no #<...> objects), so the reply
;;; honors the same writable-data guarantee as ipc-reply.scm. The four sections
;;; are:
;;;   commands   -- the registered command catalog (name, category, summary,
;;;                 arguments, documentation);
;;;   procedures -- public bindings of the documented (minde ...)
;;;                 modules (name, module, signature, documentation);
;;;   gsubrs     -- the wm-* Rust primitives (name, signature, documentation);
;;;   hooks      -- the (minde hooks) event hooks (name, arguments,
;;;                 documentation).
;;;
;;; The gsubr and hook facts live here as the single structured source: the
;;; runtime answer and the generated doc/generated/api-catalog.scm are both
;;; produced from it, so the file and the live reply cannot drift.

;;; --- Structured source of truth for the non-reflectable surface -----------

;; wm-* gsubrs are Rust primitives registered in src/guile/mod.rs; they carry
;; no Guile docstring at runtime, so their signature and one-line description
;; are recorded here.  Keep in sync with the register_gsubr calls in
;; src/guile/mod.rs; tests/api-introspect-test.scm compares this table against
;; the registration sites in the Rust source and fails on any omission.
(define %api-gsubr-metadata
  '((wm-spawn "(wm-spawn argv [token])"
     "Start a nonempty list of up to 256 literal strings or one executable name without a shell. Return #t if started or queued, #f on rejection. Use wm-spawn-with-status for exit callbacks instead of passing a token directly.")
    (wm-wayland-display "(wm-wayland-display)"
     "Return the compositor's Wayland socket name even during startup, or #f if unavailable.")
    (wm-quit "(wm-quit)"
     "Quit the compositor and stop the event loop.")
    (wm-set-emergency-exit "(wm-set-emergency-exit mods keysym-name)"
     "Set the native emergency exit chord with modifier mask MODS (shift=1, ctrl=4, alt=8, super=64) and an XKB key name; #f #f disables it. Returns #f without changes on invalid input. Works before startup and bypasses Scheme, lock and shortcut-inhibit policy.")
    (wm-log "(wm-log message)"
     "Append MESSAGE to the compositor log.")
    (wm-version "(wm-version)"
     "Return the running binary's version and build revision, exactly as minde --version prints it.")
    (wm-place-window "(wm-place-window id x y w h)"
     "Move and size the tiled window ID to the given rectangle.")
    (wm-focus-window "(wm-focus-window id)"
     "Give keyboard focus to the window ID.")
    (wm-close-window "(wm-close-window id)"
     "Politely request the client of window ID to close it.")
    (wm-clear-focus "(wm-clear-focus)"
     "Drop keyboard focus so no window is focused.")
    (wm-present-frame "(wm-present-frame [start? id])"
     "Offer or update a frame presentation with window ID or #f for blank. No arguments withdraw it.")
    (wm-stop-sharing "(wm-stop-sharing)"
     "Stop ext image capture sessions and withdraw the presentation.")
    (wm-message "(wm-message text [timeout-ms])"
     "Show an on-screen message, optionally auto-clearing after TIMEOUT-MS.")
    (wm-clear-message "(wm-clear-message)"
     "Remove the current on-screen message.")
    (wm-add-overlay "(wm-add-overlay x y text)"
     "Add a positioned text overlay at output coordinates X,Y.")
    (wm-clear-overlays "(wm-clear-overlays)"
     "Remove every text overlay.")
    (wm-show-hints "(wm-show-hints targets ttl-ms [previous])"
     "Draw a batch of (window-id x y width height label) rows in global logical coordinates. A #f window draws a preview frame. Return a fresh handle or #f. A successful replacement retires PREVIOUS.")
    (wm-dismiss-hints "(wm-dismiss-hints handle)"
     "Remove only the batch named by HANDLE. Return #f if it was already gone.")
    (wm-hints-active? "(wm-hints-active? handle)"
     "Return whether HANDLE still names a live batch with valid targets.")
    (wm-hints-shown? "(wm-hints-shown? handle)"
     "Return whether HANDLE is active and has appeared in a submitted frame on every target output.")
    (wm-map-surface-rect "(wm-map-surface-rect id x y width height surface-width surface-height)"
     "Translate a root-surface rectangle to (geometry-revision x y width height) in global logical pixels. Return #f unless the committed native surface size, visibility and hit target agree.")
    (wm-begin-takeover "(wm-begin-takeover indicator id)"
     "Arm one interruptible operation for focused window ID. INDICATOR is a live hint handle. Dismissing it or receiving physical input stops the operation.")
    (wm-takeover-status "(wm-takeover-status indicator)"
     "Return waiting, ready, running, done or stopped. Dispatch requires that INDICATOR has appeared in a submitted frame.")
    (wm-takeover-type "(wm-takeover-type indicator text)"
     "Queue up to 64 printable characters from the current keyboard layout for a ready takeover. Physical input cancels remaining steps.")
    (wm-takeover-move "(wm-takeover-move indicator revision x y)"
     "Move the pointer once inside the takeover target if the global logical position and geometry revision still agree. Never click.")
    (wm-border-color "(wm-border-color hex)"
     "Set the focus-border color from a \"#rrggbb\" string.")
    (wm-configure-appearance! "(wm-configure-appearance! settings)"
     "Apply an alist of border-width, background, message-font-size, message-padding, message-border-width, message-foreground, message-background and message-border-color. Sizes are logical pixels; colors are #rrggbb strings. Reject invalid or duplicate settings with #f and no changes; omitted fields retain their values.")
    (wm-focus-rect "(wm-focus-rect x y w h)"
     "Draw the focus rectangle at the given geometry.")
    (wm-output-geometry "(wm-output-geometry)"
     "Return the primary output usable rectangle.")
    (wm-run-after-ms "(wm-run-after-ms ms token)"
     "Run the callback stored under TOKEN after MS milliseconds.")
    (wm-set-fullscreen "(wm-set-fullscreen id fullscreen?)"
     "Set whether window ID is fullscreen.")
    (wm-kill-window "(wm-kill-window id)"
     "Forcibly terminate the client owning window ID.")
    (wm-warp-pointer "(wm-warp-pointer x y)"
     "Warp the pointer to global logical output coordinates X,Y.")
    (wm-pointer-position "(wm-pointer-position)"
     "Return the pointer position as (X Y) in global logical coordinates.")
    (wm-pointed-window "(wm-pointed-window)"
     "Sample the topmost window at the seat pointer as (ID X Y) in global logical pixels. Return #f over a gap, panel or lock surface.")
    (wm-window-geometry "(wm-window-geometry id)"
     "Return visible window ID's global logical (X Y WIDTH HEIGHT), or #f.")
    (wm-request-paste "(wm-request-paste)"
     "Read CLIPBOARD asynchronously and deliver it to minde's active prompt.")
    (wm-outputs "(wm-outputs)"
     "Return ((id x y w h name) ...): every output's usable rectangle.")
    (wm-output-heads "(wm-output-heads)"
     "Return one alist per known head (disabled too): name, enabled, make, model, serial, description, mode, preferred-mode, position, scale, transform, adaptive-sync, modes.")
    (wm-configure-output! "(wm-configure-output! name alist)"
     "Queue an output change for head NAME from an alist of mode/position/scale/transform/enabled/adaptive-sync; wrapped by configure-output!.")
    (wm-keyboard-layouts "(wm-keyboard-layouts)"
     "Return one ((name . \"...\") (active . bool)) alist per XKB layout group of the seat keyboard; wrapped by keyboard-layouts.")
    (wm-set-keyboard-layout! "(wm-set-keyboard-layout! spec)"
     "Queue a switch of the active XKB layout group; SPEC is an index or the symbol next/prev; wrapped by set-keyboard-layout!.")
    (wm-runtime-info "(wm-runtime-info)"
     "Return (backend xwayland-status xdisplay uptime-ms).")
    (wm-control-ready? "(wm-control-ready?)"
     "Return whether this is the compositor Guile thread with live state outside nested Rust command application; controlled actions require this context.")
    (wm-set-clipboard "(wm-set-clipboard text)"
     "Set the Wayland CLIPBOARD selection contents to TEXT.")
    (wm-set-primary "(wm-set-primary text)"
     "Set the Wayland PRIMARY (middle-click) selection contents to TEXT.")
    (wm-place-float "(wm-place-float id x y w h)"
     "Move and size the floating window ID to the given rectangle.")
    (wm-window-pid "(wm-window-pid id)"
     "Return the native client or local X11 client PID for window ID, or #f if unavailable.")
    (wm-window-title "(wm-window-title id)"
     "The (title . app-id) pair the client set on window ID, or #f.")
    (wm-geometry-revision "(wm-geometry-revision)"
     "Monotonic process-local epoch for changes in committed window geometry, including changes reverted between snapshot reads.")
    (wm-transient-ids "(wm-transient-ids)"
     "Return transient window IDs from Wayland parent and X11 transient hints.")
    (wm-window-hints "(wm-window-hints id)"
     "Placement hints of window ID as ((parent . id|#f) (type . normal|dialog|utility|splash|other) (size . (w . h)|#f)), or #f for an unknown window.")
    (wm-floating-ids "(wm-floating-ids)"
     "The window ids the compositor currently treats as floating.")
    (wm-timing-stats "(wm-timing-stats)"
     "Per-probe (name count total-us max-us buckets) timing of command application, key dispatch, rendering, layer arrangement, capture work and connector scans.")
    (wm-timing-slow "(wm-timing-slow)"
     "The most recent samples that exceeded one 60 Hz frame, oldest first, as (name us age-ms context); the context names the bound key, command or output and never contains typed text.")
    (wm-place-windows "(wm-place-windows placements)"
     "Apply a whole layout at once: PLACEMENTS is a list of (id x y w h) tiled or (id x y w h #f) float entries; returns the ids of unknown windows.")
    (wm-raise-window "(wm-raise-window id)"
     "Raise window ID to the top of the stack.")
    (wm-set-floating "(wm-set-floating id floating?)"
     "Set whether window ID floats above the tiling layout.")
    (wm-send-string "(wm-send-string text [delay-ms])"
     "Type TEXT through paced synthetic key events (20 ms between characters by default). Unmapped characters use a temporary client keymap without changing the clipboard.")
    (wm-type "(wm-type text [delay-ms])"
     "Alias of wm-send-string: type TEXT through paced key events, using a temporary client keymap for unmapped characters without changing the clipboard.")
    (wm-click "(wm-click button [count])"
     "Click BUTTON COUNT times after a hover/settle motion; accepts left/middle/right symbols, 1/2/3, or evdev codes.")
    (wm-send-key "(wm-send-key mods keysym-name)"
     "Synthesize a paced key press/release with modifier mask MODS; Enter aliases Return.")
    (wm-send-input-sequence "(wm-send-input-sequence window-id steps settle-ms [screenshot-path [grid-step [wait-quiet]]])"
     "Validate and queue a window-bound input sequence with window-relative pointer coordinates, optional settle delay, optional trailing screenshot (path string, or (focused . path) to capture whichever window holds focus after settle, with optional grid overlay), and optional adaptive wait-quiet (#f for fixed settle-ms, #t for 2500 ms max, or integer 150..5000 ms using settle-ms clamped to 80..1000 ms as the quiet window). Passing #f for WINDOW-ID runs pure preflight validation without allocating a token. Returns an automation token (or #t on preflight), (invalid-step index reason), destination-exists, or #f.")
    (wm-paste "(wm-paste)"
     "Send Ctrl+V to the focused surface using the synthetic key queue.")
    (wm-button-press "(wm-button-press button)"
     "Press and hold BUTTON (left/middle/right, 1/2/3 or evdev code) after a hover/settle motion until wm-button-release; returns #f for an unknown button.")
    (wm-button-release "(wm-button-release button)"
     "Release BUTTON previously held by wm-button-press, in queue order with other synthetic input.")
    (wm-drag "(wm-drag x1 y1 x2 y2 [steps])"
     "Drag with the left button from X1,Y1 to X2,Y2: warp, press, STEPS paced motion events (default 10, 1-200), release. Works for native Wayland and XWayland clients.")
    (wm-scroll "(wm-scroll dx dy)"
     "Scroll DX/DY wheel notches (1 = one wheel click) at the current pointer position; sends discrete value120 plus continuous values.")
    (wm-screenshot "(wm-screenshot path [window-id])"
     "Publish a new PNG below wm-screenshot-directory; reject symlinks, traversal and existing files. The complete file appears atomically. Untargeted capture uses the pointer output; WINDOW-ID uses its greatest-overlap output and full rectangle at that output's scale, without stitching. Offscreen targets fail asynchronously. Returns a token or #f; completion via wm-automation-status.")
    (wm-screenshot-checked "(wm-screenshot-checked path [window-id [grid-step [rect [zoom]]]])"
     "Like wm-screenshot, but accepts #f for window-id, optional grid-step (#f, #t for 100 px, or integer 25..400) for a coordinate ruler overlay, optional rect (x y w h) logical crop, optional zoom (1..4) nearest-neighbor upscale, returns destination-exists on collision, and #f for other rejections.")
    (wm-screenshot-directory "(wm-screenshot-directory)"
     "The absolute screenshot directory: MINDE_SCREENSHOT_DIR or the private runtime directory's minde/screenshots child. Returns #f for invalid configuration.")
    (wm-warp-pointer-relative "(wm-warp-pointer-relative dx dy)"
     "Warp the pointer by a relative delta DX,DY.")
    (wm-set-key-repeat "(wm-set-key-repeat enabled?)"
     "Enable or disable compositor-side repeat for keys consumed by a prompt or keymap. This does not change client repeat settings.")
    (wm-set-keyboard-repeat! "(wm-set-keyboard-repeat! rate delay-ms)"
     "Set shared client and compositor repeat timing: exact integer rate 0-1000 Hz and delay 0-10000 ms. Rate 0 disables repeat. Stops any active compositor repeat; the next press uses the new settings. Invalid arguments return #f without changes.")
    (wm-idle-ms "(wm-idle-ms)"
     "Return monotonic milliseconds since input or session resume, counting from startup.")
    (wm-input-devices "(wm-input-devices)"
     "Return ((name cap ...) ...): the present libinput devices.")
    (wm-configure-input-rule! "(wm-configure-input-rule! match tap natural accel click output [options])"
     "Low-level input rule primitive wrapped by wm-configure-input!. OUTPUT is a connector name, an empty string for automatic association, or #f to omit it. Optional OPTIONS is an alist with accel-speed, scroll-method, scroll-button, left-handed, disable-while-typing and middle-emulation. Invalid options return #f without replacing the rule.")
    (wm-session-lock-confirmed? "(wm-session-lock-confirmed?)"
                              "Whether the locked session has passed its output presentation barrier; safe to suspend.")
    (wm-session-locked? "(wm-session-locked?)"
     "Return whether the session is currently locked.")
    (wm-session-lock-abandoned? "(wm-session-lock-abandoned?)"
     "Return whether the session remains locked without a live owner; false as soon as a replacement takes ownership.")
    (wm-publish-event "(wm-publish-event line)"
     "Mirror one serialized event LINE to every event-socket subscriber.")
    (wm-events-active? "(wm-events-active?)"
     "Return whether any event-socket subscriber is connected.")
    (wm-event-cursor "(wm-event-cursor)"
     "Return the current journal sequence, including events published without listeners.")
    (wm-events-since "(wm-events-since cursor)"
     "Return ((sequence . N) (gap . BOOL) (events . ((SEQ LINE) ...))). A gap means CURSOR is stale or in the future; resnapshot. The journal has finite count and byte bounds.")
    (wm-drop-files "(wm-drop-files x y paths)"
     "Schedule a native Wayland copy drop of absolute regular-file PATHS and return its token or #f.")
    (wm-drop-text "(wm-drop-text x y text)"
     "Schedule a native Wayland plain-text copy drop and return its token or #f.")
    (wm-automation-status "(wm-automation-status token)"
     "Return (OPERATION STATUS), (OPERATION STATUS CAPTURED-WINDOW), (OPERATION STATUS CAPTURED-WINDOW-OR-#F SETTLE-OUTCOME), or (OPERATION STATUS CAPTURED-WINDOW-OR-#F SETTLE-OUTCOME-OR-#F META-ALIST) for a recent asynchronous automation token, or #f.")))

;; Hook events and native journal events (automation-result, window-geometry).
;; name, payload argument names, one-line description.
(define %api-hook-metadata
  '((new-window (id title app-id) "A window was mapped and placed.")
    (window-title-changed (id title app-id) "A mapped window changed its title or application identifier.")
    (window-geometry (id rectangle)
     "Native journal event: committed window geometry changed; RECTANGLE is (x y width height), or #f for a hidden or unavailable window.")
    (destroy-window (id) "A window was unmapped.")
    (focus-window (id) "The shown window changed (ID or #f).")
    (urgent-window (id) "A window requested attention.")
    (focus-frame (x y w h) "The current frame changed.")
    (focus-group (name) "The focused group switched.")
    (message (text) "Something was echoed to the user.")
    (session-lock () "The session-lock surface came up.")
    (session-lock-lost () "The lock owner disappeared; the session remains locked.")
    (session-unlock () "The session-lock surface went away.")
    (automation-result (token operation status)
     "An asynchronous automation request reached a terminal status.")))

;; The documented public modules, matching generate-api-reference.scm.
(define %api-public-modules
  '((minde windows)
    (minde frames)
    (minde groups)
    (minde layouts)
    (minde input)
    (minde commands)
    (minde hooks)
    (minde status)
    (minde control)))

;;; --- Helpers ---------------------------------------------------------------

(define (api-arity-signature name procedure)
  "Best-effort signature string for PROCEDURE from its minimum arity."
  (let* ((arity (procedure-minimum-arity procedure))
         (required (and arity (list-ref arity 0)))
         (optional (and arity (list-ref arity 1)))
         (rest? (and arity (list-ref arity 2))))
    (if (not arity)
        (format #f "(~a ...)" name)
        (let ((parts (append
                      (map (lambda (i) (format #f "arg-~a" (+ i 1)))
                           (iota required))
                      (map (lambda (i) (format #f "[opt-~a]" (+ i 1)))
                           (iota optional))
                      (if rest? '("...") '()))))
          (format #f "(~a~a)" name
                  (if (null? parts) ""
                      (string-append " " (string-join parts " "))))))))

(define (api-string doc)
  "DOC as a plain string, or the empty string when absent."
  (if (and (string? doc) (not (string-null? doc))) doc ""))

(define (api-name-matches? filter name)
  "True when FILTER is #f/empty or a case-insensitive substring of NAME."
  (or (not filter)
      (not (string? filter))
      (string-null? filter)
      (string-contains (string-downcase (symbol->string name))
                       (string-downcase filter))))

;;; --- Section builders ------------------------------------------------------

(define (api-commands filter)
  "Registered command catalog entries as plain alists, optionally filtered."
  (filter-map
   (lambda (name)
     (and (api-name-matches? filter name)
          (describe-action name)))
   (command-names)))

(define (api-module-procedures module-name filter)
  "Public bindings of MODULE-NAME as plain alists, optionally filtered."
  (let ((interface (resolve-interface module-name)))
    (sort
     (filter-map
      (lambda (pair)
        (let* ((name (car pair)) (binding (cdr pair))
               (value (and (variable-bound? binding) (variable-ref binding))))
          (and (api-name-matches? filter name)
               (list (cons 'name name)
                     (cons 'module module-name)
                     (cons 'signature
                           (if (procedure? value)
                               (api-arity-signature name value)
                               (symbol->string name)))
                     (cons 'documentation
                           (api-string
                            (and (procedure? value)
                                 (procedure-documentation value))))))))
      (module-map cons interface))
     (lambda (a b)
       (string<? (symbol->string (assq-ref a 'name))
                 (symbol->string (assq-ref b 'name)))))))

(define (api-procedures filter)
  "Public bindings of every documented module, optionally filtered."
  (append-map (lambda (module-name)
                (api-module-procedures module-name filter))
              %api-public-modules))

(define (api-gsubrs filter)
  "The wm-* Rust primitives as plain alists, optionally filtered."
  (filter-map
   (lambda (entry)
     (and (api-name-matches? filter (car entry))
          (list (cons 'name (car entry))
                (cons 'signature (cadr entry))
                (cons 'documentation (caddr entry)))))
   %api-gsubr-metadata))

(define (api-hooks filter)
  "The (minde hooks) event hooks as plain alists, optionally filtered."
  (filter-map
   (lambda (entry)
     (and (api-name-matches? filter (car entry))
          (list (cons 'name (car entry))
                (cons 'arguments (cadr entry))
                (cons 'documentation (caddr entry)))))
   %api-hook-metadata))

;;; --- Entry point -----------------------------------------------------------

(define* (describe-api #:optional filter)
  "Returns the full compositor control surface as plain re-readable data:
an alist with keys commands, procedures, gsubrs and hooks, each mapping to a
list of per-item alists. FILTER, when a non-empty string, keeps only items
whose name contains it (case-insensitive apropos). Everything returned is
`write'-able and re-`read'-able, honoring the IPC writable-data guarantee.

Typical agent use over the IPC socket:
  (describe-api)          ; the whole surface
  (describe-api \"float\")  ; just the floating-window primitives"
  (list (cons 'commands (api-commands filter))
        (cons 'procedures (api-procedures filter))
        (cons 'gsubrs (api-gsubrs filter))
        (cons 'hooks (api-hooks filter))))
