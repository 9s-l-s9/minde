;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; A final transcript is ordinary text. No provider, microphone, shell,
;;; arbitrary command or Scheme reader participates in intent selection.

(define-module (minde agent-voice)
  #:use-module (minde agent-assist)
  #:use-module (minde voice-commands)
  #:export (voice-command))

(define (fail code) (throw 'agent-error code))
(define (abstain reason) (list '("status" . "abstained") (cons "reason" reason)))

(define (confirm-step call epoch session id reply)
  ;; Poll only for completion. Losing this exchange cannot change the
  ;; known outcome of the resize and must not trigger another dispatch.
  (define end (+ (get-internal-real-time) (* 2 internal-time-units-per-second)))
  (define (finish revision)
    (acons "follow-up" (and revision #t)
           (if revision (acons "settled-revision" revision reply) reply)))
  (catch 'agent-error
    (lambda ()
      (let loop ()
        (let ((ack (guide-request call "voice-ack" epoch session id)))
          (cond
           ((and (equal? "ready" (assoc-ref ack "status"))
                 (exact-integer? (assoc-ref ack "revision"))) (finish (assoc-ref ack "revision")))
           ((and (equal? "pending" (assoc-ref ack "status")) (< (get-internal-real-time) end))
            (usleep 50000) (loop))
           (else (finish #f))))))
    (lambda _ (finish #f))))

(define (submit call epoch session revision intent action id utterance)
  (define (dispatch)
    (guide-request call "voice" epoch session revision intent action id utterance))
  (define (unknown reason)
    (list '("status" . "outcome-unknown") (cons "reason" reason)
          (cons "session" session) (cons "request-id" id)))
  (if (not id) (dispatch)
      (catch 'agent-error
        (lambda ()
          (let ((reply (dispatch)))
            (cond
             ((equal? "abstained" (assoc-ref reply "status")) reply)
             ((not (and (equal? session (assoc-ref reply "session"))
                        (equal? id (assoc-ref reply "request-id"))))
              (unknown "invalid-receipt"))
             ((equal? "error" (assoc-ref reply "status")) reply)
             ((not (and (equal? "applied" (assoc-ref reply "status"))
                        (equal? (symbol->string action) (assoc-ref reply "action"))
                        (exact-integer? (assoc-ref reply "revision"))))
              (unknown "invalid-result"))
             ((not (memq intent '(wider repeat))) reply)
             ((not (and (eq? #t (assoc-ref reply "confirm-resize"))
                        (exact-integer? (assoc-ref reply "width"))
                        (exact-integer? (assoc-ref reply "before"))
                        (<= 1 (- (assoc-ref reply "width") (assoc-ref reply "before")) 32)))
              (unknown "unverified-width"))
             (else (confirm-step call epoch session id reply)))))
        (lambda (_ reason) (unknown reason)))))

(define (voice-command call transcript allowed execute? utterance)
  (unless (or (not utterance) (utterance-id? utterance)) (fail "invalid-utterance"))
  (let* ((intent (transcript-intent transcript)) (action (voice-action intent)))
    (cond
     ((not action) (abstain "unknown-phrase"))
     ((and (or execute? (pair? allowed)) (not (member (symbol->string action) allowed)))
      (fail "execution-not-authorized"))
     ((and execute? (not utterance)) (fail "utterance-required"))
     (else
      (let* ((state (guide-request call "assist-status")) (epoch (assoc-ref state "generation")))
        (if (not (and (equal? "idle" (assoc-ref state "status")) (exact-integer? epoch)))
            (abstain "mode-busy")
            (let* ((snapshot (if execute? (call "request") (call "query" "desktop")))
                   (session (assoc-ref snapshot "session")) (rev (assoc-ref snapshot "revision"))
                   (id (and execute? (assoc-ref snapshot "request-id"))))
              (unless (and (string? session) (exact-integer? rev)
                           (or (not execute?) (string? id))) (fail "invalid-request"))
              (submit call epoch session rev intent action id utterance))))))))
