;;; SPDX-License-Identifier: GPL-3.0-or-later
(use-modules (minde foundation geometry)
             (minde foundation tree)
             (minde foundation serialization)
             ((minde foundation hooks) #:prefix hook:)
             (minde foundation keys))

(define failures 0)
(define (check name actual expected)
  (if (equal? actual expected)
      (format #t "ok - ~a~%" name)
      (begin (set! failures (+ failures 1))
             (format #t "FAIL - ~a: expected ~s, got ~s~%"
                     name expected actual))))

(check "rectangle union" (rect-union '((0 0 10 10) (10 0 5 20))) '(0 0 15 20))
(let* ((origin '(0 0 10 10))
       (wide '(10 2 10 6))
       (narrow '(10 8 10 2)))
  (check "directional neighbor prefers overlap"
         (directional-neighbor origin (list narrow wide) 'right) wide))

(let* ((tree (make-split 'horizontal 1/2 (make-leaf 'a) (make-leaf 'b)))
       (encoded (tree->sexp tree))
       (decoded (sexp->tree encoded)))
  (check "tree validates" (tree-valid? tree) #t)
  (check "tree leaf order" (map leaf-value (tree-leaves decoded)) '(a b))
  (check "tree serialization round trip" (tree->sexp decoded) encoded))

(let ((bad-child '(split diagonal 1/2 (leaf a) (leaf b))))
  (check "decoder reports the invalid descendant before its parent"
         (catch 'misc-error
           (lambda () (sexp->tree (list 'split 'invalid 0 bad-child '(leaf c))))
           (lambda (key proc message arguments . rest) (car (last-pair arguments))))
         bad-child))

(check "datum string round trip"
       (string->datum (datum->string '(version 1 (a . b))))
       '(version 1 (a . b)))

(let ((path (string-append "/tmp/minde-serialization-"
                           (number->string (getpid)) ".scm")))
  (write-versioned-datum-file path 'minde-test 1 '(safe state))
  (check "versioned atomic file round trip"
         (read-versioned-datum-file path 'minde-test 1)
         '(safe state))
  ;; A leftover temporary file models interruption before rename: readers
  ;; continue to observe the last complete target.
  (call-with-output-file (string-append path ".tmp.interrupted")
    (lambda (port) (display "(truncated" port)))
  (check "interrupted write preserves previous state"
         (read-versioned-datum-file path 'minde-test 1)
         '(safe state))
  (check "wrong persistence version rejected"
         (catch #t
           (lambda () (read-versioned-datum-file path 'minde-test 2) #f)
           (lambda _ #t))
         #t)
  (delete-file path)
  (delete-file (string-append path ".tmp.interrupted")))

(let ((registry (hook:make-hook-registry)) (seen '()) (errors 0))
  (hook:add-hook! registry 'event (lambda (value) (set! seen (cons value seen))))
  (hook:add-hook! registry 'event (lambda (_) (error "expected")))
  (hook:run-hook! registry 'event (lambda _ (set! errors (+ errors 1))) 'payload)
  (check "hook survives callback error" seen '(payload))
  (check "hook reports callback error" errors 1)
  (hook:add-hook! registry 'success (lambda () (set! seen '(success))))
  (hook:run-hook! registry 'success #f)
  (check "successful hook does not need an error handler" seen '(success)))

(for-each
 (lambda (registry)
   (let* ((seen '())
          (old (lambda () (set! seen (cons 'old seen))))
          (new (lambda () (set! seen (cons 'new seen))))
          (change (lambda ()
                    (hook:remove-hook! registry 'event old)
                    (hook:add-hook! registry 'event new))))
     (hook:add-hook! registry 'event old)
     (hook:add-hook! registry 'event old)
     (hook:add-hook! registry 'event change)
     (hook:run-hook! registry 'event error)
     (check "mutating hook keeps this firing's ordered duplicates" seen '(old old))
     (hook:run-hook! registry 'event error)
     (check "next hook firing sees added and removed handlers" seen '(new old old))))
 (list (hook:make-hook-registry) (cons 'hook-registry '())))

(for-each
 (lambda (case)
   (check "duplicate and aliased modifiers preserve their bits"
          (modifiers->bitmask (car case)) (cadr case))
   (check "duplicate and aliased modifiers preserve key notation"
          (key-notation (car case) "x") (caddr case)))
 '((() 0 "x")
   ((ctrl ctrl) 4 "C-x")
   ((ctrl control) 4 "C-x")
   ((alt meta) 8 "M-x")
   ((shift shift) 1 "S-x")
   ((super logo super) 64 "s-x")
   ((ctrl shift shift) 5 "C-S-x")
   ((ctrl control alt meta shift shift super logo) 77 "C-M-S-s-x")))

(let ((registry (make-key-registry)))
  (register-key! registry '(ctrl alt) "x" 'command)
  (check "canonical key notation" (key-notation '(ctrl alt) "x") "C-M-x")
  (check "key registry lookup" (lookup-key registry 12 "x") 'command)
  (check "key registry lookup accepts repeated aliases"
         (lookup-key registry '(control ctrl meta alt) "x") 'command)
  (check "key collision rejected"
         (catch #t
           (lambda () (register-key! registry 12 "x" 'other) #f)
           (lambda _ #t))
         #t))

(if (zero? failures)
    (format #t "all foundation tests passed~%")
    (exit 1))
