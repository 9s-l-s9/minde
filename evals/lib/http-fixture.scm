;; SPDX-License-Identifier: GPL-3.0-or-later
;; Minimal offline Guile HTTP fixture server for browser eval tasks.
;; Usage: guile --no-auto-compile evals/lib/http-fixture.scm FIXTURE_DIR PORT_FILE SUBMISSION_FILE

(use-modules (web server)
             (web server http)
             (web request)
             (web response)
             (web uri)
             (ice-9 binary-ports)
             (ice-9 textual-ports)
             (rnrs bytevectors)
             (srfi srfi-1))

(define (mime-type path)
  (cond
    ((string-suffix? ".html" path) '(text/html (charset . "utf-8")))
    ((string-suffix? ".js" path) '(application/javascript (charset . "utf-8")))
    ((string-suffix? ".css" path) '(text/css (charset . "utf-8")))
    ((string-suffix? ".json" path) '(application/json (charset . "utf-8")))
    (else '(text/plain (charset . "utf-8")))))

(define (safe-relative-path uri-path)
  (let* ((trimmed (if (string-prefix? "/" uri-path)
                      (substring uri-path 1)
                      uri-path))
         (target (if (string-null? trimmed) "index.html" trimmed)))
    (if (or (string-contains target "..")
            (string-prefix? "/" target))
        #f
        target)))

(define (make-handler fixture-dir submission-file)
  (lambda (request body)
    (let ((method (request-method request))
          (path (uri-path (request-uri request))))
      (cond
        ((and (eq? method 'POST) (string=? path "/submit"))
         (let ((payload (cond
                          ((bytevector? body) (utf8->string body))
                          ((string? body) body)
                          (else ""))))
           (call-with-output-file submission-file
             (lambda (port)
               (put-string port payload)))
           (values
            (build-response #:code 200
                            #:headers '((content-type . (application/json (charset . "utf-8")))))
            "{\"status\":\"accepted\",\"receipt\":\"ACME-2026-OK\"}")))
        ((eq? method 'GET)
         (let* ((rel (safe-relative-path path))
                (full (and rel (string-append fixture-dir "/" rel))))
           (if (and full (file-exists? full) (eq? (stat:type (stat full)) 'regular))
               (values
                (build-response #:code 200
                                #:headers `((content-type . ,(mime-type full))))
                (call-with-input-file full get-bytevector-all #:binary #t))
               (values (build-response #:code 404) "not found"))))
        (else
         (values (build-response #:code 405) "method not allowed"))))))

(define (main args)
  (unless (= (length args) 4)
    (format (current-error-port)
            "usage: http-fixture.scm FIXTURE_DIR PORT_FILE SUBMISSION_FILE~%")
    (exit 2))
  (let* ((fixture-dir (list-ref args 1))
         (port-file (list-ref args 2))
         (submission-file (list-ref args 3))
         (sock (socket PF_INET SOCK_STREAM 0)))
    (setsockopt sock SOL_SOCKET SO_REUSEADDR 1)
    (bind sock AF_INET INADDR_LOOPBACK 0)
    (listen sock 16)
    (let ((bound-port (sockaddr:port (getsockname sock))))
      (call-with-output-file port-file
        (lambda (p) (format p "~a~%" bound-port)))
      (run-server (make-handler fixture-dir submission-file)
                  'http
                  `(#:socket ,sock)))))

(main (command-line))
