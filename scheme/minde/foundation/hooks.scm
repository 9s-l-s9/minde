;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Dependency-free named hook registries.

(define-module (minde foundation hooks)
  #:use-module (srfi srfi-1)
  #:export (make-hook-registry event-hook-procedures
            add-hook! remove-hook! run-hook!))

(define (make-hook-registry)
  "Returns an empty mutable named-hook registry."
  (cons 'hook-registry (make-hash-table)))

(define (event-hook-procedures registry name)
  "Returns the procedures registered for NAME, newest first."
  (let ((entries (cdr registry)))
    (if (hash-table? entries)
        (hashq-ref entries name '())
        ;; Registries created before a live reload have an alist here.
        (or (assq-ref entries name) '()))))

(define (set-hook-procedures! registry name procedures)
  (let ((entries (cdr registry)))
    (cond
     ((not (hash-table? entries))
      (set-cdr! registry (assq-set! entries name procedures)))
     ((null? procedures) (hashq-remove! entries name))
     (else (hashq-set! entries name procedures)))
    *unspecified*))

(define (add-hook! registry name procedure)
  "Adds PROCEDURE to hook NAME in REGISTRY."
  (set-hook-procedures! registry name
                        (cons procedure (event-hook-procedures registry name))))

(define (remove-hook! registry name procedure)
  "Removes PROCEDURE from hook NAME in REGISTRY."
  (set-hook-procedures! registry name
                        (delq procedure (event-hook-procedures registry name))))

(define (run-hook! registry name on-error . arguments)
  "Runs hook NAME with ARGUMENTS, forwarding callback failures to ON-ERROR."
  ;; A successful callback never needs ON-ERROR. Keep that lazy behavior
  ;; for callers without an error procedure, while passing real handlers
  ;; straight to catch, without allocating a forwarding closure.
  (let ((handler (if (procedure? on-error) on-error
                     (lambda args (apply on-error args)))))
    (let loop ((rest (event-hook-procedures registry name)))
      (when (pair? rest)
        (let ((procedure (car rest)))
          (catch #t (lambda () (apply procedure arguments)) handler))
        (loop (cdr rest))))))
