;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Client-only IPC, JSON projection, event observation, and interactive REPL.
(define-module (minde control-client)
  #:use-module (ice-9 match)
  #:use-module (ice-9 rdelim)
  #:use-module (rnrs bytevectors)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-13)
  #:use-module (srfi srfi-14)
  #:autoload (system foreign) (int long pointer->procedure make-c-struct parse-c-struct)
  #:export (control-client-main ipc-request read-one-datum build-control-expression
            emit-reply wait-for-action watch-desktop))

(define %max-reply-bytes (* 1024 1024))
(define %max-request-bytes (* 64 1024))
(define %replay-remaining (make-parameter 0))
(define %json-projector
  (delay (module-ref (resolve-interface '(minde control-json)) 'control-json)))
(define (milliseconds)
  (quotient (* (get-internal-real-time) 1000) internal-time-units-per-second))

(define %clock-gettime
  (delay (pointer->procedure int (dynamic-func "clock_gettime" (dynamic-link)) (list int '*))))

(define (wait-deadline timeout-ms)
  (let* ((local-now (milliseconds))
         (native-deadline (getenv "MINDE_WAIT_DEADLINE_MS")))
    (+ local-now
       (if native-deadline
           (let* ((deadline (string->number native-deadline 10))
                  (timespec (list long long))
                  (time (make-c-struct timespec '(0 0))))
             (unless (and (exact-integer? deadline) (>= deadline 0))
               (throw 'client-error "invalid MINDE_WAIT_DEADLINE_MS"))
             ;; CLOCK_MONOTONIC is shared with the native process. Guile's
             ;; internal real time starts at this process's initialization.
             (unless (zero? ((force %clock-gettime) 1 time))
               (error "cannot read CLOCK_MONOTONIC"))
             (match (parse-c-struct time timespec)
               ((seconds nanoseconds)
                (min timeout-ms (- deadline (+ (* seconds 1000) (quotient nanoseconds 1000000)))))))
           timeout-ms))))
(define (read-one-datum text)
  (catch #t
    (lambda ()
      (with-fluids ((read-eval? #f))
        (call-with-input-string text
          (lambda (port)
            (let ((value (read port)))
              (when (or (eof-object? value) (not (eof-object? (read port))))
                (throw 'client-error "expected exactly one Scheme datum"))
              value)))))
    (lambda (key . args)
      (if (eq? key 'client-error) (apply throw key args)
          (throw 'client-error "invalid Scheme datum")))))
(define (scheme-string datum)
  (call-with-output-string (lambda (port) (write datum port))))
(define (transport-error code message sent?)
  `(error ,code () ,message ""
          ((stage . transport) (outcome . ,(if sent? 'unknown 'not-started))
           (execution-started? . ,(if sent? 'unknown #f))
           (execution-completed? . #f)
           (effects-may-have-occurred? . ,(and sent? #t)))))
(define (remaining-time deadline)
  (let ((remaining (- deadline (milliseconds))))
    (when (<= remaining 0) (throw 'transport-failure 'timeout "IPC deadline exceeded"))
    remaining))
(define (wait-ready sock write? deadline)
  (let ((remaining (remaining-time deadline)))
    (catch 'system-error
      (lambda ()
        (let ((ready (select (if write? '() (list sock))
                            (if write? (list sock) '()) '()
                            (quotient remaining 1000) (* (modulo remaining 1000) 1000))))
          (unless (pair? (list-ref ready (if write? 1 0)))
            (throw 'transport-failure 'timeout "IPC deadline exceeded"))))
      (lambda args
        (if (= (system-error-errno args) EINTR)
            (wait-ready sock write? deadline)
            (apply throw args))))))
(define (would-block? arguments)
  (memv (system-error-errno arguments) (list EAGAIN EWOULDBLOCK EINPROGRESS EINTR)))
(define (check-runtime-directory! path)
  (let ((st (stat (dirname path))))
    (unless (and (eq? (stat:type st) 'directory)
                 (= (stat:uid st) (geteuid))
                 (zero? (logand (stat:perms st) #o077)))
      (throw 'transport-failure 'unsafe-runtime-directory
             "runtime directory must be private and owned by the calling user"))))
(define (connect-before-deadline sock path deadline)
  (let loop ()
    (remaining-time deadline)
    ;; Guile returns #f for a pending nonblocking connect; it need not throw.
    (unless (catch 'system-error
              (lambda () (connect sock AF_UNIX path))
              (lambda args
                (cond ((= (system-error-errno args) EISCONN) #t)
                      ((or (would-block? args) (= (system-error-errno args) EALREADY)) #f)
                      (else (apply throw args)))))
      (wait-ready sock #t deadline)
      (unless (zero? (getsockopt sock SOL_SOCKET SO_ERROR))
        (throw 'transport-failure 'connection-failed "could not connect to IPC socket"))
      ;; A full AF_UNIX accept queue leaves the socket writable with SO_ERROR
      ;; zero, but no peer. Retry connecting, with a bounded pause to avoid spin.
      (unless (catch 'system-error
                (lambda () (getpeername sock) #t)
                (lambda args
                  (if (memv (system-error-errno args) (list ENOTCONN EINTR))
                      #f (apply throw args))))
        (usleep (* 1000 (min 10 (remaining-time deadline))))
        (loop)))))
(define* (ipc-request path expression #:key (timeout-ms 2000))
  "One bounded request/response exchange, with no automatic request replay. A lost
reply after sending is an unknown outcome; timeout does not cancel evaluation."
  (ipc-request-until path expression (+ (milliseconds) timeout-ms)))

(define (ipc-request-until path expression deadline)
  (let ((sock #f) (sent? #f))
    (catch #t
      (lambda ()
        (let ((request (string->utf8 expression)))
          (check-runtime-directory! path)
          (when (> (bytevector-length request) %max-request-bytes)
            (throw 'transport-failure 'request-too-large "request exceeds 64 KiB"))
          (set! sock (socket PF_UNIX SOCK_STREAM 0))
          ;; Guile does not export Linux's MSG_NOSIGNAL on every build.
          ;; This client process reports EPIPE as structured transport failure.
          (sigaction SIGPIPE SIG_IGN)
          (fcntl sock F_SETFL (logior O_NONBLOCK (fcntl sock F_GETFL)))
          (connect-before-deadline sock path deadline)
          (let send-loop ((bytes request))
            (let ((remaining (bytevector-length bytes)))
              (unless (zero? remaining)
                (wait-ready sock #t deadline)
                (let ((n (catch 'system-error
                           (lambda () (send sock bytes))
                           (lambda args
                             (if (would-block? args) 0 (apply throw args))))))
                  ;; EAGAIN/EINTR deliver no bytes. Any positive partial write
                  ;; makes a subsequent failure an unknown action outcome.
                  (if (zero? n)
                      (send-loop bytes)
                      (begin
                        (set! sent? #t)
                        (unless (= n remaining)
                          (let ((suffix (make-bytevector (- remaining n))))
                            (bytevector-copy! bytes n suffix 0 (- remaining n))
                            (send-loop suffix)))))))))
          (shutdown sock 1)
          (let ((buffer (make-bytevector 8192)))
            (let receive-loop ((chunks '()) (total 0))
              (wait-ready sock #f deadline)
              (let ((n (catch 'system-error
                         (lambda () (recv! sock buffer))
                         (lambda args
                           (if (would-block? args) -1 (apply throw args))))))
                (cond
                 ((negative? n) (receive-loop chunks total))
                 ((zero? n)
                  (close sock) (set! sock #f)
                  (let ((bytes (make-bytevector total)))
                    (let copy ((chunks (reverse chunks)) (offset 0))
                      (unless (null? chunks)
                        (let ((n (bytevector-length (car chunks))))
                          (bytevector-copy! (car chunks) 0 bytes offset n)
                          (copy (cdr chunks) (+ offset n)))))
                    (let ((reply (catch #t
                                   (lambda () (read-one-datum (utf8->string bytes)))
                                   (lambda _ (throw 'transport-failure 'invalid-reply
                                                    "missing, incomplete, or invalid IPC reply")))))
                      (unless (and (list? reply)
                                   (or (and (= (length reply) 2) (eq? (car reply) 'ok))
                                       (and (>= (length reply) 5) (eq? (car reply) 'error)
                                            (string? (list-ref reply 3))
                                            (string? (list-ref reply 4))
                                            (or (= (length reply) 5)
                                                (and (list? (list-ref reply 5))
                                                     (every (lambda (entry)
                                                              (and (pair? entry) (symbol? (car entry))))
                                                            (list-ref reply 5)))))))
                        (throw 'transport-failure 'invalid-reply "invalid IPC envelope"))
                      reply)))
                 ((> (+ total n) %max-reply-bytes)
                  (throw 'transport-failure 'reply-too-large "IPC reply exceeds 1 MiB"))
                 (else
                  (let ((chunk (make-bytevector n)))
                    (bytevector-copy! buffer 0 chunk 0 n)
                    (receive-loop (cons chunk chunks) (+ total n))))))))))
      (lambda (key . args)
        (when sock (false-if-exception (close sock)))
        (if (eq? key 'transport-failure)
            (transport-error (car args) (cadr args) sent?)
            (transport-error 'connection-failed
                             "IPC connection failed; inspect receipt before retrying any action"
                             sent?))))))

(define* (request-before-deadline path expression deadline #:optional (absolute? #f))
  (let ((remaining (- deadline (milliseconds))))
    (if (positive? remaining)
        (begin
          (when (positive? (%replay-remaining))
            (%replay-remaining (1- (%replay-remaining))))
          (if absolute?
              (ipc-request-until path expression deadline)
              (ipc-request path expression #:timeout-ms remaining)))
        (transport-error 'timeout "IPC deadline exceeded before sending request" #f))))

(define (quote-datum datum) (list 'quote datum))
(define (option options name default) (let ((entry (assoc name options))) (if entry (cdr entry) default)))
(define (optional-keywords options)
  (append (if (option options "--session" #f) (list #:session (option options "--session" #f)) '())
          (if (option options "--revision" #f) (list #:if-revision (option options "--revision" #f)) '())
          (if (option options "--request-id" #f) (list #:request-id (option options "--request-id" #f)) '())))
(define (parse-call arguments)
  (match arguments
    ((name source)
     (list 'perform-action! (quote-datum (string->symbol name))
           (quote-datum (read-one-datum source))))
    (_ (throw 'client-error "invalid command or arguments; run mindectl --help"))))
(define (call-expression call options)
  (scheme-string (append call (optional-keywords options))))
(define (build-control-expression command arguments options)
  "Build code from typed datums and quoted literals, never interpolate strings."
  (match (cons command arguments)
    (("eval" expression) expression)
    (("capabilities") "(capabilities)")
    (("help") "(help)")
    (("help" name) (scheme-string `(describe-action ',(string->symbol name))))
    (("search" query) (scheme-string `(search-actions ,query)))
    (("query" "desktop") "(desktop-snapshot)")
    (("query" "windows") "((@@ (minde control) windows-snapshot))")
    (("request") "(new-action-request)")
    (("guide" operation datum)
     (scheme-string `(guidance! ,operation ',(read-one-datum datum))))
    (("call" . arguments) (call-expression (parse-call arguments) options))
    (("events-since" sequence)
     (let ((number (string->number sequence)))
       (unless (and (exact-integer? number) (>= number 0)) (throw 'client-error "sequence must be a nonnegative integer"))
       (scheme-string `(events-since ,number ,@(if (option options "--session" #f)
                                                 (list #:session (option options "--session" #f)) '())))))
    (_ (throw 'client-error "invalid command or arguments; run mindectl --help"))))
(define (reply-failed? reply kind)
  (or (eq? (car reply) 'error)
      (and (eq? kind 'action) (eq? (assq-ref (cadr reply) 'status) 'error))))
(define (transport-error? reply)
  (and (eq? (car reply) 'error) (> (length reply) 5)
       (eq? (assq-ref (list-ref reply 5) 'stage) 'transport)))
(define* (emit-reply reply kind #:key (mode 'human) (backtrace? #f) (recovery? #f))
  "Machine modes keep errors on stdout; diagnostics never contaminate it."
  (cond
   ((eq? mode 'json)
    (display ((force %json-projector)
              (if (eq? (car reply) 'error) reply (cadr reply))
              (if (eq? (car reply) 'error) 'ipc-error kind))) (newline))
   ((eq? mode 'scheme) (write reply) (newline))
   ((and (eq? (car reply) 'ok) (eq? kind 'help) (string? (cadr reply)))
    (let ((text (cadr reply)))
      (display text)
      (unless (string-suffix? "\n" text) (newline))))
   ((eq? (car reply) 'ok)
    (let ((port (if (reply-failed? reply kind) (current-error-port) (current-output-port))))
      (write (cadr reply) port) (newline port)))
   (else
    (format (current-error-port) "mindectl: ~a: ~a~%" (cadr reply) (list-ref reply 3))
    (when (and recovery? (transport-error? reply))
      (let* ((metadata (list-ref reply 5)) (id (assq-ref metadata 'request-id))
             (session (assq-ref metadata 'session)))
        (when id
          (if session
              (format (current-error-port) "mindectl: request-id ~s, session ~s~%" id session)
              (format (current-error-port) "mindectl: request-id ~s~%" id)))))
    (when (and backtrace? (not (string-null? (list-ref reply 4))))
      (display (list-ref reply 4) (current-error-port)))))
  (cond ((transport-error? reply) 3)
        ((reply-failed? reply kind) 1) (else 0)))

(define (check-configuration path file live? timeout-ms)
  ;; Read locally so --live checks exactly the supplied data, even when the
  ;; session has a different working directory. Never load the user's init.
  (catch #t
    (lambda ()
      (let* ((config (resolve-interface '(minde config)))
             (datum ((module-ref config 'read-configuration) file)))
        (if live?
            (ipc-request path
                         (scheme-string
                          `(begin ((@ (minde config) check-configuration-datum)
                                   ',datum)
                                  #t))
                         #:timeout-ms timeout-ms)
            (begin
              ((module-ref (resolve-interface '(minde command-catalog))
                           'register-builtin-command-schemas!))
              ((module-ref (resolve-interface '(minde control)) 'register-control-commands!))
              ((module-ref config 'check-configuration-datum) datum)
              '(ok #t)))))
    (lambda (key . args)
      `(error invalid-configuration ()
              ,(call-with-output-string
                (lambda (port) (print-exception port #f key args)))
              "" ((stage . validation) (execution-started? . #f)
                  (execution-completed? . #f) (effects-may-have-occurred? . #f))))))
(define (close-event-wakeup! wake)
  (when (vector-ref wake 0) (false-if-exception (close (vector-ref wake 0))))
  (vector-set! wake 0 #f))

(define (connect-event-wakeup! wake path deadline)
  (when (and (zero? (%replay-remaining)) (not (vector-ref wake 0))
             (>= (milliseconds) (vector-ref wake 1)))
    (vector-set! wake 1 (+ (milliseconds) 1000))
    (let ((sock #f))
      (catch #t
        (lambda ()
          (check-runtime-directory! path)
          (set! sock (socket PF_UNIX SOCK_STREAM 0))
          (fcntl sock F_SETFL (logior O_NONBLOCK (fcntl sock F_GETFL)))
          (connect-before-deadline sock (string-append (dirname path) "/minde-events.sock")
                                   (min deadline (+ (milliseconds) 200)))
          (vector-set! wake 0 sock))
        (lambda _ (when sock (false-if-exception (close sock))))))))

(define* (await-event! wake path deadline delay #:optional (event-delay delay))
  ;; The native client already waited between the recorded polls.
  (and (zero? (%replay-remaining))
       (await-live-event! wake path deadline delay event-delay)))

(define (await-live-event! wake path deadline delay event-delay)
  ;; The push socket is a wakeup hint; the journal/receipt remains authoritative.
  ;; A bounded safety check covers an event lost before accept or a custom
  ;; operation that changes state without publishing. Never read an unbounded
  ;; line: even a partial line may wake us, and floods are drained in batches.
  (let* ((now (milliseconds))
         (next-poll (min deadline (+ now delay)))
         (next-event-poll (min deadline (+ now event-delay))))
    (connect-event-wakeup! wake path next-event-poll)
    (let ((sock (vector-ref wake 0)))
      (if (not sock)
          (begin (usleep (* 1000 (max 0 (- next-poll (milliseconds))))) #f)
          (catch #t
            (lambda ()
              (wait-ready sock #f next-event-poll)
              (let ((buffer (or (vector-ref wake 2)
                                (let ((buffer (make-bytevector 8192)))
                                  (vector-set! wake 2 buffer)
                                  buffer))))
                (let drain ((left 8) (seen? #f))
                  (let ((n (catch 'system-error
                             (lambda () (recv! sock buffer))
                             (lambda args (if (would-block? args) -1 (apply throw args))))))
                    (cond ((negative? n) seen?)
                          ((zero? n) (close-event-wakeup! wake) #f)
                          ((= left 1) #t)
                          (else (drain (- left 1) #t)))))))
            (lambda (key . args)
              (unless (and (eq? key 'transport-failure) (eq? (car args) 'timeout))
                (close-event-wakeup! wake))
              #f))))))

(define (unique-fields? value)
  (and (list? value)
       (let ((seen (make-hash-table)))
         (every (lambda (entry)
                  (and (pair? entry) (symbol? (car entry))
                       (not (hashq-ref seen (car entry)))
                       (hashq-set! seen (car entry) #t)))
                value))))

(define (session-from-receipt-id id)
  ;; The server writes a positive decimal counter with no leading zeroes.
  (let ((separator (and (string? id) (string-rindex id #\:))))
    (and separator (> separator 0)
         (< (1+ separator) (string-length id))
         (not (char=? #\0 (string-ref id (1+ separator))))
         (string-every (lambda (c) (char<=? #\0 c #\9)) id (1+ separator))
         (substring id 0 separator))))

(define (revision? value)
  (and (exact-integer? value) (>= value 0)))

(define (valid-allocation? receipt)
  (and (unique-fields? receipt) (= (length receipt) 3)
       (let ((session (session-from-receipt-id (assq-ref receipt 'request-id))))
         (and session (equal? session (assq-ref receipt 'session))
              (revision? (assq-ref receipt 'revision))))))

(define (valid-receipt? receipt id guard)
  (and (unique-fields? receipt)
       (equal? (assq-ref receipt 'request-id) id)
       (or (not (assq 'schema-version receipt)) (eqv? (assq-ref receipt 'schema-version) 1))
       (or (not (assq 'revision receipt)) (revision? (assq-ref receipt 'revision)))
       (let* ((session (assq-ref receipt 'session))
              (matches? (or (not guard) (equal? guard session)))
              (prefix (session-from-receipt-id id))
              (consistent? (and matches? (equal? prefix session)))
              (error (assq-ref receipt 'error)))
         (and (string? session) (not (string-null? session))
              (case (assq-ref receipt 'status)
                ((ready pending applied unchanged) (and consistent? (not error)))
                ((error)
                 (and (unique-fields? error) (symbol? (assq-ref error 'code))
                      (case (assq-ref error 'code)
                        ((session-mismatch invalid-request-id)
                         (and (eq? (assq-ref error 'stage) 'validation)
                              (not (assq-ref error 'effects-may-have-occurred))
                              (if (eq? (assq-ref error 'code) 'session-mismatch)
                                  (not (equal? (or guard prefix) session))
                                  (and matches? (or (not prefix) (equal? prefix session))))))
                        (else consistent?))))
                (else #f))))))

(define (pending-action? reply)
  (and (eq? (car reply) 'ok) (memq (assq-ref (cadr reply) 'status) '(pending ready))))

(define (check-action-reply reply id session)
  (if (or (eq? (car reply) 'error) (valid-receipt? (cadr reply) id session))
      reply
      (transport-error 'invalid-reply "invalid action receipt" #t)))

(define (with-recovery-receipt reply id session)
  (let ((metadata (remove (lambda (entry) (memq (car entry) '(request-id session)))
                          (list-ref reply 5))))
    (append (take reply 5)
            (list (append metadata `((request-id . ,id) (session . ,session)))))))

(define (observe-action path wake deadline id session submitted?)
  (define expression
    (scheme-string `(action-status ,id ,@(if session (list #:session session) '()))))
  (define (observation-timeout)
    (if submitted?
        (with-recovery-receipt
         (transport-error 'observation-timeout "Action observation deadline exceeded. The action may still complete." #t)
         id session)
        (transport-error 'observation-timeout "wait deadline exceeded; action may still complete" #t)))
  ;; Poll immediately to cover completion before subscriber registration.
  (let loop ((delay 50))
    (let* ((until (if submitted? deadline (min deadline (+ (milliseconds) 2000))))
           (reply (check-action-reply (request-before-deadline path expression until #t) id session)))
      (cond
       ((and submitted? (transport-error? reply))
        (if (eq? (cadr reply) 'timeout)
            (observation-timeout)
            (with-recovery-receipt (transport-error (cadr reply) (list-ref reply 3) #t) id session)))
       ((not (pending-action? reply)) reply)
       ((>= (milliseconds) deadline) (observation-timeout))
       (else
        (let ((event? (await-event! wake path deadline delay)))
          (if (>= (milliseconds) deadline)
              (observation-timeout)
              (loop (if event? 50 (min 1000 (* 2 delay)))))))))))

(define* (wait-for-action path id #:key (session #f) (timeout-ms 10000))
  "Observe receipts using event wakeups, with bounded polling fallback.
Expiry stops observation, never the action."
  (let ((deadline (wait-deadline timeout-ms)) (wake (vector #f 0 #f)))
    (dynamic-wind
      (lambda () (connect-event-wakeup! wake path (min deadline (+ (milliseconds) 50))))
      (lambda () (observe-action path wake deadline id session #f))
      (lambda () (close-event-wakeup! wake)))))

(define (submit-action path call options deadline wait?)
  (let* ((explicit-id (option options "--request-id" #f))
         (allocation (and (not explicit-id)
                          (request-before-deadline path "(new-action-request)" deadline wait?))))
    (cond
     ((and allocation (eq? (car allocation) 'error)
           (not (and (transport-error? allocation) (eq? (cadr allocation) 'invalid-reply))))
      (values allocation #f #f))
     ((and allocation (not (valid-allocation? (cadr allocation))))
      (values (transport-error 'invalid-reply "invalid action request allocation" #f) #f #f))
     (else
      (let* ((receipt (and allocation (cadr allocation)))
             (id (or explicit-id (assq-ref receipt 'request-id)))
             (session (or (option options "--session" #f)
                          (and allocation (assq-ref receipt 'session))))
             (revision (or (option options "--revision" #f)
                           (and allocation (assq-ref receipt 'revision))))
             (expression (call-expression call `(("--session" . ,session)
                                                 ("--revision" . ,revision)
                                                 ("--request-id" . ,id)))))
        (values (request-before-deadline path expression deadline wait?) id session))))))

(define (run-action-call path call options deadline wait?)
  (define (invoke wake)
    (call-with-values (lambda () (submit-action path call options deadline wait?))
      (lambda (submission id guard)
        (let* ((session (or guard (session-from-receipt-id id)))
               (reply (check-action-reply submission id session)))
          (cond
           ((and wake (pending-action? reply))
            (observe-action path wake deadline id session #t))
           ((and id (eq? (car reply) 'error) (> (length reply) 5))
            (with-recovery-receipt reply id session))
           (else reply))))))
  (if wait?
      (let ((wake (vector #f 0 #f)))
        (dynamic-wind
          (lambda () (connect-event-wakeup! wake path (min deadline (+ (milliseconds) 50))))
          (lambda () (invoke wake))
          (lambda () (close-event-wakeup! wake))))
      (invoke #f)))

(define* (watch-desktop path #:key (mode 'scheme) (count #f) (interval-ms 200))
  "Emit a snapshot, then journal pages. Snapshot's cursor is the handoff;
advance to each page's watermark, including empty redacted pages. Read-only
reconnection always obtains a fresh snapshot, never retries an action."
  (define (publish reply kind)
    (cond ((eq? mode 'json)
           (display (string-append "{\"type\":\"" (symbol->string kind)
                                   "\",\"data\":" ((force %json-projector) (cadr reply) kind) "}"))
           (newline))
          (else (write `(ok ((type . ,kind) (data . ,(cadr reply))))) (newline)))
    (force-output))
  (let ((wake (vector #f 0 #f)))
    (dynamic-wind
        (lambda () (connect-event-wakeup! wake path (+ (milliseconds) 200)))
        (lambda ()
          (let loop ((session #f) (cursor #f) (emitted 0) (delay (max 1 interval-ms)))
            (if (and count (>= emitted count)) 0
                (let* ((snapshot? (not session))
                       (reply (ipc-request path
                                           (if snapshot? "(desktop-snapshot)"
                                               (scheme-string `(events-since ,cursor #:session ,session))))))
                  (cond
                   ((eq? (car reply) 'error)
                    ;; A stream reconnect is safe because both operations only inspect.
                    (format (current-error-port) "mindectl watch: ~a; reconnecting~%" (cadr reply))
                    (close-event-wakeup! wake)
                    (usleep (* delay 1000))
                    (connect-event-wakeup! wake path (+ (milliseconds) 200))
                    (loop #f #f emitted (min 1000 (* 2 delay))))
                   (snapshot?
                    (publish reply 'desktop)
                    (loop (assq-ref (cadr reply) 'session)
                          (assq-ref (cadr reply) 'event-sequence) (+ emitted 1) (max 1 interval-ms)))
                   ((or (assq-ref (cadr reply) 'gap)
                        (not (equal? session (assq-ref (cadr reply) 'session))))
                    (loop #f #f emitted (max 1 interval-ms)))
                   (else
                    (publish reply 'events)
                    (let ((event? (and (not (and count (>= (+ emitted 1) count)))
                                       (await-event! wake path (+ (milliseconds) 2000) delay 2000))))
                      (loop session (assq-ref (cadr reply) 'sequence) (+ emitted 1)
                            (if event? (max 1 interval-ms) (min 1000 (* 2 delay)))))))))))
        (lambda () (close-event-wakeup! wake)))))

(define value-options
  '("--session" "--revision" "--request-id" "--timeout-ms" "--count" "--output"))
(define switches
  '("--machine" "--scheme" "--json" "--backtrace" "--live" "--wait" "--events" "--help" "-h"))

;; Keep operands as strings and options as pairs. Consume each required
;; value before inspecting the next option, even when it looks like help.
(define (scan-arguments arguments)
  (let loop ((remaining arguments) (tokens '()))
    (match remaining
      (() (reverse tokens))
      (("--" . rest) (append-reverse tokens rest))
      ((word . rest)
       (if (or (string-prefix? "--" word) (string=? word "-h"))
           (let* ((split (string-index word #\=))
                  (name (if split (substring word 0 split) word)))
             (cond
              ((member name switches)
               (loop rest (acons name (if split 'unexpected-value #t) tokens)))
              ((member name value-options)
               (cond
                (split (loop rest (acons name (substring word (1+ split)) tokens)))
                ((pair? rest) (loop (cdr rest) (acons name (car rest) tokens)))
                (else (loop rest (acons name 'unknown tokens)))))
              (else (loop rest (acons word 'unknown tokens)))))
           (loop rest (cons word tokens)))))))

(define (output-mode tokens)
  (cond ((any (lambda (item) (and (pair? item) (eq? (cdr item) 'unexpected-value))) tokens) 'human)
        ((member '("--json" . #t) tokens) 'json)
        ((or (member '("--scheme" . #t) tokens) (member '("--machine" . #t) tokens)) 'scheme)
        (else 'human)))

(define (parse-options tokens)
  (let loop ((remaining tokens) (positionals '()) (options '()))
    (match remaining
      (() (values (reverse positionals) options))
      (((name . 'unexpected-value) . _)
       (throw 'client-error (string-append name " takes no value")))
      (((name . 'unknown) . _)
       (throw 'client-error (string-append "unknown or incomplete option: " name)))
      (((name . raw) . rest)
       (let* ((numeric? (member name '("--revision" "--timeout-ms" "--count")))
              (value (if numeric? (string->number raw) raw)))
         (when (and numeric? (not (and (exact-integer? value) (>= value 0))))
           (throw 'client-error (string-append name " requires a nonnegative integer")))
         (when (and (string=? name "--timeout-ms") (or (= value 0) (> value 3600000)))
           (throw 'client-error "--timeout-ms must be between 1 and 3600000"))
         (when (and (string=? name "--count") (= value 0))
           (throw 'client-error "--count must be positive"))
         (loop rest positionals (acons name value options))))
      ((word . rest) (loop rest (cons word positionals) options)))))

(define (command-kind command args)
  (cond ((string=? command "query") (if (equal? args '("desktop")) 'desktop 'windows))
        ((member command '("call" "wait")) 'action)
        ((string=? command "help") (if (null? args) 'help 'description))
        ((string=? command "guide")
         (if (and (pair? args) (equal? (car args) "assist-select")) 'action 'guidance))
        ((string=? command "events-since") 'events)
        ((member command '("capabilities" "search" "request")) (string->symbol command))
        (else 'raw)))
(define (validate-options command options)
  (for-each
   (lambda (entry)
     (let ((name (car entry)))
       (unless (cond
                ((member name '("--session")) (member command '("call" "wait" "events-since")))
                ((member name '("--revision" "--request-id" "--wait")) (string=? command "call"))
                ((string=? name "--count") (string=? command "watch"))
                ((string=? name "--live") (string=? command "check-config"))
                ((string=? name "--output") (string=? command "report"))
                ((string=? name "--events") (string=? command "subscribe"))
                ((string=? name "--timeout-ms") (not (member command '("watch" "repl"))))
                (else (not (string=? command "repl"))))
         (throw 'client-error (string-append name " does not apply to " command)))))
   options))
(define (ensure-directory path)
  (unless (file-exists? path)
    (ensure-directory (dirname path))
    (mkdir path #o700)))
(define (repl-input-state source)
  (catch #t
    (lambda ()
      (with-fluids ((read-eval? #f))
        (call-with-input-string source
          (lambda (port)
            (let ((datum (read port)))
              (cond ((eof-object? datum) 'empty)
                    ((eof-object? (read port)) 'complete)
                    (else 'invalid)))))))
    (lambda (key . args)
      (let ((message (scheme-string args)))
        (if (and (eq? key 'read-error)
                 (or (string-contains message "end of input")
                     (string-contains message "unterminated")))
            'incomplete 'invalid)))))
(define (repl path)
  (let* ((interactive? (isatty? (current-input-port)))
         (readline-module (and interactive? (false-if-exception (resolve-interface '(ice-9 readline)))))
         (binding (lambda (name) (and readline-module (module-ref readline-module name))))
         (history (string-append (or (getenv "XDG_STATE_HOME")
                                    (string-append (or (getenv "HOME") "/tmp") "/.local/state"))
                                 "/minde/repl-history"))
         (catalog (ipc-request path "(capabilities)"))
         (names (if (eq? (car catalog) 'ok)
                    (map (lambda (entry) (symbol->string (assq-ref entry 'name)))
                         (assq-ref (cadr catalog) 'actions)) '()))
         (completion (and readline-module ((binding 'make-completion-function)
                                          (append '("help" "desktop-snapshot" "describe-action" "perform-action!"
                                                    "action-status" "new-action-request" ",help" ",quit") names)))))
    (when readline-module
      (false-if-exception ((binding 'read-history) history)))
    (define (next-line prompt)
      (if readline-module
          ((binding 'with-readline-completion-function) completion
           (lambda () ((binding 'readline) prompt)))
          (begin (when interactive? (display prompt) (force-output)) (read-line))))
    (define (remember source)
      (when readline-module
        ((binding 'add-history) source)
        (false-if-exception
         (begin (ensure-directory (dirname history))
                ;; Create with restrictive mode before readline opens it.
                (let ((port (open history (logior O_WRONLY O_CREAT) #o600))) (close port))
                (chmod history #o600)
                ((binding 'write-history) history)))))
    (when interactive?
      (display "Minde remote Scheme REPL. ,help [ACTION], ,quit. Evaluation runs on the compositor thread.\n"))
    (let loop ((source ""))
      (let ((line (next-line (if (string-null? source) "minde> " "... "))))
        (cond
         ((eof-object? line)
          (if (string-null? source) 0
              (begin (format (current-error-port) "mindectl: incomplete Scheme input~%") 2)))
         ((and (string-null? source) (string=? (string-trim-both line) ",quit")) 0)
         ((and (string-null? source)
               (or (string=? line ",help") (string-prefix? ",help " line)))
          (let ((name (string-trim-both (substring line 5))))
            (emit-reply (ipc-request path (if (string-null? name) "(help)"
                                             (scheme-string `(describe-action ',(string->symbol name)))))
                        (if (string-null? name) 'help 'description)))
          (loop ""))
         (else
          (let* ((source (string-append source line "\n"))
                 (parsed (repl-input-state source)))
            (case parsed
              ((empty) (loop ""))
              ((incomplete) (loop source))
              ((invalid) (format (current-error-port) "mindectl: invalid Scheme input~%") (loop ""))
              (else (remember source) (emit-reply (ipc-request path source) 'raw) (loop ""))))))))))

(define (local-help-topic tokens)
  (let loop ((remaining tokens) (operands '()))
    (match remaining
      (() #f)
      ((((or "-h" "--help") . #t) . _) (reverse operands))
      (((? string? word) . rest) (loop rest (cons word operands)))
      ((_ . rest) (loop rest operands)))))

(define (show-local-help topic)
  ;; Only a short action identifier is interpolated, never a datum or an
  ;; arbitrary terminal escape sequence. Each line contains at most one ACTION.
  (let* ((command (car topic))
         (prefix (string-append "usage: mindectl " command))
         (name (and (string=? command "call") (pair? (cdr topic)) (cadr topic)))
         (action (and name (<= 1 (string-length name) 64)
                      (char-alphabetic? (string-ref name 0))
                      (string-every (lambda (c)
                                      (and (char-set-contains? char-set:ascii c)
                                           (or (char-alphabetic? c) (char-numeric? c)
                                               (string-index "-_!?" c))))
                                    name)
                      name)))
    (call-with-input-file (search-path %load-path "minde/control-help.txt")
      (lambda (port)
        (let loop ((printing? #f))
          (let ((line (read-line port)))
            (cond
             ((or (eof-object? line) (and printing? (string-null? line))) printing?)
             ((or printing? (string=? prefix line)
                  (string-prefix? (string-append prefix " ") line))
              (let ((index (and action (string-contains line "ACTION"))))
                (display (if index (string-replace line action index (+ index 6)) line))
                (newline))
              (loop #t))
             (else (loop #f)))))))))

(define (control-client-main arguments)
  "Entry point: PATH followed by the CLI arguments. Returns an exit status."
  (let* ((count (string->number (or (getenv "MINDE_REPLAY_EXCHANGES") "") 10))
         (tokens (scan-arguments (cdr arguments)))
         (topic (local-help-topic tokens)))
    (parameterize ((%replay-remaining (if (and (exact-integer? count) (positive? count)) count 0)))
      (if topic
          (begin
            (unless (and (pair? topic) (show-local-help topic))
              (call-with-input-file (search-path %load-path "minde/control-usage.txt")
                (lambda (port) (display (read-string port)))))
            0)
          (run-control-client (car arguments) tokens (output-mode tokens))))))

(define (run-control-client path tokens mode)
  (catch #t
    (lambda ()
      (call-with-values (lambda () (parse-options tokens))
        (lambda (positionals options)
          (when (null? positionals) (throw 'client-error "missing command"))
          (let* ((command (car positionals)) (args (cdr positionals))
                 (kind (command-kind command args)))
            (validate-options command options)
            (cond
             ((and (string=? command "query") (equal? args '("state"))
                   (equal? options '(("--json" . #t))))
              (let ((reply (ipc-request path "(current-state-json)")))
                (if (eq? (car reply) 'ok)
                    (begin (display (cadr reply)) (newline) 0)
                    (emit-reply reply 'raw))))
             ((string=? command "check-config")
              (unless (= (length args) 1) (throw 'client-error "check-config requires a file"))
              (let ((reply (check-configuration path (car args) (option options "--live" #f)
                                               (option options "--timeout-ms" 2000))))
                (if (and (eq? mode 'human) (eq? (car reply) 'ok))
                    (begin (format #t "configuration valid: ~a~%" (car args)) 0)
                    (emit-reply reply 'raw #:mode mode #:backtrace? (option options "--backtrace" #f)))))
             ((string=? command "watch")
              (unless (null? args) (throw 'client-error "watch accepts no positional arguments"))
              (watch-desktop path #:mode mode #:count (option options "--count" #f)))
             ((string=? command "repl")
              (if (null? args) (repl path) (throw 'client-error "repl accepts no positional arguments")))
             (else
              (let* ((wait? (option options "--wait" #f))
                     (timeout-ms (option options "--timeout-ms" (if wait? 10000 2000)))
                     (deadline (if wait? (wait-deadline timeout-ms) (+ (milliseconds) timeout-ms)))
                     (reply
                      (cond
                       ((string=? command "call")
                        (run-action-call path (parse-call args) options deadline wait?))
                       ((string=? command "wait")
                        (unless (= (length args) 1) (throw 'client-error "wait requires a receipt ID"))
                        (wait-for-action path (car args) #:session (option options "--session" #f)
                                         #:timeout-ms (option options "--timeout-ms" 10000)))
                       (else
                        (request-before-deadline path (build-control-expression command args options) deadline)))))
                (emit-reply reply kind #:mode mode #:backtrace? (option options "--backtrace" #f)
                            #:recovery? wait?))))))))
    (lambda (key . args)
      (let* ((validation? (memq key '(client-error read-error)))
             (message (if (eq? key 'client-error) (car args)
                          "invalid command arguments or reply"))
             (reply `(error ,(if validation? 'invalid-argument 'client-error) () ,message ""
                            ((stage . ,(if validation? 'validation 'client))
                             (execution-started? . ,(if validation? #f 'unknown))
                             (execution-completed? . #f)
                             (effects-may-have-occurred? . ,(not validation?))))))
        (emit-reply reply 'raw #:mode mode))
      2)))
