;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Finite requests shared by the local client and the compositor.

(define-module (minde assistance-policy)
  #:use-module (ice-9 match)
  #:use-module (srfi srfi-13)
  #:export (assistant-request? selector-actions))

(define selector-actions '("focus-window!" "switch-group!"))

(define (short? text limit)
  (and (string? text) (<= 1 (string-length text) limit)
       (not (string-null? (string-trim-both text)))
       (not (string-any (lambda (c) (memq (char-general-category c) '(Cc Cf Zl Zp))) text))))

(define (assistant-request? mode action selector takeover?)
  ;; The client needs explicit takeover in addition to --execute and the
  ;; action allowlist. Reject stray fields, truncated labels and shell-like
  ;; operation names. User strings are always single data arguments.
  (and (string? mode) (string? action)
       (member mode '("guide" "preview" "background" "control"))
       (eq? takeover? (string=? mode "control"))
       (match selector
         ((role name scope value)
          (define (named?)
            (and (short? name 24) (or (not scope) (short? scope 24))))
          (match action
            ("click" (and (equal? role "push-button") (named?) (not value)))
            ("set-text" (and (string=? mode "background") (equal? role "text") (named?)
                             (short? value 256)))
            ("move" (and takeover? (short? role 24) (named?) (not value)))
            ("type" (and takeover? (not role) (not name) (not scope)
                         (short? value 64)))
            (_ #f)))
         (_ #f))))
