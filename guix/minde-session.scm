#!@GUILE@ --no-auto-compile
!#
;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Bare-TTY session entry point. Guix substitutes absolute store paths.

(define (regular-file? path)
  (let ((info (stat path #f)))
    (and info (eq? (stat:type info) 'regular))))

(define (ensure-directory dir)
  (unless (file-exists? dir)
    (ensure-directory (dirname dir))
    (catch 'system-error
      (lambda () (mkdir dir))
      (lambda args
        (unless (= EEXIST (system-error-errno args)) (apply throw args))))))

(define (prepend-path! name prefix)
  (setenv name (string-append prefix ":" (or (getenv name) ""))))

;; The wlroots suffix selects wlr.portal on older desktop portal versions.
(setenv "XDG_CURRENT_DESKTOP" "minde:wlroots")
(prepend-path! "PATH" "@COREUTILS@/bin:@DBUS@/bin")
(setenv "MINDE_SCHEME_DIR" "@OUT@/share/minde/scheme")
(prepend-path! "GUILE_LOAD_PATH" "@OUT@/share/guile/site/3.0")
(prepend-path! "GUILE_LOAD_COMPILED_PATH" "@OUT@/lib/guile/3.0/site-ccache")
(setenv "GUILE_AUTO_COMPILE" "0")
(setenv "__EGL_VENDOR_LIBRARY_DIRS" "@MESA@/share/glvnd/egl_vendor.d")
(setenv "RUST_BACKTRACE" "1")

(define home (getenv "HOME"))
(unless (regular-file? (string-append home "/.config/minde/init.scm"))
  (setenv "MINDE_INIT" "@OUT@/share/minde/scheme/init.scm"))

(define logdir
  (let ((state (getenv "XDG_STATE_HOME")))
    (if (and state (not (string-null? state)))
        (string-append state "/minde")
        (string-append home "/.local/state/minde"))))

(define (session-log generation)
  (string-append logdir
                 (case generation
                   ((0) "/session.log")
                   ((1) "/session.previous.log")
                   (else (format #f "/session.previous.~a.log" generation)))))

;; Age the current and four previous logs only when a current log exists.
(ensure-directory logdir)
(when (regular-file? (session-log 0))
  (for-each (lambda (n)
              (when (regular-file? (session-log n))
                (rename-file (session-log n) (session-log (1+ n)))))
            '(4 3 2 1 0)))

;; Both descriptors must still refer to the same file after exec.
(let ((fd (open-fdes (session-log 0) (logior O_WRONLY O_CREAT O_TRUNC) #o666)))
  (dup2 fd 1)
  (dup2 fd 2)
  (when (> fd 2) (close-fdes fd)))
(apply execl "@OUT@/bin/minde" "@OUT@/bin/minde" "--tty" (cdr (command-line)))
