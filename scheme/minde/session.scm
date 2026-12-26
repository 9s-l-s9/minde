;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; session.scm -- session management: screen lock, suspend, logout.
;;;
;;; StumpWM (X11) had nothing to port here -- X11 never standardized a
;;; session-lock protocol, so StumpWM users always reached for an
;;; external locker themselves. Wayland has one (ext-session-lock-v1,
;;; implemented on the Rust side); this module still delegates the
;;; actual locking UI to an external program (default swaylock),
;;; StumpWM-style "run a command, don't reinvent one", but coordinates
;;; with the Rust side's session-lock state so suspend! can wait for the
;;; lock to actually be up.
;;;
;;; Interface contract with the Rust side: it calls three 0-arg events,
;;; `wm-on-session-lock`, `wm-on-session-lock-lost`, and `wm-on-session-unlock`,
;;; defined and exported from (minde groups) (see the comment there) rather than
;;; here, because that's where this codebase's other Rust-facing 0/N-arg
;;; event entry points already live. They run the corresponding named hooks
;;; via (minde hooks); suspend! below adds a
;;; one-shot 'session-lock hook of its own to know when it's safe to
;;; actually suspend, instead of racing the locker's own startup time.
;;;
;;; Same load-time constraint as frames.scm: nothing here may call a
;;; wm-* Rust subr, or wm-run-after (a Scheme wrapper defined by
;;; init.scm itself), at module load time. init.scm injects those capabilities
;;; after defining the wrapper.

(define-module (minde session)
  ;; Non-declarative: the config variables below are documented (README,
  ;; "Session management") as user-overridable via (set! %lock-command
  ;; ...) from init.scm. Guile 3's default declarative modules let the
  ;; compiler constant-fold a module's own top-level references, so a
  ;; compiled build would read the ORIGINAL value while an external set!
  ;; only mutated the exported copy -- suspend!/lock-screen! would ignore
  ;; the user's override. #:declarative? #f keeps those cross-references
  ;; going through the live variable, honoring the set! contract.
  #:declarative? #f
  #:use-module ((srfi srfi-1) #:select (every))
  #:use-module (minde compositor frames)
  #:use-module (minde hooks)
  #:use-module (minde ui prompt)
  #:export (logout!
            lock-screen!
            suspend!
            %lock-command
            %lock-restart?
            %suspend-command
            %lock-on-suspend?
            %lock-timeout-ms))

;; ---------------------------------------------------------------------
;; User-configurable defaults (StumpWM-style plain variables -- override
;; after loading, e.g. (set! %lock-command "hyprlock") from init.scm).
;; A string names one executable. Use a list to supply literal arguments.
;; ---------------------------------------------------------------------

