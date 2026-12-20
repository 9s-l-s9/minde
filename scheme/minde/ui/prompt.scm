;;; input.scm -- native input prompt, StumpWM's read-one-line.
;;;
;;; The compositor itself prompts for a line of input in the message
;;; overlay: no external launcher involved. init.scm delegates every
;;; keypress here while a prompt is active. Editing keys mirror StumpWM's
;;; *input-map* (input.lisp).
;;;
;;; Same load-time constraint as frames.scm: nothing here calls a wm-*
;;; Rust subr at module load time.

(define-module (minde ui prompt)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:export (configure-prompt-ui!
            read-one-line
            input-active?
            input-owned?
            input-handle-key!
            input-paste!
            input-abort!))

;; ---------------------------------------------------------------------
;; Rust subrs, looked up dynamically (see frames.scm for why)
;; ---------------------------------------------------------------------

(define %show (lambda (text duration) #f))
(define %clear (lambda () #f))
(define %set-key-repeat (lambda (enabled?) #f))
(define %request-paste (lambda () #f))
(define %set-clipboard (lambda (text) #f))

(define* (configure-prompt-ui! #:key show clear set-key-repeat
                               request-paste set-clipboard)
  "Inject display and clipboard operations. Omitted operations keep their
current value, allowing this module to run without a compositor."
  (when show (set! %show show))
  (when clear (set! %clear clear))
  (when set-key-repeat (set! %set-key-repeat set-key-repeat))
  (when request-paste (set! %request-paste request-paste))
  (when set-clipboard (set! %set-clipboard set-clipboard)))

(define (show! text) (%show text 0))
(define (clear!) (%clear))

;; ---------------------------------------------------------------------
;; State
;; ---------------------------------------------------------------------

(define-record-type <input-state>
  (make-input-state prompt buffer cursor on-submit on-abort completions
                    comp-matches comp-index history-key history-pos saved)
  input-state?
  (prompt in-prompt)
  (buffer in-buffer set-in-buffer!)
  (cursor in-cursor set-in-cursor!)
  (on-submit in-on-submit)
  (on-abort in-on-abort)
  (completions in-completions)
  (comp-matches in-comp-matches set-in-comp-matches!)
  (comp-index in-comp-index set-in-comp-index!)
  (history-key in-history-key)
  (history-pos in-history-pos set-in-history-pos!)
  (saved in-saved set-in-saved!))

(define %current #f)

;; Store entries oldest first so new submissions append and navigation
;; can index from the end in most-recent-first order.
(define-record-type <history>
  (make-history lines length)
  history?
  (lines history-lines set-history-lines!)
  (length history-length set-history-length!))

(define %histories (make-hash-table))

(define (input-active?)
  "Returns true while a one-line input prompt owns keyboard input."
  (and %current #t))

(define (input-owned? callback)
  "Whether CALLBACK still owns the prompt. Timers must not close a newer one."
  (and %current (eq? callback (in-on-submit %current))))

(define* (read-one-line prompt on-submit
                        #:key (completions '()) (initial "") (history 'default)
                        (on-abort #f))
  "Prompts for a line of input in the message overlay. ON-SUBMIT is
called with the entered string on RET; ON-ABORT (if given) on C-g/ESC.
COMPLETIONS is a list of strings or a thunk returning one (TAB cycles
prefix matches). HISTORY names the history list (C-p/C-n)."
  (set! %current
        (make-input-state prompt initial (string-length initial)
                          on-submit on-abort completions
                          #f 0 history -1 ""))
  ;; The prompt consumes every key, so clients never auto-repeat them;
  ;; have the compositor re-fire held keys until the prompt closes.
  (%set-key-repeat #t)
  (redraw!))

;; ---------------------------------------------------------------------
;; Rendering
;; ---------------------------------------------------------------------

(define (redraw!)
  (let* ((i %current)
         (buf (in-buffer i))
         (pos (in-cursor i)))
    (show! (string-append (in-prompt i)
                          (substring buf 0 pos) "|" (substring buf pos)))))

;; ---------------------------------------------------------------------
;; Buffer editing primitives
;; ---------------------------------------------------------------------

(define (insert! s)
  (let* ((i %current) (buf (in-buffer i)) (pos (in-cursor i)))
    (set-in-buffer! i (string-append (substring buf 0 pos) s (substring buf pos)))
    (set-in-cursor! i (+ pos (string-length s)))))

(define (delete-backward!)
  (let* ((i %current) (buf (in-buffer i)) (pos (in-cursor i)))
    (when (> pos 0)
      (set-in-buffer! i (string-append (substring buf 0 (- pos 1)) (substring buf pos)))
      (set-in-cursor! i (- pos 1)))))

(define (delete-forward!)
  (let* ((i %current) (buf (in-buffer i)) (pos (in-cursor i)))
    (when (< pos (string-length buf))
      (set-in-buffer! i (string-append (substring buf 0 pos) (substring buf (+ pos 1)))))))

(define (move! delta)
  (let ((i %current))
    (set-in-cursor! i (max 0 (min (string-length (in-buffer i))
                                  (+ (in-cursor i) delta))))))

(define (word-char? c) (or (char-alphabetic? c) (char-numeric? c)))

(define (word-boundary buf pos dir)
  "Position after moving one word in DIR (+1/-1) from POS."
  (let ((len (string-length buf)))
    (if (> dir 0)
        (let skip ((p pos))
          (cond ((>= p len) len)
                ((not (word-char? (string-ref buf p))) (skip (+ p 1)))
                (else (let eat ((p p))
                        (if (and (< p len) (word-char? (string-ref buf p)))
                            (eat (+ p 1)) p)))))
        (let skip ((p pos))
          (cond ((<= p 0) 0)
                ((not (word-char? (string-ref buf (- p 1)))) (skip (- p 1)))
                (else (let eat ((p p))
                        (if (and (> p 0) (word-char? (string-ref buf (- p 1))))
                            (eat (- p 1)) p))))))))

(define (input-paste! text)
  "Inserts TEXT (clipboard contents delivered async by Rust via
handle-paste!) at point. No-op if the prompt closed in the meantime;
newlines collapse to spaces since the prompt is a single line."
  (when (and %current text (not (string-null? text)))
    (insert! (string-map (lambda (c) (if (or (eqv? c #\newline)
                                             (eqv? c #\return))
                                         #\space c))
                         text))
    (redraw!)))

(define (kill-region! start end)
  (let* ((i %current) (buf (in-buffer i)))
    (set-in-buffer! i (string-append (substring buf 0 start) (substring buf end)))
    (set-in-cursor! i start)))

;; ---------------------------------------------------------------------
;; Completion (prefix match, TAB cycles -- StumpWM input-refine-prefix)
;; ---------------------------------------------------------------------

(define (completion-candidates)
  (let ((c (in-completions %current)))
    (if (procedure? c) (c) c)))

(define (complete! dir)
  (let ((i %current))
    (unless (in-comp-matches i)
      (let ((prefix (in-buffer i)))
        (set-in-comp-matches!
         i (list->vector
            (filter (lambda (s) (string-prefix? prefix s))
                    (completion-candidates))))
        (set-in-comp-index! i (if (> dir 0) -1 0))))
    (let* ((matches (in-comp-matches i))
           (count (vector-length matches)))
      (when (> count 0)
        (let ((index (modulo (+ (in-comp-index i) dir) count)))
          (set-in-comp-index! i index)
          (set-in-buffer! i (vector-ref matches index))
          (set-in-cursor! i (string-length (in-buffer i))))))))

(define (reset-completion!)
  (set-in-comp-matches! %current #f))

;; ---------------------------------------------------------------------
;; History
;; ---------------------------------------------------------------------

(define (history-push! key line)
  (unless (string-null? line)
    (let ((history (hash-ref %histories key)))
      (unless history
        (set! history (make-history (make-vector 8) 0))
        (hash-set! %histories key history))
      (let ((lines (history-lines history))
            (count (history-length history)))
        (unless (and (> count 0) (string=? (vector-ref lines (- count 1)) line))
          (when (= count (vector-length lines))
            (let ((next (make-vector (* 2 count))))
              (vector-copy! next 0 lines)
              (set-history-lines! history next)
              (set! lines next)))
          (vector-set! lines count line)
          (set-history-length! history (+ count 1)))))))

(define (history-move! dir)
  (let* ((i %current)
         (history (hash-ref %histories (in-history-key i)))
         (count (if history (history-length history) 0))
         (pos (+ (in-history-pos i) dir)))
    (when (= (in-history-pos i) -1)
      (set-in-saved! i (in-buffer i)))
    (cond
     ((< pos -1) #f)
     ((= pos -1)
      (set-in-history-pos! i -1)
      (set-in-buffer! i (in-saved i))
      (set-in-cursor! i (string-length (in-buffer i))))
     ((< pos count)
      (set-in-history-pos! i pos)
      (set-in-buffer! i (vector-ref (history-lines history) (- count pos 1)))
      (set-in-cursor! i (string-length (in-buffer i)))))))

;; ---------------------------------------------------------------------
;; Finishing
;; ---------------------------------------------------------------------

(define (submit!)
  (let* ((i %current)
         (line (in-buffer i))
         (cb (in-on-submit i)))
    (history-push! (in-history-key i) line)
    (set! %current #f)
    (%set-key-repeat #f)
    (clear!)
    (cb line)))

(define (input-abort!)
  "Closes the active prompt and invokes its optional abort callback."
  (let ((cb (and %current (in-on-abort %current))))
    (set! %current #f)
    (%set-key-repeat #f)
    (clear!)
    (when cb (cb))))

;; ---------------------------------------------------------------------
;; Key dispatch (StumpWM *input-map* subset)
;; ---------------------------------------------------------------------

;; Modifier bit values mirror init.scm: shift=1 ctrl=4 alt=8 super=64.
(define (ctrl? mods) (logtest mods 4))
(define (alt? mods) (logtest mods 8))
(define (super? mods) (logtest mods 64))

(define (input-handle-key! mods keysym-name utf8)
  "Handles one keypress while a prompt is active. Always consumes (#t)."
  (let* ((i %current)
         (buf (in-buffer i))
         (pos (in-cursor i))
         (key (if (and (ctrl? mods) (= 1 (string-length keysym-name)))
                  (string-append "C-" keysym-name)
                  keysym-name))
         (meta-key (if (and (alt? mods) (= 1 (string-length keysym-name)))
                       (string-append "M-" keysym-name)
                       #f)))
    ;; Any key other than TAB restarts completion matching.
    (unless (member keysym-name '("Tab" "ISO_Left_Tab"))
      (reset-completion!))
    (cond
     ((member keysym-name '("Return" "KP_Enter")) (submit!))
     ((or (string=? keysym-name "Escape") (equal? key "C-g")) (input-abort!))
     ((string=? keysym-name "BackSpace")
      (if (or (ctrl? mods) (alt? mods))
          (kill-region! (word-boundary buf pos -1) pos)
          (delete-backward!))
      (redraw!))
     ((or (string=? keysym-name "Delete") (equal? key "C-d")) (delete-forward!) (redraw!))
     ((equal? meta-key "M-d") (kill-region! pos (word-boundary buf pos 1)) (redraw!))
     ((or (string=? keysym-name "Left") (equal? key "C-b")) (move! -1) (redraw!))
     ((or (string=? keysym-name "Right") (equal? key "C-f")) (move! 1) (redraw!))
     ((equal? meta-key "M-b")
      (set-in-cursor! i (word-boundary buf pos -1)) (redraw!))
     ((equal? meta-key "M-f")
      (set-in-cursor! i (word-boundary buf pos 1)) (redraw!))
     ((or (string=? keysym-name "Home") (equal? key "C-a"))
      (set-in-cursor! i 0) (redraw!))
     ((or (string=? keysym-name "End") (equal? key "C-e"))
      (set-in-cursor! i (string-length buf)) (redraw!))
     ;; Clipboard: C-y (StumpWM/Emacs yank) or C-v requests the current
     ;; selection from Rust; the text arrives asynchronously via
     ;; handle-paste! -> input-paste!. M-w copies the buffer.
     ((or (equal? key "C-y") (equal? key "C-v"))
      (%request-paste))
     ((equal? meta-key "M-w")
      (%set-clipboard buf)
      (redraw!))
     ((equal? key "C-k") (kill-region! pos (string-length buf)) (redraw!))
     ((equal? key "C-u") (kill-region! 0 pos) (redraw!))
     ((or (string=? keysym-name "Up") (equal? key "C-p")) (history-move! 1) (redraw!))
     ((or (string=? keysym-name "Down") (equal? key "C-n")) (history-move! -1) (redraw!))
     ((string=? keysym-name "Tab") (complete! 1) (redraw!))
     ((string=? keysym-name "ISO_Left_Tab") (complete! -1) (redraw!))
     ;; Self-insert: whatever text the keymap says this key produces.
     ((and (not (string-null? utf8)) (not (ctrl? mods)) (not (super? mods)))
      (insert! utf8) (redraw!))
     (else #f)) ; unknown chord: swallow silently (modifiers, F-keys, ...)
    #t))
