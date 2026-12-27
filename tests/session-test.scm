;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; session-test.scm -- Guile-only unit test of logout!/lock-screen!/
;;; suspend! ((minde session)) and the wm-on-session-lock/unlock
;;; Rust-facing events defined in (minde groups).
;;;
;;; Run with:
;;;   guile -L scheme tests/session-test.scm
;;;
;;; Injects the five callbacks required by the module's explicit runtime
;;; boundary. The real Rust side is not built while this runs; lock state and
;;; timer delivery are controlled by the fakes below.

(use-modules (srfi srfi-1))

(define %spawned '())          ; commands passed to wm-spawn, newest first
(define %quit? #f)
(define %log-lines '())
(define %messages '())         ; echoed text, newest first
(define %timers '())           ; (ms . thunk), newest first, from wm-run-after

(define (wm-spawn cmd) (set! %spawned (cons cmd %spawned)) #t)
(define (wm-quit) (set! %quit? #t) #t)
(define (wm-log msg) (set! %log-lines (cons msg %log-lines)) #t)
(define (wm-message text . _) (set! %messages (cons text %messages)) #t)
;; Stands in for init.scm's own (define (wm-run-after ms thunk) ...) wrapper.
(define (wm-run-after ms thunk) (set! %timers (cons (cons ms thunk) %timers)) #t)
;; Privacy/input locking starts immediately; suspend readiness waits for
;; presentation confirmation. Keep both fakes distinct to exercise that gap.
(define %immediate-locked? #f)
(define %lock-confirmed? #f)
(define (wm-session-locked?) %immediate-locked?)
(define (wm-session-lock-confirmed?) %lock-confirmed?)
(define %abandoned? #f)
(define (wm-session-lock-abandoned?) %abandoned?)

;; Now it's safe to load the modules under test.
(use-modules (minde compositor frames))
(use-modules (minde hooks))
(use-modules (minde groups))
(use-modules (minde ui prompt))
(use-modules (minde session))

;; Security-sensitive operations must not silently no-op before the runtime
;; boundary is registered.
(define %unconfigured-runtime-rejected?
  (catch #t
    (lambda () (lock-screen!) #f)
    (lambda _ #t)))

((@@ (minde session) configure-session-runtime!)
 #:spawn wm-spawn
 #:quit wm-quit
 #:run-after wm-run-after
 #:session-locked? wm-session-lock-confirmed?
 #:lock-abandoned? wm-session-lock-abandoned?)

;; ---------------------------------------------------------------------
;; Tiny assertion helpers
;; ---------------------------------------------------------------------

(define %failures 0)

(define (check name got expected)
  (if (equal? got expected)
      (format #t "ok - ~a~%" name)
      (begin
        (set! %failures (+ %failures 1))
        (format #t "FAIL - ~a: expected ~s, got ~s~%" name expected got))))

(define (spawned? cmd) (and (member cmd %spawned) #t))
(define (echoed-containing? substring)
  (and (any (lambda (m) (string-contains m substring)) %messages) #t))

(check "unconfigured session runtime is rejected"
       %unconfigured-runtime-rejected? #t)

;; ---------------------------------------------------------------------
;; logout!: prompts, only "y"/"yes" actually quits, and it's the exact
;; same procedure the Print Q and portable "s q" bindings call, so
;; testing it here covers both.
;; ---------------------------------------------------------------------

(logout!)
(check "logout! opens a confirmation prompt" (input-active?) #t)
(input-handle-key! 0 "n" "n")
(input-handle-key! 0 "Return" "")
(check "answering n does not quit" %quit? #f)

(logout!)
(input-handle-key! 0 "y" "y")
(input-handle-key! 0 "Return" "")
(check "answering y quits" %quit? #t)
(set! %quit? #f)

;; ---------------------------------------------------------------------
;; The defaults must pass separate arguments to the runtime. Neither
;; the PATH hint nor a successful launch confirms the lock.
;; ---------------------------------------------------------------------

(check "default lock argv" %lock-command '("swaylock" "-f"))
(check "default suspend argv" %suspend-command '("loginctl" "suspend"))
(set! %lock-command '("true" "--image" "it's green.png" "" "$literal"))
(set! %messages '())
(suspend!)
(check "suspend starts only the locker, preserving each argument"
       %spawned (list %lock-command))
(check "only the executable is checked on PATH"
       (echoed-containing? "not found on PATH") #f)
(wm-on-session-lock)
(check "confirmation starts the default suspend argv"
       %spawned (list %suspend-command %lock-command))
(wm-on-session-unlock)

(set! %lock-command "true") ; near-universally on PATH
(set! %spawned '())
(set! %messages '())
(lock-screen!)
(check "lock-screen! spawns %lock-command" (spawned? "true") #t)
(check "lock-screen! does not warn about a present program"
       (echoed-containing? "not found on PATH") #f)

(set! %lock-command "true --literal")
(lock-screen!)
(check "a string names just one executable, including spaces"
       (and (spawned? "true --literal")
            (echoed-containing? "true --literal not found on PATH")) #t)

(set! %lock-command "definitely-not-a-real-minde-binary-xyz")
(set! %spawned '())
(set! %messages '())
(lock-screen!)
(check "lock-screen! still submits a missing program to the runtime"
       (spawned? "definitely-not-a-real-minde-binary-xyz") #t)
(check "lock-screen! warns about a missing program"
       (echoed-containing? "not found on PATH") #t)

(set! %lock-command "true") ; restore for the suspend! tests below

;; ---------------------------------------------------------------------
;; suspend!: default %lock-on-suspend? #t locks first and waits for
;; wm-on-session-lock before spawning %suspend-command.
;; ---------------------------------------------------------------------

(set! %suspend-command "false")

(set! %spawned '())
(set! %timers '())
(suspend!)
(check "suspend! locks first" (spawned? "true") #t)
(check "suspend! does not suspend before the lock confirms"
       (spawned? "false") #f)
(check "suspend! armed a timeout fallback" (= (length %timers) 1) #t)

(wm-on-session-lock)
(check "suspend! suspends once the lock is confirmed" (spawned? "false") #t)

(set! %spawned '())
(wm-on-session-lock) ; a later relock must not re-trigger a stale suspend
(check "a later session-lock event does not re-trigger suspend"
       (spawned? "false") #f)

;; ---------------------------------------------------------------------
;; suspend!: fails closed when the lock never confirms in time.
;; ---------------------------------------------------------------------

(set! %spawned '())
(set! %timers '())
(set! %messages '())
(suspend!)
(check "suspend! locked again" (spawned? "true") #t)
(for-each (lambda (timer) ((cdr timer))) %timers) ; fire the armed timeout
(check "suspend! does not suspend when the lock never confirms"
       (spawned? "false") #f)
(check "suspend! echoes a cancellation message on timeout"
       (echoed-containing? "cancelled") #t)

(set! %spawned '())
(wm-on-session-lock) ; a confirmation arriving after the timeout is too late
(check "a late lock confirmation after timeout does not suspend"
       (spawned? "false") #f)

;; ---------------------------------------------------------------------
;; suspend!: %lock-on-suspend? #f suspends immediately, no lock.
;; ---------------------------------------------------------------------

(set! %lock-on-suspend? #f)
(set! %spawned '())
(suspend!)
(check "suspend! skips locking when %lock-on-suspend? is #f"
       (spawned? "false") #t)
(check "suspend! does not lock when %lock-on-suspend? is #f"
       (spawned? "true") #f)
(set! %lock-on-suspend? #t)

;; ---------------------------------------------------------------------
;; suspend!: a second call while one is already pending is a no-op echo,
;; not a second race with a duplicated hook.
;; ---------------------------------------------------------------------

(set! %spawned '())
(set! %timers '())
(set! %messages '())
(suspend!)
(suspend!)
(check "a second suspend! while pending does not lock twice"
       (length (filter (lambda (c) (string=? c "true")) %spawned)) 1)
(check "a second suspend! while pending echoes a hint"
       (echoed-containing? "already pending") #t)
(wm-on-session-lock)
(check "the pending suspend still completes exactly once"
       (length (filter (lambda (c) (string=? c "false")) %spawned)) 1)

;; A completed attempt's timer can arrive during a later attempt (e.g. a
;; quick resume and re-suspend). It must only cancel the attempt that armed it.
(set! %timers '())
(suspend!)
(define first-suspend-timeout (cdar %timers))
(wm-on-session-lock)
(wm-on-session-unlock)
(set! %spawned '())
(set! %messages '())
(suspend!)
(first-suspend-timeout)
(check "an earlier successful suspend's timeout does not cancel a new attempt"
       (echoed-containing? "cancelled") #f)
(wm-on-session-lock)
(check "the new suspend still completes after a stale timeout"
       (length (filter (lambda (c) (string=? c "false")) %spawned)) 1)
((cdar %timers))
(check "a timeout after confirmation does not suspend again"
       (length (filter (lambda (c) (string=? c "false")) %spawned)) 1)

(set! %timers '())
(set! %spawned '())
(set! %messages '())
(suspend!)
(first-suspend-timeout)
(check "an ignored stale timeout leaves the current attempt armed"
       (echoed-containing? "cancelled") #f)
((cdar %timers))
(check "the current attempt's timeout still cancels after a stale timeout"
       (echoed-containing? "cancelled") #t)
(check "the current timeout never runs the suspend command"
       (spawned? "false") #f)
(wm-on-session-lock)
(check "confirmation after the current timeout does not suspend"
       (spawned? "false") #f)

;; ---------------------------------------------------------------------
;; An accepted lock protects input/privacy before its first locked frame is
;; presented. That immediate guard must not take suspend!'s confirmed shortcut.
;; ---------------------------------------------------------------------

(set! %immediate-locked? #t)
(set! %lock-confirmed? #f)
(set! %spawned '())
(set! %timers '())
(suspend!)
(check "an immediately locked but unconfirmed session waits before suspend"
       (spawned? "false") #f)
(check "an unconfirmed session arms its confirmation timeout"
       (length %timers) 1)
(set! %lock-confirmed? #t)
(wm-on-session-lock)
(check "presentation confirmation completes the waiting suspend once"
       (length (filter (lambda (c) (string=? c "false")) %spawned)) 1)
(wm-on-session-lock)
(check "repeated confirmation does not complete the same suspend twice"
       (length (filter (lambda (c) (string=? c "false")) %spawned)) 1)
(set! %immediate-locked? #f)
(set! %lock-confirmed? #f)

;; ---------------------------------------------------------------------
;; Once locked presentation is confirmed, another suspend! needs neither
;; another locker nor a confirmation hook. Its injected callback reports
;; confirmed safety, rather than the earlier input/privacy guard.
;; ---------------------------------------------------------------------

(set! %immediate-locked? #t)
(set! %lock-confirmed? #t)
(set! %spawned '())
(set! %timers '())
(suspend!)
(check "suspend! while already locked suspends immediately"
       (spawned? "false") #t)
(check "suspend! while already locked does not respawn the locker"
       (spawned? "true") #f)
(check "suspend! while already locked arms no timeout" %timers '())
(set! %immediate-locked? #f)
(set! %lock-confirmed? #f)

;; A failed setup must not leave a suspend attached to the next manual lock.
;; Its already-recorded timeout must also be harmless during a later retry.
(define (unrelated-lock-hook) #t)
(add-event-hook! 'session-lock unrelated-lock-hook)
(define (check-failed-suspend name command spawn schedule expected-key)
  (set! %lock-command command)
  (set! %spawned '())
  (set! %timers '())
  (set! %messages '())
  ((@@ (minde session) configure-session-runtime!)
   #:spawn spawn #:quit wm-quit #:run-after schedule
   #:session-locked? wm-session-lock-confirmed?
   #:lock-abandoned? wm-session-lock-abandoned?)
  (let ((failure (catch #t (lambda () (suspend!) #f) (lambda args args))))
    (check (string-append name ": reports the setup error")
           (and failure (car failure)) expected-key)
    (when (memq expected-key '(locker-start-failed timer-start-failed))
      (check (string-append name ": preserves the original error payload")
             failure (list expected-key 'detail))))
  (check (string-append name ": immediately disarmed")
         (@@ (minde session) %suspend-armed?) #f)
  (check (string-append name ": preserves only the unrelated hook")
         (event-hook-procedures 'session-lock) (list unrelated-lock-hook))
  (let ((failed-timers %timers))
    (set! %lock-command "true")
    ((@@ (minde session) configure-session-runtime!)
     #:spawn wm-spawn #:quit wm-quit #:run-after wm-run-after
     #:session-locked? wm-session-lock-confirmed?
     #:lock-abandoned? wm-session-lock-abandoned?)
    (wm-on-session-lock)
    (check (string-append name ": a later manual lock does not suspend")
           (spawned? "false") #f)
    (set! %spawned '())
    (suspend!)
    (check (string-append name ": can start a fresh attempt") (spawned? "true") #t)
    (for-each (lambda (timer) ((cdr timer))) failed-timers)
    (check (string-append name ": stale timers cannot cancel the retry")
           (@@ (minde session) %suspend-armed?) #t)
    (wm-on-session-lock)
    (for-each (lambda (timer) ((cdr timer))) %timers)
    (wm-on-session-lock)
    (check (string-append name ": retry suspends exactly once")
           (length (filter (lambda (c) (equal? c "false")) %spawned)) 1)))

(check-failed-suspend "false locker command" #f wm-spawn wm-run-after 'wrong-type-arg)
(for-each
 (lambda (command)
   (check-failed-suspend (format #f "malformed locker ~s" command)
                         command wm-spawn wm-run-after 'wrong-type-arg))
 '("" () ("" "arg") ("true" #f) ("true" . "arg") ("true" "bad\x00arg")))
(check-failed-suspend "rejected spawn" '("true") (const #f) wm-run-after 'misc-error)
(check-failed-suspend "throwing spawn" "true"
                      (lambda (command)
                        (wm-spawn command)
                        (throw 'locker-start-failed 'detail))
                      wm-run-after 'locker-start-failed)
(check-failed-suspend "throwing timer registration" "true" wm-spawn
                      (lambda (ms thunk)
                        (wm-run-after ms thunk)
                        (throw 'timer-start-failed 'detail))
                      'timer-start-failed)
(check-failed-suspend "rejected timer registration" "true" wm-spawn
                      (lambda _ #f) 'misc-error)

(set! %spawned '())
(check "continuation escape preserves its result"
       (call/cc
        (lambda (escape)
          ((@@ (minde session) configure-session-runtime!)
           #:spawn (lambda (_) (escape 'escaped))
           #:quit wm-quit #:run-after wm-run-after
           #:session-locked? wm-session-lock-confirmed?
           #:lock-abandoned? wm-session-lock-abandoned?)
          (suspend!)
          'returned))
       'escaped)
(check "continuation escape disarms the pending suspend"
       (@@ (minde session) %suspend-armed?) #f)
(check "continuation escape preserves unrelated hooks"
       (event-hook-procedures 'session-lock) (list unrelated-lock-hook))
((@@ (minde session) configure-session-runtime!)
 #:spawn wm-spawn #:quit wm-quit #:run-after wm-run-after
 #:session-locked? wm-session-lock-confirmed?
 #:lock-abandoned? wm-session-lock-abandoned?)
(wm-on-session-lock)
(check "a manual lock after continuation escape does not suspend"
       (spawned? "false") #f)
(remove-event-hook! 'session-lock unrelated-lock-hook)

;; ---------------------------------------------------------------------
;; wm-on-session-lock / wm-on-session-unlock ((minde groups)) run
;; user-extensible 'session-lock / 'session-unlock hooks.
;; ---------------------------------------------------------------------

(define %lock-hook-fired 0)
(define %unlock-hook-fired 0)
(add-event-hook! 'session-lock
  (lambda () (set! %lock-hook-fired (+ %lock-hook-fired 1))))
(add-event-hook! 'session-unlock
  (lambda () (set! %unlock-hook-fired (+ %unlock-hook-fired 1))))
(wm-on-session-lock)
(wm-on-session-unlock)
(check "wm-on-session-lock runs the session-lock hook"
       (>= %lock-hook-fired 1) #t)
(check "wm-on-session-unlock runs the session-unlock hook"
       (>= %unlock-hook-fired 1) #t)

;; Drive timers individually, rather than merely inspecting registrations.
(define (fire-recovery-timer!)
  (let ((timer (last %timers)))
    (set! %timers (drop-right %timers 1))
    ((cdr timer))))
(set! %spawned '())
(set! %timers '())
(set! %abandoned? #t)
(set! %lock-command '("replacement-locker" "--theme" "my theme"))
(wm-on-session-lock-lost)
(wm-on-session-lock-lost)
(check "owner loss schedules one delayed retry" (map car %timers) '(1000))
(check "loss does not spawn synchronously" %spawned '())
(fire-recovery-timer!)
(check "retry spawns the configured locker" %spawned (list %lock-command))
(check "missing replacement doubles the backoff" (map car %timers) '(2000))
(for-each (lambda (_) (fire-recovery-timer!)) (iota 5))
(check "backoff is capped at 30 seconds" (map car %timers) '(30000))

;; Ownership is enough: a replacement need not have confirmed presentation.
(set! %abandoned? #f)
(set! %lock-confirmed? #f)
(set! %spawned '())
(fire-recovery-timer!)
(check "replacement ownership stops retries before confirmation" %spawned '())
(check "replacement leaves no recovery timer" %timers '())
(set! %abandoned? #t)
(wm-on-session-lock-lost)
(check "a crashing replacement retains the backoff" (map car %timers) '(30000))

;; A stale timer after unlock cannot act on a later lock's abandoned state.
(define stale-recovery (cdr (car %timers)))
(wm-on-session-unlock)
(set! %timers '())
(wm-on-session-lock-lost)
(stale-recovery)
(check "unlock invalidates the old generation" %spawned '())
(check "unlock resets the next recovery delay" (map car %timers) '(1000))

;; Disabling the default policy also cancels already queued recovery work.
(set! %lock-restart? #f)
(fire-recovery-timer!)
(wm-on-session-lock-lost)
(check "disabled recovery does not spawn" %spawned '())
(check "disabled recovery does not schedule" %timers '())
(set! %lock-restart? #t)

((@@ (minde session) configure-session-runtime!)
 #:spawn (lambda (_) (throw 'locker-exec-failed)) #:quit wm-quit
 #:run-after wm-run-after #:session-locked? wm-session-lock-confirmed?
 #:lock-abandoned? wm-session-lock-abandoned?)
(wm-on-session-lock-lost)
(fire-recovery-timer!)
(check "spawn failure retains a delayed retry" (map car %timers) '(2000))
(wm-on-session-unlock)

(set! %timers '())
(set! %spawned '())
((@@ (minde session) configure-session-runtime!)
 #:spawn (let ((reject? #t))
           (lambda (argv)
             (if reject? (begin (set! reject? #f) #f) (wm-spawn argv))))
 #:quit wm-quit #:run-after wm-run-after
 #:session-locked? wm-session-lock-confirmed?
 #:lock-abandoned? wm-session-lock-abandoned?)
(wm-on-session-lock-lost)
(fire-recovery-timer!)
(check "rejected replacement keeps its next retry" (map car %timers) '(2000))
(check "rejected replacement did not start" %spawned '())
(fire-recovery-timer!)
(check "retry after native rejection starts the configured locker"
       %spawned (list %lock-command))
(wm-on-session-unlock)

(set! %spawned '())
(set! %timers '())
((@@ (minde session) configure-session-runtime!)
 #:spawn wm-spawn #:quit wm-quit
 #:run-after (lambda (ms thunk)
               (wm-run-after ms thunk)
               (throw 'recovery-timer-failed))
 #:session-locked? wm-session-lock-confirmed?
 #:lock-abandoned? wm-session-lock-abandoned?)
(wm-on-session-lock-lost)
(check "failed timer registration leaves recovery idle"
       (@@ (minde session) %lock-recovery-pending?) #f)
(fire-recovery-timer!)
(check "callback from failed registration cannot spawn" %spawned '())
((@@ (minde session) configure-session-runtime!)
 #:spawn wm-spawn #:quit wm-quit #:run-after wm-run-after
 #:session-locked? wm-session-lock-confirmed?
 #:lock-abandoned? wm-session-lock-abandoned?)
(wm-on-session-lock-lost)
(fire-recovery-timer!)
(check "recovery can retry after registration failure"
       %spawned (list %lock-command))
(wm-on-session-unlock)

(if (zero? %failures)
    (format #t "all session tests passed~%")
    (exit 1))