(define %lock-command '("swaylock" "-f"))
(define %lock-restart? #t)
;; Guix systems run elogind rather than full systemd, but elogind speaks
;; the same logind D-Bus API, so loginctl still works unmodified.
(define %suspend-command '("loginctl" "suspend"))
(define %lock-on-suspend? #t)
;; How long suspend! waits for wm-on-session-lock to confirm the locker
;; actually came up before giving up. swaylock's own startup is close to
;; instant; this is generous headroom for a cold cache or loaded system.
(define %lock-timeout-ms 5000)

;; ---------------------------------------------------------------------
;; Runtime capabilities are injected explicitly by init.scm after its timer
;; wrapper has been defined. Session locking and suspension are security
;; boundaries: silently treating an absent or misspelled primitive as #f can
;; turn a lock request into a no-op, and also conflates absence with a
;; legitimate false result from wm-session-locked?. Keeping the callbacks in
;; this module also makes standalone tests independent of Guile's global-module
;; lookup rules.
;; ---------------------------------------------------------------------

(define %runtime-spawn #f)
(define %runtime-quit #f)
(define %runtime-run-after #f)
(define %runtime-session-locked? #f)
(define %runtime-lock-abandoned? #f)

(define (require-procedure name value)
  (unless (procedure? value)
    (error "session runtime capability must be a procedure" name value)))

(define* (configure-session-runtime! #:key spawn quit run-after session-locked? lock-abandoned?)
  "Registers the five runtime callbacks required by session management.
All callbacks are validated before any are installed, so a bad registration
cannot leave the module partially configured."
  (for-each (lambda (entry) (require-procedure (car entry) (cdr entry)))
            `((spawn . ,spawn)
              (quit . ,quit)
              (run-after . ,run-after)
              (session-locked? . ,session-locked?)
              (lock-abandoned? . ,lock-abandoned?)))
  (set! %runtime-spawn spawn)
  (set! %runtime-quit quit)
  (set! %runtime-run-after run-after)
  (set! %runtime-session-locked? session-locked?)
  (set! %runtime-lock-abandoned? lock-abandoned?)
  #t)

(define (runtime-capability name value)
  (or value (error "session runtime has not been configured" name)))

(define (run-after ms thunk)
  ((runtime-capability 'run-after %runtime-run-after) ms thunk))

;; ---------------------------------------------------------------------
;; Validate configured commands before forwarding them to the injected
;; runtime. The PATH check is only a hint, since a queued launch can
;; still fail on the compositor's main thread.
;; ---------------------------------------------------------------------

(define (command-program cmd)
  (let ((argv (if (string? cmd) (list cmd) cmd)))
    (unless (and (pair? argv) (list? argv)
                 (every (lambda (arg)
                          (and (string? arg) (not (string-index arg #\nul))))
                        argv)
                 (not (string-null? (car argv))))
      (scm-error 'wrong-type-arg "spawn!"
                 "Expected a program name or a nonempty argument list of strings"
                 '() #f))
    (car argv)))

(define (program-missing? prog)
  "Best-effort PATH search for PROG. Returns #f (assume present) for an
explicit path or when PATH can't be read, rather than false-alarming."
  (let ((path (getenv "PATH")))
    (and path (not (string-index prog #\/))
         (not (search-path (parse-path path) prog)))))

(define* (spawn! cmd #:key warn-if-missing?)
  (let ((prog (command-program cmd)))
    (when (and warn-if-missing? (program-missing? prog))
      (echo (format #f "warning: ~a not found on PATH" prog)))
    ;; Rejection must unwind suspend!'s pending lock hook immediately.
    (or ((runtime-capability 'spawn %runtime-spawn) cmd)
        (error "cannot start session program" prog))))

;; ---------------------------------------------------------------------
;; Logout
;; ---------------------------------------------------------------------

(define (logout!)
  "Ends the compositor after an explicit yes/no confirmation (StumpWM
quit-confirm style). Ending the compositor ends the whole Wayland
session (back to the login screen), so this must never fire from a
single keystroke -- it only calls the Rust wm-quit subr once the prompt
is answered \"y\" or \"yes\"."
  (read-one-line "log out (ends the session)? (yes/n) "
    (lambda (answer)
      (when (member answer '("y" "yes"))
        ((runtime-capability 'quit %runtime-quit))))))

;; ---------------------------------------------------------------------
;; Lock
;; ---------------------------------------------------------------------

(define (lock-screen!)
  "Locks the session by spawning %lock-command (default '(\"swaylock\" \"-f\")).
Warns when the configured locker appears to be missing from PATH.
Invalid configuration or runtime errors propagate to the caller.
Spawning does not itself confirm that the session is locked."
  (spawn! %lock-command #:warn-if-missing? #t)
  (echo "locking..."))

;; An abandoned lock never opens the desktop. Retry the configured UI after
;; 1, 2, 4, 8, 16, then 30 seconds between attempts. Keep the backoff across
;; owners that repeatedly crash; a successful unlock resets it. The runtime
;; predicate becomes false at ownership acquisition, before presentation,
;; so a slowly starting replacement is never mistaken for another failure.
(define %lock-recovery-generation 0)
(define %lock-recovery-pending? #f)
(define %lock-recovery-delay-ms 1000)

(define (cancel-lock-recovery!)
  (set! %lock-recovery-generation (+ 1 %lock-recovery-generation))
  (set! %lock-recovery-pending? #f)
  (set! %lock-recovery-delay-ms 1000))

(define (schedule-lock-recovery!)
  (when (and %lock-restart? (not %lock-recovery-pending?))
    (let ((generation %lock-recovery-generation)
          (delay %lock-recovery-delay-ms)
          (registered? #f))
      (dynamic-wind
        (lambda () (set! %lock-recovery-pending? #t))
        (lambda ()
          (unless (run-after delay (lambda () (retry-lock-recovery! generation delay)))
            (error "cannot schedule session lock recovery"))
          (set! registered? #t))
        (lambda ()
          ;; Invalidate a callback even if registration queued it then threw.
          (unless registered? (cancel-lock-recovery!)))))))

(define (retry-lock-recovery! generation delay)
  (when (= generation %lock-recovery-generation)
    (set! %lock-recovery-pending? #f)
    (when (and %lock-restart?
               ((runtime-capability 'lock-abandoned? %runtime-lock-abandoned?)))
      (set! %lock-recovery-delay-ms (min 30000 (* 2 delay)))
      ;; Schedule before spawning: an invalid command or a failed spawn
      ;; still gets a later attempt, even when no new lock owner appears.
      (schedule-lock-recovery!)
      (catch #t
        (lambda () (spawn! %lock-command))
        (lambda args
          (format (current-error-port) "minde: cannot restart locker: ~s~%" args))))))

(add-event-hook! 'session-lock-lost schedule-lock-recovery!)
(add-event-hook! 'session-unlock cancel-lock-recovery!)

;; ---------------------------------------------------------------------
;; Suspend: locks first, then waits for confirmation that the lock
;; surface is actually up (via the 'session-lock hook that (minde
;; groups)'s wm-on-session-lock runs) before suspending, so the machine
;; always wakes locked. Spawning the locker and suspending in the same
;; breath would race swaylock's own startup -- it forks and talks to the
;; compositor before the lock surface exists -- and suspending mid-race
;; would wake the machine unlocked, defeating the entire point of this
;; command.
;;
;; If the lock never confirms within %lock-timeout-ms, suspend! gives up
;; and does NOT suspend (fails closed): silently suspending anyway on an
;; unconfirmed lock would be a worse security bug -- an unlocked machine
;; that looks asleep -- than a suspend that has to be retried by hand.
;; ---------------------------------------------------------------------

(define %suspend-armed? #f)
(define %suspend-generation 0)

(define (disarm-suspend! generation)
  (and %suspend-armed? (= generation %suspend-generation)
       (begin
         (set! %suspend-armed? #f)
         (remove-event-hook! 'session-lock on-locked-for-suspend!)
         #t)))

(define (on-locked-for-suspend!)
  (when (disarm-suspend! %suspend-generation)
    (spawn! %suspend-command)))

(define (on-lock-timeout! generation)
  (when (disarm-suspend! generation)
    (echo "suspend cancelled: lock did not confirm in time")))

(define (suspend!)
  "Suspends the machine (default '(\"loginctl\" \"suspend\"), elogind-compatible).
When %lock-on-suspend? is true (the default), locks first and waits for
confirmation before suspending -- see the comment above. When false,
suspends immediately without locking."
  (cond
   ((not %lock-on-suspend?) (spawn! %suspend-command))
   ;; Already locked (locker running before suspend! was called): the
   ;; 'session-lock hook fires after every active output is safe, so
   ;; waiting for it here would just time out. The runtime callback is
   ;; wm-session-lock-confirmed?, not the immediate wm-session-locked?
   ;; input/privacy guard. Unlike the former dynamic lookup, an absent callback
   ;; is a configuration error rather than being mistaken for "unlocked".
   (((runtime-capability 'session-locked? %runtime-session-locked?))
    (spawn! %suspend-command))
   (%suspend-armed? (echo "suspend already pending"))
   (else
    (set! %suspend-generation (+ %suspend-generation 1))
    (let ((generation %suspend-generation) (prepared? #f))
      (dynamic-wind
        (lambda () #t)
        (lambda ()
          (set! %suspend-armed? #t)
          (add-event-hook! 'session-lock on-locked-for-suspend!)
          ;; Establish the timeout before starting the locker. A failed
          ;; registration cannot leave an attempt waiting without a deadline.
          (unless (run-after %lock-timeout-ms
                            (lambda () (on-lock-timeout! generation)))
            (error "cannot schedule suspend lock timeout"))
          (lock-screen!)
          (set! prepared? #t)
          #t)
        (lambda ()
          ;; Exceptions and non-local exits preserve their original result,
          ;; but must not attach a suspend to an unrelated future lock.
          (unless prepared? (disarm-suspend! generation))))))))
