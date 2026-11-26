;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Generic immutable binary split trees.

(define-module (minde foundation tree)
  #:use-module (srfi srfi-9)
  #:use-module (ice-9 match)
  #:export (make-leaf leaf? leaf-value
            make-split split? split-orientation split-ratio
            split-first split-second
            tree-leaves tree-map tree-fold tree-valid?
            tree->sexp sexp->tree))

(define-record-type <leaf>
  (make-leaf value) leaf? (value leaf-value))

(define-record-type <split>
  (make-split orientation ratio first second)
  split?
  (orientation split-orientation)
  (ratio split-ratio)
  (first split-first)
  (second split-second))

(define (tree-leaves tree)
  (let walk ((node tree) (tail '()))
    (if (leaf? node)
        (cons node tail)
        (walk (split-first node) (walk (split-second node) tail)))))

(define (tree-map procedure tree)
  (if (leaf? tree)
      (make-leaf (procedure (leaf-value tree)))
      (make-split (split-orientation tree) (split-ratio tree)
                  (tree-map procedure (split-first tree))
                  (tree-map procedure (split-second tree)))))

(define (tree-fold leaf-procedure split-procedure tree)
  (if (leaf? tree)
      (leaf-procedure (leaf-value tree))
      (split-procedure
       (split-orientation tree) (split-ratio tree)
       (tree-fold leaf-procedure split-procedure (split-first tree))
       (tree-fold leaf-procedure split-procedure (split-second tree)))))

(define (valid-split-fields? orientation ratio)
  (and (memq orientation '(horizontal vertical))
       (number? ratio) (< 0 ratio 1)))

(define (tree-valid? tree)
  (or (leaf? tree)
      (and (split? tree)
           (valid-split-fields? (split-orientation tree) (split-ratio tree))
           (tree-valid? (split-first tree))
           (tree-valid? (split-second tree)))))

(define (tree->sexp tree)
  (tree-fold (lambda (value) (list 'leaf value))
             (lambda (orientation ratio first second)
               (list 'split orientation ratio first second))
             tree))

(define (sexp->tree sexp)
  (match sexp
    (('leaf value) (make-leaf value))
    (('split orientation ratio first second)
     (let* ((left (sexp->tree first))
            (right (sexp->tree second)))
       (if (valid-split-fields? orientation ratio)
           (make-split orientation ratio left right)
           (error "invalid split tree" sexp))))
    (_ (error "invalid split tree" sexp))))
