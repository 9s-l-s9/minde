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

;; Loading (ice-9 format) anywhere rebinds the global `format' to its far
;; slower implementation, so the layout strings avoid it.
(define (displayed value)
  (if (number? value) (number->string value) (object->string value display)))

(define (layout-state layout)
  (match layout
    ((mode id ('dynamic position ratio))
     `((kind . "dynamic")
       (head_mode . ,(symbol->string mode))
       (head_id . ,id)
       (master_position . ,(symbol->string position))
       (master_ratio . ,(displayed ratio))))
    ((mode id ('manual spec))
     `((kind . "manual")
       (head_mode . ,(symbol->string mode))
       (head_id . ,id)
       (spec . ,(object->string spec))))))

(define (capture-status-body redact? outputs)
  (let* ((focused (focused-window-id))
         (title (and focused (not redact?) (window-title focused)))
         (app-id (and focused (not redact?) (or (window-app-id focused) "")))
         (urgent (urgent-windows)))
    (make-status-body
     (group-status-summaries)
     (string-copy (current-group-name))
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
  (if (string-index value %json-escape-characters)
      (call-with-output-string
       (lambda (port) (write-json-string value port)))
      (string-append "\"" value "\"")))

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

;; The schema writer below knows every field, so it concatenates fragments
;; instead of dispatching each value through a port. tests/status-test.scm
;; holds it to the generic encoder's output.
(define (json-atom value)
  (cond ((string? value) (json-string value))
        ((number? value) (number->string value))
        ((boolean? value) (if value "true" "false"))
        ((eq? value 'null) "null")
        ((symbol? value) (json-string (symbol->string value)))
        (else (json-value value))))

(define (json-array values encode)
  (string-append "[" (string-join (map encode values) ",") "]"))

(define (remembering-last encode)
  ;; Most publications change the focused window only. Reuse the fragment of
  ;; a value `equal?' to the previous one; one pair keeps input and fragment
  ;; consistent when the REPL thread encodes concurrently.
  (let ((last #f))
    (lambda (value)
      (let ((entry last))
        (if (and entry (equal? (car entry) value))
            (cdr entry)
            (let ((fragment (encode value)))
              (set! last (cons value fragment))
              fragment))))))

(define (group-json group)
  (match group
    ((name focused? count floating? dynamic?)
     (string-append "{\"name\":" (json-atom name)
                    ",\"focused\":" (json-atom focused?)
                    ",\"window_count\":" (json-atom count)
                    ",\"floating\":" (json-atom floating?)
                    ",\"dynamic\":" (json-atom dynamic?)
                    "}"))))

(define (output-json output)
  (string-append "{\"id\":" (json-atom (list-ref output 0))
                 ",\"x\":" (json-atom (list-ref output 1))
                 ",\"y\":" (json-atom (list-ref output 2))
                 ",\"width\":" (json-atom (list-ref output 3))
                 ",\"height\":" (json-atom (list-ref output 4))
                 ",\"name\":" (json-atom (output-name output))
                 "}"))

(define (focused-window-json focused redact?)
  (match focused
    (#f "null")
    ((id title app-id urgent?)
     (string-append "{\"id\":" (json-atom id)
                    (if redact?
                        ""
                        (string-append ",\"title\":" (json-atom title)
                                       ",\"app_id\":" (json-atom app-id)))
                    ",\"urgent\":" (json-atom urgent?)
                    "}"))))

(define (encode-layout layout)
  (match layout
    ((mode id ('dynamic position ratio))
     (string-append "{\"kind\":\"dynamic\",\"head_mode\":" (json-atom mode)
                    ",\"head_id\":" (json-atom id)
                    ",\"master_position\":" (json-atom position)
                    ",\"master_ratio\":" (json-string (displayed ratio))
                    "}"))
    ((mode id ('manual spec))
     (string-append "{\"kind\":\"manual\",\"head_mode\":" (json-atom mode)
                    ",\"head_id\":" (json-atom id)
                    ",\"spec\":" (json-string (object->string spec))
                    "}"))))

;; Like own-status-body, these rely on group summaries and layouts being
;; fresh, unshared data.
(define groups-json
  (remembering-last (lambda (groups) (json-array groups group-json))))
(define layout-json (remembering-last encode-layout))

(define (status-json body redact? sequence generated-at-ms runtime)
  (string-append
   "{\"schema_version\":" (json-atom status-schema-version)
   ",\"sequence\":" (json-atom sequence)
   ",\"generated_at_ms\":" (json-atom generated-at-ms)
   ",\"runtime\":{\"backend\":" (json-atom (list-ref runtime 0))
   ",\"xwayland\":" (json-atom (list-ref runtime 1))
   ",\"xdisplay\":" (json-atom (runtime-display runtime))
   ",\"uptime_ms\":" (json-atom (list-ref runtime 3))
   "},\"groups\":" (groups-json (status-body-groups body))
   ",\"focused_group\":" (json-atom (status-body-focused-group body))
   ",\"focused_window\":"
   (focused-window-json (status-body-focused-window body) redact?)
   ",\"urgent_windows\":" (json-array (status-body-urgent body) json-atom)
   ",\"outputs\":" (json-array (status-body-outputs body) output-json)
   ",\"layout\":" (layout-json (status-body-layout body))
   "}"))

(define* (current-state-json #:key (redact? #f))
  "Returns the current compositor state as one compact schema-v1 JSON object."
  (let* ((sequence %sequence)
         (generated-at-ms (current-time-milliseconds))
         (runtime (call-runtime-info))
         (body (capture-status-body redact? (or (rust-call-if-bound 'wm-outputs) '()))))
    (status-json body redact? sequence generated-at-ms runtime)))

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

(define (atomic-write-file path fallback text)
  (let ((temporary #f)
        (directory (dirname path)))
    (define (open-temporary)
      (set! temporary (string-append path ".tmp.XXXXXX"))
      ;; TEXT is written in one piece: an unbuffered port spares the block
      ;; buffer a buffered one would allocate for every publication.
      (let ((port (mkstemp! temporary "w0")))
        ;; The compositor installs no locale for Guile. Its default port
        ;; encoding is then ASCII, which would turn every other character
        ;; into "?", and do so through iconv.
        (set-port-encoding! port "UTF-8")
        port))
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
          (put-string port (string-append text "\n"))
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
                             (status-json %last-body #f %sequence
                                          generated-at-ms %last-runtime))
          (atomic-write-file legacy fallback (current-status-text))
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
