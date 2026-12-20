;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Local command dispatch. One confirmed resize can authorize another
;;; step on the same live frame. It never authorizes input to a client.

(define-module (minde voice)
  #:use-module (ice-9 match)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:use-module (minde commands)
  #:use-module (minde control)
  #:use-module (minde compositor frames)
  #:use-module (minde compositor model)
  #:use-module (minde compositor revision)
  #:use-module (minde compositor rust)
  #:use-module (minde groups)
  #:use-module (minde voice-commands)
  #:export (voice! acknowledge-voice! clear-voice!))

(define (result status . fields) (acons 'status status fields))
(define (abstain reason) (result 'abstained (cons 'reason reason)))
(define (clock-ms) (quotient (* 1000 (get-internal-real-time)) internal-time-units-per-second))
(define %lifetime 20000)

;; A client may supply the same utterance ID across reconnects. Bound
;; memory like the action receipt cache. Stopping clears the permission
;; to continue, never the record of an already delivered utterance.
(define %seen '())
(define (remember! id)
  (when id
    (set! %seen (cons (string-copy id) (take %seen (min 255 (length %seen)))))))

(define-record-type <step>
  (make-step action frame window policy deadline settle)
  step?
  (action step-action)
  (frame step-frame)
  (window step-window)
  (policy step-policy)
  (deadline step-deadline)
  (settle step-settle set-step-settle!)
  (revision step-revision set-step-revision!))

(define %last #f)
(define (clear-voice!) (set! %last #f))

(define (same-target? step snapshot)
  (let ((action (step-action step)))
    (and (< (clock-ms) (step-deadline step))
         (not (assq-ref snapshot 'redacted))
         (equal? (assq-ref action 'session) (assq-ref snapshot 'session))
         (= (step-policy step) (policy-revision))
         (eq? (step-frame step) (current-frame))
         (eqv? (step-window step) (focused-window-id))
         (= (frame-w (current-frame)) (assq-ref (assq-ref action 'value) 'width))
         (equal? action (action-status (assq-ref action 'request-id))))))

(define (frame-widths)
  (filter-map (lambda (frame)
                (let* ((id (frame-current-window frame))
                       (rect (and id (rust-call-if-bound 'wm-window-geometry id))))
                  (and rect (list id (frame-w frame) (caddr rect)))))
              (frame-leaves (current-tree))))

(define (settlement-check widths snapshot)
  ;; A Wayland configure can move the client now and change its committed
  ;; width later. Account for every affected client before arming another
  ;; step. Some clients already have their new size at dispatch time.
  (let* ((epoch (rust-call-if-bound 'wm-geometry-revision))
         (revision (assq-ref snapshot 'revision))
         (outputs (assq-ref snapshot 'outputs))
         (expected
          (filter-map
           (lambda (frame)
             (let* ((id (frame-current-window frame))
                    (old (and id (assv id widths))))
               (and old (not (= (cadr old) (frame-w frame)))
                    (list id (- (frame-w frame) (cadr old)) (caddr old)
                          (rust-call-if-bound 'wm-window-geometry id)))))
           (frame-leaves (current-tree)))))
    (lambda (now)
      (let ((delta (and epoch (- (rust-call 'wm-geometry-revision) epoch))))
        (and (equal? outputs (assq-ref now 'outputs))
             (or (= revision (assq-ref now 'revision)) (and delta (positive? delta)))
             (let loop ((rest expected) (changes 0) (pending? #f))
               (match rest
                 (() (and (or (not delta) (= changes delta)) (if pending? 'pending 'ready)))
                 (((id diff original (x y w h)) . tail)
                  (match (rust-call-if-bound 'wm-window-geometry id)
                    ((nx ny nw nh)
                     (and (= x nx) (= y ny) (= h nh)
                          (or (= original nw) (positive? (* diff (- nw original))))
                          (loop tail (if (= w nw) changes (1+ changes))
                                (or pending? (= original nw)))))
                    (_ #f)))
                 (_ #f))))))))


(define (remember-step! action widths later)
  (let ((step (make-step action (current-frame) (focused-window-id) (policy-revision)
                         (+ (clock-ms) %lifetime) (settlement-check widths (desktop-snapshot)))))
    (set-step-revision! step #f)
    (set! %last step)
    (later %lifetime (lambda () (when (eq? step %last) (clear-voice!))))))

(define (acknowledge-voice! session request)
  ;; A lost action reply must never seed a "repeat". Only a client that
  ;; received and checked that particular successful result gets here.
  (let ((step %last) (snapshot (desktop-snapshot)))
    (cond
     ((not (and step (step-settle step) (equal? session (assq-ref snapshot 'session))
                (equal? request (assq-ref (step-action step) 'request-id))))
      (abstain 'no-context))
     (else
      (case (and (same-target? step snapshot) ((step-settle step) snapshot))
        ((pending) (result 'pending))
        ((ready)
         (set-step-settle! step #f)
         (set-step-revision! step (assq-ref snapshot 'revision))
         (result 'ready (cons 'revision (step-revision step))))
        (else (clear-voice!) (abstain 'stale-state)))))))

(define (registered? name)
  ;; A reloaded user command using a familiar name is not an alias.
  (let ((cmd (command-ref name)))
    (and cmd (command-typed? cmd)
         (case name
           ((focus-window!) (eq? (command-procedure cmd) (@@ (minde control) focus-target!)))
           ((resize-frame-width!)
            (eq? (command-procedure cmd) (@@ (minde control) resize-width-target!)))
           (else #f)))))

(define (next-target)
  (let* ((ids (all-window-ids)) (current (focused-window-id)) (tail (memv current ids))
         (next (and (pair? ids) (if (and tail (pair? (cdr tail))) (cadr tail) (car ids)))))
    (if (and next (not (eqv? next current)))
        (list (cons 'window next))
        (abstain 'no-next-window))))

(define (editor-target snapshot)
  (match (filter-map
          (lambda (w)
            (and (any (lambda (key)
                        (let ((s (assq-ref w key))) (and (string? s) (string-ci=? s "editor"))))
                      '(title app-id))
                 (assq-ref w 'id)))
          (vector->list (assq-ref snapshot 'windows)))
    (() (abstain 'no-match))
    ((id) (list (cons 'window id)))
    (_ (abstain 'ambiguous))))

(define (width-target previous undo?)
  (let* ((name (current-group-name)) (head (current-head-id))
         (index (and (current-tree)
                     (list-index (lambda (f) (eq? f (current-frame))) (frame-leaves (current-tree)))))
         (width (and undo? (assq-ref (assq-ref (step-action previous) 'value) 'before)))
         (plan (and index ((@@ (minde control) selected-width-plan) name head index width))))
    (if plan
        (list (cons 'group name) (cons 'head head) (cons 'frame index)
              (cons 'width (car plan)))
        (abstain 'no-width-step))))

(define (resolve intent previous snapshot)
  (case intent
    ((next) (next-target))
    ((editor) (editor-target snapshot))
    ((wider) (width-target #f #f))
    ((repeat back)
     (cond
      ((or (not previous) (not (step-revision previous))) (abstain 'clarify))
      ((not (and (eqv? (step-revision previous) (assq-ref snapshot 'revision))
                 (same-target? previous snapshot))) (abstain 'stale-state))
      (else (width-target previous (eq? intent 'back)))))
    (else (abstain 'unknown-phrase))))

(define (dispatch intent name arguments session revision request later)
  (let* ((widths (and (memq intent '(wider repeat)) (frame-widths)))
         (answer (perform-action! name arguments #:session session #:if-revision revision
                                  #:request-id request))
         (status (assq-ref answer 'status))
         (value (assq-ref answer 'value)))
    (if (eq? status 'applied)
        (begin
          (when widths (remember-step! answer widths later))
          (append (result 'applied (cons 'action name) (cons 'request-id request)
                          (cons 'session session) (cons 'revision (assq-ref answer 'revision))
                          (cons 'confirm-resize (and widths #t))) value))
        (result 'error (cons 'request-id request) (cons 'session session)
                (cons 'reason (or (and (assq-ref answer 'error)
                                       (assq-ref (assq-ref answer 'error) 'code))
                                  'outcome-unknown))))))

(define (voice! session revision intent authorized request utterance later)
  (let* ((snapshot (desktop-snapshot)) (name (voice-action intent)) (previous %last))
    (cond
     ((and request (not (utterance-id? utterance))) (abstain 'utterance-required))
     ((not (and name (eq? name authorized) (registered? name))) (abstain 'disallowed-action))
     ((or (not (equal? session (assq-ref snapshot 'session)))
          (assq-ref snapshot 'redacted)
          (not (eqv? revision (assq-ref snapshot 'revision))))
      (abstain 'stale-state))
     ((and utterance (member utterance %seen)) (abstain 'duplicate))
     ((and request (not (eq? 'ready (assq-ref (action-status request) 'status))))
      (abstain 'invalid-request-id))
     (else
      (when request (remember! utterance) (clear-voice!))
      (let ((args (resolve intent previous snapshot)))
        (cond ((assq-ref args 'status) args)
              ((not request) (append (result 'dry-run (cons 'action name)) args))
              (else (dispatch intent name args session revision request later))))))))
