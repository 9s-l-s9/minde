;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Schema-directed JSON projection; arbitrary Scheme data is never guessed.
(define-module (minde control-json)
  #:export (control-json raw-scheme-json))

(define %json-escaped-characters
  (char-set-union (ucs-range->char-set 0 32) (char-set #\" #\\)))
(define %hex-digits "0123456789abcdef")

(define (write-json-escape char port)
  (case char
    ((#\") (display "\\\"" port))
    ((#\\) (display "\\\\" port))
    ((#\newline) (display "\\n" port))
    ((#\return) (display "\\r" port))
    ((#\tab) (display "\\t" port))
    (else
     (let ((code (char->integer char)))
       (display "\\u00" port)
       (write-char (string-ref %hex-digits (ash code -4)) port)
       (write-char (string-ref %hex-digits (logand code 15)) port)))))

(define (write-json-string value port)
  (write-char #\" port)
  (let ((end (string-length value)))
    (let loop ((start 0))
      (let ((escape (string-index value %json-escaped-characters start end)))
        (cond
         (escape
          (unless (= start escape)
            (display (substring/read-only value start escape) port))
          (write-json-escape (string-ref value escape) port)
          (loop (+ escape 1)))
         ((zero? start) (display value port))
         ((< start end) (display (substring/read-only value start end) port))))))
  (write-char #\" port))

(define (write-array values project port)
  (write-char #\[ port)
  (if (vector? values)
      (let ((end (vector-length values)))
        (do ((index 0 (+ index 1)))
            ((= index end))
          (unless (zero? index) (write-char #\, port))
          (project (vector-ref values index) port)))
      (let ((first? #t))
        (for-each (lambda (item)
                    (if first? (set! first? #f) (write-char #\, port))
                    (project item port))
                  values)))
  (write-char #\] port))

(define-syntax-rule (raw-json-literal value otherwise)
  (cond ((exact-integer? value) (number->string value))
        ((boolean? value) (if value "true" "false"))
        ((and (real? value) (inexact? value) (finite? value)) (number->string value))
        (else otherwise)))

(define (write-raw-json-value value port)
  (if (string? value)
      (write-json-string value port)
      (begin
        (display "{\"$scheme\":" port)
        (write-json-string (call-with-output-string (lambda (output) (write value output))) port)
        (write-char #\} port))))

(define (write-raw-scheme-json value port)
  ;; Write JSON literals straight to PORT; Guile prints numbers exactly as
  ;; number->string does.
  (cond ((exact-integer? value) (write value port))
        ((boolean? value) (display (if value "true" "false") port))
        ((and (real? value) (inexact? value) (finite? value)) (write value port))
        (else (write-raw-json-value value port))))

(define (raw-scheme-json value)
  "Lossless canonical Scheme fallback. Lists, symbols, exact rationals, etc.
are explicitly tagged, never inferred to be a JSON object or array."
  (raw-json-literal value
    (call-with-output-string (lambda (port) (write-raw-json-value value port)))))

(define (write-scalar value port)
  (cond ((eq? value 'null) (display "null" port))
        ((symbol? value) (write-json-string (symbol->string value) port))
        (else (write-raw-scheme-json value port))))

(define (unique-action-alist? value)
  (and (pair? value)
       (list? value)
       (let ((seen (make-hash-table)))
         (let loop ((rest value))
           (cond
            ((null? rest) #t)
            ((and (pair? (car rest)) (symbol? (caar rest)))
             (let ((key (symbol->string (caar rest))))
               (if (or (string=? key "$scheme") (hash-ref seen key))
                   #f
                   (begin
                     (hash-set! seen key #t)
                     (loop (cdr rest))))))
            (else #f))))))

(define (write-action-field value port)
  (if (vector? value)
      (write-array value write-scalar port)
      (write-scalar value port)))

(define (write-action-alist-or-raw value port)
  (if (unique-action-alist? value)
      (begin
        (display "{\"$scheme\":" port)
        (write-json-string (call-with-output-string (lambda (out) (write value out))) port)
        (for-each (lambda (entry)
                    (write-char #\, port)
                    (write-json-string (symbol->string (car entry)) port)
                    (write-char #\: port)
                    (write-action-field (cdr entry) port))
                  value)
        (write-char #\} port))
      (write-raw-scheme-json value port)))

(define (write-type value port)
  (if (list? value) (write-array value write-type port) (write-scalar value port)))

(define (write-record value kind port)
  (if (not value)
      (display "false" port)
      (let ((first? #t))
        (write-char #\{ port)
        (for-each (lambda (entry)
                    (if first? (set! first? #f) (write-char #\, port))
                    (write-json-string (symbol->string (car entry)) port)
                    (write-char #\: port)
                    (write-field kind (car entry) (cdr entry) port))
                  value)
        (write-char #\} port))))

(define (write-record-array values kind port)
  (write-array values (lambda (item port) (write-record item kind port)) port))

(define (write-field kind key value port)
  (cond
   ((and (eq? kind 'desktop) (memq key '(groups windows outputs)))
    (write-record-array value (case key ((groups) 'group) ((windows) 'window) (else 'output)) port))
   ((and (memq kind '(group guidance)) (eq? key 'frames)) (write-record-array value 'frame port))
   ((and (eq? kind 'guidance) (eq? key 'choices)) (write-record-array value 'guidance port))
   ((and (eq? kind 'guidance) (memq key '(targets keys entry-hooks opens-map)))
    (write-array value write-scalar port))
   ((and (eq? kind 'frame) (memq key '(outline client)))
    (if (eq? value 'null) (display "null" port) (write-array value write-scalar port)))
   ((and (eq? kind 'group) (eq? key 'trees)) (write-record-array value 'tree port))
   ((and (eq? kind 'desktop) (eq? key 'layout-definitions))
    (write-record-array value 'layout-definition port))
   ((and (eq? kind 'window) (eq? key 'locations)) (write-record-array value 'location port))
   ((and (eq? kind 'windows) (eq? key 'windows)) (write-record-array value 'window port))
   ((and (eq? kind 'capabilities) (memq key '(actions tools))) (write-record-array value 'summary port))
   ((and (eq? kind 'description) (eq? key 'parameters))
    (if value (write-record-array value 'parameter port) (display "false" port)))
   ((and (eq? kind 'parameter) (eq? key 'type)) (write-type value port))
   ((and (eq? kind 'parameter) (memq key '(default enum)))
    (if (eq? key 'enum)
        (write-array value write-raw-scheme-json port)
        (write-raw-scheme-json value port)))
   ((and (eq? kind 'description) (memq key '(examples preconditions result-schema)))
    (write-raw-scheme-json value port))
   ((and (eq? kind 'events) (eq? key 'events)) (write-record-array value 'event port))
   ((and (eq? kind 'event) (eq? key 'arguments)) (write-array value write-raw-scheme-json port))
   ((and (eq? kind 'action) (eq? key 'error)) (write-record value 'action-error port))
   ((and (eq? kind 'action) (eq? key 'value))
    (if (eq? value 'null) (display "null" port) (write-action-alist-or-raw value port)))
   ((and (eq? kind 'action-error) (eq? key 'details)) (write-action-alist-or-raw value port))
   ((memq key '(geometry float-geometry layouts schema-types schema-constructors effects arguments))
    (if (or (vector? value) (list? value))
        (write-array value write-scalar port)
        (write-scalar value port)))
   ((and (eq? kind 'frame) (eq? key 'windows)) (write-array value write-scalar port))
   (else (write-scalar value port))))

(define (control-json value kind)
  "Project known KIND's versioned schema. KIND raw uses lossless Scheme tags.
Action value and extension fields containing compound data remain tagged."
  (if (memq kind '(raw help))
      (raw-scheme-json value)
      (call-with-output-string
       (lambda (port)
         (case kind
           ((search) (write-record-array value 'summary port))
           ((ipc-error)
            (display "{\"error\":{\"code\":" port)
            (write-scalar (cadr value) port)
            (display ",\"arguments\":" port)
            (write-raw-scheme-json (caddr value) port)
            (display ",\"message\":" port)
            (write-json-string (list-ref value 3) port)
            (display ",\"metadata\":" port)
            (if (> (length value) 5)
                (write-record (list-ref value 5) 'metadata port)
                (display "{}" port))
            (display "}}" port))
           (else (write-record value kind port)))))))
