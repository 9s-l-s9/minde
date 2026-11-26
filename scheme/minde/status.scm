;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Stable, versioned status API for IPC clients and external bars.

(define-module (minde status)
  #:use-module (ice-9 match)
  #:use-module (ice-9 textual-ports)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-13)
  #:use-module (srfi srfi-14)
  #:use-module (srfi srfi-9)
  #:use-module (minde compositor frames)
  #:use-module (minde compositor rust)
  #:use-module (minde groups)
  #:export (status-schema-version
            current-status-text
            current-state
            current-state-json
            status-file-path
            publish-status!))

(define status-schema-version 1)
(define %api-binding-documentation
  '((status-schema-version . "The integer schema version emitted by the structured status API.")))
(define %sequence 0)
(define %last-body #f)
(define %last-runtime #f)
(define %write-pending? #f)
(define %write-scheduled? #f)

(define (nonempty-environment name)
  (let ((value (getenv name)))
    (and value (not (string-null? value)) value)))

(define (fallback-directory)
  (string-append (or (nonempty-environment "TMPDIR") "/tmp")
                 "/minde-" (number->string (geteuid))))

(define (default-status-file-path runtime fallback)
  (if runtime
      (string-append runtime "/minde/status.json")
      (string-append fallback "/status.json")))

(define (status-file-path)
  "Returns the path of the atomically published structured status file."
  (or (nonempty-environment "MINDE_STATUS_PATH")
      (let ((runtime (nonempty-environment "XDG_RUNTIME_DIR")))
        (default-status-file-path runtime (and (not runtime) (fallback-directory))))))

(define (legacy-status-file-path)
  (string-append (or (nonempty-environment "XDG_RUNTIME_DIR") (fallback-directory))
                 "/minde-status"))

(define (current-time-milliseconds)
  (let ((now (gettimeofday)))
    (+ (* (car now) 1000) (quotient (cdr now) 1000))))

(define (call-runtime-info)
  (or (rust-call-if-bound 'wm-runtime-info)
      '("unknown" "unknown" -1 0)))

;; Keep policy data in its native shape until a consumer needs a projection.
(define-record-type <status-body>
  (make-status-body groups focused-group focused-window urgent outputs layout)
  status-body?
  (groups status-body-groups)
  (focused-group status-body-focused-group)
  (focused-window status-body-focused-window)
  (urgent status-body-urgent)
  (outputs status-body-outputs)
  (layout status-body-layout))

(define (output-name output)
  (let ((rest (list-tail output 5)))
    (if (pair? rest) (car rest) "unknown")))

(define (output-state outputs)
  (list->vector
   (map (lambda (output)
          `((id . ,(list-ref output 0))
            (x . ,(list-ref output 1))
            (y . ,(list-ref output 2))
            (width . ,(list-ref output 3))
            (height . ,(list-ref output 4))
            (name . ,(output-name output))))
        outputs)))

(define (group-state groups)
  (list->vector
   (map (match-lambda
          ((name focused? count floating? dynamic?)
           `((name . ,name)
             (focused . ,focused?)
             (window_count . ,count)
             (floating . ,floating?)
             (dynamic . ,dynamic?))))
        groups)))

(define (layout-state layout)
  (match layout
    ((mode id ('dynamic position ratio))
     `((kind . "dynamic")
       (head_mode . ,(symbol->string mode))
       (head_id . ,id)
       (master_position . ,(symbol->string position))
       (master_ratio . ,(format #f "~a" ratio))))
    ((mode id ('manual spec))
     `((kind . "manual")
       (head_mode . ,(symbol->string mode))
       (head_id . ,id)
       (spec . ,(format #f "~s" spec))))))

(define (capture-status-body redact? outputs)
  (let* ((focused (focused-window-id))
         (title (and focused (not redact?) (window-title focused)))
         (app-id (and focused (not redact?) (or (window-app-id focused) "")))
         (urgent (urgent-windows)))
    (make-status-body
     (group-status-summaries)
     (current-group-name)
     (and focused (list focused title app-id (and (member focused urgent) #t)))
     urgent
     outputs
     (list (head-mode) (current-head-id) (current-layout-status)))))

(define (state-body body redact?)
  `((groups . ,(group-state (status-body-groups body)))
    (focused_group . ,(status-body-focused-group body))
    (focused_window . ,(match (status-body-focused-window body)
                         (#f 'null)
                         ((id title app-id urgent?)
                          `((id . ,id)
                            ,@(if redact? '() `((title . ,title) (app_id . ,app-id)))
                            (urgent . ,urgent?)))))
    (urgent_windows . ,(list->vector (status-body-urgent body)))
    (outputs . ,(output-state (status-body-outputs body)))
    (layout . ,(layout-state (status-body-layout body)))))

(define (same-outputs? previous current)
  ;; Only the first six fields contribute to the public projection.
  (or (eq? previous current)
      (and (pair? previous) (pair? current)
           (let ((old (car previous)) (new (car current)))
             (and (equal? (list-ref old 0) (list-ref new 0))
                  (equal? (list-ref old 1) (list-ref new 1))
                  (equal? (list-ref old 2) (list-ref new 2))
                  (equal? (list-ref old 3) (list-ref new 3))
                  (equal? (list-ref old 4) (list-ref new 4))
                  (equal? (output-name old) (output-name new))))
           (same-outputs? (cdr previous) (cdr current)))))

(define (same-status? previous body)
  (and previous
       (equal? (status-body-groups previous) (status-body-groups body))
       (equal? (status-body-focused-group previous) (status-body-focused-group body))
       (equal? (status-body-focused-window previous) (status-body-focused-window body))
       (equal? (status-body-urgent previous) (status-body-urgent body))
       (same-outputs? (status-body-outputs previous) (status-body-outputs body))
       (equal? (status-body-layout previous) (status-body-layout body))))

(define (own-status-body body)
  ;; Pending writes outlive the capture. Snapshot the list spines supplied
  ;; by the compositor, just as the public vector projections do.
  (make-status-body (status-body-groups body)
                    (status-body-focused-group body)
                    (status-body-focused-window body)
                    (list-copy (status-body-urgent body))
                    (map (lambda (output)
                           (list (list-ref output 0) (list-ref output 1)
                                 (list-ref output 2) (list-ref output 3)
                                 (list-ref output 4) (output-name output)))
                         (status-body-outputs body))
                    (status-body-layout body)))

(define (runtime-display runtime)
  (let ((display (list-ref runtime 2)))
    (if (negative? display) 'null display)))

(define (state-with-header body sequence generated-at-ms runtime)
  `((schema_version . ,status-schema-version)
    (sequence . ,sequence)
    (generated_at_ms . ,generated-at-ms)
    (runtime . ((backend . ,(list-ref runtime 0))
                (xwayland . ,(list-ref runtime 1))
                (xdisplay . ,(runtime-display runtime))
                (uptime_ms . ,(list-ref runtime 3))))
    ,@body))

(define* (current-state #:key (redact? #f) (sequence %sequence)
                        (generated-at-ms (current-time-milliseconds))
                        (runtime-info (call-runtime-info)))
  "Returns the schema-versioned compositor state as an alist.
When REDACT? is true, window titles and application identifiers are omitted."
  (state-with-header
   (state-body (capture-status-body redact? (or (rust-call-if-bound 'wm-outputs) '()))
               redact?)
   sequence generated-at-ms runtime-info))

(define %json-escape-characters
  (list->char-set (append (map integer->char (iota 32)) (list #\" #\\))))

(define (write-json-string value port)
  (write-escaped-json-string value port))

(define %json-control-escapes
  (list->vector
   (map (lambda (code)
          (case (integer->char code)
            ((#\newline) "\\n")
            ((#\return) "\\r")
            ((#\tab) "\\t")
            (else
             (let ((hex "0123456789abcdef"))
               (string #\\ #\u #\0 #\0
                       (string-ref hex (quotient code 16))
                       (string-ref hex (modulo code 16)))))))
        (iota 32))))

(define (write-escaped-json-string value port)
  (write-char #\" port)
  (let loop ((start 0))
    (let ((escape (string-index value %json-escape-characters start)))
      (if escape
          (let ((character (string-ref value escape)))
            (unless (= start escape)
              (put-string port value start (- escape start)))
            (display (case character
                       ((#\") "\\\"")
                       ((#\\) "\\\\")
                       (else (vector-ref %json-control-escapes
                                         (char->integer character))))
                     port)
            (loop (+ escape 1)))
          (put-string port value start))))
  (write-char #\" port))

(define (json-string value)
  (call-with-output-string
   (lambda (port) (write-json-string value port))))

(define (write-json value port)
  ;; Compact JSON straight onto PORT: no intermediate strings per node.
  (cond
   ((eq? value 'null) (display "null" port))
   ((boolean? value) (display (if value "true" "false") port))
   ((number? value) (display (number->string value) port))
   ((string? value) (write-json-string value port))
   ((symbol? value) (write-json-string (symbol->string value) port))
   ((vector? value)
    (display #\[ port)
    (let ((count (vector-length value)))
      (do ((index 0 (+ index 1)))
          ((= index count))
        (unless (zero? index) (display #\, port))
        (write-json (vector-ref value index) port)))
    (display #\] port))
   ;; list? rejects dotted/cyclic object spines. Validate each key as it
   ;; is written so valid alists need only one walk after that check.
   ((list? value)
    (display #\{ port)
    (let loop ((entries value) (first? #t))
      (unless (null? entries)
        (let* ((entry (car entries)) (key (and (pair? entry) (car entry))))
          (unless first? (display #\, port))
          (write-json-string
           (cond ((symbol? key) (symbol->string key))
                 ((string? key) key)
                 (else (error "value cannot be represented in status JSON" value)))
           port)
          (display #\: port)
          (write-json (cdr entry) port)
          (loop (cdr entries) #f))))
    (display #\} port))
   (else (error "value cannot be represented in status JSON" value))))

(define (json-value value)
  (call-with-output-string (lambda (port) (write-json value port))))

(define-syntax write-status-fields
  (syntax-rules ()
    ((_ port (prefix value) ...)
     (begin (begin (display prefix port) (write-json value port)) ...))))

(define (write-status-array values encode port)
  (write-char #\[ port)
  (unless (null? values)
    (encode (car values) port)
    (let loop ((tail (cdr values)))
      (unless (null? tail)
        (write-char #\, port)
        (encode (car tail) port)
        (loop (cdr tail)))))
  (write-char #\] port))

(define (write-group-json group port)
  (match group
    ((name focused? count floating? dynamic?)
     (write-status-fields port
       ("{\"name\":" name)
       (",\"focused\":" focused?)
       (",\"window_count\":" count)
       (",\"floating\":" floating?)
       (",\"dynamic\":" dynamic?))))
  (write-char #\} port))

(define (write-output-json output port)
  (write-status-fields port
    ("{\"id\":" (list-ref output 0))
    (",\"x\":" (list-ref output 1))
    (",\"y\":" (list-ref output 2))
    (",\"width\":" (list-ref output 3))
    (",\"height\":" (list-ref output 4))
    (",\"name\":" (output-name output)))
  (write-char #\} port))

(define (write-focused-window-json focused redact? port)
  (match focused
    (#f (display "null" port))
    ((id title app-id urgent?)
     (write-status-fields port ("{\"id\":" id))
     (unless redact?
       (write-status-fields port (",\"title\":" title) (",\"app_id\":" app-id)))
     (write-status-fields port (",\"urgent\":" urgent?))
     (write-char #\} port))))

(define (write-layout-json layout port)
  (match layout
    ((mode id ('dynamic position ratio))
     (display "{\"kind\":\"dynamic\"" port)
     (write-status-fields port
       (",\"head_mode\":" mode)
       (",\"head_id\":" id)
       (",\"master_position\":" position)
       (",\"master_ratio\":" (format #f "~a" ratio))))
    ((mode id ('manual spec))
     (display "{\"kind\":\"manual\"" port)
     (write-status-fields port
       (",\"head_mode\":" mode)
       (",\"head_id\":" id)
       (",\"spec\":" (format #f "~s" spec)))))
  (write-char #\} port))

(define (write-status-json body redact? sequence generated-at-ms runtime port)
  (write-status-fields port
    ("{\"schema_version\":" status-schema-version)
    (",\"sequence\":" sequence)
    (",\"generated_at_ms\":" generated-at-ms)
    (",\"runtime\":{\"backend\":" (list-ref runtime 0))
    (",\"xwayland\":" (list-ref runtime 1))
    (",\"xdisplay\":" (runtime-display runtime))
    (",\"uptime_ms\":" (list-ref runtime 3)))
  (display "},\"groups\":" port)
  (write-status-array (status-body-groups body) write-group-json port)
  (write-status-fields port (",\"focused_group\":" (status-body-focused-group body)))
  (display ",\"focused_window\":" port)
  (write-focused-window-json (status-body-focused-window body) redact? port)
  (display ",\"urgent_windows\":" port)
  (write-status-array (status-body-urgent body) write-json port)
  (display ",\"outputs\":" port)
  (write-status-array (status-body-outputs body) write-output-json port)
  (display ",\"layout\":" port)
  (write-layout-json (status-body-layout body) port)
  (write-char #\} port))

(define* (current-state-json #:key (redact? #f))
  "Returns the current compositor state as one compact schema-v1 JSON object."
  (let* ((sequence %sequence)
         (generated-at-ms (current-time-milliseconds))
         (runtime (call-runtime-info))
         (body (capture-status-body redact? (or (rust-call-if-bound 'wm-outputs) '()))))
    (call-with-output-string
     (lambda (port)
       (write-status-json body redact? sequence generated-at-ms runtime port)))))

(define (catch-file-error errno operation recover)
  (catch 'system-error operation
    (lambda arguments
      (if (= (system-error-errno arguments) errno)
          (recover)
          (apply throw arguments)))))

(define (make-status-directory directory)
  (catch-file-error EEXIST (lambda () (mkdir directory #o700)) (lambda () #f)))

(define (check-private-directory directory)
  ;; Without XDG_RUNTIME_DIR another user may have created or linked this
  ;; directory. Check the entry itself, including after a competing mkdir.
  (let ((metadata (catch-file-error ENOENT (lambda () (lstat directory))
                    (lambda ()
                      (make-status-directory directory)
                      (lstat directory)))))
    (unless (and (eq? (stat:type metadata) 'directory)
                 (= (stat:uid metadata) (geteuid))
                 (zero? (logand (stat:perms metadata) #o077)))
      (error "status directory must be private and owned by the session user"
             directory))))

(define (atomic-write-file path fallback write-contents)
  (let ((temporary #f)
        (directory (dirname path)))
    (define (open-temporary)
      (set! temporary (string-append path ".tmp.XXXXXX"))
      (mkstemp! temporary "w"))
    (let ((port (if (and fallback (string=? directory fallback))
                    (begin (check-private-directory directory) (open-temporary))
                    (catch-file-error ENOENT open-temporary
                      (lambda ()
                        (make-status-directory directory)
                        (open-temporary))))))
      (dynamic-wind
        (lambda () #t)
        (lambda ()
          ;; mkstemp! opens exclusively with at most 0600. Set the exact
          ;; mode through the descriptor even under a restrictive umask.
          (chmod port #o600)
          (write-contents port)
          (newline port)
          (close-port port)
          (rename-file temporary path)
          (set! temporary #f))
        (lambda ()
          (when temporary
            (false-if-exception (close-port port))
            (false-if-exception (delete-file temporary))))))))

(define (current-status-text)
  "Returns a one-line summary suitable for an external bar such as eww."
  (status-line))

(define (write-status-files!)
  ;; Writes the most recently published state. Runs from a 0 ms timer when
  ;; the compositor offers one, so a burst of publications (a group switch
  ;; syncs several times) costs one pair of file writes.
  (set! %write-scheduled? #f)
  (when %write-pending?
    (catch #t
      (lambda ()
        (let* ((runtime (nonempty-environment "XDG_RUNTIME_DIR"))
               (fallback (and (not runtime) (fallback-directory)))
               (override (nonempty-environment "MINDE_STATUS_PATH"))
               (path (or override (default-status-file-path runtime fallback)))
               (legacy (string-append (or runtime fallback) "/minde-status"))
               (generated-at-ms (current-time-milliseconds)))
          (atomic-write-file path fallback
                             (lambda (port)
                               (write-status-json %last-body #f %sequence
                                                  generated-at-ms %last-runtime port)))
          (atomic-write-file legacy fallback
                             (lambda (port) (display (current-status-text) port)))
          ;; Failure in either file leaves the sequence pending without
          ;; arming a retry loop.
          (set! %write-pending? #f)))
      (lambda (key . arguments)
        (rust-call-if-bound
         'wm-log
         (format #f "status publication failed: ~a ~s" key arguments))))))

(define (schedule-status-write!)
  ;; wm-run-after is init.scm's timer wrapper; without it (unit tests, a
  ;; headless evaluation) the files are written immediately.
  (unless %write-scheduled?
    (set! %write-scheduled? #t)
    (unless (eq? #t (rust-call-if-bound 'wm-run-after 0 write-status-files!))
      (write-status-files!))))

(define (publish-status!)
  "Atomically publishes status.json and the compatibility text status file.
Unchanged compositor state is not rewritten after a successful publication;
the sequence advances per change even when several changes coalesce into one
write. Failed writes remain pending for the next publication, which retries
without advancing the sequence unless the state changed. Errors are
logged and swallowed so a missing runtime directory cannot interrupt window
management. Before any output is configured there is nothing meaningful to
report (and no head geometry to describe), so the call returns immediately
without building the state body or touching the sequence number; the sync
hook's own state build only ever runs after the first output exists."
  (let ((outputs (or (rust-call-if-bound 'wm-outputs) '())))
    (unless (null? outputs)
      (let ((runtime (call-runtime-info))
            (body (capture-status-body #f outputs)))
        ;; Compare the observable runtime fields while excluding uptime.
        (unless (and %last-runtime
                     (equal? (list-ref %last-runtime 0) (list-ref runtime 0))
                     (equal? (list-ref %last-runtime 1) (list-ref runtime 1))
                     (equal? (list-ref %last-runtime 2) (list-ref runtime 2))
                     (same-status? %last-body body))
          (set! %last-body (own-status-body body))
          (set! %last-runtime (list-copy runtime))
          (set! %sequence (+ %sequence 1))
          (set! %write-pending? #t))
        (when %write-pending? (schedule-status-write!)))))
  %sequence)
