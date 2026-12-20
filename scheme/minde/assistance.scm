;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; A single expiring helper request, bound to one window and operation.
;;; AT-SPI is always invoked by the client outside the compositor thread.

(define-module (minde assistance)
  #:use-module (ice-9 match)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:use-module (srfi srfi-13)
  #:use-module (minde assistance-policy)
  #:use-module (minde compositor frames)
  #:use-module (minde compositor rust)
  #:use-module (minde control)
  #:export (assistant-active? assistant-start! assistant-stop! assistant-status assistant-banner
            assistant-step! assistant-claim!))

(define-record-type <run>
  (make-run session revision handle permit mode target action selector mapping)
  run?
  (session run-session) (revision run-revision)
  (handle run-handle) (permit run-permit)
  (mode run-mode) (target run-target) (action run-action)
  (selector run-selector) (mapping run-mapping)
  (spent? spent? mark-spent!))

(define %active #f)
(define (result status . fields) (acons 'status status fields))
(define (target snapshot id)
  (and (not (assq-ref snapshot 'redacted))
       (find (lambda (w) (eqv? (assq-ref w 'id) id))
             (vector->list (assq-ref snapshot 'windows)))))

(define* (assistant-stop! #:optional permit)
  (if (and %active (or (not permit) (equal? permit (run-permit %active))))
      (let ((handle (run-handle %active)))
        (set! %active #f)
        (rust-call 'wm-dismiss-hints handle)
        (result 'stopped))
      (result 'idle)))

(define (live? run)
  (and (rust-call 'wm-hints-active? (run-handle run))
       (or (not (run-mapping run)) (valid-map? (run-mapping run)))
       (let* ((snapshot (desktop-snapshot))
              (w (target snapshot (run-target run))))
         (and w (equal? (assq-ref snapshot 'session) (run-session run))
              ;; The user can keep working elsewhere in Background mode.
              (or (equal? "background" (run-mode run))
                  (and (assq-ref w 'visible)
                       (eqv? (assq-ref snapshot 'revision) (run-revision run))))
              (or (not (equal? "control" (run-mode run)))
                  (and (assq-ref w 'focused)
                       (not (eq? 'stopped (rust-call 'wm-takeover-status (run-handle run))))))))))

(define (assistant-active?)
  (when (and %active (not (live? %active))) (assistant-stop!))
  (and %active #t))

(define (watch! run later)
  (when (and (eq? run %active) (assistant-active?))
    (later 150 (lambda () (watch! run later)))))

(define (phase run)
  (cond ((spent? run) 'spent)
        ((equal? (run-mode run) "control")
         (rust-call 'wm-takeover-status (run-handle run)))
        ((rust-call 'wm-hints-shown? (run-handle run)) 'ready)
        (else 'waiting)))

(define* (assistant-status #:optional permit)
  (if (and (assistant-active?) (or (not permit) (equal? permit (run-permit %active))))
      (result (phase %active) (cons 'mode (run-mode %active)) (cons 'target (run-target %active))
              (cons 'action (run-action %active)) (cons 'handle (run-handle %active)))
      (result (if permit 'stopped 'idle))))

(define (valid-map? mapping)
  (match mapping
    (((? exact-integer? epoch) (? exact-integer?) (? exact-integer?)
      (? exact-integer? w) (? exact-integer? h))
     (and (>= epoch 0) (>= w 3) (>= h 3)
          (eqv? epoch (rust-call-if-bound 'wm-geometry-revision))))
    (_ #f)))

(define (describe mode id action fields)
  (match fields
    ((_ name scope _)
     (format #f "~a   #~a   ~a~a~a~a"
             (string-titlecase mode) id action
             (if scope (string-append "  " scope " /") "")
             (if name (string-append "  " name) "")
             (if (equal? mode "control") "   Any input stops" "")))))

(define (assistant-banner description)
  ;; Mark a strip on the user's output, never switch to a hidden target.
  (match (assv (current-head-id) (heads))
    ((_ x y w h)
     (let ((width (min 560 w)) (height (if (> (string-length description) 60) 190 100)))
       (list (list #f (+ x (quotient (- w width) 2)) y width (min height h) description))))
    (_ '())))

(define (marks id description mapping)
  (if mapping
      (list (append (list id) (cdr mapping) (list description)))
      (assistant-banner description)))

(define (activate! session revision mode id action selector mapping rows later)
  (let ((handle (rust-call 'wm-show-hints rows (if (equal? mode "preview") 4000 20000) #f)))
    (cond
     ((not handle) (result 'unavailable))
     ((and (equal? mode "control") (not (rust-call 'wm-begin-takeover handle id)))
      (rust-call 'wm-dismiss-hints handle)
      (result 'unavailable))
     (else
      (let* ((permit (format #f "~a:~a" session handle))
             (run (make-run session revision handle permit mode id action selector mapping)))
        (mark-spent! run #f)
        (set! %active run)
        (watch! run later)
        (if (eq? %active run)
            (result 'started (cons 'permit permit) (cons 'handle handle)
                    (cons 'mode mode) (cons 'action action) (cons 'target id))
            (result 'stale-state)))))))

(define (assistant-start! args prepare! ask later)
  (match args
    (((? string? session) (? exact-integer? revision) mode (? exact-integer? id)
      action selector mapping takeover?)
     (let* ((snapshot (desktop-snapshot)) (w (target snapshot id)))
       (cond
        ((not (assistant-request? mode action selector takeover?)) (result 'not-authorized))
        ((not (and w (equal? session (assq-ref snapshot 'session))
                   (eqv? revision (assq-ref snapshot 'revision))))
         (result 'stale-state))
        ((or (and (not (equal? mode "background")) (not (assq-ref w 'visible)))
             (and takeover? (not (assq-ref w 'focused)))
             (and mapping (not (valid-map? mapping)))
             (and (equal? action "move") (not mapping)))
         (result 'unavailable))
        ((not (prepare!)) (result 'busy))
        (else
         (let* ((label (describe mode id action selector))
                (rows (marks id label mapping))
                (start (lambda ()
                         (activate! session revision mode id action selector mapping rows later))))
           (if (equal? mode "preview")
               (ask session revision rows 15000
                    (string-append label "   Enter to confirm, Esc to cancel ")
                    (lambda (line) (if (string-null? line) (start) (result 'cancelled)))
                    #:kind 'widget #:draft id)
               (start)))))))
    (_ (result 'invalid-arguments))))

(define (assistant-step! permit)
  (if (and (assistant-active?) (equal? permit (run-permit %active))
           (equal? (run-mode %active) "control") (eq? (phase %active) 'ready))
      (let ((handle (run-handle %active)))
        (if (match (run-action %active)
              ("type" (rust-call 'wm-takeover-type handle (last (run-selector %active))))
              ("move" (match (run-mapping %active)
                        ((epoch x y w h)
                         (rust-call 'wm-takeover-move handle epoch
                                    (+ x (quotient w 2)) (+ y (quotient h 2))))))
              (_ #f))
            (assistant-status permit)
            (result 'unavailable)))
      (result 'not-authorized)))

(define (assistant-claim! args)
  ;; Called after the live widget search, before DoAction or SetTextContents.
  ;; A lost reply consumes the permit. Keep the indicator until the call
  ;; returns, or at most until its deadline if the client disappears.
  (if (and (assistant-active?) (eq? 'ready (phase %active))
           (member (run-mode %active) '("background" "control" "preview"))
           (member (run-action %active) '("click" "set-text"))
           (equal? args (append (list (run-permit %active) (run-target %active)
                                      (run-action %active)) (run-selector %active))))
      (begin (mark-spent! %active #t) (result 'granted))
      (result 'not-authorized)))
