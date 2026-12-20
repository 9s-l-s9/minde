;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; A prompt owns one expiring set of hints and one immutable snapshot.
;;; The client supplies IDs, never code, predicates or keyboard bindings.

(define-module (minde guidance)
  #:use-module (ice-9 match)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:use-module (srfi srfi-13)
  #:use-module (minde compositor rust)
  #:use-module (minde control)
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

(define (caption text)
  ;; Reserve room for a number and keep untrusted window titles on one line.
  (if (string? text)
      (string-map (lambda (c) (if (char-set-contains? char-set:iso-control c) #\space c))
                  (string-take text (min (string-length text) 40)))
      ""))

(define-record-type <question>
  (make-question session revision handle deadline submit)
  question?
  (session question-session)
  (revision question-revision)
  (handle question-handle)
  (deadline question-deadline)
  (submit question-submit))

(define %question #f)
;; Retain only the most recent answer. A slow client can lose its answer but
;; can never accept a result from a different question or compositor.
(define %answer #f)

(define (reply q value)
  (acons 'session (question-session q)
         (acons 'token (question-handle q) value)))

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

(define (ask! session revision rows ttl prompt accept)
  (define deadline (+ (now-ms) ttl))
  (when %question (refresh! %question))
  (cond
   ((or %question (not (%idle?))) (result 'busy))
   ((rust-call 'wm-show-hints rows ttl)
    => (lambda (handle)
         (letrec* ((submit
                    (lambda (text)
                      (when (eq? q %question)
                        (let ((why (invalid-reason q)))
                          (finish! q (if why (result why) (accept text)))))))
                   (q (make-question session revision handle deadline submit)))
           (set! %question q)
           (read-one-line prompt submit #:history 'guidance
                          #:on-abort (lambda () (finish! q (result 'cancelled))))
           (watch! q)
           (reply q (result 'waiting)))))
   (else (result 'unavailable))))

(define (question-result session token)
  (when %question (refresh! %question))
  (cond ((and %question (equal? session (question-session %question))
              (eqv? token (question-handle %question)))
         (reply %question (result 'waiting)))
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

(define (guidance! operation arguments)
  "Handle a bounded local request. Never evaluate text supplied by a caller."
  (match (cons operation arguments)
    (("choose" (? string? session) (? natural? revision) (? duration? ttl)
      (? list? ids))
     (if (and (<= 2 (length ids) 32) (every natural? ids))
         (choose! session revision ttl ids)
         (result 'unavailable)))
    (("answer" (? string? session) (? natural? token))
     (question-result session token))
    (_ (result 'invalid-arguments))))
