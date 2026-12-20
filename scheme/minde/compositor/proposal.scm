;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Preview the current head of a manual group without installing the tree.

(define-module (minde compositor proposal)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-13)
  #:use-module (ice-9 match)
  #:use-module (minde compositor frames)
  #:use-module (minde groups)
  #:use-module (minde control)
  #:use-module ((minde layouts) #:prefix layout:)
  #:export (preset-proposal proposal-marks confirm-proposal! caption))

(define* (caption text #:optional (limit 40))
  ;; A title must not be able to insert new lines or reorder the ID prefix.
  (if (string? text)
      (string-map (lambda (c)
                    (if (memq (char-general-category c) '(Cc Cf Zl Zp)) #\space c))
                  (string-take text (min (string-length text) limit)))
      ""))

(define (previewable? spec)
  ;; Bound expanded trees too. Configuration can contain shared subtrees.
  (let ((remaining 63))
    (let walk ((node spec))
      (set! remaining (- remaining 1))
      (and (>= remaining 0)
           (match node
             ('leaf #t)
             (((or 'hsplit 'vsplit) (? real? r) a b)
              (and (< 0 r 1) (walk a) (walk b)))
             (_ #f))))))

(define (proposal spec priority)
  (and (not (fullscreen-window)) (not (dynamic-group?))
       (not (group-float? (current-group)))
       (previewable? spec)
       (let* ((plan ((@@ (minde compositor frames) prepare-layout) spec priority))
              (frames ((@@ (minde compositor frames) prepared-layout-frames) plan)))
         `((group . ,(string-copy (current-group-name))) (head . ,(current-head-id))
           (spec . ,(copy-tree spec)) (frames . ,frames)))))

(define (preset-proposal name)
  ;; The typed apply-layout! action selects frame zero before redistributing.
  ;; The direct Scheme action instead prioritizes the current frame.
  (let ((layout (proposal (layout:layout-spec name)
                          (list (frame-current-window (car (frame-leaves (current-tree))))))))
    (and layout (acons 'layout (string-copy name) layout))))

(define (frame-label frame)
  (let* ((ids (vector->list (assq-ref frame 'windows)))
         (prefix (format #f "Frame ~a  " (+ 1 (assq-ref frame 'index)))))
    (if (null? ids)
        (string-append prefix "Empty")
        (let* ((id (car ids)) (clean (caption (window-title id) 28))
               (stack (cdr ids)))
          (string-append
           prefix (format #f "#~a ~a" id clean)
           (cond ((null? stack) "")
                 ((> (length stack) 4) (format #f "  (+~a)" (length stack)))
                 (else (format #f "  [~a]" (string-join (map number->string stack) ", ")))))))))

(define (proposal-marks draft)
  (map (lambda (frame)
         (append (list #f) (vector->list (assq-ref frame 'outline))
                 (list (frame-label frame))))
       (assq-ref draft 'frames)))

(define (confirm-proposal! draft session revision)
  ;; Recompute while still on the compositor thread. The receipt protects
  ;; against a change and its inverse. Equality also checks the actual
  ;; definition, gaps and assignments, including live configuration edits.
  (let* ((name (assq-ref draft 'layout))
         (receipt (new-action-request)))
    (if (and (equal? session (assq-ref receipt 'session))
             (eqv? revision (assq-ref receipt 'revision))
             (equal? draft (preset-proposal name)))
        (let ((applied
               (perform-action! 'apply-layout!
                                (map (lambda (key) (assq key draft)) '(group head layout))
                                #:session session #:if-revision revision
                                #:request-id (assq-ref receipt 'request-id))))
          (list (assq 'status applied) (assq 'request-id applied)
                (assq 'revision applied)))
        '((status . stale-state)))))
