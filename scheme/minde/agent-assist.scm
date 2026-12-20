;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Local helper modes. All application I/O happens in the client.

(define-module (minde agent-assist)
  #:use-module (ice-9 match)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-13)
  #:use-module (srfi srfi-14)
  #:use-module (minde assistance-policy)
  #:use-module ((minde control-client) #:select (read-one-datum))
  #:export (assist guarded-selector guide-request))

(define (fail code) (throw 'agent-error code))
(define (guide-request call op . args) (call "guide" op (format #f "~s" args)))
(define (generation state)
  (let ((n (assoc-ref state "generation")))
    (if (and (exact-integer? n) (>= n 0)) n (fail "unsupported-mode-policy"))))

(define (guarded-selector call)
  ;; Take the generation before asking any classifier. Check again in the
  ;; same compositor turn as dispatch, including after a start-stop cycle.
  (let* ((state (guide-request call "assist-status")) (epoch (generation state)))
    (unless (equal? (assoc-ref state "status") "idle") (fail "mode-busy"))
    (lambda args
      (match args
        (("call" name datum "--session" session "--revision" revision "--request-id" receipt)
         (guide-request call "assist-select" epoch session (string->number revision)
                        receipt name (read-one-datum datum)))
        (("guide" "choose" datum)
         (apply guide-request call "assist-choose" epoch (read-one-datum datum)))
        (("call" . _) (fail "invalid-selector-action"))
        (_ (apply call args))))))

(define (mapping reply)
  (let* ((m (assoc-ref (assoc-ref reply "result") "mapping"))
         (bounds (assoc-ref m "bounds")))
    (and (equal? (assoc-ref m "status") "verified")
         (equal? (assoc-ref bounds "space") "logical")
         (cons (assoc-ref m "geometry-revision")
               (map (lambda (k) (assoc-ref bounds k)) '("x" "y" "width" "height"))))))

(define (widget call id fields op . options)
  (match fields
    ((role name scope _)
     (let ((reply (apply call "a11y" op (number->string id)
                         (append (list (string-append "--role=" role) (string-append "--name=" name))
                                 (if scope (list (string-append "--within-name=" scope)) '())
                                 options))))
       (unless (eq? #t (assoc-ref reply "ok"))
         (fail (or (assoc-ref reply "error") "application-unavailable")))
       reply))))

(define (named! call permit id action fields)
  (let* ((value (last fields))
         (reply (apply widget call id fields action "--permit" permit
                       (if value (list (string-append "--value=" value)) '()))))
    (unless (eq? #t (assoc-ref reply "result")) (fail "application-declined"))
    (if value
        (let ((readback (assoc-ref (widget call id fields "inspect") "result")))
          (unless (and (eq? #f (assoc-ref readback "text_truncated"))
                       (equal? value (assoc-ref readback "text")))
            (fail "readback-failed"))
          "verified")
        "accepted")))

(define (wait-for state next expired? cancel)
  (let loop ((current state))
    (cond
     ((not (member (assoc-ref current "status") '("waiting" "running"))) current)
     ((expired?) (cancel) (fail "timeout"))
     (else (usleep 50000) (loop (next))))))

(define (dispatch call mode id action fields start expired?)
  (let* ((permit (assoc-ref start "permit"))
         (poll (lambda () (guide-request call "assist-status" permit)))
         (release (lambda () (guide-request call "assist-stop" permit)))
         (keep? #f))
    (unless (and (string? permit) (equal? (assoc-ref start "mode") mode)
                 (equal? (assoc-ref start "action") action) (eqv? (assoc-ref start "target") id))
      (fail "invalid-permit"))
    (dynamic-wind
      (const #t)
      (lambda ()
        (let* ((shown (wait-for (poll) poll expired? release))
               ;; Leave time to read the takeover indicator and intervene
               ;; before the very first key. Recheck after this delay.
               (current (if (and (equal? mode "control")
                                 (equal? (assoc-ref shown "status") "ready"))
                            (begin (usleep 350000) (poll)) shown))
               (status (assoc-ref current "status"))
               (outcome
                (cond
                 ((not (equal? status "ready")) (if (equal? status "stopped") status (fail "not-ready")))
                 ((expired?) (fail "timeout"))
                 ((equal? mode "guide") (set! keep? #t) "shown")
                 ((member action '("type" "move"))
                  (let* ((result (wait-for (guide-request call "assist-step" permit) poll expired? release))
                         (state (assoc-ref result "status")))
                    (if (member state '("done" "stopped")) state (fail "input-unavailable"))))
                 (else (named! call permit id action fields)))))
          (list (cons "status" outcome) (cons "mode" mode) (cons "target" id)
                (cons "action" action))))
      (lambda () (unless keep? (release))))))

(define (deadline seconds)
  (let ((end (+ (get-internal-real-time) (* seconds internal-time-units-per-second))))
    (lambda () (>= (get-internal-real-time) end))))

(define (assist call action options allowed execute? timeout)
  (define (option name) (assoc-ref options name))
  (let* ((mode (or (option "--mode") "guide"))
         (raw (option "--window"))
         (id (and raw (string-every char-set:digit raw) (string->number raw)))
         (takeover? (option "--take-over"))
         (role (or (option "--role")
                   (match action ("click" "push-button") ("set-text" "text") (_ #f))))
         (fields (list role (option "--name") (option "--within-name") (option "--value")))
         (expired? (deadline timeout)))
    (unless (and (exact-integer? id) (>= id 0)) (fail "window-id-required"))
    (unless (assistant-request? mode action fields takeover?) (fail "unsupported-mode-action"))
    (when (and (or execute? (pair? allowed)) (not (member action allowed)))
      (fail "execution-not-authorized"))
    (if (not execute?)
        (list '("status" . "dry-run") (cons "mode" mode) (cons "target" id) (cons "action" action))
        (let* ((epoch (generation (guide-request call "assist-status")))
               (desktop (call "query" "desktop"))
               (session (assoc-ref desktop "session")) (rev (assoc-ref desktop "revision")))
          (unless (and (string? session) (exact-integer? rev)
                       (eq? #f (assoc-ref desktop "redacted"))
                       (vector? (assoc-ref desktop "windows"))
                       (any (lambda (w) (eqv? id (assoc-ref w "id")))
                            (vector->list (assoc-ref desktop "windows")))) (fail "target-unavailable"))
          (let* ((box (and (or (member mode '("guide" "preview")) (equal? action "move"))
                           (mapping (widget call id fields "locate"))))
                 (request (if (expired?) (fail "timeout")
                              (guide-request call "assist-start" epoch session rev mode id action
                                             fields box takeover?)))
                 (token (assoc-ref request "token"))
                 ;; The human confirmation period starts at display, after
                 ;; discovery. A slow widget lookup must not shorten it.
                 (start (wait-for request
                                  (lambda () (guide-request call "answer" session token)) (deadline 16)
                                  (lambda () (guide-request call "cancel" session token)))))
            (match (assoc-ref start "status")
              ("started" (dispatch call mode id action fields start (deadline 20)))
              ((or "cancelled" "stale-state" "timeout") start)
              (reason (fail (or reason "invalid-response")))))))))
