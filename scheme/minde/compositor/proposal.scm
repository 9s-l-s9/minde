;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Preview the current head of a manual group without installing the tree.

(define-module (minde compositor proposal)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-13)
  #:use-module (ice-9 copy-tree)
  #:use-module (ice-9 match)
  #:use-module (minde compositor frames)
  #:use-module (minde groups)
  #:use-module (minde control)
  #:use-module ((minde layouts) #:prefix layout:)
  #:export (preset-proposal pair-proposal proposal-marks confirm-proposal!
            manual-head caption))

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

(define (manual-head)
  (and (not (fullscreen-window)) (not (dynamic-group?))
       (not (group-float? (current-group)))
       (assv (current-head-id) (heads))))

(define* (proposal spec priority #:optional (floats '()))
  (and (manual-head) (previewable? spec)
       (let* ((plan ((@@ (minde compositor frames) prepare-layout) spec priority floats))
              (frames ((@@ (minde compositor frames) prepared-layout-frames) plan)))
         `((group . ,(string-copy (current-group-name))) (head . ,(current-head-id))
           (spec . ,(copy-tree spec)) (frames . ,frames)))))

(define (preset-proposal name)
  ;; The typed apply-layout! action selects frame zero before redistributing.
  ;; The direct Scheme action instead prioritizes the current frame.
  (let ((layout (proposal (layout:layout-spec name)
                          (list (frame-current-window (car (frame-leaves (current-tree))))))))
    (and layout (acons 'layout (string-copy name) layout))))

(define (pair-proposal left right share)
  ;; SHARE is the fraction for LEFT. Reversing the pair complements it.
  (define ids (list left right))
  (define floats (filter window-floating? ids))
  (and (memv share '(1/3 1/2 2/3))
       ((@@ (minde control) pair-eligible?) left right)
       (let ((layout (proposal (list 'hsplit share 'leaf 'leaf) ids floats))
             (larger (cond ((= share 1/2) 'equal) ((> share 1/2) 'left) (else 'right))))
         (and layout
              (acons 'layout (format #f "#~a (~a)   #~a (~a)" left share right (- 1 share))
                     (acons 'left left (acons 'right right (acons 'larger larger layout))))))))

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
  (let* ((receipt (new-action-request))
         (left (assq-ref draft 'left))
         (action (if left 'arrange-pair! 'apply-layout!))
         (keys (if left '(group head left right larger) '(group head layout))))
    (if (and (equal? session (assq-ref receipt 'session))
             (eqv? revision (assq-ref receipt 'revision))
             (equal? draft
                     (if left
                         (pair-proposal left (assq-ref draft 'right) (cadr (assq-ref draft 'spec)))
                         (preset-proposal (assq-ref draft 'layout)))))
        (let ((applied
               (perform-action! action (map (lambda (key) (assq key draft)) keys)
                                #:session session #:if-revision revision
                                #:request-id (assq-ref receipt 'request-id))))
          (list (assq 'status applied) (assq 'request-id applied)
                (assq 'revision applied)))
        '((status . stale-state)))))
