;;; menu.scm -- multi-line navigable menu, StumpWM's select-from-menu.
;;;
;;; Renders a list of items in the message overlay (which is already
;;; multi-line; see render_message in src/render.rs) with a "> " marker
;;; on the selected row, and owns the keyboard while open -- init.scm's
;;; wm-handle-key delegates every keypress here while (menu-active?),
;;; exactly like the input prompt.
;;;
;;; Keys: C-n/C-p/Down/Up move, digits jump into the visible page,
;;; Return selects, C-g/Escape aborts. Printable characters narrow the
;;; list incrementally (StumpWM's menu search); BackSpace widens it
;;; again. Pass #:filter? #f to disable filtering, which frees j/k for
;;; navigation (rat-free StumpWM style).
;;;
;;; Same load-time constraint as frames.scm: nothing here calls a wm-*
;;; Rust subr at module load time.

(define-module (minde ui menu)
  #:use-module (srfi srfi-9)
  #:use-module (ice-9 optargs)
  #:export (configure-menu-ui!
            select-from-menu
            menu-active?
            menu-handle-key!
            menu-abort!))

(define %show (lambda (text duration) #f))
(define %clear (lambda () #f))
(define %set-key-repeat (lambda (enabled?) #f))

(define* (configure-menu-ui! #:key show clear set-key-repeat)
  "Inject display operations. Omitted operations retain their current value."
  (when show (set! %show show))
  (when clear (set! %clear clear))
  (when set-key-repeat (set! %set-key-repeat set-key-repeat)))

(define (show! text) (%show text 0))
(define (clear!) (%clear))

;; ---------------------------------------------------------------------
;; State
;; ---------------------------------------------------------------------

;; ITEMS is the full vector of (label . value) pairs. VIEW is the filtered
;; vector, SELECTED indexes into VIEW, and OFFSET is the first
;; visible row (scrolling window of %page-size rows).
(define-record-type <menu-state>
  (make-menu-state prompt items view selected offset filter filter?
                   on-select on-abort)
  menu-state?
  (prompt menu-prompt)
  (items menu-items)
  (view menu-view set-menu-view!)
  (selected menu-selected set-menu-selected!)
  (offset menu-offset set-menu-offset!)
  (filter menu-filter set-menu-filter!)
  (filter? menu-filter?)
  (on-select menu-on-select)
  (on-abort menu-on-abort))

(define %menu #f)

;; Rows shown at once; the message overlay caps its own height too, so
;; keep this comfortably below a 720p screen's line budget.
(define %page-size 15)

(define (menu-active?) (and %menu #t))

(define* (select-from-menu items on-select
                           #:key (prompt "") (on-abort #f) (filter? #t))
  "Opens a menu over ITEMS -- (label . value) pairs, or plain strings
(which stand for themselves). ON-SELECT is called with the chosen
item's value; ON-ABORT (if given) on C-g/Escape."
  (let* ((normalized (list->vector items))
         (count (vector-length normalized)))
    (if (zero? count)
        (%show "nothing to select" 1500)
        (begin
          (do ((i 0 (+ i 1))) ((= i count))
            (let ((item (vector-ref normalized i)))
              (unless (pair? item)
                (vector-set! normalized i (cons item item)))))
          (set! %menu (make-menu-state prompt normalized normalized 0 0 "" filter?
                                       on-select on-abort))
          ;; Menus consume every key; let held keys (C-n/C-p paging,
          ;; BackSpace in the filter) repeat compositor-side.
          (%set-key-repeat #t)
          (redraw!)))))

;; ---------------------------------------------------------------------
;; Rendering
;; ---------------------------------------------------------------------

(define (redraw!)
  (let* ((m %menu)
         (view (menu-view m))
         (off (menu-offset m))
         (sel (menu-selected m))
         (count (vector-length view))
         (end (min count (+ off %page-size)))
         (footer (if (< end count)
                     (list (string-append "  ... (" (number->string (- count end))
                                          " more)"))
                     '()))
         (header (string-append
                  (menu-prompt m)
                  (if (string-null? (menu-filter m))
                      ""
                      (string-append " [" (menu-filter m) "]"))))
         (rows
          (if (= off end)
              '("  (no match)")
              (let loop ((i off) (acc '()))
                (if (= i end)
                    (reverse! acc footer)
                    (let ((row (- i off))
                          (label (car (vector-ref view i))))
                      (loop (+ i 1)
                            (cons (string-append
                                   (if (= i sel) "> " "  ")
                                   (if (< row 10) (number->string row) " ")
                                   " "
                                   (if (string? label) label (format #f "~a" label)))
                                  acc))))))))
    (show! (string-join (if (string-null? header) rows (cons header rows)) "\n"))))

;; ---------------------------------------------------------------------
;; Navigation / filtering
;; ---------------------------------------------------------------------

(define (move-selection! delta)
  (let* ((m %menu)
         (n (vector-length (menu-view m))))
    (when (> n 0)
      (set-menu-selected! m (modulo (+ (menu-selected m) delta) n))
      ;; Wrapping jumps need the offset re-derived, not just nudged.
      (let ((sel (menu-selected m)))
        (set-menu-offset! m (max 0 (min (menu-offset m) sel)))
        (when (>= sel (+ (menu-offset m) %page-size))
          (set-menu-offset! m (- sel (- %page-size 1))))))
    (redraw!)))

(define (apply-filter!)
  (let* ((m %menu)
         (items (menu-items m))
         (f (string-downcase (menu-filter m))))
    (set-menu-view!
     m (if (string-null? f)
           items
           (let ((count (vector-length items)))
             (let loop ((i 0) (matches '()))
               (if (= i count)
                   (list->vector (reverse! matches))
                   (let ((item (vector-ref items i)))
                     (loop (+ i 1)
                           (if (string-contains (string-downcase (car item)) f)
                               (cons item matches)
                               matches))))))))
    (set-menu-selected! m 0)
    (set-menu-offset! m 0)
    (redraw!)))

(define (close!)
  (set! %menu #f)
  (%set-key-repeat #f)
  (clear!))

(define (menu-abort!)
  (let ((m %menu))
    (close!)
    (when (and m (menu-on-abort m))
      ((menu-on-abort m)))))

(define (select-current!)
  (let* ((m %menu)
         (view (menu-view m))
         (sel (menu-selected m)))
    (if (>= sel (vector-length view))
        (menu-abort!)
        (let ((value (cdr (vector-ref view sel)))
              (on-select (menu-on-select m)))
          (close!)
          (on-select value)))))

(define (select-visible-digit! d)
  "Digits select from the visible page (matching the numbers drawn)."
  (let* ((m %menu)
         (idx (+ (menu-offset m) d)))
    (when (< idx (vector-length (menu-view m)))
      (set-menu-selected! m idx)
      (select-current!))))

(define (menu-handle-key! mods keysym-name utf8)
  "Handles one keypress while the menu is open. Always returns #t (the
menu owns the keyboard)."
  (let* ((m %menu)
         (ctrl? (positive? (logand mods 4)))
         (key (if ctrl? (string-append "C-" keysym-name) keysym-name)))
    (cond
     ((or (equal? key "C-g") (string=? keysym-name "Escape"))
      (menu-abort!))
     ((member keysym-name '("Return" "KP_Enter")) (select-current!))
     ((or (equal? key "C-n") (string=? keysym-name "Down")) (move-selection! 1))
     ((or (equal? key "C-p") (string=? keysym-name "Up")) (move-selection! -1))
     ((and (not (menu-filter? m)) (equal? key "j")) (move-selection! 1))
     ((and (not (menu-filter? m)) (equal? key "k")) (move-selection! -1))
     ((and (= (string-length keysym-name) 1)
           (char-numeric? (string-ref keysym-name 0))
           (not ctrl?))
      (select-visible-digit! (- (char->integer (string-ref keysym-name 0))
                                (char->integer #\0))))
     ((string=? keysym-name "BackSpace")
      (let ((f (menu-filter m)))
        (unless (string-null? f)
          (set-menu-filter! m (substring f 0 (- (string-length f) 1)))
          (apply-filter!))))
     ((and (menu-filter? m) (string? utf8) (= (string-length utf8) 1)
           (not ctrl?))
      (set-menu-filter! m (string-append (menu-filter m) utf8))
      (apply-filter!))
     (else #t)))
  #t)
