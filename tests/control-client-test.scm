;;; SPDX-License-Identifier: GPL-3.0-or-later
(use-modules (minde control-client) (ice-9 textual-ports) (srfi srfi-1) (srfi srfi-13))
(define checks 0)
(define failures 0)
(define (check name value)
  (set! checks (1+ checks))
  (unless value (set! failures (+ failures 1)) (format #t "FAIL: ~a~%" name)))
(define (throws? thunk) (catch #t (lambda () (thunk) #f) (lambda _ #t)))

(check "plain client import leaves optional modules unloaded"
       (every (lambda (name)
                (not (resolve-module (list 'minde name) #f #:ensure #f)))
              '(config control-json command-catalog control)))
(use-modules (minde control-json))

(check "read exactly one datum" (equal? (read-one-datum "((a . 1))") '((a . 1))))
(check "empty reader input rejected" (throws? (lambda () (read-one-datum ""))))
(check "surplus reader input rejected" (throws? (lambda () (read-one-datum "1 2"))))
(define changed? #f)
(with-fluids ((read-eval? #t))
  (check "reader eval disabled regardless of inherited setting"
         (throws? (lambda () (read-one-datum "#.(set! changed? #t)")))))
(check "reader did not execute input" (not changed?))

(let* ((name "name) (error \"injected\") (")
       (value "text\" (error \"injected\")")
       (arguments (call-with-output-string (lambda (p) (write `((text . ,value)) p))))
       (code (read-one-datum (build-control-expression
                             "call" (list name arguments)
                             '(("--session" . "s\"quoted") ("--revision" . 7) ("--request-id" . "s:1"))))))
  (check "action name is quoted data" (equal? (cadr code) `(quote ,(string->symbol name))))
  (check "named arguments are quoted data" (equal? (caddr code) `(quote ((text . ,value)))))
  (check "session is a literal string" (equal? (list-ref code 4) "s\"quoted")))
(check "raw eval retains source" (equal? (build-control-expression "eval" '("(+ 1 2)") '()) "(+ 1 2)"))
(check "windows query calls the window projection"
       (equal? (read-one-datum (build-control-expression "query" '("windows") '()))
               '((@@ (minde control) windows-snapshot))))
(check "unknown command rejected" (throws? (lambda () (build-control-expression "unknown" '() '()))))
(check "invalid cursor rejected" (throws? (lambda () (build-control-expression "events-since" '("-1") '()))))
(check "raw list is tagged, never guessed to be an object"
       (string=? (control-json '((a . 1)) 'raw) "{\"$scheme\":\"((a . 1))\"}"))
(check "empty raw list retains Scheme identity"
       (string=? (control-json '() 'raw) "{\"$scheme\":\"()\"}"))
(check "raw unspecified remains explicit"
       (string=? (control-json '(unspecified) 'raw) "{\"$scheme\":\"(unspecified)\"}"))
(check "raw rationals retain exactness"
       (string=? (control-json 1/3 'raw) "{\"$scheme\":\"1/3\"}"))
(check "raw symbols and strings differ"
       (not (equal? (control-json 'a 'raw) (control-json "a" 'raw))))
(check "known object and vector schemas become JSON objects and arrays"
       (string=? (control-json '((windows . #()) (focused-window . null)) 'desktop)
                 "{\"windows\":[],\"focused-window\":null}"))
(check "undeclared effects remain unknown"
       (string=? (control-json '((actions . (((effects . unknown))))) 'capabilities)
                 "{\"actions\":[{\"effects\":\"unknown\"}]}"))
(check "action missing value is JSON null"
       (string=? (control-json '((status . pending) (value . null)) 'action)
                 "{\"status\":\"pending\",\"value\":null}"))
(check "action alist value projects typed JSON fields while keeping $scheme"
       (string=? (control-json '((status . applied)
                                 (value . ((path . "/tmp/a.png")
                                           (new-windows . #(1 2))
                                           (settled . quiet)
                                           (visual-changed . #t))))
                               'action)
                 "{\"status\":\"applied\",\"value\":{\"$scheme\":\"((path . \\\"/tmp/a.png\\\") (new-windows . #(1 2)) (settled . quiet) (visual-changed . #t))\",\"path\":\"/tmp/a.png\",\"new-windows\":[1,2],\"settled\":\"quiet\",\"visual-changed\":true}}"))
(check "action-error alist details project typed JSON fields while keeping $scheme"
       (string=? (control-json '((status . error)
                                 (error . ((code . invalid-step)
                                           (details . ((step . 1) (reason . "bad chord"))))))
                               'action)
                 "{\"status\":\"error\",\"error\":{\"code\":\"invalid-step\",\"details\":{\"$scheme\":\"((step . 1) (reason . \\\"bad chord\\\"))\",\"step\":1,\"reason\":\"bad chord\"}}}"))
(check "layout tree is a declared object"
       (string-contains (control-json '((groups . #(((trees . #(((head . 0) (scheme . "(leaf)")))))))) 'desktop)
                        "\"trees\":[{\"head\":0,\"scheme\":\"(leaf)\"}]"))
(check "JSON escaping preserves control characters and Unicode"
       (string=? (control-json "λ\n\"\\" 'raw) "\"λ\\n\\\"\\\\\""))
(check "all C0 escapes preserve their spelling between clean Unicode spans"
       (let ((controls (list->string (map integer->char (iota 32)))))
         (string=? (raw-scheme-json (string-append "λ" controls "界"))
                   (string-append "\"λ\\u0000\\u0001\\u0002\\u0003\\u0004\\u0005\\u0006\\u0007"
                                  "\\u0008\\t\\n\\u000b\\u000c\\r\\u000e\\u000f"
                                  "\\u0010\\u0011\\u0012\\u0013\\u0014\\u0015\\u0016\\u0017"
                                  "\\u0018\\u0019\\u001a\\u001b\\u001c\\u001d\\u001e\\u001f界\""))))
(check "record field order, optional false, null, and number spelling are preserved"
       (string=? (control-json '((z . 3.5) (error . #f) (value . null) (a . -4)) 'action)
                 "{\"z\":3.5,\"error\":false,\"value\":null,\"a\":-4}"))
(check "JSON output is atomic when a later field cannot be projected"
       (string-null?
        (call-with-output-string
         (lambda (out)
           (with-output-to-port out
             (lambda ()
               (unless (throws?
                        (lambda ()
                          (emit-reply '(ok ((session . "started") (windows . #(#t))))
                                      'desktop #:mode 'json)))
                 (display "projection unexpectedly succeeded"))))))))

(define* (run-waited-call options exchanges #:key (quiet-event? #f) (timeout-ms "700")
                          (command '("call" "focus-window!" "((window . 42))"
                                     "--wait" "--request-id" "test:17")))
  (let* ((directory (mkdtemp (string-copy "/tmp/minde-client-XXXXXX")))
         (path (string-append directory "/minde-ipc.sock"))
         (event-path (string-append directory "/minde-events.sock"))
         (listener (socket AF_UNIX SOCK_STREAM 0))
         (event-listener (and quiet-event? (socket AF_UNIX SOCK_STREAM 0)))
         (server #f))
    (dynamic-wind
      (lambda () #t)
      (lambda ()
        (bind listener AF_UNIX path)
        (listen listener 4)
        (when event-listener
          (bind event-listener AF_UNIX event-path)
          (listen event-listener 4))
        (force-output)
        (set! server (primitive-fork))
        (when (zero? server)
          (alarm 5)
          (primitive-exit
           (catch #t
             (lambda ()
               (let ((event-peer (and event-listener (car (accept event-listener)))))
                 (for-each
                  (lambda (exchange)
                    (let ((client (car (accept listener))))
                      (unless (equal? (read-one-datum (get-string-all client)) (car exchange))
                        (error "unexpected request"))
                      (display (cdr exchange) client)
                      (close-port client)))
                  exchanges)
                 (when event-peer (close-port event-peer)))
               0)
             (lambda _ 1))))
        (let* ((stdout (open-output-string))
               (stderr (open-output-string))
               (status
                (with-output-to-port stdout
                  (lambda ()
                    (with-error-to-port stderr
                      (lambda ()
                        (control-client-main
                         (append (list path (string-append "--timeout-ms=" timeout-ms)) command options)))))))
               (server-status (cdr (waitpid server))))
          (set! server #f)
          (check "expected call exchanges arrived" (equal? 0 (status:exit-val server-status)))
          (check "no unexpected submission or observation"
                 (null? (car (select (list listener) '() '() 0))))
          (list status (get-output-string stdout) (get-output-string stderr))))
      (lambda ()
        (when server (kill server SIGKILL) (waitpid server))
        (close-port listener)
        (when event-listener (close-port event-listener) (delete-file event-path))
        (when (file-exists? path) (delete-file path))
        (rmdir directory)))))

(define submission '(perform-action! 'focus-window! '((window . 42)) #:request-id "test:17"))
(define status-query '(action-status "test:17" #:session "test"))
(let* ((pending "(ok ((session . \"test\") (request-id . \"test:17\") (status . pending)))")
       (applied "(ok ((session . \"test\") (request-id . \"test:17\") (status . applied)))")
       (exchanges `((,submission . ,pending) (,status-query . ,pending) (,status-query . ,applied))))
  (let ((result (run-waited-call '("--scheme") exchanges)))
    (check "call wait falls back to polling without an event socket" (equal? (car result) 0))
    (check "call wait returns only the terminal receipt" (equal? (cadr result) (string-append applied "\n"))))
  (let ((result (run-waited-call '("--scheme") exchanges #:quiet-event? #t #:timeout-ms "200")))
    (check "quiet event socket still polls within the 200 ms budget" (equal? (car result) 0))
    (check "quiet event socket returns the completed receipt" (equal? (cadr result) (string-append applied "\n"))))
  ;; Ordinary backoff between these eight replies would take over three seconds.
  (let ((original (getenv "MINDE_REPLAY_EXCHANGES"))
        (history (append (make-list 7 (cons status-query pending)) (list (cons status-query applied)))))
    (dynamic-wind
      (lambda () (setenv "MINDE_REPLAY_EXCHANGES" (number->string (length history))))
      (lambda ()
        (let ((result (run-waited-call '("--scheme") history #:timeout-ms "400"
                                       #:command '("wait" "test:17" "--session" "test"))))
          (check "recorded wait polls finish within the remaining budget"
                 (and (equal? (car result) 0) (equal? (cadr result) (string-append applied "\n"))))))
      (lambda () (if original (setenv "MINDE_REPLAY_EXCHANGES" original)
                     (unsetenv "MINDE_REPLAY_EXCHANGES"))))))

(let ((original (getenv "MINDE_WAIT_DEADLINE_MS")))
  (dynamic-wind
    (lambda () (setenv "MINDE_WAIT_DEADLINE_MS" "0"))
    (lambda ()
      (let ((result (run-waited-call '("--scheme") '())))
        (check "expired native deadline is preserved by delegation" (equal? (car result) 3))
        (check "expired native deadline returns timeout" (string-contains (cadr result) "(error timeout "))))
    (lambda ()
      (if original (setenv "MINDE_WAIT_DEADLINE_MS" original)
          (unsetenv "MINDE_WAIT_DEADLINE_MS")))))

(let ((result (run-waited-call '() `((,submission . "")))))
  (check "call wait reports a lost submission reply as transport failure" (equal? (car result) 3))
  (check "human transport diagnostics retain the explicit receipt ID"
         (string-contains (caddr result) "request-id \"test:17\""))
  (check "human transport diagnostics retain the receipt session"
         (string-contains (caddr result) "session \"test\"")))

(let ((result (run-waited-call '() '() #:command '("call" "focus-window!" "-h"))))
  (check "short help does not require the other operands"
         (and (zero? (car result)) (string-prefix? "usage: mindectl call focus-window!" (cadr result))
              (string-null? (caddr result)))))
(let ((result (run-waited-call '() '((-h . "(ok 42)")) #:command '("eval" "--" "-h"))))
  (check "separator makes help literal" (equal? result '(0 "42\n" ""))))
(let ((result (run-waited-call '("--wait=no" "--json") '())))
  (check "switch with a value always diagnoses usage on stderr"
         (and (= (car result) 2) (string-null? (cadr result))
              (string-contains (caddr result) "--wait takes no value"))))
(for-each
 (lambda (reply)
   (let ((result (run-waited-call '("--scheme") (list (cons '(new-action-request) reply))
                                  #:command '("call" "focus-window!" "((window . 42))"))))
     (check "invalid allocations cannot submit an action"
            (and (= (car result) 3)
                 (string-contains (cadr result) "(error invalid-reply ")
                 (string-contains (cadr result) "(outcome . not-started)")))))
 '("(ok ((request-id . \"test:17\") (session . \"test\") (revision . -1)))"
   "(ok ((request-id . \"test:017\") (session . \"test\") (revision . 0)))"
   "(ok ((request-id . \"other:17\") (session . \"test\") (revision . 1)))"
   "(ok ((request-id . \"test:17\") (session . \"test\") (revision . 1) (revision . 2)))"))
(for-each
 (lambda (reply)
   (let ((result (run-waited-call '("--scheme") (list (cons submission reply)))))
     (check "unrecognized receipt retains the original ID"
            (and (= (car result) 3) (string-contains (cadr result) "(error invalid-reply ")
                 (string-contains (cadr result) "(request-id . \"test:17\")")))))
 '("(ok ((session . \"test\") (request-id . \"test:18\") (status . pending)))"
   "(ok ((session . \"other\") (request-id . \"test:17\") (status . applied)))"
   "(ok ((session . \"test\") (request-id . \"test:17\") (status . ready) (status . applied)))"
   "(ok ((session . \"test\") (request-id . \"test:17\") (status . error)))"
   "(ok #<opaque>)"))
(let ((error-reply "(ok ((session . \"next\") (request-id . \"test:17\") (status . error) (error . ((code . session-mismatch) (stage . validation)))))"))
  (for-each
   (lambda (options)
     (let* ((result (run-waited-call options (list (cons status-query error-reply))
                                     #:command '("wait" "test:17" "--session=test")))
            (human? (null? options)))
       (check "session rejection is an operation error, on the selected stream"
              (and (= (car result) 1)
                   (string-contains ((if human? caddr cadr) result) "session-mismatch")
                   (string-null? ((if human? cadr caddr) result))))))
   '(() ("--json") ("--machine") ("--scheme"))))

(format #t "control-client-test: ~a checks, ~a failures~%" checks failures)
(unless (zero? failures) (exit 1))
