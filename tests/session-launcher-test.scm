;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Run the packaged login script with a fake compositor and an empty PATH.
(use-modules (ice-9 ftw) (ice-9 regex) (ice-9 textual-ports) (srfi srfi-1))

(define guile (canonicalize-path (search-path (parse-path (getenv "PATH")) "guile")))
(define root (mkdtemp (string-copy "/tmp/minde login-XXXXXX")))
(define (path suffix) (string-append root suffix))
(define launcher (path "/bin/minde-session"))
(define (check expected actual)
  (unless (equal? expected actual)
    (error "unexpected session launcher result" expected actual)))
(define (put path text)
  (call-with-output-file path (lambda (port) (display text port))))
(define (get path) (call-with-input-file path get-string-all))

(define (install-fixture!)
  (mkdir (path "/bin"))
  (put launcher
       (fold (lambda (replacement source)
               (regexp-substitute/global #f (car replacement) source
                                         'pre (cdr replacement) 'post))
             (get "guix/minde-session.scm")
             (list (cons "@GUILE@" guile) (cons "@OUT@" root)
                   (cons "@MESA@" "/mesa") (cons "@COREUTILS@" "/coreutils")
                   (cons "@DBUS@" "/dbus"))))
  (chmod launcher #o700)
  (put (path "/bin/minde")
       (string-append
        "#!" guile " --no-auto-compile\n!#\n"
        "(write (cdr (command-line))) (newline)\n"
        "(write (map getenv '(\"XDG_CURRENT_DESKTOP\" \"PATH\" \"MINDE_SCHEME_DIR\"
                              \"GUILE_LOAD_PATH\" \"GUILE_LOAD_COMPILED_PATH\"
                              \"GUILE_AUTO_COMPILE\" \"__EGL_VENDOR_LIBRARY_DIRS\"
                              \"RUST_BACKTRACE\" \"MINDE_INIT\")))\n"
        "(newline) (force-output) (display \"stderr\\n\" (current-error-port))\n"
        "(exit 17)\n"))
  (chmod (path "/bin/minde") #o700))

(define (launch! dir init)
  (check 17 (status:exit-val (system* launcher "--test" "a b" "" "$HOME" "'*'")))
  (call-with-input-file (string-append dir "/session.log")
    (lambda (port)
      (check '("--tty" "--test" "a b" "" "$HOME" "'*'") (read port))
      (check (list "minde:wlroots" "/coreutils/bin:/dbus/bin:/empty"
                   (path "/share/minde/scheme")
                   (path "/share/guile/site/3.0:/source")
                   (path "/lib/guile/3.0/site-ccache:/compiled")
                   "0" "/mesa/share/glvnd/egl_vendor.d" "1" init)
             (read port))
      (check 'stderr (read port))
      (check #t (eof-object? (read port))))))

(define (run)
  (define state (path "/state/subdirectory"))
  (define dir (string-append state "/minde"))
  (define (log suffix) (string-append dir "/session" suffix ".log"))
  (define (previous n) (log (format #f ".previous.~a" n)))
  (install-fixture!)
  (setenv "HOME" root)
  (setenv "PATH" "/empty")
  (setenv "GUILE_LOAD_PATH" "/source")
  (setenv "GUILE_LOAD_COMPILED_PATH" "/compiled")
  (setenv "XDG_STATE_HOME" state)
  (setenv "MINDE_INIT" "/custom")
  (launch! dir (path "/share/minde/scheme/init.scm"))

  ;; A personal init leaves the caller's selector alone. Keep exactly
  ;; five older sessions and discard the oldest when rotating a full set.
  (mkdir (path "/.config"))
  (mkdir (path "/.config/minde"))
  (put (path "/.config/minde/init.scm") "")
  (put (log "") "current")
  (put (log ".previous") "1")
  (for-each (lambda (n) (put (previous n) (number->string n))) '(2 3 4 5))
  (launch! dir "/custom")
  (check "current" (get (log ".previous")))
  (check '("1" "2" "3" "4") (map (compose get previous) '(2 3 4 5)))
  (check #f (file-exists? (previous 6)))

  (delete-file (log ""))
  (unsetenv "MINDE_INIT")
  (launch! dir #f)
  (check "current" (get (log ".previous")))
  (setenv "XDG_STATE_HOME" "")
  (launch! (path "/.local/state/minde") #f))

(dynamic-wind
  (const #t)
  run
  (lambda ()
    (file-system-fold (const #t) (lambda (p _ result) (delete-file p))
                      (const #t) (lambda (p _ result) (rmdir p))
                      (const #t) error #f root)))
(display "session launcher tests passed\n")
