;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Discover effective bindings without invoking a key, a command or an
;;; entry hook. Only actual procedure identity establishes equivalence.

(define-module (minde teaching)
  #:use-module (ice-9 match)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-13)
  #:use-module (srfi srfi-14)
  #:use-module (minde commands)
  #:use-module (minde compositor frames)
  #:use-module (minde foundation keys)
  #:use-module (minde groups)
  #:export (teach palette-offer!))

(define %read-maps (const #f))
(define (configure-teaching! read-maps)
  (set! %read-maps read-maps))

(define (result status . fields) (acons 'status status fields))
(define (notation chord) (key-notation (car chord) (cdr chord)))

(define (shortcuts procedure)
  ;; Unknown closures may call any command. Report the uncertainty even
  ;; when their documentation happens to be identical to a known summary.
  (match (%read-maps)
    ((prefix root globals exit-key child-map modifier? compiled)
     (let ((known (make-hash-table)) (found '()) (hooks '()) (opens '())
           (unknown? #f) (budget 2048))
       (define (chord bindings key)
         (and (string? key) (<= 1 (string-length key) 64)
              (call-with-values (lambda () (parse-key-spec key))
                (lambda (mods name)
                  (and (string=? key (key-notation mods name))
                       (not (modifier? name)) (not (string=? name "question"))
                       (not (equal? exit-key (cons mods name)))
                       (or (not (eq? root bindings)) (not (string=? name (cdr prefix)))
                           (hash-ref root name))
                       key)))))
       (define (walk bindings path parents entered?)
         (if (or (memq bindings parents) (> (length parents) 12))
             (set! unknown? #t)
             (hash-for-each
              (lambda (key action)
                (set! budget (1- budget))
                (when (< budget 0) (throw 'too-many-bindings))
                (let* ((step (if (eq? bindings globals)
                                 (and (pair? key) (exact-integer? (car key))
                                      (string? (cdr key)) (not (equal? key prefix))
                                      (not (equal? key exit-key)) (notation key))
                                 (chord bindings key)))
                       (next (and step (append path (list step))))
                       (proc (hashq-ref compiled action action))
                       (child (or (and (hash-table? action) action)
                                  (child-map bindings key))))
                  (when (and step action)
                    (cond
                     ((eq? procedure proc)
                      (let ((text (string-join next " ")))
                        (set! found (cons text found))
                        (when child (set! opens (cons text opens)))
                        (when entered? (set! hooks (cons text hooks)))))
                     ((not (or (hash-table? action) (eq? proc 'parameterized)
                               (hashq-ref known proc) (eq? proc stay) (eq? proc follow)))
                      (set! unknown? #t)))
                    (when child
                      (walk child next (cons bindings parents)
                            (or entered? (procedure? action)))))))
              bindings)))
       (for-each (lambda (name)
                   (hashq-set! known (command-procedure (command-ref name)) #t))
                 (command-names))
       (catch 'too-many-bindings
         (lambda ()
           (unless (equal? prefix exit-key) (walk root (list (notation prefix)) '() #f))
           (walk globals '() '() #f))
         (lambda _ (set! unknown? #t)))
       (list (cons 'prefix (notation prefix))
             (cons 'binding (cond ((pair? found) 'bound) (unknown? 'unknown) (else 'unbound)))
             (cons 'keys (sort found string<?))
             (cons 'entry-hooks (sort hooks string<?))
             (cons 'opens-map (sort opens string<?))
             (cons 'unidentified? unknown?))))
    (_ '((binding . unknown) (keys) (entry-hooks) (opens-map) (unidentified? . #t)))))

(define stay move-window-to-next-group!)
(define follow move-current-window-to-next-group-and-follow!)
(define (group-question? text)
  (match (string-tokenize (string-downcase text) char-set:letter)
    (((or "wie" "wo") "verschiebe" "ich" (or "dieses" "das" "ein" "mein")
      "fenster" "in" "die" (or "nächste" "naechste") "gruppe") #t)
    (("wie" "kann" "ich" (or "dieses" "das" "ein" "mein") "fenster"
      "in" "die" (or "nächste" "naechste") "gruppe" "verschieben") #t)
    (("move" (or "the" "this") "window" "to" "the" "next" "group") #t)
    (_ #f)))

(define (resolve-task text)
  (cond ((equal? text "group:stay") stay)
        ((equal? text "group:follow") follow)
        ((command-ref (string->symbol text))
         => (lambda (cmd) (and (null? (command-arguments cmd)) (command-procedure cmd))))
        ((equal? text "move-window-to-next-group!") stay)
        (else #f)))

(define (palette-name proc preferred)
  (define (matches? name)
    (let ((cmd (command-ref name)))
      (and cmd (null? (command-arguments cmd)) (eq? (command-procedure cmd) proc))))
  (or (and (matches? preferred) preferred) (find matches? (command-names))))

(define (describe text proc scheme?)
  (let* ((name (palette-name proc (string->symbol text)))
         (focus (cond ((eq? proc stay) 'stay) ((eq? proc follow) 'follow) (else 'custom)))
         (summary (case focus
                    ((stay) "Move the focused window to the next group and stay here.")
                    ((follow) "Move the focused window to the next group and follow it.")
                    (else (command-summary (command-ref name))))))
    (append (list (cons 'operation text) (cons 'summary summary) (cons 'focus focus)
                  (cons 'palette (and name (symbol->string name))))
            (shortcuts proc)
            (if scheme?
                (list (cons 'scheme
                            (case focus
                              ((stay) "((@ (minde groups) move-window-to-next-group!))")
                              ((follow) "((@ (minde groups) move-current-window-to-next-group-and-follow!))")
                              (else (format #f "(invoke-command '~a)" name)))))
                '()))))

(define (teach text scheme?)
  (cond ((not (<= 1 (string-length text) 256)) (result 'invalid-arguments))
        ((group-question? text)
         (result 'clarify '(mode . guide)
                 (cons 'choices (list (describe "group:stay" stay scheme?)
                                      (describe "group:follow" follow scheme?)))))
        ((resolve-task text)
         => (lambda (proc)
              (append (result 'explained '(mode . guide)) (describe text proc scheme?))))
        ((command-ref (string->symbol text)) (result 'arguments-required))
        (else (result 'unknown-command))))

(define (palette-offer! text name execute? ask)
  ;; Only unregistered group operations need a new entry. Every other
  ;; resolved procedure already occurs in command-palette!'s item list.
  (let* ((info (teach text #f)) (key (assq-ref info 'palette)))
    (cond
     ((not (eq? 'explained (assq-ref info 'status))) info)
     (key (result 'existing (cons 'name key) (cons 'summary (assq-ref info 'summary))))
     ((not (and (memq (resolve-task text) (list stay follow))
                (string? name) (<= 1 (string-length name) 32)
                ((@@ (minde commands) canonical-command-name?) (string->symbol name))))
      (result 'invalid-name))
     (else
      (let ((symbol (string->symbol name)) (summary (assq-ref info 'summary))
            (proc (resolve-task text)))
        (cond
         ((command-ref symbol) (result 'name-taken))
         ((not execute?) (result 'dry-run (cons 'name name) (cons 'summary summary)))
         (else
          (ask name summary
               (lambda (line)
                 (cond
                  ((not (string-null? line)) (result 'cancelled))
                  ((command-ref symbol) (result 'name-taken))
                  ((palette-name proc symbol) (result 'stale-state))
                  (else
                   ;; Capture no window ID. The group operation reads focus
                   ;; only when the user eventually invokes this command.
                   (register-command! symbol proc #:category 'group #:summary summary)
                   (result 'registered (cons 'name name) (cons 'summary summary)))))))))))))
