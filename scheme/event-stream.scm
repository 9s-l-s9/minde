;;; event-stream.scm -- serialize fired event hooks onto the push socket.
;;;
;;; Loaded by init.scm (and by tests/event-stream-test.scm headlessly). Kept in
;;; a plain file rather than a public module so it can be exercised in isolation
;;; without the compositor, and without touching the frozen public (minde ...)
;;; module API.
;;;
;;; `run-event-hook!' (in (minde hooks)) resolves and calls the top-level
;;; `minde-mirror-event' defined here on every firing, so ALL events reach
;;; subscribers with no user-installed hook. The event is serialized to one
;;; readable s-expression line -- the event name followed by its hook payload,
;;; matching the shapes in %api-hook-metadata, e.g.
;;;   (new-window 42 "firefox" "org.mozilla.firefox")
;;; -- and handed to the wm-publish-event gsubr, which fans it out. Rust appends
;;; the terminating newline.
;;;
;;; Writable-data guarantee: payload values outside the ordinary scalar path
;;; pass through `ipc-writable-datum' (from ipc-reply.scm), so a live #<...>
;;; irritant that slipped into a payload is bounded to a readable string.
;;;
;;; Every publication is also retained in Rust's bounded event journal, even
;;; with no socket subscriber. A snapshot's journal cursor plus events-since
;;; closes the snapshot/subscription race; the legacy socket is a wakeup hint.
;;;
;;; Lock privacy: while the session is locked, title- and content-bearing
;;; events are filtered, mirroring (minde status)'s redact? policy (window
;;; id retained; human-readable title and app-id omitted). new-window keeps its
;;; id but blanks title and app-id; message (arbitrary on-screen text) is
;;; suppressed entirely, as are unknown extension events. Known state events,
;;; including urgency and geometry, keep flowing while locked. Journal replay
;;; applies the same policy to events recorded before the lock.

(use-modules (ice-9 match)
             (srfi srfi-13)
             (srfi srfi-14)
             ((minde event-policy) #:prefix events:))

(define (event-writable-payload? payload)
  (and (list? payload)
       (let loop ((args payload))
         (or (null? args)
             (and (ipc-writable-leaf? (car args)) (loop (cdr args)))))))

(define-inlinable (event-datum name payload)
  (cons name (if (event-writable-payload? payload)
                 payload
                 (map ipc-writable-datum payload))))

(define %plain-event-text
  (char-set-difference (ucs-range->char-set 32 127) (char-set #\" #\\)))

(define (event-id? value)
  (and (exact-integer? value) (<= 0 value #x7fffffffffffffff)))

(define (plain-event-text? value)
  (and (string? value) (string-every %plain-event-text value)))

(define (write-event-line datum)
  ;; These common shapes use fixed names, decimal IDs and strings that need
  ;; no escaping. The Guile writer handles every other payload.
  (or (match datum
        (((and name (or 'focus-window 'destroy-window 'urgent-window))
          (? event-id? id))
         (string-append "(" (symbol->string name) " " (number->string id) ")"))
        (((and name (or 'focus-window 'urgent-window)) #f)
         (string-append "(" (symbol->string name) " #f)"))
        (((and name (or 'new-window 'window-title-changed))
          (? event-id? id) (? plain-event-text? title) (? plain-event-text? app-id))
         (string-append "(" (symbol->string name) " " (number->string id)
                        " \"" title "\" \"" app-id "\")"))
        (((and name (or 'focus-group 'message)) (? plain-event-text? value))
         (string-append "(" (symbol->string name) " \"" value "\")"))
        (_ #f))
      (object->string datum)))

(define (event->line name args locked?)
  "Returns the readable one-line s-expression for event NAME with payload ARGS,
or #f when the event is suppressed under LOCKED?. Payload values honor the same
type and budget checks as ipc-writable-datum."
  (let ((payload (if locked? (events:event-redact-args name args) args)))
    (and payload (write-event-line (event-datum name payload)))))

(define %session-locked?
  (if (defined? 'wm-session-locked?) wm-session-locked? (lambda () #f)))

(define %event-publisher-module (current-module))
;; A cached variable skips name lookup on every hook and still sees updates
;; to the publisher, including a runtime stub installed after a headless load.
(define %event-publisher (module-variable %event-publisher-module 'wm-publish-event))
(define remember-hook-event! (@@ (minde control) remember-hook-event!))

(define (minde-mirror-event name args)
  "Serializes event NAME with payload list ARGS and mirrors it to every
event-socket subscriber and the bounded journal via wm-publish-event. Called
by run-event-hook! for every firing. A missing gsubr (headless load) or a
lock-suppressed event is a no-op."
  (unless %event-publisher
    (set! %event-publisher (module-variable %event-publisher-module 'wm-publish-event)))
  (when (and %event-publisher (variable-bound? %event-publisher))
    (let ((payload (if (%session-locked?) (events:event-redact-args name args) args)))
      (when payload
        (let* ((datum (event-datum name payload))
               (line (write-event-line datum)))
          ;; The replay cache verifies the wire datum before retaining it.
          (remember-hook-event! line datum)
          ((variable-ref %event-publisher) line))))))
