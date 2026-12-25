;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Exercise the public control loop against real Scheme policy and Rust fakes.

(use-modules (srfi srfi-1) (rnrs bytevectors)
             ((rnrs base) #:select (vector-map)))
(define %placements (make-hash-table))
(define %focused #f)
(define %closed '())
(define %captures '())
(define %automation (make-hash-table))
(define %next-token 0)
(define %locked? #f)
(define %ready? #t)
(define %cursor 0)
(define %journal '())
(define %gap? #f)
(define %geometry-revision 0)
(define (wm-geometry-revision) %geometry-revision)
(define (wm-place-window id x y w h)
  (hash-set! %placements id (list x y w h)) #t)
(define wm-place-float wm-place-window)
(define (wm-focus-window id) (set! %focused id) #t)
(define (wm-clear-focus) (set! %focused #f) #t)
(define (wm-close-window id) (set! %closed (cons id %closed)) #t)
(define (wm-set-floating id enabled) #t)
(define (wm-set-fullscreen id enabled) #t)
(define (wm-raise-window id) #t)
(define (wm-focus-rect . args) #t)
(define (wm-message . args) #t)
(define (wm-log text) #t)
(define (wm-output-geometry) '(0 0 1280 720))
(define %outputs '((0 0 0 1280 720 "headless")))
(define %output-reads 0)
(define (wm-outputs)
  (set! %output-reads (+ %output-reads 1))
  %outputs)
(define %metadata (make-hash-table))
(define %metadata-reads 0)
(define (wm-window-title id)
  (set! %metadata-reads (+ %metadata-reads 1))
  (hashv-ref %metadata id))
(define %geometry-reads 0)
(define (wm-window-geometry id)
  (set! %geometry-reads (+ %geometry-reads 1))
  (let ((r (hash-ref %placements id)))
    (and r (>= (car r) 0) (>= (cadr r) 0) r)))
(define (wm-session-locked?) %locked?)
(define (wm-control-ready?) %ready?)
(define (wm-event-cursor) %cursor)
(define (wm-events-since sequence)
  `((sequence . ,%cursor) (gap . ,%gap?)
    (events . ,(if %gap? '() (filter (lambda (e) (> (car e) sequence)) %journal)))))
(define %checked-shot-mode 'ok)
(define (wm-screenshot-checked path window grid rect zoom)
  (case %checked-shot-mode
    ((exists) 'destination-exists)
    ((reject) #f)
    (else
     (set! %next-token (+ %next-token 1))
     (set! %captures (cons (list path window grid rect zoom) %captures))
     (hash-set! %automation %next-token '(screenshot pending))
     %next-token)))
(define %screenshot-directory "/tmp/minde-control-screenshots")
(define (wm-screenshot-directory) %screenshot-directory)
(define (wm-automation-status token) (hash-ref %automation token))

(use-modules (minde commands) (minde control) (minde control-json)
             (minde compositor frames)
             (minde groups) (minde hooks) (minde layouts))
(load-from-path "ipc-reply.scm")

(define (minde-mirror-event name args)
  (set! %cursor (+ %cursor 1))
  (set! %journal
        (append %journal
                (list (list %cursor
                            (call-with-output-string
                             (lambda (p) (write (cons name args) p))))))))
(set-sync-hook! note-desktop-change!)
(register-control-commands!)
(update-output-geometry! 0 0 1280 720)

(define failures 0)
(define checks 0)
(define (check description actual expected)
  (set! checks (+ checks 1))
  (unless (equal? actual expected)
    (set! failures (+ failures 1))
    (format #t "FAIL - ~a: expected ~s, got ~s~%" description expected actual)))
(define (check-true description value) (check description (and value #t) #t))
(define (status result) (assq-ref result 'status))
(define (code result) (assq-ref (assq-ref result 'error) 'code))
(define (details result) (assq-ref (assq-ref result 'error) 'details))

;; control-json keeps the raw Scheme tag but drops *all* named fields when
;; a detail key occurs twice. Check the actual wire projection as well.
(define* (check-projection reply #:optional (fields (details reply)))
  (let ((keys (map car fields))
        (json (control-json reply 'action)))
    (check "receipt field names are unique" keys (delete-duplicates keys))
    (check-true "every field has a JSON projection"
                (and (pair? keys)
                     (every (lambda (key)
                              (string-contains json (format #f "\"~a\":" key)))
                            keys)))))
(define (window id)
  (find (lambda (w) (= id (assq-ref w 'id)))
        (vector->list (assq-ref (desktop-snapshot) 'windows))))
(define (frame-count group)
  (vector-length
   (assq-ref (find (lambda (g) (string=? group (assq-ref g 'name)))
                  (vector->list (assq-ref (desktop-snapshot) 'groups))) 'frames)))
(define* (act name arguments #:optional (request (new-action-request)))
  (perform-action! name arguments
                   #:session (assq-ref request 'session)
                   #:if-revision (assq-ref request 'revision)
                   #:request-id (assq-ref request 'request-id)))

(define (check-invalid-id reply)
  (let ((error (or (assq-ref reply 'error) '())))
    (check "noncanonical receipt is rejected" (status reply) 'error)
    (check "invalid receipt code" (assq-ref error 'code) 'invalid-request-id)
    (check "invalid receipt fails during validation" (assq-ref error 'stage) 'validation)
    (check "invalid receipt cannot have effects" (assq-ref error 'effects-may-have-occurred) #f)))

;; Cross a decimal-width boundary while retaining the first receipt. Its
;; zero-padded alias now fits within the maximum issued ID length.
(let* ((request (new-action-request)) (id (assq-ref request 'request-id))
       (prefix (string-append (assq-ref request 'session) ":"))
       (suffix (substring id (string-length prefix))))
  (do ((i 0 (+ i 1))) ((= i 9)) (new-action-request))
  (for-each
   (lambda (text)
     (let ((alias (string-append prefix text)))
       (check-invalid-id (action-status alias))
       (check-invalid-id (act 'windows '() (acons 'request-id alias request)))))
   (list (string-append "0" suffix) (string-append "+" suffix)
         (string-append " " suffix) "1." "١" "0" "11" ""))
  (check "invalid aliases leave the canonical receipt ready" (status (action-status id)) 'ready)
  (check "short canonical ID remains usable after counter growth" (status (act 'windows '() request)) 'applied)
  (check "successful receipt retains its issued spelling" (assq-ref (action-status id) 'request-id) id))

;; Rust allocates window identifiers from zero; zero is a valid target, not
;; the absence marker (Scheme uses #f for that).
(handle-window-map! 0 "First mapped window" "zero-id")
(check "zero window ID remains visible in desktop facts" (assq-ref (window 0) 'id) 0)
(check "first Rust window is accepted by typed focus"
       (status (act 'focus-window! '((window . 0)))) 'unchanged)
(check "zero ID actually retains keyboard focus" %focused 0)
(check "zero window ID is accepted by targeted screenshot"
       (status (act 'screenshot '((path . "/tmp/minde-control-screenshots/zero-window.png") (window . 0)))) 'pending)
(check "zero window ID is accepted by close"
       (status (act 'close-window! '((window . 0)))) 'pending)
(check "native close receives zero without substitution" %closed '(0))
(handle-window-unmap! 0)
(set! %closed '())
(set! %captures '())

;; The native epoch detects a client geometry change followed by its inverse,
;; even when the eventual desktop body is identical and no Scheme hook ran.
(let ((request (new-action-request)))
  (set! %geometry-revision (+ %geometry-revision 2))
  (check "committed geometry reversal invalidates an observed revision"
         (code (act 'windows '() request)) 'stale-state))

;; Duplicate titles in separate groups must not merge identities.
(handle-window-map! 1 "Same title" "app-one")
(handle-window-map! 2 "Same title" "app-two")
(switch-to-group! " II ")
(handle-window-map! 3 "Same title" "app-three")
(check "snapshot inventories hidden and visible groups"
       (map (lambda (w) (assq-ref w 'id))
            (vector->list (assq-ref (desktop-snapshot) 'windows))) '(1 2 3))
(check "hidden window retains ownership" (assq-ref (window 1) 'group) " I ")
(check "hidden geometry is unavailable" (assq-ref (window 1) 'geometry) 'null)
(check "hidden window visibility is false" (assq-ref (window 1) 'visible) #f)
(let ((before (desktop-snapshot)))
  (check "observation does not invent a new revision"
         (assq-ref (desktop-snapshot) 'revision) (assq-ref before 'revision)))
(check "focus across group boundary applies"
       (status (act 'focus-window! '((window . 1)))) 'applied)
(check "desktop snapshot observes focus after the cache was populated"
       (assq-ref (desktop-snapshot) 'focused-window) 1)
(check "cross-group action actually changes policy focus" (focused-window-id) 1)
(check "cross-group action actually changes Rust focus" %focused 1)
(check "cross-group focus activates owner's group" (current-group-name) " I ")
(check "repeating explicit focus is unchanged"
       (status (act 'focus-window! '((window . 1)))) 'unchanged)

;; Validation rejects calls before any mutation.
(for-each
 (lambda (arguments)
   (check "invalid named arguments are rejected"
          (code (act 'close-window! arguments)) 'invalid-argument))
 '(((window . "1")) ((window . -1)) ((window . 1) (unknown . #t))
   ((window . 1) (window . 2)) ()))
(check "invalid calls never send close requests" %closed '())
(for-each
 (lambda (sample)
   (let* ((request (new-action-request))
          (reply (act (car sample) (cadr sample) request))
          (expected (cadddr sample)))
     (check "target and argument failures retain their code" (code reply) (caddr sample))
     (check "error details are a flat association list" (details reply) expected)
     (check-projection reply)
     (check "stored receipt preserves flat details"
            (details (action-status (assq-ref request 'request-id))) expected)
     (check "rejected invocation replays the same details"
            (details (act (car sample) (cadr sample) request)) expected)))
 '((focus-window! ((window . 999)) unknown-window
     ((window . 999) (reason . "No current window has this ID.")
      (hint . "Run mindectl query windows --json for current window IDs.")))
   (switch-group! ((group . "missing group")) unknown-group
     ((group . "missing group") (reason . "No current group has this name.")
      (hint . "Run mindectl query desktop --json and check groups[].name.")))
   (close-window! ((window . "wrong type")) invalid-argument
     ((command . close-window!) (reason . type-or-constraint) (parameter . window)
      (usage . "((window . integer>=0))")))))
(set! %ready? #f)
(let ((reply (act 'close-window! '((window . 1)))))
  (check "unsafe execution context is rejected" (code reply) 'unsupported-context)
  (check "errors without details retain the empty list" (details reply) '()))
(set! %ready? #t)
(check "context rejection sends no close" %closed '())
(let ((request (new-action-request)))
  (focus-window-by-id! 2)
  (focus-window-by-id! 1)
  (check "a mutation and its inverse still invalidate the old revision"
         (code (act 'close-window! '((window . 1)) request)) 'stale-state))
(check "stale revision sends no close" %closed '())
(let* ((request (new-action-request)) (id (assq-ref request 'request-id)))
  (focus-window-by-id! 2)
  (focus-window-by-id! 1)
  (let* ((actual (assq-ref (desktop-snapshot) 'revision))
         (reply (act 'close-window! '((window . 1)) request)))
    (check "stale call is rejected" (code reply) 'stale-state)
    (check "stale-state details expose both revisions" (details reply)
           `((expected . ,(assq-ref request 'revision)) (actual . ,actual))))
  (check "stale rejection is a terminal observable receipt"
         (code (action-status id)) 'stale-state)
  (check "retry of same stale invocation returns its original rejection"
         (code (act 'close-window! '((window . 1)) request)) 'stale-state)
  (check "stale rejected ID cannot be rebound to another invocation"
         (code (act 'close-window! '((window . 2)) request)) 'request-id-conflict)
  (check "conflicting retry preserves the original stale rejection"
         (code (action-status id)) 'stale-state))
(for-each
 (lambda (arguments expected)
   (let* ((request (new-action-request)) (id (assq-ref request 'request-id)))
     (check "validation failure is returned" (code (act 'close-window! arguments request)) expected)
     (check "validation rejection is observable by receipt ID" (code (action-status id)) expected)
     (check "identical rejected invocation replays rejection"
            (code (act 'close-window! arguments request)) expected)
     (check "different arguments cannot reuse rejected receipt"
            (code (act 'close-window! '((window . 1)) request)) 'request-id-conflict)
     (check "conflict does not overwrite rejection" (code (action-status id)) expected)))
 '(((window . "not-an-id")) ((window . 999))) '(invalid-argument unknown-window))
(check "validation receipt tests sent no close" %closed '())
(let ((request (new-action-request)))
  ;; This window is in a hidden group, so title changes do not need frame sync.
  (handle-window-title-change! 3 "Temporary title" "app-three")
  (handle-window-title-change! 3 "Same title" "app-three")
  (check "hidden title change and reversal invalidate preconditions"
         (code (act 'close-window! '((window . 1)) request)) 'stale-state))
(check "wrong compositor epoch rejects before mutation"
       (code (perform-action! 'close-window! '((window . 1)) #:session "other-session"))
       'session-mismatch)

;; Moves and setters verify real policy changes, including no-op setters.
(check "move across groups applies"
       (status (act 'move-window-to-group! '((window . 2) (group . " II ")))) 'applied)
(check "moved window belongs to destination" (group-has-window? " II " 2) #t)
(check "move does not follow" (current-group-name) " I ")
(check "float setter applies across groups"
       (status (act 'set-window-floating! '((window . 2) (enabled . #t)))) 'applied)
(check "float setter changed managed state" (window-floating? 2) #t)
(check "same float setting is unchanged"
       (status (act 'set-window-floating! '((window . 2) (enabled . #t)))) 'unchanged)
(check "fullscreen setter applies"
       (status (act 'set-window-fullscreen! '((window . 2) (enabled . #t)))) 'applied)
(check "disabling fullscreen for another target preserves owner"
       (status (act 'set-window-fullscreen! '((window . 3) (enabled . #f)))) 'unchanged)
(check "unrelated fullscreen disable keeps current fullscreen" (fullscreen-window) 2)
(act 'set-window-fullscreen! '((window . 2) (enabled . #f)))

;; Fullscreen belongs to a group even while another group is active.
(handle-window-fullscreen! 1 #t)
(handle-window-fullscreen! 2 #t)
(check "snapshot retains hidden fullscreen" (assq-ref (window 1) 'fullscreen) #t)
(check "snapshot retains active fullscreen" (assq-ref (window 2) 'fullscreen) #t)
(check "hidden fullscreen stays invisible" (assq-ref (window 1) 'visible) #f)
(check "enabling hidden fullscreen again is unchanged"
       (status (act 'set-window-fullscreen! '((window . 1) (enabled . #t)))) 'unchanged)
(check "unchanged hidden fullscreen preserves group" (current-group-name) " II ")
(check "unchanged hidden fullscreen preserves active owner" (fullscreen-window) 2)
(let* ((request (new-action-request))
       (reply (act 'set-window-fullscreen! '((window . 1) (enabled . #f)) request)))
  (check "disabling hidden fullscreen applies" (status reply) 'applied)
  (check "disabled hidden fullscreen is reported" (assq-ref (window 1) 'fullscreen) #f)
  (check "hidden disable preserves active group" (current-group-name) " II ")
  (check "hidden disable preserves active fullscreen" (fullscreen-window) 2)
  (check "hidden disable preserves keyboard focus" %focused 2)
  (check "hidden disable replays its receipt"
         (act 'set-window-fullscreen! '((window . 1) (enabled . #f)) request) reply))
(check "repeated hidden disable is unchanged"
       (status (act 'set-window-fullscreen! '((window . 1) (enabled . #f)))) 'unchanged)
(check "enabling a hidden target applies"
       (status (act 'set-window-fullscreen! '((window . 1) (enabled . #t)))) 'applied)
(check "new fullscreen activates its target" (focused-window-id) 1)
(check "new fullscreen preserves the outgoing group's owner" (assq-ref (window 2) 'fullscreen) #t)
(check "disabling hidden floating fullscreen applies"
       (status (act 'set-window-fullscreen! '((window . 2) (enabled . #f)))) 'applied)
(check "hidden floating disable preserves current fullscreen" (fullscreen-window) 1)
(check "hidden floating disable clears its own state" (assq-ref (window 2) 'fullscreen) #f)
(handle-window-fullscreen! 2 #t)
(check "enabling replaces the target group's other fullscreen owner"
       (status (act 'set-window-fullscreen! '((window . 3) (enabled . #t)))) 'applied)
(check "replacement is fullscreen" (fullscreen-window) 3)
(check "replacement receives keyboard focus" %focused 3)
(check "replacement retires its peer" (assq-ref (window 2) 'fullscreen) #f)
(check "replacement preserves the other group's fullscreen" (assq-ref (window 1) 'fullscreen) #t)
(act 'set-window-fullscreen! '((window . 3) (enabled . #f)))
(switch-to-group! " I ")
(define (cancel-fullscreen-on-switch . args)
  (remove-event-hook! 'focus-group cancel-fullscreen-on-switch)
  (handle-window-fullscreen! 3 #f))
(add-event-hook! 'focus-group cancel-fullscreen-on-switch)
(let ((reply (act 'set-window-fullscreen! '((window . 3) (enabled . #t)))))
  (remove-event-hook! 'focus-group cancel-fullscreen-on-switch)
  (check "a hook can invalidate the requested fullscreen state" (status reply) 'error)
  (when (eq? (status reply) 'error)
    (check "fullscreen hook failure is a postcondition failure" (code reply) 'postcondition-failed)
    (check "fullscreen hook failure records possible effects"
           (assq-ref (assq-ref reply 'error) 'effects-may-have-occurred) #t)))
(check "fullscreen hook leaves the unrelated owner intact" (assq-ref (window 1) 'fullscreen) #t)
(act 'set-window-fullscreen! '((window . 1) (enabled . #f)))
(act 'set-window-fullscreen! '((window . 3) (enabled . #f)))
(focus-window-by-id! 2)

;; A pending receipt is replayed without resending, even after state changes.
(let* ((request (new-action-request))
       (reply (act 'close-window! '((window . 3)) request))
       (id (assq-ref request 'request-id)))
  (check "close initially waits for observed disappearance" (status reply) 'pending)
  (check "close sent exactly once" %closed '(3))
  (check "duplicate pending close returns pending"
         (status (act 'close-window! '((window . 3)) request)) 'pending)
  (check "duplicate does not send another close" %closed '(3))
  (check "reusing request ID for different action conflicts"
         (code (act 'focus-window! '((window . 3)) request)) 'request-id-conflict)
  (handle-window-unmap! 3)
  (check "close becomes applied when window disappears" (status (action-status id)) 'applied)
  (check "duplicate completed request survives vanished target"
         (status (act 'close-window! '((window . 3)) request)) 'applied)
  (check "completion replay still does not resend" %closed '(3)))

;; Screenshot completion, failure, and eviction all have finite outcomes.
(for-each
 (lambda (terminal expected)
   (let* ((reply (act 'screenshot '((path . "/tmp/minde-control-screenshots/control.png"))))
          (id (assq-ref reply 'request-id))
          (token (assq-ref (assq-ref reply 'value) 'token)))
     (check "screenshot starts pending" (status reply) 'pending)
     (if terminal
         (hash-set! %automation token (list 'screenshot terminal))
         (hash-remove! %automation token))
     (let ((observed (action-status id)))
       (check "screenshot terminal state is observable"
              (if (eq? expected 'applied) (status observed) (code observed)) expected))))
 '(done failed #f) '(applied operation-failed outcome-unknown))
(check "capture without absolute output path is rejected"
       (code (act 'screenshot '((path . "relative.png")))) 'invalid-path)
(check "rejected screenshot was never queued" (length %captures) 3)

;; Errors after effects must also be receipted and must not repeat effects.
(define %effect-count 0)
(register-command! 'effect-then-error!
 (lambda () (set! %effect-count (+ %effect-count 1)) (error "after effect"))
 #:parameters '() #:category 'test #:summary "Test receipt on exception"
 #:effects '(counter) #:completion 'immediate)
(let* ((request (new-action-request)) (reply (act 'effect-then-error! '() request)))
  (check "execution error records possible effects"
         (assq-ref (assq-ref reply 'error) 'effects-may-have-occurred) #t)
  (check "execution error replay stays an error"
         (code (act 'effect-then-error! '() request)) 'execution-failed)
  (check "execution error retry never repeats effects" %effect-count 1))

;; A custom command must not leave a receipt that is impossible to serialize.
(define %result-effects 0)
(for-each
 (lambda (name produce schema)
   (register-command! name
    (lambda () (set! %result-effects (+ %result-effects 1)) (produce))
    #:parameters '() #:category 'test #:summary "Test result validation"
    #:effects '(counter) #:result-schema schema #:completion 'immediate)
   (let* ((before %result-effects)
          (request (new-action-request)) (reply (act name '() request))
          (replay (act name '() request)))
     (check "invalid custom result becomes a readable action error" (status reply) 'error)
     (check "invalid result reports possible effects"
            (assq-ref (assq-ref reply 'error) 'effects-may-have-occurred) #t)
     (check "invalid result receipt itself remains serializable"
            (car (ipc-ok-reply reply)) 'ok)
     (check "invalid result replay retains failure" (status replay) 'error)
     (check "invalid result replay cannot repeat effects" %result-effects (+ before 1))))
 '(opaque-result! mistyped-result! oversized-result!)
 (list (lambda () (current-output-port)) (lambda () "not an integer")
       (lambda () (expt 2 %ipc-reply-max-chars)))
 '(any integer any))

;; Async extensions must return the identity needed by their observation
;; policy. Malformed values become terminal errors, not poisoned pendings.
(for-each
 (lambda (name completion value)
   (register-command! name
    (lambda () (set! %result-effects (+ %result-effects 1)) value)
    #:parameters '() #:category 'test #:summary "Malformed async result"
    #:result-schema 'any #:completion completion)
   (let* ((before %result-effects) (request (new-action-request))
          (reply (act name '() request)))
     (check "invalid async result is rejected before pending storage" (code reply) 'invalid-result)
     (check "invalid async result remains observable"
            (code (action-status (assq-ref request 'request-id))) 'invalid-result)
     (check "invalid async result replay is terminal"
            (code (act name '() request)) 'invalid-result)
     (check "invalid async replay does not repeat effects" %result-effects (+ before 1))))
 '(missing-token! false-token! oversized-token! missing-close-target! negative-close-target!)
 '(automation automation automation window-disappeared window-disappeared)
 (list '() '((token . #f)) `((token . ,(expt 2 64))) '() '((window . -1))))

(register-command! 'external-counter!
 (lambda () (set! %effect-count (+ %effect-count 1)) %effect-count)
 #:parameters '() #:category 'test #:summary "Change an effect outside desktop facts"
 #:effects '(counter) #:result-schema 'integer #:completion 'immediate)
(check "custom effects outside the snapshot still report execution"
       (status (act 'external-counter! '())) 'applied)

(for-each
 (lambda (condition)
   (let ((name (if (eq? condition 'control-error) 'opaque-control-error!
                   'opaque-validation-error!)))
     (register-command! name
      (lambda ()
        (set! %effect-count (+ %effect-count 1))
        (throw condition 'custom-failure (current-output-port)))
      #:parameters '() #:category 'test #:summary "Opaque custom exception"
      #:effects '(counter) #:completion 'immediate)
     (let* ((before %effect-count) (request (new-action-request))
            (reply (act name '() request)))
       (check "opaque custom error diagnostics remain writable"
              (car (ipc-ok-reply reply)) 'ok)
       (check "custom exception preserves stable error code" (code reply) 'custom-failure)
       (check "opaque diagnostic replay preserves the error"
              (code (act name '() request)) 'custom-failure)
       (check "opaque custom error replay does not repeat effects" %effect-count (+ before 1)))))
 '(control-error command-validation-error))

(register-command! 'empty-control-error!
 (lambda () (throw 'control-error))
 #:parameters '() #:category 'test #:summary "Malformed custom exception"
 #:completion 'immediate)
(check "malformed custom exception cannot break error handling"
       (code (act 'empty-control-error! '())) 'execution-failed)

(register-command! 'bounded-argument!
 (lambda (value) (set! %effect-count (+ %effect-count 1)) %effect-count)
 #:parameters '(((name . value) (type . any))) #:category 'test
 #:summary "Bound request fingerprint serialization" #:effects '(counter)
 #:result-schema 'integer #:completion 'immediate)
(let* ((before %effect-count) (request (new-action-request))
       (id (assq-ref request 'request-id)))
  (check "oversized request fingerprint is rejected before invocation"
         (code (act 'bounded-argument! `((value . ,(expt 2 %ipc-reply-max-chars))) request))
         'result-too-large)
  (check "oversized validated argument cannot reach the command" %effect-count before)
  (check "unfingerprintable rejection remains observable"
         (code (action-status id)) 'result-too-large)
  (check "unfingerprintable retransmission cannot bypass the terminal rejection"
         (code (act 'bounded-argument! `((value . ,(expt 2 %ipc-reply-max-chars))) request))
         'request-id-conflict)
  (check "unfingerprintable rejected ID cannot become a new valid invocation"
         (code (act 'bounded-argument! '((value . 1)) request)) 'request-id-conflict)
  (check "unfingerprintable receipt conflict never invokes command" %effect-count before))

(let* ((reply (act 'external-counter! '()))
       (id (assq-ref reply 'request-id))
       (expected (assq-ref reply 'value)))
  (set-cdr! (assq 'status reply) 'pending)
  (set-cdr! (assq 'value reply) 'altered)
  (let ((observed (action-status id)))
    (check "annotating a direct action result cannot mutate the stored receipt"
           (status observed) 'applied)
    (check "receipt retains its original value" (assq-ref observed 'value) expected)
    (set-cdr! (assq 'value observed) 'altered-again)
    (check "annotating queried receipt cannot mutate stored value"
           (assq-ref (action-status id) 'value) expected)))

(let* ((request (new-action-request))
       (id (assq-ref request 'request-id))
       (ready (action-status id)))
  (string-set! (assq-ref request 'session) 0 #\X)
  (string-set! (assq-ref ready 'request-id) 0 #\X)
  (string-set! (assq-ref ready 'session) 0 #\X)
  (check "receipt allocation and ready replies own their strings"
         (status (action-status id)) 'ready))

;; A sealed receipt owns strings and bytevectors from both the command and callers.
(define mutable-result (vector (string-copy "title") (u8-list->bytevector '(1 2))))
(register-command! 'mutable-result! (lambda () mutable-result)
 #:parameters '() #:category 'test #:summary "Return mutable wire data")
(let* ((reply (act 'mutable-result! '()))
       (id (assq-ref reply 'request-id))
       (value (assq-ref reply 'value)))
  (string-set! (vector-ref mutable-result 0) 0 #\M)
  (bytevector-u8-set! (vector-ref mutable-result 1) 0 9)
  (string-set! (assq-ref reply 'session) 0 #\X)
  (string-set! (vector-ref value 0) 0 #\X)
  (bytevector-u8-set! (vector-ref value 1) 0 8)
  (let ((polled (assq-ref (action-status id) 'value)))
    (check "stored receipt owns mutable command and reply data" polled '#("title" #vu8(1 2)))
    (bytevector-u8-set! (vector-ref polled 1) 1 7)
    (check "settled polls detach bytevectors" (assq-ref (action-status id) 'value)
           '#("title" #vu8(1 2)))))

;; Hooks can alter context during focus; do not split the replacement group.
(switch-to-group! " I ")
(split-frame-horizontal!)
(define (redirect-frame . args)
  (remove-event-hook! 'focus-frame redirect-frame)
  (switch-to-group! " II "))
(let ((destination-before (frame-count " II ")))
  (add-event-hook! 'focus-frame redirect-frame)
  (let ((reply (act 'split-frame!
                    '((group . " I ") (head . 0) (frame . 1) (direction . vertical)))))
    (remove-event-hook! 'focus-frame redirect-frame)
    (check "focus hook changing context aborts targeted split" (status reply) 'error)
    (check "replacement group was not split by mistake"
           (frame-count " II ") destination-before)))

;; Hooks also run after the split. A different tree with the expected count
;; must not masquerade as a successful postcondition for the requested group.
(switch-to-group! " II ")
(apply-layout-spec! '(hsplit 1/2 leaf leaf))
(switch-to-group! " I ")
(apply-layout-spec! 'leaf)
(let ((request (new-action-request)))
  (add-event-hook! 'focus-frame redirect-frame)
  (let ((reply (act 'split-frame!
                    '((group . " I ") (head . 0) (frame . 0) (direction . vertical))
                    request)))
    (remove-event-hook! 'focus-frame redirect-frame)
    (check "split hook switching to a same-count tree fails postcondition"
           (code reply) 'postcondition-failed)
    (check "post-split failure reports that effects occurred"
           (assq-ref (assq-ref reply 'error) 'effects-may-have-occurred) #t)
    (check "requested group was split before the hook switched away" (frame-count " I ") 2)
    (check "replacement group retained its existing layout" (frame-count " II ") 2)
    (check "retry returns the stored postcondition failure"
           (code (act 'split-frame!
                      '((group . " I ") (head . 0) (frame . 0) (direction . vertical))
                      request)) 'postcondition-failed)
    (check "retry after partial effects never splits again" (frame-count " I ") 2)))

;; Applying a layout fires a message hook; success must mean the layout stuck.
(switch-to-group! " I ")
(define-layout! "review-two" '(hsplit 1/2 leaf leaf))
(define (undo-layout . args)
  (remove-event-hook! 'message undo-layout)
  (apply-layout-spec! 'leaf))
(add-event-hook! 'message undo-layout)
(let ((reply (act 'apply-layout! '((group . " I ") (head . 0) (layout . "review-two")))))
  (remove-event-hook! 'message undo-layout)
  (check "layout changed by hook cannot claim the desired layout applied" (status reply) 'error))

;; Replay applies query-time privacy, including content recorded before lock.
(set! %journal '((1 "(new-window 8 \"Secret title\" \"secret.app\")")
                  (2 "(message \"Secret message\")")
                  (3 "(automation-result 7 screenshot done)")
                  (4 "(window-geometry 8 (10 20 640 480))")
                  (5 "(window-title-changed 8 \"Another secret\" \"secret.app\")")))
(set! %cursor 5)
(set! %locked? #t)
(let* ((snapshot (desktop-snapshot))
       (reply (events-since 0)) (events (vector->list (assq-ref reply 'events))))
  (check "lock forces snapshot redaction" (assq-ref snapshot 'redacted) #t)
  (check-true "locked snapshot omits titles and app IDs"
              (every (lambda (w) (and (not (assq 'title w)) (not (assq 'app-id w))))
                     (vector->list (assq-ref snapshot 'windows))))
  (check "locked replay suppresses content messages" (length events) 4)
  (check "locked replay retains committed geometry notifications"
         (assq-ref (list-ref events 2) 'arguments) '#(8 (10 20 640 480)))
  (check "pre-lock title is redacted during replay"
         (assq-ref (car events) 'arguments) '#(8 "" ""))
  (check "pre-lock title changes are also redacted"
         (assq-ref (last events) 'arguments) '#(8 "" ""))
  (check "redaction does not lose journal watermark" (assq-ref reply 'sequence) 5))
(set! %locked? #f)
(set! %gap? #t)
(check "journal gap requests explicit resynchronization"
       (assq-ref (events-since 0) 'gap) #t)
(check "journal gap cannot be mistaken for partial replay"
       (assq-ref (events-since 0) 'events) '#())
(set! %gap? #f)
(check "session mismatch requires a new snapshot"
       (assq-ref (events-since 0 #:session "other") 'gap) #t)
(check "session mismatch supplies no potentially misapplied events"
       (assq-ref (events-since 0 #:session "other") 'events) '#())
(define %reader-effect? #f)
(set! %journal '((1 "#.(begin (set! %reader-effect? #t) '(focus-window 1))")
                  (2 "(focus-window 2) (focus-window 3)")
                  (3 "(focus-window 4) ; trailing comment")
                  (4 "(focus-window 5)")))
(set! %cursor 4)
(let ((page (with-fluids ((read-eval? #t)) (events-since 0))))
  (check "replaying event data never invokes read-time evaluation" %reader-effect? #f)
  (check "a malformed entry does not hide later valid events"
         (vector-map (lambda (e) (assq-ref e 'sequence)) (assq-ref page 'events))
         '#(3 4)))

(let* ((line "(automation-result 507 screenshot done (\"raw result\")) ; Rust row")
       (index ((@@ (minde control) event-cache-index) line))
       (cached (lambda () ((@@ (minde control) event-cache-ref) index line))))
  (set! %journal (list (list 11 line) (list 12 (string-copy line))))
  (set! %cursor 12)
  (check "raw journal event starts outside the cache" (cached) #f)
  (let ((events (assq-ref (events-since 10) 'events)))
    (check "journal owns sequence even for two identical lines"
           (vector-map (lambda (event) (assq-ref event 'sequence)) events) '#(11 12))
    (let ((first-args (assq-ref (vector-ref events 0) 'arguments))
          (second-args (assq-ref (vector-ref events 1) 'arguments)))
      (string-set! (car (vector-ref first-args 3)) 0 #\x)
      (check "identical lines produce independent replay results"
             second-args '#(507 screenshot done ("raw result")))))
  (check "valid fallback data is memoized under the raw line including its comment"
         (cached) '(automation-result 507 screenshot done ("raw result"))))

(set! %journal '((14 "(message \"filtered\")") (15 "malformed-event") (16) (17 #f)))
(set! %cursor 17)
(let ((page (events-since 12 #:redact? #t)))
  (check "replay can filter every journal row" (assq-ref page 'events) '#())
  (check "a fully filtered replay keeps the Rust watermark" (assq-ref page 'sequence) 17))

(let* ((line "(extension #e1e200)")
       (index ((@@ (minde control) event-cache-index) line)))
  (set! %journal (list (list 18 line)))
  (set! %cursor 18)
  (check "short raw lines can carry large exact numbers"
         (assq-ref (vector-ref (assq-ref (events-since 17) 'events) 0) 'arguments)
         (vector (expt 10 200)))
  (check "a large number does not amplify cache memory"
         ((@@ (minde control) event-cache-ref) index line) #f))

(let ((line "(extension #z)"))
  (set! %journal (list (list 19 line)))
  (set! %cursor 19)
  (for-each
   (lambda (value)
     (parameterize ((read-hash-procedures
                     (acons #\z (lambda (char port) value) (read-hash-procedures))))
       (check "replay with custom reader bindings respects the current parser"
              (assq-ref (vector-ref (assq-ref (events-since 18) 'events) 0) 'arguments)
              (vector value))))
   '(first second)))

;; Aliases must not execute a mutation, reserve its receipt, or retain bulk
;; caller text. A later canonical submission and replay still execute once.
(for-each
 (lambda (padding)
   (let* ((request (new-action-request)) (id (assq-ref request 'request-id))
          (prefix (string-append (assq-ref request 'session) ":"))
          (alias (string-append prefix (make-string padding #\0)
                                (substring id (string-length prefix))))
          (bad-request (acons 'request-id alias request))
          (before %effect-count)
          (rejected (act 'external-counter! '() bad-request)))
     (check-invalid-id rejected)
     (when (> (string-length alias) 512)
       (check-true "oversized rejected ID is not echoed" (eq? (assq-ref rejected 'request-id) 'null)))
     (check "invalid ID never invokes the action" %effect-count before)
     (check "invalid ID does not reserve another receipt" (status (action-status id)) 'ready)
     (let ((reply (act 'external-counter! '() request)))
       (check "canonical mutation applies" (status reply) 'applied)
       (check-true "applied receipt uses only the issued ID" (equal? (assq-ref reply 'request-id) id))
       (check "canonical mutation executes once" %effect-count (+ before 1))
       (check-invalid-id (action-status alias))
       (check-invalid-id (act 'external-counter! '() bad-request))
       (check-true "alias cannot replace the stored canonical result" (equal? (action-status id) reply))
       (check-true "canonical replay remains identical" (equal? (act 'external-counter! '() request) reply))
       (check "rejected aliases and replay never repeat effects" %effect-count (+ before 1)))))
 '(1 3 60000))

;; Once an issued ID ages out it must never become a fresh request again.
(let* ((request (new-action-request))
       (id (assq-ref request 'request-id)) (before (length %closed)))
  (act 'close-window! '((window . 1)) request)
  (do ((i 0 (+ i 1))) ((= i 256)) (new-action-request))
  (check "expired receipt query reports unknown outcome"
         (code (action-status id)) 'outcome-unknown)
  (check "expired request ID cannot execute again"
         (code (act 'close-window! '((window . 1)) request)) 'outcome-unknown)
  (let* ((prefix (string-append (assq-ref request 'session) ":"))
         (alias (string-append prefix "0" (substring id (string-length prefix)))))
    (check-invalid-id (action-status alias))
    (check-invalid-id (act 'close-window! '((window . 1)) (acons 'request-id alias request))))
  (check "expiry never repeats close" (length %closed) (+ before 1)))

;; A desktop snapshot must retain head identity instead of flattening frames.
(set! %outputs '((0 0 0 1280 720 "left") (1 1280 0 800 600 "right")))
(handle-heads-change! (map (lambda (o) (take o 5)) %outputs))
(switch-to-group! " I ")
(focus-head! 1)
(handle-window-map! 11 "Second output" "multihead-test")
(focus-head! 0)
(check "desktop snapshot includes every enabled output"
       (vector-length (assq-ref (desktop-snapshot) 'outputs)) 2)
(check "window-to-frame location preserves its output head"
       (assq-ref (vector-ref (assq-ref (window 11) 'locations) 0) 'head) 1)
(check "typed focus crosses head boundary"
       (status (act 'focus-window! '((window . 11)))) 'applied)
(check "cross-head focus targets correct head" (current-head-id) 1)
(check "cross-head focus targets correct window" (focused-window-id) 11)
(check-true "geometry stays in desktop coordinates on second output"
            (>= (vector-ref (assq-ref (window 11) 'geometry) 0) 1280))

;; A window's owner is already resolved by ID; focus must not resolve its
;; display name again when private state contains duplicate names.
(use-modules (minde compositor model))
(define identity-a (create-group! "control-identity-a"))
(define identity-b (create-group! "control-identity-b"))
(handle-window-map! 20 "identity target" "identity-test")
(set-group-name! identity-b (group-name identity-a))
(switch-to-group! "control-identity-a")
(check "typed focus uses the owning group record"
       (status (act 'focus-window! '((window . 20)))) 'applied)
(check-true "typed focus activates the intended duplicate-name group" (eq? identity-b (current-group)))
(check "typed focus delivers keyboard focus to the target" %focused 20)

;; Observations reuse desktop facts, but callers never own the cached data.
(let* ((snapshot (desktop-snapshot)) (before %geometry-reads)
       (request (new-action-request)))
  (do ((i 0 (+ i 1))) ((= i 100))
    (action-status (assq-ref request 'request-id)))
  (check "receipt allocation and polling do not inspect every window" %geometry-reads before)
  (desktop-snapshot)
  (desktop-snapshot #:redact? #t)
  (check "unchanged and redacted snapshots reuse gathered facts" %geometry-reads before)
  (set-cdr! (assq 'focused-group snapshot) "corrupted")
  (let ((w (vector-ref (assq-ref snapshot 'windows) 0)))
    (string-set! (assq-ref w 'title) 0 #\X)
    (vector-set! (assq-ref w 'locations) 0 'corrupted))
  (check "snapshot mutation cannot corrupt cached group facts"
         (assq-ref (desktop-snapshot) 'focused-group) (current-group-name))
  (check-true "snapshot mutation cannot corrupt cached window facts"
              (not (equal? (vector-ref (assq-ref snapshot 'windows) 0)
                           (vector-ref (assq-ref (desktop-snapshot) 'windows) 0)))))
(let ((app-id (string-copy "live.app")))
  (hashv-set! %metadata 20 (cons "" app-id))
  (note-desktop-change!)
  (let* ((metadata-before %metadata-reads)
         (geometry-before %geometry-reads)
         (outputs-before %output-reads)
         (snapshot (desktop-snapshot))
         (windows (assq-ref snapshot 'windows)))
    (check "cold snapshots sample outputs once" (- %output-reads outputs-before) 1)
    (check "cold snapshots read metadata once per window"
           (- %metadata-reads metadata-before) (vector-length windows))
    (check "cold snapshots only read geometry for visible window records"
           (- %geometry-reads geometry-before)
           (count (lambda (w) (assq-ref w 'visible)) (vector->list windows)))
    (check "empty live title falls back to live app ID" (assq-ref (window 20) 'title) "live.app")
    (string-set! app-id 0 #\X)
    (let ((current (desktop-snapshot)))
      (check "uncommitted native metadata updates without a journal event"
             (assq-ref current 'event-sequence) (assq-ref snapshot 'event-sequence))
      (check "uncommitted native metadata keeps the policy revision"
             (assq-ref current 'revision) (assq-ref snapshot 'revision))
      (check "the snapshot reads current metadata before the title hook runs"
             (assq-ref (window 20) 'app-id) "Xive.app")
      (check "the earlier snapshot owns its metadata strings"
             (assq-ref (find (lambda (w) (= (assq-ref w 'id) 20))
                             (vector->list windows)) 'app-id) "live.app")))
  (rename-window! "local rename")
  (let ((w (window 20)))
    (check "title override wins over live metadata" (assq-ref w 'title) "local rename")
    (check "title override does not hide live app ID" (assq-ref w 'app-id) "Xive.app")))
(let* ((procedure (command-procedure (command-ref 'windows)))
       (projected (assq-ref (procedure) 'windows))
       (expected (assq-ref (desktop-snapshot) 'windows)))
  (check "narrow windows projection matches desktop" projected expected)
  (vector-set! projected 0 'changed)
  (check "narrow windows projection detaches caller mutations"
         (assq-ref (procedure) 'windows) expected)
  (set! %locked? #t)
  (check "narrow windows projection also redacts under lock"
         (assq-ref (procedure) 'windows) (assq-ref (desktop-snapshot) 'windows))
  (set! %locked? #f))
(let ((install (@@ (minde commands) install-capabilities-reader!))
      (saved (@@ (minde commands) %read-capabilities)))
  (install (lambda () 'compiled-reader))
  (check "compiled capabilities dispatches through installed reader" (capabilities) 'compiled-reader)
  (install saved))
(let ((saved minde-ipc-eval))
  (set! minde-ipc-eval (lambda (_) "custom"))
  (check "a previously replaced evaluator disables a new stream reader"
         (((@@ (minde control) make-ipc-cached-reader)) #t) #f)
  (set! minde-ipc-eval saved))
(let* ((cached (@@ (minde control) cached-desktop-snapshot))
       (snapshot (cached #f))
       (redacted (cached #t)))
  (check-true "unchanged desktop requests reuse the full snapshot"
              (eq? snapshot (cached #f)))
  (check-true "explicit redaction reuses a separate snapshot"
              (and (assq-ref redacted 'redacted) (eq? redacted (cached #t))))
  (check-true "redaction omits window titles"
              (every (lambda (w) (not (assq 'title w)))
                     (vector->list (assq-ref redacted 'windows))))
  (set! %cursor (+ %cursor 1))
  (let ((current (cached #f)))
    (check "the full snapshot observes a cursor-only change"
           (assq-ref current 'event-sequence) %cursor)
    (check "a cursor-only change preserves the desktop revision"
           (assq-ref current 'revision) (assq-ref snapshot 'revision)))
  (set! %locked? #t)
  (let ((locked (cached #f)))
    (check "locking without an event forces snapshot redaction"
           (list (assq-ref locked 'locked) (assq-ref locked 'redacted)) '(#t #t))
    (check-true "forced and explicit redaction share the locked snapshot"
                (eq? locked (cached #t))))
  (set! %locked? #f)
  (check "unlocking restores the unredacted snapshot"
         (assq-ref (cached #f) 'redacted) #f))
(let ((before (desktop-snapshot)))
  (create-group-in-background! "cache-background")
  (check "background group creation invalidates cached facts"
         (vector-length (assq-ref (desktop-snapshot) 'groups))
         (+ 1 (vector-length (assq-ref before 'groups)))))
(let* ((g (create-group-in-background! "cache-hidden-tree"))
       (name (group-name g))
       (request (new-action-request))
       (snapshot (desktop-snapshot))
       (policy-before ((@@ (minde compositor revision) policy-revision))))
  (check "the hidden group initially has one frame" (frame-count name) 1)
  (restore-group-frames! g '((hsplit 1/2 leaf leaf) (() ()) (#f #f) 0))
  (check "a hidden frame rebuild rejects an outstanding request"
         (code (act 'switch-group! '((group . "cache-hidden-tree")) request)) 'stale-state)
  (check "the hidden frame change does not sync the policy"
         ((@@ (minde compositor revision) policy-revision)) policy-before)
  (check "the cached desktop sees a hidden frame rebuild without a sync"
         (frame-count name) 2)
  (check "the hidden frame rebuild does not change the journal cursor"
         (assq-ref (desktop-snapshot) 'event-sequence)
         (assq-ref snapshot 'event-sequence)))
(desktop-snapshot)
(rename-current-group! "cache-renamed")
(check "group rename invalidates cached facts"
       (assq-ref (desktop-snapshot) 'focused-group) " cache-renamed ")
(desktop-snapshot)
(define-layout! "cache-layout" '(hsplit 1/2 leaf leaf))
(check-true "layout registration invalidates cached facts"
            (member "cache-layout" (vector->list (assq-ref (desktop-snapshot) 'layouts))))
(let* ((spec (list 'hsplit 1/2 'leaf 'leaf))
       (definition
         (lambda ()
           (find (lambda (entry) (equal? (assq-ref entry 'name) "cache-mutable-layout"))
                 (vector->list (assq-ref (desktop-snapshot) 'layout-definitions))))))
  (define-layout! "cache-mutable-layout" spec)
  (let ((before (definition)))
    (set-car! (cdr spec) 3/4)
    (check "editing a layout in place refreshes its cached rendering"
           (assq-ref (definition) 'scheme) "(hsplit 3/4 leaf leaf)")
    (check "the earlier layout rendering stays detached"
           (assq-ref before 'scheme) "(hsplit 1/2 leaf leaf)")))
(float-window! 20 '(10 20 200 150))
(desktop-snapshot)
(update-floating-window-geometry! 20 30 40 210 160)
(check "settled floating policy invalidates cached facts"
       (assq-ref (window 20) 'float-geometry) '#(30 40 210 160))
(let ((geometry (hash-ref %placements 20)))
  (desktop-snapshot)
  (hash-set! %placements 20 '(40 50 220 180))
  (set! %geometry-revision (1+ %geometry-revision))
  (check "a new geometry revision invalidates the cached window"
         (assq-ref (window 20) 'geometry) '#(40 50 220 180))
  (hash-set! %placements 20 geometry)
  (set! %geometry-revision (1+ %geometry-revision)))
(let* ((before (desktop-snapshot)) (revision (assq-ref before 'revision)))
  (set! %outputs '((0 0 0 1200 720 "renamed-output") (1 1280 0 800 600 "right")))
  (check "native output metadata invalidates cached facts"
         (assq-ref (vector-ref (assq-ref (desktop-snapshot) 'outputs) 0) 'name) "renamed-output")
  (check "native output geometry invalidates cached facts"
         (assq-ref (vector-ref (assq-ref (desktop-snapshot) 'outputs) 0) 'geometry)
         '#(0 0 1200 720))
  (check-true "native output metadata invalidates receipt preconditions"
              (> (assq-ref (new-action-request) 'revision) revision)))

(let ((g (create-group-in-background! " typed target ")))
  (let ((reply (act 'switch-group! '((group . "typed target")))))
    (check "typed group names ignore display padding" (status reply) 'applied)
    (check "typed group responses use the stored name"
           (assq-ref (assq-ref reply 'value) 'group) (group-name g)))
  (check "typed group names trim surrounding whitespace"
         (status (act 'switch-group! '((group . "\ttyped target\n")))) 'applied))
(for-each
 (lambda (path)
   (check "typed screenshots reject paths outside their directory"
          (code (act 'screenshot `((path . ,path)))) 'invalid-path))
 '("/tmp/outside.png" "/tmp/minde-control-screenshots-other/x.png"
   "/tmp/minde-control-screenshots/../outside.png"))

(let ((install (@@ (minde commands) install-capabilities-reader!))
      (saved (@@ (minde commands) %read-capabilities)))
  (install (lambda () 'compiled-reader))
  (check "compiled capabilities dispatches through installed reader" (capabilities) 'compiled-reader)
  (install saved))
(let ((saved minde-ipc-eval))
  (set! minde-ipc-eval (lambda (_) "custom"))
  (check "a previously replaced evaluator disables a new stream reader"
         (((@@ (minde control) make-ipc-cached-reader)) #t) #f)
  (set! minde-ipc-eval saved))
(let* ((cached (@@ (minde control) cached-capabilities))
       (build (@@ (minde commands) build-capabilities))
       (read-cached ((@@ (minde control) make-ipc-cached-reader)))
       (summary (lambda (name)
                  (find (lambda (entry) (eq? (assq-ref entry 'name) name))
                        (assq-ref (capabilities) 'actions))))
       (before (cached)))
  (check "cached capabilities match the uncached catalog" (capabilities) (build))
  (check-true "unchanged registry reuses the capability cache" (eq? before (cached)))
  (check "cached capability wire reply matches ordinary IPC"
         (read-cached #t) (minde-ipc-eval "(capabilities)"))
  (check "cached desktop wire reply matches ordinary IPC"
         (read-cached #f) (minde-ipc-eval "(desktop-snapshot)"))
  (check "unchanged desktop replies can reuse the transport's bytes"
         (read-cached #f #t) #t)
  (check "unchanged capability replies can reuse the transport's bytes"
         (read-cached #t #t) #t)
  (set! %locked? #t)
  (check "cached desktop wire reply redacts when locked"
         (read-cached #f #t) (minde-ipc-eval "(desktop-snapshot)"))
  (set! %locked? #f)
  (let ((label (string-copy "First summary")) (effects (list 'read)) (scope (vector 'window)))
    (register-command! 'cache-test (lambda () #t)
                       #:category 'test #:summary label #:effects effects #:scope scope)
    (cached)
    (string-set! label 0 #\X)
    (set-car! effects 'other)
    (vector-set! scope 0 'other)
    (check "registration owns summary, effects and scope" (build) (capabilities)))
  (let ((returned (summary 'cache-test)))
    (check "registration immediately invalidates capabilities"
           (assq-ref returned 'summary) "First summary")
    (string-set! (assq-ref returned 'summary) 0 #\X)
    (set-car! (assq-ref returned 'effects) 'changed)
    (check "capabilities detach mutable metadata from callers"
           (capabilities) (build)))
  (clear-command-registry!)
  (check "clearing the registry invalidates capabilities"
         (assq-ref (capabilities) 'actions) '())
  (register-command! 'cache-test (lambda () #f)
                     #:category 'test #:summary "Replacement summary")
  (check "re-registering a command replaces its cached summary"
         (assq-ref (summary 'cache-test) 'summary) "Replacement summary")
  (check "updated cached capabilities match the uncached catalog"
         (capabilities) (build))
  (check "updated capability wire reply matches ordinary IPC"
         (read-cached #t #t) (minde-ipc-eval "(capabilities)")))

;; arrange-pair! accepts stacked tiled windows on the current manual head
;; (including whitespace-trimmed group names) while rejecting duplicate,
;; foreign-group or inactive-group targets during validation.
(register-control-commands!)
(switch-to-group! " I ")
(when (fullscreen-window)
  (set-group-fullscreen! (current-group) (fullscreen-window) #f))
(focus-head! 0)
(apply-layout-spec! 'leaf)
(handle-window-map! 70 "Left stacked" "term")
(handle-window-map! 71 "Right stacked" "term")
(let* ((a 70) (b 71)
       (reply (act 'arrange-pair!
                   `((group . "I") (head . 0) (left . ,a) (right . ,b) (larger . left)))))
  (check "arrange-pair! tiles two stacked windows in one frame"
         (status reply) 'applied)
  (check "arrange-pair! installs 2/3-1/3 split with exact left/right order"
         (map frame-current-window (frame-leaves (current-tree)))
         (list a b))
  (let ((rev (act 'arrange-pair!
                  `((group . " I ") (head . 0) (left . ,b) (right . ,a) (larger . right)))))
    (check "arrange-pair! swaps order with larger=right"
           (status rev) 'applied)
    (check "arrange-pair! keeps requested swapped selections"
           (map frame-current-window (frame-leaves (current-tree)))
           (list b a)))
  (let ((dup (act 'arrange-pair!
                  `((group . "I") (head . 0) (left . ,a) (right . ,a) (larger . equal)))))
    (check "arrange-pair! rejects duplicate window IDs" (code dup) 'target-unavailable)
    (check "duplicate rejection explains reason"
           (assq-ref (details dup) 'reason) 'duplicate-window)
    (check "duplicate rejection occurs at validation stage without effects"
           (assq-ref (assq-ref dup 'error) 'effects-may-have-occurred) #f))
  (let ((wrong-grp (act 'arrange-pair!
                        `((group . "II") (head . 0) (left . ,a) (right . ,b) (larger . equal)))))
    (check "arrange-pair! rejects inactive group at validation stage"
           (code wrong-grp) 'target-unavailable)
    (check "inactive group rejection explains reason"
           (assq-ref (details wrong-grp) 'reason) 'inactive-group)
    (check "inactive group rejection reports no effects"
           (assq-ref (assq-ref wrong-grp 'error) 'effects-may-have-occurred) #f)))

;; Screenshot target-unavailable on a window without visible geometry reports
;; window-not-visible and actionable guidance.
(let ((saved (hash-ref %placements 70)))
  (hash-remove! %placements 70)
  (let ((reply (act 'screenshot
                    '((path . "/tmp/minde-control-screenshots/hidden.png")
                      (window . 70)))))
    (check "hidden window screenshot fails with target-unavailable"
           (code reply) 'target-unavailable)
    (check "hidden window screenshot reports window ID and reason"
           (list (assq-ref (details reply) 'window)
                 (assq-ref (details reply) 'reason))
           '(70 window-not-visible))
    (check-true "hidden window screenshot provides recovery hint"
                (string? (assq-ref (details reply) 'hint))))
  (when saved (hash-set! %placements 70 saved)))

;; Distinguish name collisions from other capture rejections.
(let ((before (length %captures))
      (path "/tmp/minde-control-screenshots/checked.png"))
  (set! %checked-shot-mode 'ok)
  (let ((reply (act 'screenshot `((path . ,path)))))
    (check "checked screenshot queues pending automation receipt"
           (status reply) 'pending)
    (check "screenshot queues one capture" (length %captures) (1+ before)))
  (set! %checked-shot-mode 'exists)
  (let ((reply (act 'screenshot `((path . ,path)))))
    (check "checked screenshot surfaces destination-exists on collision"
           (code reply) 'destination-exists)
    (check "destination-exists carries colliding path detail"
           (assq-ref (details reply) 'path) path)
    (check "collision queues no capture" (length %captures) (1+ before)))
  (set! %checked-shot-mode 'reject)
  (let ((reply (act 'screenshot `((path . ,path)))))
    (check "checked screenshot maps #f to request-rejected"
           (code reply) 'request-rejected)
    (check "rejection queues no capture" (length %captures) (1+ before)))
  (set! %checked-shot-mode 'ok)
  (let* ((a (act 'screenshot '((grid . #t))))
         (b (act 'screenshot '((grid . 50))))
         (pa (assq-ref (assq-ref a 'value) 'path))
         (pb (assq-ref (assq-ref b 'value) 'path)))
    (check "screenshot with omitted path auto-generates unique path"
           (and (eq? (status a) 'pending)
                (string? pa) (string? pb) (not (string=? pa pb)))
           #t)
    (check "screenshot grid #t defaults to 100 logical px"
           (assq-ref (assq-ref a 'value) 'grid) 100)
    (check "screenshot explicit grid step is recorded"
           (assq-ref (assq-ref b 'value) 'grid) 50))
  (check "screenshot rejects out-of-range grid step"
         (code (act 'screenshot '((grid . 10)))) 'invalid-argument))

;; Typed send-input! enforces focus unless (focus . #t), rejects while locked,
;; preflights steps/destination before focusing (stage=validation), and hashes
;; receipts with SHA-256 so neither valid nor malformed typed text is retained.
(check "control sha256-hex matches FIPS 180-4 vector"
       ((@@ (minde control) sha256-hex) "abc")
       "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
(define %seq-mode 'ok)
(define %seq-calls '())
(define (wm-send-input-sequence window steps settle-ms . rest)
  (when window
    (set! %seq-calls (cons (list window steps settle-ms rest) %seq-calls)))
  (case %seq-mode
    ((invalid-step) '(invalid-step 1 "unknown key chord"))
    ((exists) 'destination-exists)
    ((reject) #f)
    (else
     (if (not window)
         #t
         (begin
           (set! %next-token (+ %next-token 1))
           (hash-set! %automation %next-token '(input-sequence pending))
           %next-token)))))
(let ()
  (focus-window-by-id! 70)
  (let ((unfocused (act 'send-input! '((window . 71) (steps . ((click 10 20)))))))
    (check "send-input! requires target focus by default" (code unfocused) 'not-focused)
    (check "not-focused fails during validation without effects"
           (assq-ref (assq-ref unfocused 'error) 'effects-may-have-occurred) #f))
  ;; Preflight rejects invalid chord / collision BEFORE switching focus.
  (set! %seq-mode 'invalid-step)
  (let ((bad-preflight (act 'send-input!
                            '((window . 71)
                              (focus . #t)
                              (steps . ((click 10 20) (key "ctrl+bogus")))))))
    (check "send-input! preflight rejects invalid step at validation stage with reason"
           (list (code bad-preflight)
                 (assq-ref (details bad-preflight) 'step)
                 (assq-ref (details bad-preflight) 'reason)
                 (assq-ref (assq-ref bad-preflight 'error) 'effects-may-have-occurred))
           '(invalid-step 1 "unknown key chord" #f))
    (check "send-input! preflight failure does not switch focus"
           (focused-window-id) 70))
  (set! %seq-mode 'exists)
  (let ((exists-pre (act 'send-input!
                         '((window . 71)
                           (focus . #t)
                           (steps . ((click 10 20)))
                           (screenshot . "/tmp/minde-control-screenshots/taken.png")))))
    (check "send-input! preflight surfaces destination-exists without effects"
           (list (code exists-pre)
                 (assq-ref (assq-ref exists-pre 'error) 'effects-may-have-occurred))
           '(destination-exists #f))
    (check "send-input! destination-exists does not switch focus"
           (focused-window-id) 70))
  (set! %seq-mode 'ok)
  ;; Locked session rejects during validation without switching focus.
  (set! %locked? #t)
  (let ((locked (act 'send-input! '((window . 71) (focus . #t) (steps . ((click 10 20)))))))
    (check "send-input! rejects locked session at validation stage"
           (list (code locked)
                 (assq-ref (assq-ref locked 'error) 'effects-may-have-occurred))
           '(locked #f))
    (check "locked send-input! does not switch focus" (focused-window-id) 70))
  (set! %locked? #f)
  (let ((auto-focus (act 'send-input!
                         '((window . 71)
                           (focus . #t)
                           (steps . ((click 120 80) (replace "top-secret-42") (key "Return")))
                           (screenshot . focused)
                           (grid . #t)))))
    (check "send-input! with (focus . #t) focuses window and queues pending receipt"
           (status auto-focus) 'pending)
    (check "send-input! focused target window 71" (focused-window-id) 71)
    (check "send-input! reports input-sequence operation and step count"
           (list (assq-ref (assq-ref auto-focus 'value) 'operation)
                 (assq-ref (assq-ref auto-focus 'value) 'step-count)
                 (assq-ref (assq-ref auto-focus 'value) 'grid))
           '(input-sequence 3 100))
    (check-true "send-input! with (screenshot . focused) auto-generates path"
                (string? (assq-ref (assq-ref auto-focus 'value) 'path)))
    ;; Simulate dialog window 72 opening, getting captured (reported in
    ;; wm-automation-status), and then closing before action-status polls:
    ;; captured-window must still report the authoritative captured ID 72.
    (handle-window-map! 72 "Open File" "chrome")
    (focus-window-by-id! 72)
    (hash-set! %automation (assq-ref (assq-ref auto-focus 'value) 'token) '(input-sequence done 72))
    (handle-window-unmap! 72)
    (focus-window-by-id! 71)
    (let* ((done (action-status (assq-ref auto-focus 'request-id)))
           (val (assq-ref done 'value)))
      (check "automatic PNG path survives settlement"
             (assq-ref val 'path) (assq-ref (assq-ref auto-focus 'value) 'path))
      (check "send-input! settled receipt preserves authoritative captured-window after focus change"
             (list (status done)
                   (assq-ref val 'focused-window)
                   (assq-ref val 'captured-window))
             '(applied 71 72)))
    (let* ((rid (assq-ref auto-focus 'request-id))
           (num ((@@ (minde control) receipt-number) rid))
           (fp (vector-ref (hash-ref (@@ (minde control) %receipts) num) 0)))
      (check "send-input! receipt fingerprint uses sha256 and redacts typed text"
             (and (string? fp) (string-prefix? "sha256:" fp)
                  (not (string-contains fp "top-secret-42")))
             #t)))
  ;; Screenshot (focus . #t) rejects oversized zoom BEFORE switching focus.
  (focus-window-by-id! 71)
  (let ((bad-zoom (act 'screenshot
                       '((window . 70) (focus . #t)
                         (rect . (0 0 2100 100)) (zoom . 4)))))
    (check "screenshot rejects oversized crop*zoom at validation stage without focusing"
           (list (code bad-zoom) (focused-window-id))
           '(invalid-argument 71)))
  ;; Screenshot (focus . #t) + (rect . (x y w h)) + (zoom . 2) zoomed lens.
  (let ((lens (act 'screenshot
                   '((window . 70) (focus . #t) (grid . 50)
                     (rect . (100 50 200 120)) (zoom . 2)))))
    (check "screenshot lens focuses target and records rect/zoom/grid"
           (list (status lens) (focused-window-id)
                 (assq-ref (assq-ref lens 'value) 'rect)
                 (assq-ref (assq-ref lens 'value) 'zoom)
                 (assq-ref (assq-ref lens 'value) 'grid))
           '(pending 70 #(100 50 200 120) 2 50)))
  (check "screenshot rejects malformed crop rect"
         (code (act 'screenshot '((rect . (-1 0 100 100))))) 'invalid-argument)
  (check "screenshot rejects zoom outside 1..4"
         (code (act 'screenshot '((zoom . 5)))) 'invalid-argument)
  ;; Malformed nested payload still gets SHA-256 hashed and conflicts on distinct retry.
  (let* ((req (new-action-request))
         (bad1 (act 'send-input! '((window . 71) (steps . ((type ("nested-secret"))))) req))
         (rid (assq-ref req 'request-id))
         (num ((@@ (minde control) receipt-number) rid))
         (fp (vector-ref (hash-ref (@@ (minde control) %receipts) num) 0))
         (conflict (act 'send-input! '((window . 71) (steps . ((type ("other-secret"))))) req)))
    (check "malformed nested send-input! fingerprint never retains secret"
           (and (string? fp) (string-prefix? "sha256:" fp)
                (not (string-contains fp "nested-secret")))
           #t)
    (check "distinct send-input! arguments on reused request-id conflict"
           (code conflict) 'request-id-conflict))
  (let ((bad-step (act 'send-input!
                       '((window . 71)
                         (steps . ((click 10 20) (bogus 1)))))))
    (check "send-input! rejects unknown step during validation"
           (code bad-step) 'invalid-step)
    (check "send-input! invalid-step reports offending 0-based index"
           (assq-ref (details bad-step) 'step) 1))
  ;; Adaptive wait-quiet validates range and exposes settled + visual-changed.
  (check "send-input! rejects out-of-range wait-quiet"
         (code (act 'send-input! '((window . 71) (focus . #t) (steps . ((click 10 20))) (wait-quiet . 50))))
         'invalid-argument)
  (let* ((quiet-call (act 'send-input!
                          '((window . 71) (focus . #t) (steps . ((click 10 20))) (wait-quiet . #t))))
         (tok (assq-ref (assq-ref quiet-call 'value) 'token)))
    (hash-set! %automation tok '(input-sequence done #f quiet))
    (let* ((done (action-status (assq-ref quiet-call 'request-id)))
           (val (assq-ref done 'value)))
      (check "send-input! wait-quiet reports settled=quiet and visual-changed=#t"
             (list (status done) (assq-ref val 'settled) (assq-ref val 'visual-changed))
             '(applied quiet #t))))
  (let* ((nc-call (act 'send-input!
                       '((window . 71) (focus . #t) (steps . ((click 10 20))) (wait-quiet . 800))))
         (tok (assq-ref (assq-ref nc-call 'value) 'token)))
    (hash-set! %automation tok '(input-sequence done #f no-change
                                  ((completed-steps . 1) (pointer-shape . text) (text-input . enabled))))
    (let* ((done (action-status (assq-ref nc-call 'request-id)))
           (val (assq-ref done 'value)))
      (check "send-input! wait-quiet reports settled=no-change and visual-changed=#f"
             (list (status done) (assq-ref val 'settled) (assq-ref val 'visual-changed))
             '(applied no-change #f))
      (check "send-input! settled receipt propagates pointer-shape and text-input hints"
             (list (assq-ref val 'pointer-shape) (assq-ref val 'text-input))
             '(text enabled))))
  (let* ((cap-fail (act 'send-input!
                        '((window . 71) (focus . #t)
                          (steps . ((click 10 20) (key "Return")))
                          (wait-quiet . #t) (screenshot . focused))))
         (tok (assq-ref (assq-ref cap-fail 'value) 'token)))
    (hash-set! %automation tok '(input-sequence failed #f quiet
                                  ((phase . capture) (reason . capture-failed) (completed-steps . 2))))
    (let* ((failed (action-status (assq-ref cap-fail 'request-id)))
           (det (details failed)))
      (check "send-input! capture failure reports phase, reason, completed-steps, and settled"
             (list (code failed) (assq-ref det 'phase) (assq-ref det 'reason)
                   (assq-ref det 'completed-steps) (assq-ref det 'settled)
                   (assq-ref det 'path) (assq-ref det 'captured-window))
             '(operation-failed capture capture-failed 2 quiet #f #f))
      (check-projection failed)
      (check-true "capture failures discourage replay of completed input"
                  (and (string-contains (assq-ref det 'hint) "already completed")
                       (string-contains (assq-ref det 'hint) "capture separately")))))
  (let* ((grab-fail (act 'send-input!
                         '((window . 71) (focus . #t) (steps . ((click 10 20))))))
         (tok (assq-ref (assq-ref grab-fail 'value) 'token)))
    (hash-set! %automation tok '(input-sequence cancelled #f #f
                                  ((phase . input) (reason . popup-grab) (completed-steps . 0))))
    (let* ((failed (action-status (assq-ref grab-fail 'request-id)))
           (det (details failed)))
      (check "send-input! input cancel reports phase, reason, and completed-steps"
             (list (code failed) (assq-ref det 'phase) (assq-ref det 'reason)
                   (assq-ref det 'completed-steps))
             '(operation-failed input popup-grab 0))
      (check-projection failed)
      (check-true "popup failures point to alternate controls"
                  (and (string-contains (assq-ref det 'hint) "active popup")
                       (string-contains (assq-ref det 'hint) "a11y")))))
  ;; Locked observation and cached replay redact window IDs and UI hints.
  (let* ((ok-call (act 'send-input!
                       '((window . 71) (focus . #t) (steps . ((click 10 20))) (wait-quiet . #t))))
         (req-id (assq-ref ok-call 'request-id))
         (tok (assq-ref (assq-ref ok-call 'value) 'token)))
    (hash-set! %automation tok '(input-sequence done 71 quiet
                                  ((pointer-shape . text) (text-input . enabled))))
    (let ((settled (action-status req-id)))
      (check "unlocked settled receipt includes hints"
             (assq-ref (assq-ref settled 'value) 'pointer-shape) 'text))
    (set! %locked? #t)
    (let* ((replayed (action-status req-id))
           (val (assq-ref replayed 'value)))
      (check "locked cached receipt redacts window IDs and hints"
             (list (assq-ref val 'window) (assq-ref val 'focused-window)
                   (assq-ref val 'captured-window) (assq-ref val 'pointer-shape)
                   (assq-ref val 'text-input))
             '(#f #f #f #f #f)))
    (set! %locked? #f)))

;; Actionable constraints must be visible to JSON callers before any effects.
(define (input-with field value)
  (act 'send-input! (acons field value '((window . 71) (steps . ((click 10 20)))))))
(define (check-constraint reply error-code parameter)
  (check "constraint names the parameter before execution"
         (list (code reply) (assq-ref (details reply) 'parameter)
               (assq-ref (assq-ref reply 'error) 'stage))
         (list error-code parameter 'validation))
  (check-projection reply))

(define (check-invalid-path reply field fragment)
  (check-constraint reply 'invalid-path field)
  (let ((hint (assq-ref (details reply) 'hint)))
    (check-true "path reason explains this rejection"
                (string-contains (assq-ref (details reply) 'reason) fragment))
    (check-true "path hint gives an automatic alternative and a result field"
                (and (string-contains hint "auto-name")
                     (string-contains hint "Copy value.path from the applied receipt.")))
    (check "rejected path never enters the wire receipt"
           (string-contains (control-json reply 'action) "private-name") #f)))
(check-invalid-path (act 'screenshot '((path . "private-name.png"))) 'path "absolute")
(check-invalid-path (input-with 'screenshot "/tmp/minde-control-screenshots/../private-name.png")
                    'screenshot "..")
(check-invalid-path (input-with 'screenshot '(focused . "/tmp/private-name.png"))
                    'screenshot "absolute")
(check-invalid-path (act 'screenshot (list (cons 'path (string-append %screenshot-directory
                                                                    "/private-name" (string #\nul)))))
                    'path "NUL")
(let ((directory %screenshot-directory))
  (set! %screenshot-directory #f)
  (check-invalid-path (act 'screenshot '()) 'path "unavailable")
  (check-invalid-path (input-with 'screenshot 'focused) 'screenshot "unavailable")
  (set! %screenshot-directory directory))

(for-each
 (lambda (reply)
   (check-constraint reply 'invalid-argument 'grid)
   (check "grid explains the default and range" (assq-ref (details reply) 'reason)
          "grid must be #f, #t (100 px), or an integer 25..400"))
 (list (act 'screenshot '((grid . 24)))
       (act 'send-input! '((window . 71) (steps . ((click 10 20))) (screenshot . #t) (grid . 401)))))
(let ((before %seq-calls))
  (for-each
   (lambda (grid)
     (let ((reply (act 'send-input!
                       (acons 'grid grid '((window . 70) (focus . #t) (steps . ((click 10 20)))
                                           (screenshot . #f))))))
       (check-constraint reply 'invalid-argument 'grid)
       (check "grid without capture fails before focusing or sending input"
              (list (assq-ref (details reply) 'reason)
                    (assq-ref (assq-ref reply 'error) 'effects-may-have-occurred)
                    (focused-window-id) (eq? %seq-calls before))
              '("grid requires screenshot to be enabled" #f 71 #t))))
   '(#t 100 401))
  (check "grid with omitted screenshot is also rejected"
         (code (input-with 'grid 25)) 'invalid-argument)
  (let ((reply (input-with 'grid #f)))
    (check "input without a screenshot accepts a disabled grid"
           (list (status reply) (assq 'path (assq-ref reply 'value))) '(pending #f))))
(let ((reply (input-with 'screenshot '(focused "private-name"))))
  (check-constraint reply 'invalid-argument 'screenshot)
  (check "screenshot lists accepted forms" (assq-ref (details reply) 'reason)
         "screenshot must be #f, #t, focused, a path string, or (focused . path)"))
(for-each
 (lambda (rect)
   (let* ((reply (act 'screenshot (list (cons 'rect rect))))
          (reason (assq-ref (details reply) 'reason)))
     (check-constraint reply 'invalid-argument 'rect)
     (check-true "crop explains both coordinate and dimension bounds"
                 (and (string-contains reason "0..32768") (string-contains reason "1..8192")))))
 '((0 32769 10 10) (0 0 8193 10)))

;; Redaction applies to the first response as well as a status lookup or retry.
;; Locking must not destroy the original receipt.
(create-dynamic-group-in-background! "private-dynamic")
(for-each
 (lambda (sample)
   (let* ((name (car sample)) (args (cadr sample)) (request (new-action-request))
          (reply (act name args request)) (det (details reply)))
     (check "target failure retains its code" (code reply) (caddr sample))
     (check "target validation rejects before effects"
            (list (assq-ref (assq-ref reply 'error) 'stage)
                  (assq-ref (assq-ref reply 'error) 'effects-may-have-occurred))
            '(validation #f))
     (check-projection reply)
     (check-true "target failure identifies the target and cause"
                 (and (assq-ref det 'reason)
                      (every (lambda (entry) (member entry det)) (cadddr sample))))
     (check-true "target hint points to a fresh query"
                 (string-contains (assq-ref det 'hint) "mindectl query"))
     (set! %locked? #t)
     (for-each
      (lambda (locked)
        (check "locked target failure keeps only recovery information"
               (map car (details locked)) '(reason hint))
        (check "locked diagnostics cannot interpolate the target"
               (string-contains (control-json locked 'action) "private-") #f))
      (list (action-status (assq-ref request 'request-id)) (act name args request)
            (act name args)))
     (set! %locked? #f)
     (check "unlock restores the original receipt"
            (details (action-status (assq-ref request 'request-id))) det)))
 '((focus-window! ((window . 999)) unknown-window ((window . 999)))
   (switch-group! ((group . "private-group")) unknown-group ((group . "private-group")))
   (split-frame! ((group . "I") (head . 99) (frame . 0) (direction . vertical))
     unknown-frame ((group . "I") (head . 99) (frame . 0) (frame-count . 0)))
   (split-frame! ((group . "I") (head . 0) (frame . 99) (direction . vertical))
     unknown-frame ((group . "I") (head . 0) (frame . 99) (frame-count . 2)))
   (split-frame! ((group . "private-dynamic") (head . 0) (frame . 0) (direction . horizontal))
     dynamic-layout ((group . "private-dynamic") (head . 0) (frame . 0)))
   (apply-layout! ((group . "I") (head . 0) (layout . "private-layout"))
     unknown-layout ((group . "I") (head . 0) (layout . "private-layout")))
   (resize-frame-width! ((group . "private-group") (head . 0) (frame . 0) (width . 600))
     unknown-group ((group . "private-group")))
   (resize-frame-width! ((group . "I") (head . 99) (frame . 0) (width . 600))
     unknown-frame ((group . "I") (head . 99) (frame . 0) (frame-count . 0)))
   (resize-frame-width! ((group . "I") (head . 0) (frame . 99) (width . 600))
     unknown-frame ((group . "I") (head . 0) (frame . 99) (frame-count . 2)))
   (resize-frame-width! ((group . "private-dynamic") (head . 0) (frame . 0) (width . 600))
     dynamic-layout ((group . "private-dynamic") (head . 0) (frame . 0)))
   (resize-frame-width! ((group . "I") (head . 0) (frame . 0) (width . 9999))
     target-unavailable ((group . "I") (head . 0) (frame . 0) (width . 9999)))))

(let* ((path "/tmp/minde-control-screenshots/private-name.png")
       (shot (cons 'focused path))
       (reply (input-with 'screenshot shot)))
  (check "focused path reaches the input primitive unchanged" (car (cadddr (car %seq-calls))) shot)
  (check "pending input receipt exposes only the resolved screenshot name"
         (assq-ref (assq-ref reply 'value) 'path) path)
  (hash-set! %automation (assq-ref (assq-ref reply 'value) 'token) '(input-sequence done 71))
  (let* ((done (action-status (assq-ref reply 'request-id))) (value (assq-ref done 'value)))
    (check "applied input receipt exposes the captured path"
           (list (status done) (assq-ref value 'path)) (list 'applied path))
    (check-projection done value))
  (set! %checked-shot-mode 'exists)
  (let ((exists (act 'screenshot (list (cons 'path path)))))
    (set! %checked-shot-mode 'ok)
    (set! %locked? #t)
    (for-each (lambda (receipt)
                (check "locked replay hides explicit paths in both errors and values"
                       (string-contains (control-json (action-status (assq-ref receipt 'request-id))
                                                      'action)
                                        "private-name") #f))
              (list reply exists))
    (set! %locked? #f)))

(for-each
 (lambda (locked-first?)
   (let* ((call (act 'send-input! '((window . 71) (steps . ((click 10 20) (key "Return"))))))
          (id (assq-ref call 'request-id))
          (token (assq-ref (assq-ref call 'value) 'token)))
     ;; A repeated field cannot hide the named JSON details or replace the hint.
     (hash-set! %automation token
                '(input-sequence cancelled #f #f
                  ((phase . input) (reason . focus-changed) (completed-steps . 1)
                   (reason . popup-grab) (hint . "private-name"))))
     (set! %locked? locked-first?)
     (let* ((reply (action-status id)) (det (details reply)) (hint (assq-ref det 'hint)))
       (check-projection reply)
       (check "focus change preserves progress"
              (list (code reply) (assq-ref det 'reason) (assq-ref det 'completed-steps)
                    (assq-ref det 'focused-window))
              (list 'operation-failed 'focus-changed 1 (and (not locked-first?) 71)))
       (check-true "focus change advises resuming only unfinished steps"
                   (every (lambda (part) (string-contains hint part))
                          '("completed-steps" "focused-window" "remaining")))
       (set! %locked? #t)
       (let ((locked (action-status id)))
         (check-projection locked)
         (check "locked input failure keeps only safe progress and guidance"
                (map car (details locked)) '(operation status phase reason completed-steps hint))
         (check "lock-safe hint survives replay" (assq-ref (details locked) 'hint) hint)
         (check "untrusted diagnostic text is discarded"
                (string-contains (control-json locked 'action) "private-name") #f)))
     (set! %locked? #f)))
 '(#f #t))

(let ((summary (command-summary (command-ref 'send-input!))))
  (check-true "typed help gives sleep limits and focused capture eligibility"
              (every (lambda (part) (string-contains summary part))
                     '("(sleep 0..2000)" "10000 ms total" "same-app" "dialog"))))

;; Typed desktop queries may have been stored before the session locked.
;; A status lookup or idempotent retry must hide their cached titles too.
(for-each
 (lambda (action)
   (let* ((request (new-action-request))
          (id (assq-ref request 'request-id))
          (original (assq-ref (act action '() request) 'value))
          (windows (assq-ref original 'windows)))
     (check-true "pre-lock receipt contains window metadata"
                 (any (lambda (w) (and (assq 'title w) (assq 'app-id w)))
                      (vector->list windows)))
     (set! %locked? #t)
     (for-each
      (lambda (reply)
        (let ((value (assq-ref reply 'value)))
          (check "locked replay retains the window count"
                 (vector-length (assq-ref value 'windows)) (vector-length windows))
          (check-true "locked replay strips cached window titles and app IDs"
                      (every (lambda (w) (not (or (assq 'title w) (assq 'app-id w))))
                             (vector->list (assq-ref value 'windows))))
          (when (eq? action 'desktop-snapshot)
            (check "replayed desktop identifies forced redaction"
                   (assq-ref value 'redacted) #t))))
      (list (action-status id) (act action '() request)))
     (set! %locked? #f)
     (check "redacting a cached snapshot does not edit the stored receipt"
            (assq-ref (action-status id) 'value) original)))
 '(windows desktop-snapshot))

(format #t "control-test: ~a checks, ~a failures~%" checks failures)
(unless (zero? failures) (exit 1))
