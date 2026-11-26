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

(use-modules ((minde event-policy) #:prefix events:))

(define (event-writable-payload? payload)
  (and (list? payload)
       (let loop ((args payload))
         (or (null? args)
             (and (ipc-writable-leaf? (car args)) (loop (cdr args)))))))

(define (event->line name args locked?)
  "Returns the readable one-line s-expression for event NAME with payload ARGS,
or #f when the event is suppressed under LOCKED?. Payload values honor the same
type and budget checks as ipc-writable-datum."
  (let ((payload (if locked? (events:event-redact-args name args) args)))
    (and payload
         (call-with-output-string
           (lambda (port)
             (write (cons name (if (event-writable-payload? payload)
                                   payload
                                   (map ipc-writable-datum payload)))
                    port))))))

(define %session-locked?
  (if (defined? 'wm-session-locked?) wm-session-locked? (lambda () #f)))

(define (minde-mirror-event name args)
  "Serializes event NAME with payload list ARGS and mirrors it to every
event-socket subscriber and the bounded journal via wm-publish-event. Called
by run-event-hook! for every firing. A missing gsubr (headless load) or a
lock-suppressed event is a no-op."
  (when (defined? 'wm-publish-event)
    (let ((line (event->line name args (%session-locked?))))
      (when line (wm-publish-event line)))))
