;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Pure placement matching, file migration and ordering diagnostics.

(define-module (minde placement)
  #:use-module (srfi srfi-1)
  #:export (placement-rules-version make-placement-matcher
            valid-placement-rules? normalize-placement-rules
            migrate-placement-rules placement-rules-from-datum
            placement-rule-matches? placement-rule-warnings))

(define placement-rules-version 2)

(define (nonempty-text? value)
  (and (string? value) (not (string-null? value))))

(define (valid-matcher? matcher)
  (and (list? matcher) (pair? matcher)
       (every (lambda (entry)
                (and (pair? entry)
                     (if (eq? (car entry) 'dialog)
                         (eq? (cdr entry) #t)
                         (and (memq (car entry) '(app-id title legacy))
                              (nonempty-text? (cdr entry))))))
              matcher)
       (= (length matcher) (length (delete-duplicates (map car matcher))))
       (or (not (assq 'legacy matcher)) (= (length matcher) 1))))

(define* (make-placement-matcher legacy app-id title #:optional (dialog? #f))
  (when (and legacy (or app-id title dialog?))
    (error "use either the deprecated string matcher or #:app-id / #:title / #:dialog?"))
  (let ((matcher (if legacy `((legacy . ,legacy))
                     (append (if app-id `((app-id . ,app-id)) '())
                             (if title `((title . ,title)) '())
                             (if dialog? '((dialog . #t)) '())))))
    (unless (valid-matcher? matcher)
      (error "placement requires a nonempty #:app-id or #:title, or #:dialog? #t"))
    ;; Exact app IDs become hash keys. Legacy matchers also match app IDs.
    (let ((app (or (assq 'app-id matcher) (assq 'legacy matcher))))
      (when app (set-cdr! app (string-copy (cdr app)))))
    matcher))

(define (valid-rule-fields? rule)
  (and (or (not (cadr rule)) (string? (cadr rule)))
       (exact-integer? (caddr rule)) (>= (caddr rule) 0)
       (every boolean? (cdddr rule))))

(define (valid-placement-rules? rules)
  (and (list? rules)
       (every (lambda (rule)
                (and (list? rule) (= (length rule) 6)
                     (valid-matcher? (car rule)) (valid-rule-fields? rule)))
              rules)))

(define (normalize-placement-rules rules)
  ;; Canonical matcher order makes equivalent hand-written rules deduplicate.
  (let ((seen (make-hash-table)))
    (filter-map
     (lambda (rule)
       (let ((canonical (cons (filter-map (lambda (key) (assq key (car rule)))
                                          '(app-id title dialog legacy))
                              (cdr rule))))
         (and (not (hash-ref seen canonical))
              (begin (hash-set! seen canonical #t) canonical))))
     rules)))

(define (migrate-placement-rules version rules)
  (unless (and (= version 1) (list? rules)
               (every (lambda (rule)
                        (and (list? rule) (<= 4 (length rule) 6)
                             (nonempty-text? (car rule))
                             (valid-rule-fields? rule)))
                      rules))
    (error "unsupported or invalid placement rules" version rules))
  (map (lambda (rule)
         (append (list `((legacy . ,(car rule)))) (take (cdr rule) 3)
                 (list (or (< (length rule) 5) (list-ref rule 4))
                       (and (= (length rule) 6) (list-ref rule 5)))))
       rules))

(define (placement-rules-from-datum datum)
  "Validates a versioned rules datum and returns version-2 rules.
Keeps duplicates so diagnostics refer to the original file's rule positions."
  (unless (and (list? datum) (= (length datum) 3)
               (eq? (car datum) 'minde-placement-rules)
               (exact-integer? (cadr datum)))
    (error "invalid placement rules file" datum))
  (let ((rules (if (= (cadr datum) placement-rules-version) (caddr datum)
                   (migrate-placement-rules (cadr datum) (caddr datum)))))
    (unless (valid-placement-rules? rules) (error "invalid placement rules" rules))
    rules))

(define* (placement-rule-matches? rule title app-id #:optional (dialog? #f))
  "True when RULE matches. DIALOG? says whether the window is a dialog
(transient or dialog-type); only rules with a dialog selector look at it."
  (let* ((matcher (car rule))
         (legacy (assq-ref matcher 'legacy))
         (app (assq-ref matcher 'app-id))
         (text (assq-ref matcher 'title)))
    (and (or (not (assq 'dialog matcher)) dialog?)
         (if legacy
             (if (nonempty-text? app-id) (string=? app-id legacy)
                 (and (string? title) (string-contains title legacy)))
             (and (or (not app) (and (string? app-id) (string=? app-id app)))
                  (or (not text) (and (string? title) (string-contains title text)))))
         #t)))

(define (matcher-covers? broad narrow)
  (let ((old (assq-ref broad 'legacy)) (new (assq-ref narrow 'legacy))
        (app (assq-ref broad 'app-id)) (other-app (assq-ref narrow 'app-id))
        (title (assq-ref broad 'title)) (other-title (assq-ref narrow 'title))
        (dialog (assq-ref broad 'dialog)) (other-dialog (assq-ref narrow 'dialog)))
    (cond
     ;; Legacy rules also match titles on clients without an app-id.
     (old (or (equal? old new) (equal? old other-app)))
     (new #f)
     (else (and (or (not dialog) other-dialog)
                (or (not app) (equal? app other-app))
                (or (not title)
                    (and other-title (string-contains other-title title))))))))

(define (shadow-index rules end rule)
  (let ((locked? (list-ref rule 4)))
    (let loop ((rest rules) (index 1))
      (and (not (eq? rest end))
           (let ((prior (car rest)))
             (if (and (or (not locked?) (list-ref prior 4))
                      (matcher-covers? (car prior) (car rule)))
                 index
                 (loop (cdr rest) (+ index 1))))))))

(define (shadow-warning index prior)
  (format #f "placement rule ~a is shadowed for initial placement by earlier rule ~a"
          index prior))

(define (appended-rule-warning rules rule)
  (let ((prior (shadow-index rules '() rule)))
    (and prior (shadow-warning (+ 1 (length rules)) prior))))

(define (placement-rule-warnings rules)
  "Returns diagnostics for rules shadowed during initial placement.
Unlocked earlier rules do not shadow locked rules at map time."
  (let loop ((rest rules) (index 1) (warnings '()))
    (if (null? rest) (reverse warnings)
        (let ((prior (shadow-index rules rest (car rest))))
          (loop (cdr rest) (+ index 1)
                (if prior (cons (shadow-warning index prior) warnings)
                    warnings))))))

;; ---------------------------------------------------------------------
;; Private ordered rule index for map-time matching. Each entry carries
;; its original position and pre-extracted matcher fields. Rules with an
;; exact app-id are indexed by it; title-only and legacy rules are always
;; candidates. Merging both candidate lists by position preserves
;; first-match order: an indexed rule for another app-id cannot match.
;; ---------------------------------------------------------------------

(define (compile-placement-rules rules)
  (let ((by-app (make-hash-table)))
    (let loop ((rest rules) (position 0) (others '()))
      (if (null? rest)
          (begin
            (hash-for-each (lambda (app entries) (hash-set! by-app app (reverse! entries)))
                           by-app)
            (cons by-app (reverse! others)))
          (let* ((rule (car rest)) (matcher (car rule))
                 (legacy (assq-ref matcher 'legacy))
                 (app (assq-ref matcher 'app-id))
                 (entry (vector position rule legacy app (assq-ref matcher 'title))))
            (if (and app (not legacy))
                (begin
                  (hash-set! by-app app (cons entry (hash-ref by-app app '())))
                  (loop (cdr rest) (+ position 1) others))
                (loop (cdr rest) (+ position 1) (cons entry others))))))))

(define (compiled-rule-matches? entry title app-id)
  ;; placement-rule-matches? on pre-extracted fields.
  (let ((legacy (vector-ref entry 2))
        (app (vector-ref entry 3))
        (text (vector-ref entry 4)))
    (if legacy
        (if (nonempty-text? app-id) (string=? app-id legacy)
            (and (string? title) (string-contains title legacy) #t))
        (and (or (not app) (and (string? app-id) (string=? app-id app)))
             (or (not text) (and (string? title) (string-contains title text) #t))))))

(define (find-compiled-placement-rule index accept? title app-id)
  "Returns the first rule, in original order, that matches TITLE and
APP-ID and satisfies ACCEPT?, or #f."
  (define (try entry)
    (and (compiled-rule-matches? entry title app-id)
         (accept? (vector-ref entry 1))
         (vector-ref entry 1)))
  (let loop ((indexed (if (string? app-id) (hash-ref (car index) app-id '()) '()))
             (others (cdr index)))
    (cond
     ((null? indexed)
      (any try others))
     ((or (null? others)
          (< (vector-ref (car indexed) 0) (vector-ref (car others) 0)))
      (or (try (car indexed)) (loop (cdr indexed) others)))
     (else
      (or (try (car others)) (loop indexed (cdr others)))))))
