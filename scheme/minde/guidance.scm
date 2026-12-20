;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; A prompt owns one expiring set of hints and one immutable snapshot.
;;; The client supplies IDs, never code, predicates or keyboard bindings.

(define-module (minde guidance)
  #:use-module (ice-9 match)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:use-module (srfi srfi-13)
  #:use-module (minde compositor rust)
  #:use-module (minde compositor proposal)
  #:use-module (minde control)
  #:use-module (minde assistance)
  #:use-module (minde assistance-policy)
  #:use-module (minde hooks)
  #:use-module (minde pointing)
  #:use-module (minde teaching)
  #:use-module (minde voice)
  #:use-module (minde voice-commands)
  #:use-module (minde ui prompt)
  #:export (guidance!))

(define %idle? (const #f))
(define %run-after #f)

(define* (configure-guidance! #:key run-after idle?)
  (set! %idle? idle?)
  (set! %run-after run-after))

(define (now-ms)
  (quotient (* 1000 (get-internal-real-time)) internal-time-units-per-second))

(define (natural? x) (and (exact-integer? x) (>= x 0)))
(define (duration? x) (and (natural? x) (<= 1 x 60000)))

(define (result status . fields) (acons 'status status fields))

(define (same-state? snapshot session revision)
  (and (not (assq-ref snapshot 'redacted))
       (equal? (assq-ref snapshot 'session) session)
       (eqv? (assq-ref snapshot 'revision) revision)))

(define-record-type <question>
  (make-question session revision token handle deadline submit kind draft feedback)
  question?
  (session question-session)
  (revision question-revision)
  ;; During collection the client keeps its ticket as F8 replaces marks.
  ;; Each actual proposal, including a correction, gets a fresh ticket.
  (token question-token)
  (handle question-handle set-question-handle!)
  (deadline question-deadline)
  (submit question-submit)
  (kind question-kind)
  (draft question-draft set-question-draft!)
  (feedback question-feedback set-question-feedback!))

(define %question #f)
(define %generation 0)
;; Retain only the most recent answer. A slow client can lose its answer but
;; can never accept a result from a different question or compositor.
(define %answer #f)

(define (reply q value)
  (acons 'session (question-session q)
         (acons 'token (question-token q) value)))

(define (finish! q value)
  (when (eq? q %question)
    (set! %question #f)
    (set! %answer (reply q value))
    (rust-call 'wm-dismiss-hints (question-handle q))
    (when (input-owned? (question-submit q)) (input-abort!))))

(define (invalid-reason q)
  (cond ((>= (now-ms) (question-deadline q)) 'timeout)
        ((not (and (rust-call 'wm-hints-active? (question-handle q))
                   (same-state? (desktop-snapshot) (question-session q)
                                (question-revision q))))
         'stale-state)
        (else #f)))

(define (refresh! q)
  (when (eq? q %question)
    (cond ((invalid-reason q) => (lambda (why) (finish! q (result why))))
          ((not (input-owned? (question-submit q))) (finish! q (result 'cancelled))))))

(define (watch! q)
  (refresh! q)
  (when (eq? q %question)
    (%run-after 120 (lambda () (watch! q)))))

(define (matches-question? session token)
  (and %question (equal? session (question-session %question))
       (eqv? token (question-token %question))))

(define (show-prompt! q prompt initial)
  (read-one-line prompt (question-submit q) #:history 'guidance #:initial initial
                 #:on-abort (lambda () (finish! q (result 'cancelled))))
  ;; A held gesture or confirmation key must never accept another step.
  (rust-call-if-bound 'wm-set-key-repeat #f))

(define (submit! q text prompt accept)
  (when (eq? q %question)
    (let ((why (invalid-reason q)))
      (cond
       (why (finish! q (result why)))
       ((not (rust-call 'wm-hints-shown? (question-handle q)))
        ;; A key already in flight cannot confirm an unseen replacement.
        ;; Keep the original deadline and require a new key after scanout.
        (show-prompt! q (if (eq? (question-kind q) 'point) (point-prompt q) prompt)
                      text))
       ((or (eq? (question-kind q) 'point)
            (and (eq? (question-kind q) 'pair) (not (string-null? text))))
        ;; read-one-line releases the prompt before invoking this callback.
        (show-prompt! q prompt "")
        (arrange! (question-session q) (question-token q) text))
       (else
        ;; Consume the generation before any action runs user hooks.
        (finish! q (result 'cancelled))
        (set! %answer (reply q (accept text))))))))

(define* (ask! session revision rows ttl prompt accept
               #:key (previous #f) (kind 'choose) (draft #f))
  (define deadline (+ (now-ms) ttl))
  (when %question (refresh! %question))
  (cond
   ((and previous
         (not (and (matches-question? session previous)
                   (or (eq? kind (question-kind %question))
                       (and (eq? kind 'pair) (eq? (question-kind %question) 'point))))))
    (result 'stale-state))
   ((and (not previous) (or %question (assistant-active?) (not (%idle?)))) (result 'busy))
   ((rust-call 'wm-show-hints rows ttl (and previous (question-handle %question)))
    => (lambda (handle)
         (letrec* ((submit (lambda (text) (submit! q text prompt accept)))
                   (q (make-question session revision handle handle deadline submit kind draft #f)))
           ;; A preview can open and close without changing the desktop
           ;; revision. Revoke older work even if the user presses Escape.
           (set! %generation (1+ %generation))
           (clear-voice!)
           (set! %question q)
           (show-prompt! q prompt "")
           (watch! q)
           (reply q (result 'waiting)))))
   (else (result 'unavailable))))

(define (question-result session token)
  (when %question (refresh! %question))
  (cond ((matches-question? session token)
         (if (eq? (question-kind %question) 'point)
             (point-state %question)
             (reply %question (result 'waiting))))
        ((and %answer (equal? session (assq-ref %answer 'session))
              (eqv? token (assq-ref %answer 'token))) %answer)
        (else (result 'stale-state))))

(define (window-before? a b)
  (let ((g (assq-ref a 'geometry)) (h (assq-ref b 'geometry)))
    (or (< (vector-ref g 0) (vector-ref h 0))
        (and (= (vector-ref g 0) (vector-ref h 0))
             (< (vector-ref g 1) (vector-ref h 1))))))

(define (numbered-mark w n)
  (match (assq-ref w 'geometry)
    (#(x y width height)
     (let ((mw (min width 16)) (mh (min height 16)))
       (list (assq-ref w 'id) (+ x (quotient (- width mw) 2))
             (+ y (quotient (- height mh) 4)) mw mh
             (format #f "~a  ~a" n (caption (assq-ref w 'title))))))))

(define (choose! session revision ttl ids)
  (let* ((snapshot (desktop-snapshot))
         (matches (filter (lambda (w) (memv (assq-ref w 'id) ids))
                          (vector->list (assq-ref snapshot 'windows)))))
    (cond
     ((not (same-state? snapshot session revision)) (result 'stale-state))
     ((not (and (= (length matches) (length ids))
                (every (lambda (w) (and (assq-ref w 'visible)
                                        (vector? (assq-ref w 'geometry))))
                       matches)))
      (result 'unavailable))
     (else
      (let* ((ordered (sort matches window-before?))
             (numbers (iota (length ordered) 1))
             (rows (map numbered-mark ordered numbers)))
        (ask! session revision rows ttl "Focus window (number, Enter or Esc) "
              (lambda (line)
                (let ((choice (assoc-ref (map cons (map number->string numbers) ordered)
                                         (string-trim-both line))))
                  (if choice (result 'selected (cons 'window-id (assq-ref choice 'id)))
                      (result 'cancelled))))))))))

(define (cancel! session token)
  (if (matches-question? session token)
      (begin (finish! %question (result 'cancelled)) %answer)
      (result 'stale-state)))

(define (offer! snapshot draft previous kind)
  (let* ((session (assq-ref snapshot 'session))
         (revision (assq-ref snapshot 'revision))
         (prompt (format #f "Preview   Group ~a   Output ~a   ~a   Enter to apply, Esc to cancel "
                         (string-trim-both (caption (assq-ref draft 'group)))
                         (assq-ref draft 'head) (caption (assq-ref draft 'layout))))
         (answer (ask! session revision (proposal-marks draft) 30000 prompt
                       (lambda (text)
                         (if (string-null? text)
                             (confirm-proposal! draft session revision)
                             (result 'cancelled)))
                       #:kind kind #:draft draft #:previous previous)))
    (if (eq? (assq-ref answer 'status) 'waiting)
        (append answer (list (cons 'revision revision)) (alist-delete 'spec draft eq?))
        answer)))

(define* (preview! name #:optional (session #f) (previous #f))
  (let ((snapshot (desktop-snapshot)))
    (cond
     ((assq-ref snapshot 'redacted) (result 'unavailable))
     ((and previous (not (matches-question? session previous))) (result 'stale-state))
     ((preset-proposal name) => (lambda (draft) (offer! snapshot draft previous 'preview)))
     (else (result 'unavailable)))))

(define %first-prompt "Preview   Point at first window and press F8, Esc to cancel ")

(define (point-prompt q)
  (string-append
   (case (question-feedback q)
     ((miss) "No new window here. ")
     ((incomplete) "Pick two windows first. ")
     ((ambiguous) "Unclear request. ")
     (else ""))
   (case (length (question-draft q))
     ((0) %first-prompt)
     ((1) "Preview   Point at a different window and press F8, Esc to cancel ")
     (else "Preview   Which window gets two thirds? 1, 2 or = for equal, then Enter "))))

(define (point-state q)
  (reply q (result (if (question-feedback q) 'clarify 'waiting)
                   (cons 'reason (or (question-feedback q) 'null))
                   (cons 'handle (question-handle q))
                   (cons 'targets (list->vector (map car (question-draft q)))))))

(define (point-start!)
  (let ((snapshot (desktop-snapshot)) (head (manual-head)))
    (if (and head (not (assq-ref snapshot 'redacted)))
        (ask! (assq-ref snapshot 'session) (assq-ref snapshot 'revision)
              (list (append (list #f) (cdr head) (list "Preview   F8")))
              30000 %first-prompt #f #:kind 'point #:draft '())
        (result 'unavailable))))

(define (point! session token)
  (when %question (refresh! %question))
  (if (and (matches-question? session token) (eq? (question-kind %question) 'point))
      (let* ((q %question) (rows (question-draft q))
             (snapshot (desktop-snapshot)) (sample (rust-call 'wm-pointed-window))
             (ttl (- (question-deadline q) (now-ms)))
             (marked?
              (and (positive? ttl)
                   (any (lambda (size)
                          (let* ((row (point-row snapshot rows sample size))
                                 (new (and row (append rows (list row))))
                                 (handle (and new (rust-call 'wm-show-hints new ttl
                                                            (question-handle q)))))
                            (and handle
                                 (begin (set-question-handle! q handle)
                                        (set-question-draft! q new) #t))))
                        '(24 3)))))
        (set-question-feedback! q (and (not marked?) 'miss))
        (show-prompt! q (point-prompt q) "")
        (point-state q))
      (result 'stale-state)))

(define (point-key!)
  (and %question (eq? (question-kind %question) 'point)
       (input-owned? (question-submit %question))
       (begin (point! (question-session %question) (question-token %question)) #t)))

(define (arrange! session token text)
  (when %question (refresh! %question))
  (if (and (matches-question? session token) (memq (question-kind %question) '(point pair)))
      (let* ((q %question) (snapshot (desktop-snapshot))
             (picking? (eq? (question-kind q) 'point))
             (draft (if picking?
                        (pointed-proposal snapshot (question-draft q) text)
                        (reverse-proposal (question-draft q) text))))
        (cond (draft (offer! snapshot draft token 'pair))
              (picking?
               (set-question-feedback! q (if (= (length (question-draft q)) 2)
                                             'ambiguous 'incomplete))
               (show-prompt! q (point-prompt q) "")
               (point-state q))
              (else
               (show-prompt! q "Preview   Type andersrum to swap, Enter to apply, Esc to cancel " "")
               (reply q (result 'clarify)))))
      (result 'stale-state)))

(define (stop-helper!)
  ;; Invalidate even a delayed selector that has not dispatched yet.
  (set! %generation (1+ %generation))
  (clear-voice!)
  (assistant-stop!)
  (when %question (finish! %question (result 'cancelled)))
  (result 'stopped))

(define (begin-helper!)
  (stop-helper!)
  (%idle?))

(add-event-hook! 'session-lock stop-helper!)

(define (mode-status)
  (when %question (refresh! %question))
  (acons 'generation %generation
         (if %question
             (result 'waiting (cons 'mode 'preview)
                     (cons 'action (case (question-kind %question)
                                     ((palette) 'register-command!)
                                     ((widget) 'click) ((choose) 'focus-window!)
                                     ((preview) 'apply-layout!) ((point pair) 'arrange-pair!)
                                     (else (question-kind %question))))
                     (cons 'target (case (question-kind %question)
                                     ((widget palette) (question-draft %question))
                                     ((preview pair) (assq-ref (question-draft %question) 'group))
                                     (else 'null))))
             (assistant-status))))

(define (selector-action! generation session revision request name args)
  (let ((state (mode-status)))
    (if (and (eq? (assq-ref state 'status) 'idle)
             (= generation %generation)
             (not (rust-call 'wm-session-locked?))
             (member name selector-actions))
        (perform-action! (string->symbol name) args #:session session
                         #:if-revision revision #:request-id request)
        (result 'error (cons 'session session) (cons 'request-id request)
                '(error (code . mode-changed) (stage . validation))))))

(define (ask-registration! name summary accept)
  (let ((snapshot (desktop-snapshot)))
    (ask! (assq-ref snapshot 'session) (assq-ref snapshot 'revision)
          (assistant-banner (string-append "Preview   Add to palette   " name))
          15000 (string-append summary "\nEnter to add for this session, Esc to cancel ")
          accept #:kind 'palette #:draft name)))

(define (voice-ready? generation)
  (and (= generation %generation) (not (rust-call 'wm-session-locked?))
       (eq? 'idle (assq-ref (mode-status) 'status)) (%idle?)))

(define (guidance! operation arguments)
  "Handle a bounded local request. Never evaluate text supplied by a caller."
  (match (cons operation arguments)
    (("voice" (? natural? generation) (? string? session) (? natural? revision)
      (? symbol? intent) (? symbol? action) request utterance)
     (cond ((not (and (or (not utterance) (utterance-id? utterance))
                      (or (not request) (string? request)))) (result 'invalid-arguments))
           ((voice-ready? generation)
            (voice! session revision intent action request utterance %run-after))
           (else (result 'abstained '(reason . mode-changed)))))
    (("voice-ack" (? natural? generation) (? string? session) (? string? request))
     (if (voice-ready? generation) (acknowledge-voice! session request)
         (result 'abstained '(reason . mode-changed))))
    (("teach" (? string? text) (? boolean? scheme?))
     (if (rust-call 'wm-session-locked?) (result 'unavailable) (teach text scheme?)))
    (("palette" (? natural? generation) (? string? text) name (? boolean? execute?))
     (cond ((or (not (= generation %generation)) (rust-call 'wm-session-locked?))
            (result 'stale-state))
           ((not (eq? 'idle (assq-ref (mode-status) 'status))) (result 'busy))
           (else (palette-offer! text name execute? ask-registration!))))
    (("assist-status") (mode-status))
    (("assist-status" (? string? permit)) (assistant-status permit))
    (("assist-stop") (stop-helper!))
    (("assist-stop" (? string? permit)) (assistant-stop! permit))
    (("assist-start" (? natural? generation) . args)
     (if (= generation %generation)
         (assistant-start! args begin-helper! ask! %run-after)
         (result 'stale-state)))
    (("assist-step" (? string? permit)) (assistant-step! permit))
    (("assist-choose" (? natural? generation) . args)
     (if (= generation %generation)
         (let ((reply (guidance! "choose" args)))
           (if (eq? (assq-ref reply 'status) 'waiting)
               (acons 'generation %generation reply)
               reply))
         (result 'stale-state)))
    (("assist-claim" . args) (assistant-claim! args))
    (("assist-select" (? natural? generation) (? string? session) (? natural? revision)
      (? string? request) (? string? name) (? list? args))
     (selector-action! generation session revision request name args))
    (("choose" (? string? session) (? natural? revision) (? duration? ttl)
      (? list? ids))
     (if (and (<= 2 (length ids) 32) (every natural? ids))
         (choose! session revision ttl ids)
         (result 'unavailable)))
    (("answer" (? string? session) (? natural? token))
     (question-result session token))
    (("preview" (? string? layout)) (preview! layout))
    (("preview" (? string? layout) (? string? session) (? natural? token))
     (preview! layout session token))
    (("point-start") (point-start!))
    (("point" (? string? session) (? natural? token)) (point! session token))
    (("arrange" (? string? session) (? natural? token) (? string? text))
     (arrange! session token text))
    (("cancel" (? string? session) (? natural? token)) (cancel! session token))
    (_ (result 'invalid-arguments))))
