;;; layouts-test.scm -- Guile-only unit test of layout presets,
;;; dump/apply round-trips, and persistence.
;;;
;;; Run with:
;;;   guile -L scheme tests/layouts-test.scm
;;;
;;; Same stub pattern as tests/frames-test.scm.

(use-modules (srfi srfi-1) (minde foundation serialization))

;; ---------------------------------------------------------------------
;; Stubs recording calls, standing in for the Rust-side subrs.
;; ---------------------------------------------------------------------

(define %placements (make-hash-table)) ; id -> (x y w h)
(define %focused #f)
(define %messages '())

(define (wm-place-window id x y w h)
  (hash-set! %placements id (list x y w h))
  #t)

(define (wm-focus-window id) (set! %focused id) #t)
(define (wm-close-window id) #t)
(define (wm-clear-focus) (set! %focused #f) #t)
(define (wm-focus-rect x y w h) #t)
(define (wm-log msg) #t)
(define (wm-message text . _) (set! %messages (cons text %messages)) #t)

;; Persistence goes to a scratch file, not the user's config.
(define %layouts-file (string-append (or (getenv "TMPDIR") "/tmp")
                                     (format #f "/minde-layouts-test-~a.scm" (getpid))))
(setenv "MINDE_LAYOUTS_FILE" %layouts-file)
(when (file-exists? %layouts-file) (delete-file %layouts-file))

(use-modules (minde compositor frames))
(use-modules (minde layouts) (minde compositor model))

;; ---------------------------------------------------------------------
;; Tiny assertion helpers
;; ---------------------------------------------------------------------

(define %failures 0)

(define (check name got expected)
  (if (equal? got expected)
      (format #t "ok - ~a~%" name)
      (begin
        (set! %failures (+ %failures 1))
        (format #t "FAIL - ~a: expected ~s, got ~s~%" name expected got))))

(define (check-true name got) (check name (if got #t #f) #t))

;; ---------------------------------------------------------------------
;; Setup: 1280x720 output, three windows in the single default frame.
;; ---------------------------------------------------------------------

(update-output-geometry! 0 0 1280 720)
(track-window-map! 1 "one" "a")
(track-window-map! 2 "two" "b")
(track-window-map! 3 "three" "c")

;; ---------------------------------------------------------------------
;; apply-layout!: main + right column (2/3 | stacked halves), windows
;; redistributed with the current window (3) into the first leaf.
;; ---------------------------------------------------------------------

(define-layout! "ms" '(hsplit 2/3 leaf (vsplit 1/2 leaf leaf)))
(check-true "layout registered" (member "ms" (layout-names)))

(apply-layout! "ms")

;; Leaf rects: (0 0 853 720), (853 0 427 360), (853 360 427 360);
;; windows placed border-inset (3px).
(check "current window 3 fills the main (left) leaf"
       (hash-ref %placements 3)
       (list 3 3 847 714))
(check "window 1 in the top-right leaf"
       (hash-ref %placements 1)
       (list 856 3 421 354))
(check "window 2 in the bottom-right leaf"
       (hash-ref %placements 2)
       (list 856 363 421 354))
(check "focus on the first leaf's window" %focused 3)
(check "window count preserved" (frame-tree-window-count) 3)

(check-true "unknown layout echoes an error, no crash"
            (begin (apply-layout! "nope")
                   (string-contains (car %messages) "no layout")))

;; ---------------------------------------------------------------------
;; dump-layout-spec round-trip: dump, re-apply, geometry unchanged.
;; ---------------------------------------------------------------------

(define %dumped (dump-layout-spec))
(check-true "dump is an hsplit" (eq? (car %dumped) 'hsplit))
(define-layout! "dumped" %dumped)
(apply-layout! "dumped")
(check "round-trip keeps the main leaf geometry"
       (hash-ref %placements 3)
       (list 3 3 847 714))
(check "round-trip keeps the stacked leaves"
       (hash-ref %placements 2)
       (list 856 363 421 354))

;; ---------------------------------------------------------------------
;; Persistence stores explicit snapshots, leaving configuration presets live.
;; ---------------------------------------------------------------------

(save-layout! "snap")
(check-true "layouts file written" (file-exists? %layouts-file))
(check "saved snapshot equals the live dump" (layout-spec "snap") (dump-layout-spec))
(load-layouts!)
(check-true "load-layouts! keeps the snapshot present"
            (member "snap" (layout-names)))
(check-true "saved echoed" (string-contains (car %messages) "saved layout"))
(check "saving a snapshot excludes unsaved configuration definitions"
       (map car (read-versioned-datum-file %layouts-file 'minde-layouts 1))
       '("snap"))
(collapse-to-one-frame!)
(save-layout! "second")
(check "saving another snapshot retains earlier snapshots"
       (read-versioned-datum-file %layouts-file 'minde-layouts 1)
       (list (cons "snap" %dumped) '("second" . leaf)))

;; Old files can already contain built-ins: upgraded definitions must win.
(write-versioned-datum-file %layouts-file 'minde-layouts 1
                           '(("full" . leaf) ("old-user" . leaf)))
(define-layout! "full" '(hsplit 1/2 leaf leaf))
(load-layouts!)
(check "configuration overrides a legacy saved built-in"
       (layout-spec "full") '(hsplit 1/2 leaf leaf))
(check "legacy user snapshots still load" (layout-spec "old-user") 'leaf)
(write-versioned-datum-file %layouts-file 'minde-layouts 1
                           '(("old-user" vsplit 1/2 leaf leaf)))
(load-layouts!)
(check "user snapshots can be updated by reloading"
       (layout-spec "old-user") '(vsplit 1/2 leaf leaf))

;; Loading merges like registering each entry in turn: untouched names keep
;; their place, reloaded names move to the end in order of their last
;; occurrence with its spec, configuration names are skipped, and the
;; revision advances once per registered entry.
(let ((before (layout-names))
      (revision (@@ (minde compositor revision) %revision)))
  (write-versioned-datum-file %layouts-file 'minde-layouts 1
                             '(("dup" . leaf) ("full" . leaf) ("old-user" . leaf)
                               ("dup" vsplit 1/2 leaf leaf) ("new" . leaf)))
  (load-layouts!)
  (check "bulk load keeps untouched names first, then last occurrences"
         (layout-names)
         (append (remove (lambda (name) (member name '("dup" "old-user" "new"))) before)
                 '("old-user" "dup" "new")))
  (check "bulk load keeps the last occurrence's spec"
         (layout-spec "dup") '(vsplit 1/2 leaf leaf))
  (check "bulk load leaves configuration presets alone"
         (layout-spec "full") '(hsplit 1/2 leaf leaf))
  (check "bulk load advances the revision once per registration"
         (- (@@ (minde compositor revision) %revision) revision) 4))
(write-versioned-datum-file %layouts-file 'minde-layouts 1
                           '(("old-user" vsplit 1/2 leaf leaf)))

;; A configuration preset replaces a saved layout of its name on every
;; load, so saving under that name must not report success.
(check "saving under a configuration preset is refused" (save-layout! "full") #f)
(check-true "the refusal names the conflict"
            (string-contains (car %messages) "defined by the configuration"))
(check "a refused save leaves the preset registered"
       (layout-spec "full") '(hsplit 1/2 leaf leaf))
(check "a refused save leaves the file untouched"
       (read-versioned-datum-file %layouts-file 'minde-layouts 1)
       '(("old-user" vsplit 1/2 leaf leaf)))

(let* ((shared (list 'vsplit 1/2 'leaf 'leaf))
       (spec (list 'hsplit 1/2 shared shared)))
  (check-true "layout validation accepts a shared subtree" (valid-layout-spec? spec))
  (apply-layout-spec! spec)
  (let ((fs (frame-leaves (current-tree))))
    (check "shared specs build independent frame records"
           (length (delete-duplicates fs eq?)) 4))
  (set-car! (cddr shared) spec)
  (check "layout validation rejects a child cycle" (valid-layout-spec? spec) #f))
(let ((cyclic-spine (list 'hsplit 1/2 'leaf 'leaf)))
  (set-cdr! (last-pair cyclic-spine) cyclic-spine)
  (check "layout validation rejects a cdr cycle" (valid-layout-spec? cyclic-spine) #f))

(update-output-geometry! -11 13 101 79)
(apply-layout-spec! '(hsplit 1/2 leaf (vsplit 1/2 leaf leaf)))
(check "dump uses the exact rounded widths and heights on an offset head"
       (dump-layout-spec) '(hsplit 50/101 leaf (vsplit 40/79 leaf leaf)))

(apply-layout-spec! 'leaf)
(set-frame-window-ids! (current-frame) '(1 2 1 1 3 4))
(set-frame-current-window! (current-frame) 4)
(apply-layout-spec! '(hsplit 1/2 leaf leaf))
(check "redistribution keeps first occurrences on each leaf and preserves mirrored IDs"
       (cdr (dump-frames)) '(((4 2 1) (1 3)) (4 1) 0))
(restore-frames! '((hsplit 1/2 leaf leaf) ((91 4 4)) (91) 8))
(check "restore preserves duplicate live orphans, pads missing stacks and clamps selection"
       (cdr (dump-frames)) '(((4 4 2 1 1 3) ()) (4 #f) 1))

(delete-file %layouts-file)

;; ---------------------------------------------------------------------

(if (zero? %failures)
    (begin
      (format #t "all tests passed~%")
      (exit 0))
    (begin
      (format #t "~a test(s) FAILED~%" %failures)
      (exit 1)))
