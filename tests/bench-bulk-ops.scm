;;; bench-bulk-ops.scm -- micro-benchmarks of bulk policy operations.
;;;
;;; Run with:
;;;   guile -L scheme tests/bench-bulk-ops.scm CASE [ITERATIONS]
;;;
;;; CASE is one of heads2 heads4 merge delete pull-marked sticky park
;;; map-rules-R retitle-rules-R (R = 10, 100, 1000) restore layouts json
;;; drift echo-windows remap-miss geometry. Each case builds its state
;;; untimed, then times only the operation under test, and prints one line:
;;;   CASE cpu-ms wall-ms allocated-bytes work
;;; WORK counts stubbed compositor calls (plus a case-specific state
;;; summary), so runs of two checkouts can be checked for equal work.
;;; Timing is reported, never asserted.

(use-modules (srfi srfi-1) (ice-9 format))

(define %calls 0)
(define (call!) (set! %calls (+ %calls 1)) #t)
(define %float-ids '())
(define %titles (make-hash-table))
(define (wm-place-window id x y w h) (call!))
(define (wm-place-float id x y w h) (call!))
(define (wm-set-floating id on) (call!))
(define (wm-raise-window id) (call!))
(define (wm-focus-window id) (call!))
(define (wm-close-window id) (call!))
(define (wm-clear-focus) (call!))
(define (wm-focus-rect x y w h) (call!))
(define (wm-output-geometry) (list 0 0 1920 1080))
(define (wm-log msg) #t)
(define (wm-message text . _) #t)
(define (wm-window-geometry id) #f)
(define (wm-floating-ids) %float-ids)
(define (wm-window-title id) (hash-ref %titles id))
(define (wm-transient-ids) '())

(define %bench-dir
  (string-append (or (getenv "TMPDIR") "/tmp") "/minde-bench-bulk-"
                 (number->string (getpid))))
(mkdir %bench-dir)
(setenv "MINDE_LAYOUTS_FILE" (string-append %bench-dir "/layouts.scm"))
(setenv "MINDE_RULES_FILE" (string-append %bench-dir "/rules.scm"))

(use-modules (minde compositor frames) (minde compositor model)
             (minde groups) (minde layouts) (minde control-json)
             (minde foundation geometry) (minde foundation serialization))

(define split-current-frame! (@@ (minde compositor frames) split-current-frame!))
(define find-group-by-name (@@ (minde groups) find-group-by-name))
(define window-group (@@ (minde groups) window-group))

(define case-name (cadr (command-line)))
(define iterations
  (if (pair? (cddr (command-line))) (string->number (caddr (command-line))) 20))

;; Timed region accumulators.
(define %cpu 0) (define %wall 0) (define %alloc 0)
(define (allocated) (assq-ref (gc-stats) 'heap-total-allocated))
(define-syntax-rule (timed body ...)
  (let ((cpu (get-internal-run-time)) (wall (get-internal-real-time))
        (bytes (allocated)))
    (let ((result (begin body ...)))
      (set! %alloc (+ %alloc (- (allocated) bytes)))
      (set! %cpu (+ %cpu (- (get-internal-run-time) cpu)))
      (set! %wall (+ %wall (- (get-internal-real-time) wall)))
      result)))

(define next-id 1)
(define* (map-window! #:optional (app "app") (title "title"))
  (let ((id next-id))
    (set! next-id (+ id 1))
    (hash-set! %titles id (cons title app))
    (handle-window-map! id title app)
    id))
(define (map-windows! n . args) (list-tabulate n (lambda (_) (apply map-window! args))))
(define (fill-frames! n)
  ;; Four leaves with N windows spread over them.
  (split-current-frame! 'horizontal)
  (split-current-frame! 'vertical)
  (focus-next-frame!)
  (split-current-frame! 'vertical)
  (let loop ((i 0) (ids '()))
    (if (= i n) (reverse ids)
        (begin (when (zero? (modulo i (max 1 (quotient n 4)))) (focus-next-frame!))
               (loop (+ i 1) (cons (map-window!) ids))))))
(define (unmap-all! ids) (for-each handle-window-unmap! ids))

(define %work-extra 0)

(define (heads-case n-heads)
  (let* ((all '((10 0 0 1920 1080) (11 1920 0 1280 1024)
                (12 3200 0 1280 1024) (13 0 1080 1920 1080)))
         (connected (list-head all n-heads)))
    (handle-heads-change! connected)
    (for-each
     (lambda (group)
       (switch-to-group! group)
       (for-each (lambda (head) (focus-head! (car head)) (fill-frames! 60)) connected))
     '(1 2 0))
    (do ((i 0 (+ i 1))) ((= i iterations))
      (timed
       (handle-heads-change! (list (car connected)))
       ;; Explicit moves and closes while undocked cancel old returns.
       (do ((k 0 (+ k 1))) ((= k 3))
         (focus-next-window!) (move-window! 'right))
       (handle-window-unmap! (car (all-window-ids)))
       (handle-heads-change! connected))
      (map-window!))
    (set! %work-extra (length (all-window-ids)))))

(define (merge-case)
  (fill-frames! 40)
  (do ((i 0 (+ i 1))) ((= i iterations))
    (let ((g (create-group-in-background! (format #f "M~a" i))))
      (switch-to-group! g)
      (let ((ids (fill-frames! 300)))
        (for-each float-window! (list-head ids 10))
        (switch-to-group! 0)
        (timed (merge-group-into-current! g))
        (set! %work-extra (+ %work-extra (length (all-window-ids))))
        (unmap-all! ids)))))

(define (delete-case)
  (switch-to-group! 1)
  (fill-frames! 40)
  (switch-to-group! 0)
  (do ((i 0 (+ i 1))) ((= i iterations))
    (let ((g (create-group! (format #f "D~a" i))))
      (let ((ids (fill-frames! 300)))
        (for-each float-window! (list-head ids 10))
        (timed (delete-current-group!))
        (set! %work-extra (+ %work-extra (length (all-window-ids))))
        (unmap-all! ids)
        (switch-to-group! 0)))))

(define (pull-marked-case)
  (fill-frames! 40)
  (do ((i 0 (+ i 1))) ((= i iterations))
    (let ((ids (list-tabulate 4 (lambda (_) (focus-next-frame!) (map-windows! 60)))))
      (for-each (lambda (id) (focus-window-by-id! id) (mark-window-toggle!))
                (concatenate ids))
      (timed (pull-marked!))
      (set! %work-extra (+ %work-extra (length (frame-window-ids (current-frame)))))
      (unmap-all! (concatenate ids)))))

(define (sticky-case)
  (for-each (lambda (g) (switch-to-group! g) (fill-frames! 150)) '(1 2 0))
  (for-each (lambda (id) (focus-window-by-id! id) (toggle-always-show!))
            (list-head (all-window-ids) 12))
  (do ((i 0 (+ i 1))) ((= i iterations))
    (timed (switch-to-group! 1) (switch-to-group! 2) (switch-to-group! 0)))
  (set! %work-extra (length (all-window-ids))))

(define (park-case)
  (for-each (lambda (g) (switch-to-group! g) (fill-frames! 400)) '(1 0))
  (do ((i 0 (+ i 1))) ((= i iterations))
    (timed (switch-to-group! 1) (switch-to-group! 0)))
  (set! %work-extra (length (all-window-ids))))

(define (rules! count)
  ;; Mostly exact app-id rules, with a sprinkle of title-only rules; only
  ;; app-NNN windows match, late in the list.
  (do ((i 0 (+ i 1))) ((= i count))
    (if (zero? (modulo i 10))
        (add-placement-rule! #:title (format #f "title-~a" i) #:group "II")
        (add-placement-rule! #:app-id (format #f "app-~a" i) #:group "III"
                             #:float? (zero? (modulo i 7))))))

(define (map-rules-case count)
  (rules! count)
  (do ((i 0 (+ i 1))) ((= i iterations))
    (let ((ids (timed (list-tabulate 100 (lambda (k)
                                           (map-window! (format #f "app-~a" (- count 1 (modulo k 3)))
                                                        "plain"))))))
      (set! %work-extra (+ %work-extra (length (all-window-ids))))
      (unmap-all! ids))))

(define (retitle-rules-case count)
  (rules! count)
  (let ((ids (map-windows! 100 "unmatched" "plain")))
    (do ((i 0 (+ i 1))) ((= i iterations))
      (timed (for-each (lambda (id)
                         (handle-window-title-change! id (format #f "plain ~a" (modulo i 2))
                                                      "unmatched"))
                       ids)))
    (set! %work-extra (length (all-window-ids)))))

(define (restore-case)
  (for-each (lambda (g) (switch-to-group! g) (fill-frames! 800)
                    (for-each float-window! (list-head (all-window-ids) 40)))
            '(1 2 0))
  (let ((file (string-append %bench-dir "/desktop.scm")))
    (dump-desktop-to-file file)
    (do ((i 0 (+ i 1))) ((= i iterations))
      (timed (restore-from-file file)))
    (set! %work-extra (length (all-window-ids)))))

(define (layouts-case)
  (define-layout! "config-0" 'leaf)
  (write-versioned-datum-file
   (getenv "MINDE_LAYOUTS_FILE") 'minde-layouts 1
   (list-tabulate 1500 (lambda (i)
                         (cons (format #f "~a-~a" (if (zero? (modulo i 50)) "config" "saved")
                                       (modulo i 1000))
                               (if (even? i) 'leaf '(hsplit 1/2 leaf leaf))))))
  (do ((i 0 (+ i 1))) ((= i iterations))
    (timed (load-layouts!)))
  (set! %work-extra (length (layout-names))))

(define (json-case)
  (let ((value `((windows
                  . ,(list-tabulate
                      600 (lambda (i)
                            `((id . ,i) (number . ,(modulo i 10)) (title . "a title")
                              (group . " I ") (frame . ,(quotient i 7))
                              (floating? . ,(odd? i)) (x . ,(* i 3)) (y . ,(* i 5))
                              (width . 640) (height . 480))))))))
    (do ((i 0 (+ i 1))) ((= i iterations))
      (set! %work-extra (timed (string-length (control-json value 'windows)))))))

(define (drift-case)
  (map-windows! 300)
  (for-each float-window! (list-head (all-window-ids) 250))
  (set! %float-ids (reverse (list-head (all-window-ids) 250)))
  (do ((i 0 (+ i 1))) ((= i iterations))
    (set! %work-extra (timed (length (mirror-drift))))))

(define (echo-windows-case)
  (fill-frames! 400)
  (do ((i 0 (+ i 1))) ((= i iterations))
    (set! %work-extra (timed (string-length (echo-windows-string))))))

(define (remap-miss-case)
  (map-window! "zen-browser" "page")
  (define-remapped-keys!
    (list-tabulate 12 (lambda (i)
                        (cons (format #f "^(zen|firefox)-[a-z]+~a?$" i)
                              (list-tabulate 6 (lambda (k) (cons (format #f "C-~a" k) "Down")))))))
  (let ((hits 0))
    (do ((i 0 (+ i 1))) ((= i iterations))
      (timed (do ((k 0 (+ k 1))) ((= k 2000))
               (when (remap-target (if (zero? (modulo k 100)) "C-1" "C-x"))
                 (set! hits (+ hits 1))))))
    (set! %work-extra hits)))

(define (geometry-case)
  (let ((long (iota 5000))
        (heads (list-tabulate 16 (lambda (i) (list (* i 1920) (* (modulo i 3) 1080) 1920 1080)))))
    (do ((i 0 (+ i 1))) ((= i iterations))
      (timed (do ((k 0 (+ k 1))) ((= k 200))
               (rect? long) (rect? '(0 0 10 10))
               (rect-union heads))))
    (set! %work-extra (apply + (rect-union heads)))))

(cond
 ((string=? case-name "heads2") (heads-case 2))
 ((string=? case-name "heads4") (heads-case 4))
 ((string=? case-name "merge") (merge-case))
 ((string=? case-name "delete") (delete-case))
 ((string=? case-name "pull-marked") (pull-marked-case))
 ((string=? case-name "sticky") (sticky-case))
 ((string=? case-name "park") (park-case))
 ((string-prefix? "map-rules-" case-name)
  (map-rules-case (string->number (substring case-name 10))))
 ((string-prefix? "retitle-rules-" case-name)
  (retitle-rules-case (string->number (substring case-name 14))))
 ((string=? case-name "restore") (restore-case))
 ((string=? case-name "layouts") (layouts-case))
 ((string=? case-name "json") (json-case))
 ((string=? case-name "drift") (drift-case))
 ((string=? case-name "echo-windows") (echo-windows-case))
 ((string=? case-name "remap-miss") (remap-miss-case))
 ((string=? case-name "geometry") (geometry-case))
 (else (format (current-error-port) "unknown case ~a~%" case-name) (exit 2)))

(define (ms ticks) (/ (* 1000.0 ticks) internal-time-units-per-second))
(format #t "~a ~,3f ~,3f ~a ~a~%" case-name (ms %cpu) (ms %wall) %alloc
        (+ %calls %work-extra))
(system* "rm" "-rf" %bench-dir)
