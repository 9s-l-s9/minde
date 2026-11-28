;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Event push serialization, sanitization and lock-privacy filtering
;;; (scheme/event-stream.scm).

(use-modules (ice-9 rdelim) (rnrs bytevectors) (minde control))

;; ipc-writable-datum lives in ipc-reply.scm; event-stream.scm reuses it for
;; the writable-data guarantee. wm-log is a Rust gsubr at runtime; stub it so
;; the envelope loads headlessly.
(define %log '())
(define (wm-log message) (set! %log (cons message %log)) #t)
;; Install runtime fakes before loading: event-stream captures these callbacks
;; once, just as it does after the Rust gsubrs are registered in the compositor.
(define %immediate-locked? #f)
(define %lock-confirmed? #f)
(define %published '())
(define %journal '())
(define (wm-events-since sequence)
  `((sequence . 1) (gap . #f) (events . ,%journal)))
(define (wm-session-locked?) %immediate-locked?)
(define (wm-session-lock-confirmed?) %lock-confirmed?)
(define (wm-session-lock-abandoned?) #f)
(define (wm-events-active?) #f)
(define (wm-publish-event line)
  (set! %published (cons line %published)) #t)
;; An older init defined this at top level. Reloading must use the module's
;; policy even when that local binding still shadows an unprefixed import.
(define (event-redact-args name args) args)
(load-from-path "ipc-reply")
(load-from-path "event-stream")

(define failures 0)
(define (check description value)
  (unless value
    (set! failures (+ failures 1))
    (format #t "FAIL - ~a~%" description)))

;; A serialized line must be exactly one datum that reads back cleanly.
(define (parse-line line)
  (call-with-input-string line
    (lambda (port)
      (let ((datum (read port)))
        (check "line is a single datum" (eof-object? (read port)))
        datum))))

;; --- Unlocked serialization matches the documented payload shapes ----------

(let ((datum (parse-line
              (event->line 'new-window '(42 "firefox" "org.mozilla.firefox") #f))))
  (check "new-window is tagged with the event name" (eq? (car datum) 'new-window))
  (check "new-window carries its full payload"
         (equal? datum '(new-window 42 "firefox" "org.mozilla.firefox"))))

(let ((datum (parse-line (event->line 'focus-window '(7) #f))))
  (check "focus-window round-trips" (equal? datum '(focus-window 7))))

(let ((datum (parse-line (event->line 'session-lock '() #f))))
  (check "payload-free event serializes as a bare name list"
         (equal? datum '(session-lock))))

(let ((datum (parse-line (event->line 'focus-frame '(0 0 800 600) #f))))
  (check "geometry event round-trips" (equal? datum '(focus-frame 0 0 800 600))))

;; --- Writable-data guarantee: a #<...> irritant is bounded, never leaked ----

(let* ((line (event->line 'message (list (current-output-port)) #f))
       (datum (parse-line line)))
  (check "unwritable payload value is bounded to a string"
         (and (eq? (car datum) 'message) (string? (cadr datum)))))

(let ((args '(42 -3 #f #t "λ\n\"" #\雪 () sym)))
  (check "ordinary scalar payload preserves the writer's exact output"
         (string=? (event->line 'message args #f)
                   (call-with-output-string (lambda (port) (write (cons 'message args) port))))))

(for-each
 (lambda (datum)
   (check "common events retain Guile's exact wire encoding"
          (string=? (event->line (car datum) (cdr datum) #f) (object->string datum))))
 '((focus-window 42) (focus-window #f) (focus-window #nil) (destroy-window 6)
   (new-window 42 "title" "example.app") (new-window 42 "雪 \"title\"\n" "example\\app")
   (focus-group " I ") (message "notice") (message "\x7f")))

(let ((args (list (make-string (- %ipc-reply-max-chars 1) #\x)
                  (make-string %ipc-reply-max-chars #\x)
                  '(#(42) 1/3))))
  (check "event budgets are per argument and still sanitize oversized values"
         (equal? (parse-line (event->line 'message args #f))
                 (list 'message (car args) "<result-too-large>" '(#(42) 1/3)))))

;; --- Lock privacy mirrors (minde status)'s redact? policy ---------------

(let ((datum (parse-line
              (event->line 'new-window '(42 "Secret Doc" "org.example") #t))))
  (check "locked new-window keeps its id" (= (cadr datum) 42))
  (check "locked new-window blanks the title" (string=? (caddr datum) ""))
  (check "locked new-window blanks the app-id" (string=? (cadddr datum) "")))

(check "locked message events are suppressed entirely"
       (not (event->line 'message '("balance is 1234") #t)))

(check "locked title-change events redact both content fields"
       (equal? (parse-line
                (event->line 'window-title-changed '(42 "Secret Doc" "org.example") #t))
               '(window-title-changed 42 "" "")))

(check "locked id-only lifecycle events keep flowing"
       (equal? (parse-line (event->line 'destroy-window '(9) #t))
               '(destroy-window 9)))

(check "locked geometry events keep flowing"
       (equal? (parse-line (event->line 'focus-frame '(1 2 3 4) #t))
               '(focus-frame 1 2 3 4)))

;; Both a live line and replay of a pre-lock event must apply the same policy.
;; Unknown extensions are available unlocked but suppressed while locked.
(define (replayed-datums reply)
  (map (lambda (entry)
         (cons (assq-ref entry 'name) (vector->list (assq-ref entry 'arguments))))
       (vector->list (assq-ref reply 'events))))
(for-each
 (lambda (sample)
   (let ((datum (car sample)) (redacted (cadr sample)))
     (set! %journal (list (list 1 (call-with-output-string (lambda (port) (write datum port))))))
     (for-each
      (lambda (locked?)
        (set! %immediate-locked? locked?)
        (let* ((expected (if locked? redacted datum))
               (line (event->line (car datum) (cdr datum) locked?))
               (replay (events-since 0)))
          (check (format #f "live policy for ~s, locked ~s" datum locked?)
                 (equal? (and line (parse-line line)) expected))
          (check (format #f "journal policy for ~s, locked ~s" datum locked?)
                 (equal? (replayed-datums replay) (if expected (list expected) '())))
          (check "filtering retains the journal watermark" (= (assq-ref replay 'sequence) 1))
          (check "explicit redaction uses the same policy as locking"
                 (equal? (replayed-datums (events-since 0 #:redact? #t))
                         (if redacted (list redacted) '())))))
      '(#f #t))))
 '(((new-window 42 "secret title" "secret.app") (new-window 42 "" ""))
   ((window-title-changed 42 "new secret" "secret.app") (window-title-changed 42 "" ""))
   ((window-geometry 42 (1 2 3 4)) (window-geometry 42 (1 2 3 4)))
   ((window-geometry-settled 42 (1 2 3 4)) (window-geometry-settled 42 (1 2 3 4)))
   ((window-geometry-settled 42 #f) (window-geometry-settled 42 #f))
   ((destroy-window 42) (destroy-window 42))
   ((focus-window #f) (focus-window #f))
   ((focus-frame 1 2 3 4) (focus-frame 1 2 3 4))
   ((focus-group " I ") (focus-group " I "))
   ((urgent-window 0) (urgent-window 0))
   ((session-lock) (session-lock))
   ((session-lock-lost) (session-lock-lost))
   ((session-unlock) (session-unlock))
   ((automation-result 7 screenshot done) (automation-result 7 screenshot done))
   ((message "secret message") #f)
   ((private-extension "private data") #f)
   ((new-window 42 "partial title") (new-window 42 "" ""))
   ((window-title-changed) #f)))
(set! %immediate-locked? #f)

;; --- minde-mirror-event drives wm-publish-event with the finished line --

(set! %published '())
(minde-mirror-event 'new-window '(1 "t" "a"))
(check "mirror published exactly one line" (= (length %published) 1))
(check "journal receives events even without live subscribers"
       (and (not (wm-events-active?)) (= (length %published) 1)))
(check "mirrored line parses to the event datum"
       (equal? (parse-line (car %published)) '(new-window 1 "t" "a")))

(define (cached-event line)
  (let ((index ((@@ (minde control) event-cache-index) line)))
    (and index ((@@ (minde control) event-cache-ref) index line))))

(let* ((title (string-copy "Original title"))
       (data (vector (list 1 2) (u8-list->bytevector '(3 4))))
       (expected '(new-window 19 "Original title" "example.app" #((1 2) #vu8(3 4)))))
  (minde-mirror-event 'new-window (list 19 title "example.app" data))
  (let ((line (car %published)))
    (set! %journal (list (list 1 (string-copy line))))
    (string-set! title 0 #\x)
    (set-car! (vector-ref data 0) 99)
    (bytevector-u8-set! (vector-ref data 1) 0 99)
    (check "publication cached the detached datum under its exact wire line"
           (equal? (cached-event line) expected))
    (let* ((replayed (car (replayed-datums (events-since 0))))
           (returned-data (list-ref replayed 4)))
      (check "cache replay is insulated from later hook mutations"
             (equal? replayed expected))
      (string-set! (list-ref replayed 2) 0 #\z)
      (set-car! (vector-ref returned-data 0) 100)
      (bytevector-u8-set! (vector-ref returned-data 1) 0 100)
      (vector-set! returned-data 0 'changed)
      (check "replay returns deeply detached hook values"
             (equal? (replayed-datums (events-since 0)) (list expected))))
    (set! %immediate-locked? #t)
    (check "cache hits still redact pre-lock data"
           (equal? (replayed-datums (events-since 0)) '((new-window 19 "" ""))))
    (set! %immediate-locked? #f)
    (check "lock redaction leaves the cached source intact"
           (equal? (replayed-datums (events-since 0)) (list expected)))))

(let ((large (make-string 4096 #\λ)))
  (minde-mirror-event 'message (list large))
  (let ((line (car %published)))
    (check "oversized hook lines do not enter the cache" (not (cached-event line)))
    (set! %journal (list (list 1 line)))
    (check "oversized journal rows still use the reader"
           (equal? (replayed-datums (events-since 0)) (list (list 'message large))))
    (check "oversized reader results do not enter the cache" (not (cached-event line)))))

(let ((options (print-options)))
  (dynamic-wind
    (lambda () (print-enable 'r7rs-symbols))
    (lambda ()
      (minde-mirror-event 'extension (list (string->symbol "two words")))
      (let ((line (car %published)))
        (check "alternate symbol encoding goes through the journal reader"
               (not (cached-event line)))
        (set! %journal (list (list 1 line)))
        (check "replay preserves the reader's interpretation of alternate text"
               (equal? (replayed-datums (events-since 0)) (list (parse-line line))))))
    (lambda () (print-options options))))

(let ((options (read-options))
      (payload (string (integer->char #x12) #\A)))
  (dynamic-wind
    (lambda () (read-enable 'r6rs-hex-escapes))
    (lambda () (minde-mirror-event 'message (list payload)))
    (lambda () (read-options options)))
  (let* ((line (car %published))
         (wire-datum (parse-line line)))
    (check "fixture uses a different hex escape interpretation"
           (not (equal? wire-datum (list 'message payload))))
    (check "alternate hex escape did not seed an incompatible datum" (not (cached-event line)))
    (set! %journal (list (list 1 line)))
    (check "first replay uses the journal reader for alternate hex escapes"
           (equal? (replayed-datums (events-since 0)) (list wire-datum)))
    (check "later cache hit preserves the journal reader datum"
           (and (equal? (cached-event line) wire-datum)
                (equal? (replayed-datums (events-since 0)) (list wire-datum))))))

(let ((title (string-copy "title before publication callback"))
      (publish wm-publish-event))
  (dynamic-wind
    (lambda ()
      (set! wm-publish-event
            (lambda (line)
              (publish line)
              (string-set! title 0 #\X))))
    (lambda () (minde-mirror-event 'new-window (list 20 title "example.app")))
    (lambda () (set! wm-publish-event publish)))
  (let ((line (car %published)))
    (check "a replacement publisher cannot change the cached payload after encoding"
           (equal? (cached-event line) (parse-line line)))))

;; An accepted lock must redact immediately, before locked presentation makes
;; suspend safe. Switching this mirror to the confirmed predicate would leak.
(set! %immediate-locked? #t)
(set! %lock-confirmed? #f)
(set! %published '())
(minde-mirror-event 'new-window '(42 "Secret Doc" "org.example"))
(check "pending lock presentation still mirrors the redacted lifecycle event"
       (= (length %published) 1))
(check "mirror redacts title and app-id before presentation confirmation"
       (equal? (parse-line (car %published)) '(new-window 42 "" "")))
(minde-mirror-event 'message '("balance is 1234"))
(check "mirror suppresses private messages before presentation confirmation"
       (= (length %published) 1))
(set! %immediate-locked? #f)
(minde-mirror-event 'new-window '(43 "Public Doc" "org.public"))
(check "mirror restores ordinary event payloads after unlock"
       (equal? (parse-line (car %published))
               '(new-window 43 "Public Doc" "org.public")))

(if (zero? failures)
    (format #t "event-stream-test: all checks passed~%")
    (begin
      (format #t "event-stream-test: ~a failure(s)~%" failures)
      (exit 1)))
