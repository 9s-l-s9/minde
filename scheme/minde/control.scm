;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Versioned desktop inspection and validated, receipted actions.

(define-module (minde control)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-13)
  #:use-module (ice-9 match)
  #:use-module (ice-9 format)
  #:use-module ((rnrs base) #:select (vector-map))
  #:use-module ((rnrs bytevectors)
                #:select (bytevector? bytevector-copy make-bytevector
                          bytevector-length bytevector-u8-ref bytevector-u8-set!
                          bytevector-copy! bytevector-u32-ref endianness
                          string->utf8))
  #:use-module (minde commands)
  #:use-module (minde compositor model)
  #:use-module (minde compositor revision)
  #:use-module (minde compositor frames)
  #:use-module (minde compositor rust)
  #:use-module (minde event-policy)
  #:use-module (minde groups)
  #:use-module ((minde layouts) #:prefix layout:)
  #:export (desktop-snapshot
            new-action-request
            perform-action!
            action-status
            events-since
            note-desktop-change!
            register-control-commands!))

;; These survive init.scm reloads. An identifier is an epoch, not a secret.
(define %session
  (let ((now (gettimeofday)))
    (format #f "~x-~x-~x" (getpid) (car now) (cdr now))))
(define %receipt-prefix (string-append %session ":"))
(define %receipt-prefix-length (string-length %receipt-prefix))
(define %request-id-length (+ %receipt-prefix-length 1))
(define %revision 0)
(define %observed-policy #f)
(define %observed-geometry #f)
(define %observed-lock #f)
(define %observed-outputs #f)
(define %observed-structure #f)
(define %observed-layouts #f)
(define %layout-facts '())
(define %body #f)
(define %window-metadata #f)
(define %plain-windows #f)
(define %plain-snapshot #f)
(define %redacted-snapshot #f)
(define %capabilities #f)
(define %receipt-limit 256)
(define %issued 0)
(define %screenshot-seq 0)
(define %receipt-floor 0)
(define %receipts (make-hash-table))
(define %pending-input-context #f)
(define %performing? #f)

(define (note-desktop-change! . ignored)
  "Invalidates observed revisions after a policy synchronization or event.
This counter also detects a supported change followed by its inverse."
  (note-policy-change!))

((@@ (minde compositor rust) define-rust-calls) #f
 (native-geometry-revision (wm-geometry-revision))
 (native-locked? (wm-session-locked?))
 (native-outputs (wm-outputs))
 (native-event-cursor (wm-event-cursor)))

(define (groups)
  ;; Read the policy owner's records, never maintain another group mirror.
  (@@ (minde groups) %groups))

(define (window-group id)
  (find (lambda (g) ((@@ (minde compositor frames) group-contains-id?) g id))
        (groups)))

(define (loaded-head g)
  (if (eq? g (current-group)) (current-head-id) (group-loaded-head g)))

(define (loaded-tree g)
  (if (eq? g (current-group)) (current-tree) (group-tree g)))

(define (group-head-tree g head)
  (if (eqv? head (loaded-head g))
      (loaded-tree g)
      (let ((entry (hash-ref (group-heads g) head)))
        (and entry (car entry)))))

(define (group-head-trees g)
  (sort
   (cons (cons (loaded-head g) (loaded-tree g))
         (hash-map->list (lambda (id pair) (cons id (car pair))) (group-heads g)))
   (lambda (a b) (< (car a) (car b)))))

(define (rect frame)
  (vector (frame-x frame) (frame-y frame) (frame-w frame) (frame-h frame)))

(define (native-tree-spec tree)
  (if (frame-node? tree) 'leaf
      (list (if (eq? (split-orientation tree) 'horizontal) 'hsplit 'vsplit)
            (split-ratio tree)
            (native-tree-spec (split-child-a tree))
            (native-tree-spec (split-child-b tree)))))

(define (frame-facts trees focused-frame locations)
  (let ((frames '()))
    (for-each
     (lambda (entry)
       (let ((head (car entry)))
         (let loop ((leaves (frame-leaves (cdr entry))) (index 0))
           (unless (null? leaves)
             (let* ((frame (car leaves))
                    (ids (frame-window-ids frame))
                    (selected (or (frame-current-window frame) 'null)))
               (for-each
                (lambda (id)
                  (hashv-set! locations id
                              (cons `((head . ,head) (frame . ,index)
                                      (selected . ,(equal? id selected)))
                                    (hashv-ref locations id '()))))
                ids)
               (set! frames
                     (cons `((head . ,head) (index . ,index) (geometry . ,(rect frame))
                             (windows . ,(list->vector ids))
                             (selected-window . ,selected)
                             (focused . ,(eq? frame focused-frame)))
                           frames))
               (loop (cdr leaves) (+ index 1)))))))
     trees)
    (list->vector (reverse! frames))))

(define (window-metadata id)
  ;; Share the live read between display title and app-id. The frame policy
  ;; owns remembered metadata and title overrides. An empty remembered pair
  ;; preserves its empty title, while an empty live pair uses the ID fallback.
  (let* ((live ((@@ (minde compositor frames) client-title) id))
         (metadata (or live (hash-ref (@@ (minde compositor frames) %window-titles) id)))
         (renamed (hash-ref (@@ (minde compositor frames) %renamed-windows) id))
         (app-id (if metadata (cdr metadata) ""))
         (title (cond (renamed renamed)
                      ((and metadata (not (string-null? (car metadata)))) (car metadata))
                      ((and metadata (or (not live) (not (string-null? app-id)))) app-id)
                      (else (format #f "window ~a" id)))))
    (values title app-id)))

(define (window-facts g name active? id locations urgent)
  (let* ((floating? (and (window-floating? id) #t))
         (visible? (and active?
                        (or floating? (any (lambda (x) (assq-ref x 'selected)) locations))))
         (geometry (and visible? (rust-call-if-bound 'wm-window-geometry id)))
         (floating-geometry (float-geometry id)))
    `((id . ,id) (group . ,name)
          (locations . ,(list->vector locations))
          (focused . ,(equal? id (focused-window-id)))
          (visible . ,(and visible? #t))
          (floating . ,floating?)
          (fullscreen . ,(equal? id (fullscreen-window g)))
          (urgent . ,(and urgent (hashv-ref urgent id #f)))
          (geometry . ,(if geometry (list->vector geometry) 'null))
          (float-geometry . ,(if floating-geometry (list->vector floating-geometry) 'null)))))

(define (group-facts g urgent)
  (let* ((name (string-copy (group-name g)))
         (active? (eq? g (current-group)))
         (trees (group-head-trees g))
         (locations (make-hash-table))
         (frames (frame-facts trees (and active? (current-frame)) locations)))
    (for-each (lambda (id)
                (unless (hashv-ref locations id) (hashv-set! locations id '())))
              (group-floats g))
    (cons
     `((name . ,name) (focused . ,active?)
       (floating . ,(group-float? g)) (dynamic . ,(and (dynamic-group? g) #t))
       (trees . ,(list->vector
                  (map (lambda (entry)
                         `((head . ,(car entry))
                           (scheme . ,(format #f "~s" (native-tree-spec (cdr entry))))))
                       trees)))
       (frames . ,frames))
     (map (lambda (id)
            (window-facts g name active? id (reverse! (hashv-ref locations id)) urgent))
          (sort (hash-map->list (lambda (id _) id) locations) <)))))

(define (layout-facts)
  (let ((entries ((@@ (minde layouts) layout-entries))))
    (unless (and %observed-layouts (equal? entries %observed-layouts))
      (set! %layout-facts
            (map (lambda (entry)
                   `((name . ,(string-copy (car entry)))
                     (scheme . ,(format #f "~s" (cdr entry)))))
                 entries))
      ;; Valid layout specs are finite trees. Observe copies so changing a
      ;; spec or name in place also invalidates its rendered representation.
      (set! %observed-layouts
            (and (every (lambda (entry) (valid-layout-spec? (cdr entry))) entries)
                 (copy-datum entries))))
    %layout-facts))

(define (desktop-body outputs locked? layouts)
  ;; Build owned facts. Copy policy strings here and use the owned native
  ;; output observation so a cached body never aliases live mutable state.
  (let* ((urgent-ids (urgent-windows))
         (urgent (and (pair? urgent-ids) (make-hash-table)))
         (facts (begin
                  (when urgent
                    (for-each (lambda (id) (hashv-set! urgent id #t)) urgent-ids))
                  (map (lambda (g) (group-facts g urgent)) (groups)))))
    `((focused-group . ,(string-copy (current-group-name)))
      (focused-window . ,(or (focused-window-id) 'null))
      (focused-head . ,(current-head-id))
      (head-mode . ,(head-mode))
      (locked . ,locked?)
      (groups . ,(list->vector (map car facts)))
      (windows . ,(list->vector (append-map cdr facts)))
      (outputs . ,(list->vector
                   (map (lambda (h)
                          `((id . ,(car h))
                            (geometry . ,(list->vector (take (cdr h) 4)))
                            (name . ,(if (> (length h) 5) (list-ref h 5) ""))))
                        outputs)))
      (layouts . ,(list->vector (map (lambda (entry) (assq-ref entry 'name)) layouts)))
      (layout-definitions . ,(list->vector layouts)))))

(define copy-datum (@@ (minde commands) copy-datum))

(define (cached-capabilities)
  (let ((generation ((@@ (minde commands) command-generation))))
    (unless (and %capabilities (= generation (car %capabilities)))
      (set! %capabilities
            (cons generation (copy-datum ((@@ (minde commands) build-capabilities))))))
    (cdr %capabilities)))

((@@ (minde commands) install-capabilities-reader!)
             (lambda () (copy-datum (cached-capabilities))))

(define (invalidate-desktop-body!)
  (set! %body #f)
  (set! %window-metadata #f)
  (set! %plain-snapshot #f)
  (set! %redacted-snapshot #f))

(define (refresh-revision!)
  ;; Observe output metadata even if no Scheme synchronization took place.
  (let* ((policy (policy-revision))
         (geometry (native-geometry-revision))
         (locked? (and (native-locked?) #t))
         (outputs (or (native-outputs) (heads))))
    (unless (and (eqv? policy %observed-policy)
                 (eqv? geometry %observed-geometry)
                 (eq? locked? %observed-lock)
                 (equal? outputs %observed-outputs))
      (set! %observed-policy policy)
      (set! %observed-geometry geometry)
      (set! %observed-lock locked?)
      (set! %observed-outputs (copy-datum outputs))
      (set! %observed-structure #f)
      (invalidate-desktop-body!)
      (set! %revision (+ %revision 1)))))

(define (desktop-structure layouts)
  ;; Low-level frame operations can rebuild an inactive group's trees
  ;; without syncing. Observe their raw facts before reusing a desktop body.
  (define (float-facts id)
    (cons id (float-geometry id)))
  (define (tree-facts tree focus)
    (if (frame-node? tree)
        (list (frame-x tree) (frame-y tree) (frame-w tree) (frame-h tree)
              (map float-facts (frame-window-ids tree))
              (frame-current-window tree) (eq? focus tree))
        (list (split-orientation tree) (split-ratio tree)
              (tree-facts (split-child-a tree) focus)
              (tree-facts (split-child-b tree) focus))))
  (let ((active (current-group))
        (frame (current-frame)))
    (list
     (current-head-id) (head-mode) (focused-window-id)
     (urgent-windows) layouts
     (map (lambda (g)
            (let* ((active? (eq? g active))
                   (focus (and active? frame)))
              (list (group-name g) active? (group-float? g) (dynamic-group? g)
                    (fullscreen-window g)
                    (map float-facts (group-floats g))
                    (loaded-head g) (tree-facts (loaded-tree g) focus)
                    (hash-map->list (lambda (head saved)
                                      (cons head (tree-facts (car saved) focus)))
                                    (group-heads g)))))
          (groups)))))

(define (cached-desktop-body)
  ;; The caller has refreshed revisions and the native geometry/lock/output
  ;; observations. Policy focus is read by desktop-structure.
  (let* ((layouts (layout-facts))
         (structure (desktop-structure layouts)))
    (unless (equal? structure %observed-structure)
      (when %body (set! %revision (+ %revision 1)))
      (set! %observed-structure (copy-datum structure))
      (invalidate-desktop-body!))
    ;; An older native bridge may offer live window geometry without an
    ;; epoch that covers asynchronous client commits.
    (when (and (not %observed-geometry) (rust-bound? 'wm-window-geometry))
      (invalidate-desktop-body!))
    (unless %body
      (set! %body (desktop-body %observed-outputs %observed-lock layouts)))
    %body))

(define (plain-body-windows windows)
  ;; XDG title and app-id requests change the live native values immediately.
  ;; The policy revision and journal are updated only on the next commit.
  (let ((metadata
         (vector-map (lambda (window)
                       (call-with-values
                           (lambda () (window-metadata (assq-ref window 'id)))
                         cons))
                     windows)))
    (unless (equal? metadata %window-metadata)
      (set! %window-metadata (copy-datum metadata))
      (set! %plain-windows
            (vector-map (lambda (window title)
                          (cons* (car window) (cadr window)
                                 (cons 'title (car title)) (cons 'app-id (cdr title))
                                 (cddr window)))
                        windows %window-metadata))
      (set! %plain-snapshot #f))
    %plain-windows))

(define (windows-snapshot)
  (refresh-revision!)
  (let ((windows (assq-ref (cached-desktop-body) 'windows)))
    `((windows . ,(copy-datum (if %observed-lock windows
                                 (plain-body-windows windows)))))))

(define (cached-desktop-snapshot redact?)
  (refresh-revision!)
  (let* ((body (cached-desktop-body))
         (windows (and (not redact?) (not %observed-lock)
                       (plain-body-windows (assq-ref body 'windows))))
         (sequence (or (native-event-cursor) 0))
         (cached (if windows %plain-snapshot %redacted-snapshot)))
    ;; Session is fixed for the module lifetime. refresh-revision! clears both
    ;; variants on policy, geometry, output or lock changes.
    (if (and cached (= (car cached) sequence))
        (cdr cached)
        (let* ((snapshot
                `((schema-version . 1) (session . ,%session) (revision . ,%revision)
                  (event-sequence . ,sequence) (redacted . ,(not windows))
                  ,@(if windows
                        (map (lambda (entry)
                               (if (eq? (car entry) 'windows)
                                   (cons 'windows windows)
                                   entry))
                             body)
                        body)))
               (entry (cons sequence snapshot)))
          (if windows
              (set! %plain-snapshot entry)
              (set! %redacted-snapshot entry))
          snapshot))))

(define* (desktop-snapshot #:key (redact? #f))
  "Returns schema-v1 desktop facts across all groups, a session epoch,
revision, and event cursor. Objects are alists; collections are vectors.
Null denotes unavailable information. Locking forces content redaction."
  (copy-datum (cached-desktop-snapshot redact?)))

(define (make-ipc-cached-reader)
  ;; Stream IPC can call these two read-only bindings directly. Keep their
  ;; reply strings private and encode misses with the regular IPC envelope
  ;; and its size/type limits. Follow live binding changes through ordinary
  ;; evaluation.
  (let* ((scope (resolve-module '(guile-user)))
         (evaluate (module-ref scope '%builtin-ipc-eval #f))
         (encode (module-ref scope 'ipc-ok-reply-string #f))
         (catalog #f)
         (desktop #f))
    (lambda* (capabilities? #:optional (has-reply? #f))
      (and evaluate encode
           (eq? evaluate (module-ref scope 'minde-ipc-eval #f))
           (eq? encode (module-ref scope 'ipc-ok-reply-string #f))
           (if capabilities?
               (and (eq? capabilities (module-ref scope 'capabilities #f))
                    (let ((datum (cached-capabilities)))
                      (if (and catalog (eq? datum (car catalog)))
                          (or has-reply? (cdr catalog))
                          (begin
                            (set! catalog (cons datum (encode datum)))
                            (cdr catalog)))))
               (and (eq? desktop-snapshot (module-ref scope 'desktop-snapshot #f))
                    (let ((datum (cached-desktop-snapshot #f)))
                      (if (and desktop (eq? datum (car desktop)))
                          (or has-reply? (cdr desktop))
                          (begin
                            (set! desktop (cons datum (encode datum)))
                            (cdr desktop))))))))))

(define* (fail code #:optional (details '()))
  (throw 'control-error code details))

(define (require-window id)
  (or (window-group id)
      (fail 'unknown-window
            `((window . ,id)
              (reason . "No current window has this ID.")
              (hint . "Run mindectl query windows --json for current window IDs.")))))

(define (require-group name)
  (let ((trimmed (string-trim-both name)))
    (or (find (lambda (g) (string=? trimmed (string-trim-both (group-name g)))) (groups))
        (fail 'unknown-group
              `((group . ,name)
                (reason . "No current group has this name.")
                (hint . "Run mindectl query desktop --json and check groups[].name."))))))

;; Share the same constraints and diagnostics between preflight and execution.
;; Only allocate a name during execution. Never retain a rejected path.
(define (capture-path parameter path generate?)
  (define (reject reason)
    (fail 'invalid-path
          `((parameter . ,parameter) (reason . ,reason)
            (hint . ,(if (eq? parameter 'path)
                         "Omit path to auto-name the PNG in the session screenshot directory. Copy value.path from the applied receipt."
                         "Use (screenshot . #t) or (screenshot . focused) to auto-name the PNG in the session screenshot directory. Copy value.screenshot from the applied receipt.")))))
  (let ((dir (rust-call-if-bound 'wm-screenshot-directory)))
    (cond
     ((not (and (string? dir) (string-prefix? "/" dir)))
      (reject "The session screenshot directory is unavailable. Check wm-screenshot-directory."))
     ((not path)
      (and generate?
           (begin
             (set! %screenshot-seq (+ %screenshot-seq 1))
             (string-append dir "/shot-" %session "-" (number->string %screenshot-seq) ".png"))))
     ((string-index path #\nul) (reject "A screenshot path cannot contain NUL."))
     ((member ".." (string-split path #\/)) (reject "A screenshot path cannot contain a .. component."))
     ((not (string-prefix? (string-append (string-trim-right dir #\/) "/") path))
      (reject "Use an absolute path below the session screenshot directory (wm-screenshot-directory)."))
     (else path))))

(define (input-screenshot screenshot generate?)
  (cond
   ((not screenshot) #f)
   ((or (eq? screenshot #t) (eq? screenshot 'focused))
    (let ((path (capture-path 'screenshot #f generate?)))
      (if (and path (eq? screenshot 'focused)) (cons 'focused path) path)))
   ((and (pair? screenshot) (eq? (car screenshot) 'focused) (string? (cdr screenshot)))
    (cons 'focused (capture-path 'screenshot (cdr screenshot) generate?)))
   ((string? screenshot) (capture-path 'screenshot screenshot generate?))
   (else
    (fail 'invalid-argument
          '((command . send-input!) (parameter . screenshot)
            (reason . "screenshot must be #f, #t, focused, a path string, or (focused . path)"))))))

(define (focus-target! id)
  (let ((g (require-window id)))
    (switch-to-group! g)
    ;; Switching runs user hooks; they may remove or move the target.
    (unless (eq? (require-window id) (current-group))
      (fail 'target-changed `((window . ,id))))
    (unless (focus-window-by-id! id)
      (fail 'target-unavailable `((window . ,id))))
    (unless (equal? id (focused-window-id))
      (fail 'postcondition-failed `((window . ,id))))
    `((focused-window . ,id))))

(define (move-target! id name)
  (let ((from (require-window id)) (to (require-group name)))
    ((module-ref (resolve-module '(minde groups)) 'move-window-between-groups!)
     id from to)
    (sync-frames!)
    (unless (eq? (require-window id) to)
      (fail 'postcondition-failed `((window . ,id))))
    `((window . ,id) (group . ,(group-name to)))))

(define (float-target! id enabled)
  (require-window id)
  (unless (eq? (and (window-floating? id) #t) enabled)
    (focus-target! id)
    (if enabled (float-window! id) (unfloat-window! id)))
  (unless (eq? (and (window-floating? id) #t) enabled)
    (fail 'postcondition-failed `((window . ,id))))
  `((window . ,id) (floating . ,enabled)))

(define (fullscreen-target! id enabled)
  (let ((group (require-window id)))
    (unless (eq? (equal? id (fullscreen-window group)) enabled)
      ;; Set the owner's state explicitly, without toggling another group's
      ;; fullscreen or reapplying state that a focus hook later changes.
      (unless (set-group-fullscreen! group id enabled)
        (fail 'target-unavailable `((window . ,id))))
      (when enabled (focus-target! id))))
  (unless (eq? (equal? id (fullscreen-window (require-window id))) enabled)
    (fail 'postcondition-failed `((window . ,id))))
  `((window . ,id) (fullscreen . ,enabled)))

(define (require-manual-frame g name head index)
  (let* ((tree (group-head-tree g head))
         (count (if tree (length (frame-leaves tree)) 0)))
    (unless (< index count)
      (fail 'unknown-frame
            `((group . ,name) (head . ,head) (frame . ,index) (frame-count . ,count)
              (reason . ,(if tree "The zero-based frame index is out of range."
                             "This group has no frame tree on the requested head."))
              (hint . "Run mindectl query desktop --json and check groups[].frames for head and index."))))
    (when (dynamic-group? g)
      (fail 'dynamic-layout
            `((group . ,name) (head . ,head) (frame . ,index)
              (reason . "The group tiles automatically. This operation requires a manual group.")
              (hint . "Run mindectl query desktop --json and choose a group with dynamic=false."))))
    tree))

(define (require-layout name head layout)
  (or (layout:layout-spec layout)
      (fail 'unknown-layout
            `((group . ,name) (head . ,head) (layout . ,layout)
              (reason . "No registered layout has this name.")
              (hint . "Run mindectl query desktop --json and choose a name from layouts.")))))

(define (select-frame! name head index)
  (let* ((g (require-group name))
         (tree (require-manual-frame g name head index)))
    (switch-to-group! g)
    (focus-head! head)
    (unless (and (eq? g (current-group)) (= head (current-head-id)))
      (fail 'target-changed))
    (let ((target (list-ref (frame-leaves tree) index)))
      (focus-frame-by-index! index)
      (unless (and (eq? g (current-group)) (= head (current-head-id))
                   (eq? target (current-frame)))
        (fail 'target-changed)))))

(define (validate-targets! name arguments)
  ;; Validate existing object references before setting the execution marker.
  ;; Wrappers repeat the checks after hooks, immediately before each mutation.
  (let ((window (assq-ref arguments 'window))
        (group (assq-ref arguments 'group)))
    (when (and window (memq name '(focus-window! move-window-to-group!
                                  set-window-floating! set-window-fullscreen!
                                  close-window! screenshot send-input!)))
      (unless (>= window 0) (fail 'invalid-argument))
      (require-window window))
    (when (memq name '(switch-group! move-window-to-group! split-frame! apply-layout!))
      (let ((g (require-group group)))
        (when (memq name '(split-frame! apply-layout!))
          (require-manual-frame g group (assq-ref arguments 'head)
                                (if (eq? name 'split-frame!) (assq-ref arguments 'frame) 0)))))
    (when (eq? name 'apply-layout!)
      (require-layout group (assq-ref arguments 'head) (assq-ref arguments 'layout)))
    (when (eq? name 'arrange-pair!)
      (let ((reason (pair-target-unavailable-reason
                     group
                     (assq-ref arguments 'head)
                     (assq-ref arguments 'left)
                     (assq-ref arguments 'right))))
        (when reason (fail 'target-unavailable `((reason . ,reason))))))
    (when (eq? name 'screenshot)
      (let ((path (assq-ref arguments 'path))
            (grid (assq-ref arguments 'grid))
            (focus? (assq-ref arguments 'focus))
            (rect (assq-ref arguments 'rect))
            (zoom (assq-ref arguments 'zoom)))
        (when (and focus? (rust-call-if-bound 'wm-session-locked?))
          (fail 'locked))
        (capture-path 'path path #f)
        (when (and path (false-if-exception (lstat path)))
          (fail 'destination-exists `((path . ,path))))
        (when grid (parse-grid-step grid))
        (when rect
          (validate-crop-rect rect)
          (let ((rw (list-ref rect 2)) (rh (list-ref rect 3)))
            (when (or (> (* rw zoom) 8192) (> (* rh zoom) 8192))
              (fail 'invalid-argument
                    '((command . screenshot)
                      (reason . "cropped dimensions times zoom must be <= 8192 px")
                      (parameter . zoom)))))
          (let ((geo (and window (rust-call-if-bound 'wm-window-geometry window))))
            (when (and geo (= (length geo) 4))
              (when (or (> (+ (list-ref rect 0) (list-ref rect 2)) (list-ref geo 2))
                        (> (+ (list-ref rect 1) (list-ref rect 3)) (list-ref geo 3)))
                (fail 'invalid-argument
                      '((command . screenshot)
                        (reason . "rect exceeds target window bounds")
                        (parameter . rect))))))))
      (when (and window (not (assq-ref arguments 'focus))
                 (not (rust-call-if-bound 'wm-window-geometry window)))
        (fail 'target-unavailable
              `((window . ,window)
                (reason . window-not-visible)
                (hint . "Window has no visible geometry; pass (focus . #t), focus it first with focus-window!, or omit window to capture the output.")))))
    (when (eq? name 'send-input!)
      (when (rust-call-if-bound 'wm-session-locked?)
        (fail 'locked))
      (let* ((steps (assq-ref arguments 'steps))
             (focus? (assq-ref arguments 'focus))
             (settle-ms (assq-ref arguments 'settle-ms))
             (screenshot (assq-ref arguments 'screenshot))
             (grid (assq-ref arguments 'grid))
             (step-grid (and grid (parse-grid-step grid 'send-input!)))
             (explicit-shot (input-screenshot screenshot #f))
             (wait-quiet-ms (parse-wait-quiet (assq-ref arguments 'wait-quiet))))
        (let loop ((rest steps) (idx 0))
          (unless (null? rest)
            (let ((step (car rest)))
              (unless (and (pair? step)
                           (memq (car step)
                                 '(move click double-click right-click drag
                                   key type replace paste scroll sleep)))
                (fail 'invalid-step
                      `((step . ,idx)
                        (reason . "unknown step kind (expected move, click, double-click, right-click, drag, key, type, replace, paste, scroll, or sleep)")))))
            (loop (cdr rest) (+ idx 1))))
        ;; Preflight steps, chords and any explicit screenshot path in Rust
        ;; before focusing or entering the execution stage.
        (when (rust-bound? 'wm-send-input-sequence)
          (let ((pre (cond
                      ((> wait-quiet-ms 0)
                       (rust-call 'wm-send-input-sequence
                                  #f steps settle-ms explicit-shot step-grid wait-quiet-ms))
                      ((and explicit-shot step-grid)
                       (rust-call 'wm-send-input-sequence
                                  #f steps settle-ms explicit-shot step-grid))
                      (explicit-shot
                       (rust-call 'wm-send-input-sequence
                                  #f steps settle-ms explicit-shot))
                      (else
                       (rust-call 'wm-send-input-sequence #f steps settle-ms)))))
            (cond
             ((and (pair? pre) (eq? (car pre) 'invalid-step))
              (fail-invalid-step pre))
             ((eq? pre 'destination-exists)
              (fail 'destination-exists
                    `((path . ,(if (pair? explicit-shot) (cdr explicit-shot) explicit-shot)))))
             ((not pre)
              (fail 'invalid-argument
                    '((command . send-input!) (reason . type-or-constraint) (parameter . steps)))))))
        (unless focus?
          (unless (eqv? window (focused-window-id))
            (fail 'not-focused
                  `((window . ,window)
                    (hint . "Target window is not focused; pass (focus . #t) or call focus-window! first."))))
          (unless (rust-call-if-bound 'wm-window-geometry window)
            (fail 'target-unavailable
                  `((window . ,window)
                    (reason . window-not-visible)
                    (hint . "Window has no visible geometry; pass (focus . #t) or focus it first.")))))))))

(define (split-target! name head index direction)
  (select-frame! name head index)
  (let ((g (current-group))
        (before (length (frame-leaves (current-tree)))))
    (case direction
      ((horizontal) (split-frame-horizontal!))
      ((vertical) (split-frame-vertical!)))
    ;; The split synchronizes and runs hooks. A replacement group's tree can
    ;; coincidentally have the expected number of leaves, so count alone does
    ;; not establish that the explicitly selected target remains current.
    (unless (and (eq? g (current-group)) (= head (current-head-id))
                 (= (+ before 1) (length (frame-leaves (current-tree)))))
      (fail 'postcondition-failed))
    `((group . ,(group-name g)) (head . ,head) (frame-count . ,(+ before 1)))))

(define (layout-target! name head layout)
  (require-layout name head layout)
  (select-frame! name head 0)
  (let ((wanted (layout:layout-spec layout)) (g (current-group)))
    (layout:apply-layout! layout)
    (unless (and (eq? g (current-group)) (= head (current-head-id))
                 (equal? wanted (native-tree-spec (current-tree))))
      (fail 'postcondition-failed)))
  `((group . ,(current-group-name)) (head . ,head) (layout . ,layout)))

(define* (pair-eligible? left right #:optional (include-stacked? #f))
  (define (selected? id)
    (if (window-floating? id)
        (and (memv id (group-floats (current-group)))
             (match (assv (current-head-id) (heads))
               ((_ x y w h)
                (match (float-geometry id)
                  ((fx fy fw fh) (and (< fx (+ x w)) (< x (+ fx fw))
                                      (< fy (+ y h)) (< y (+ fy fh))))))))
        (any (lambda (f)
               (if include-stacked?
                   (memv id (frame-window-ids f))
                   (eqv? id (frame-current-window f))))
             (frame-leaves (current-tree)))))
  (and (not (eqv? left right)) (selected? left) (selected? right)))

(define (pair-target-unavailable-reason name head left right)
  (cond
   ((not (eq? (require-group name) (current-group))) 'inactive-group)
   ((not (= head (current-head-id))) 'wrong-head)
   ((fullscreen-window) 'fullscreen-active)
   ((dynamic-group?) 'dynamic-group)
   ((group-float? (current-group)) 'floating-group)
   ((eqv? left right) 'duplicate-window)
   ((not (pair-eligible? left right #t)) 'window-not-eligible)
   (else #f)))

;; Voice commands probe for a possible step and depend on #f at the limit.
;; The typed action can report the same refusal with its target and cause.
(define* (selected-width-plan name head index width #:optional (unavailable (lambda (_) #f)))
  (cond
   ((not (eq? (require-group name) (current-group))) (unavailable 'inactive-group))
   ((not (eqv? head (current-head-id))) (unavailable 'wrong-head))
   ((fullscreen-window) (unavailable 'fullscreen-active))
   ((dynamic-group?) (unavailable 'dynamic-group))
   ((group-float? (current-group)) (unavailable 'floating-group))
   ((not (current-tree)) (unavailable 'missing-frame-tree))
   ((not (eqv? index (list-index (lambda (f) (eq? f (current-frame)))
                                 (frame-leaves (current-tree)))))
    (unavailable 'frame-not-selected))
   ((not (eqv? (focused-window-id) (frame-current-window (current-frame))))
    (unavailable 'window-not-focused))
   (else (or ((@@ (minde compositor frames) frame-width-plan) width)
             (unavailable 'width-unavailable)))))

(define (resize-width-target! name head index width)
  (define (unavailable reason)
    (fail 'target-unavailable
          `((group . ,name) (head . ,head) (frame . ,index) (width . ,width)
            (reason . ,reason)
            (hint . "Check the focused manual frame with mindectl query desktop --json. A horizontal split and a feasible width change of 1..32 pixels are required."))))
  (let* ((plan (selected-width-plan name head index width unavailable))
         (group (current-group)) (frame (current-frame)) (before (frame-w frame))
         (window (focused-window-id)))
    ((cdr plan))
    (unless (and (eq? group (current-group)) (= head (current-head-id))
                 (eq? frame (current-frame)) (eqv? window (focused-window-id))
                 (= width (frame-w frame)))
      (fail 'postcondition-failed))
    (list (cons 'group (current-group-name)) (cons 'head head) (cons 'frame index)
          (cons 'before before) (cons 'width width))))

(define (pair-target! name head left right larger)
  (let ((reason (pair-target-unavailable-reason name head left right)))
    (when reason (fail 'target-unavailable `((reason . ,reason)))))
  (let* ((g (require-group name))
         (ids (list left right))
         (share (case larger ((left) 2/3) ((right) 1/3) ((equal) 1/2)))
         (spec (list 'hsplit share 'leaf 'leaf))
         (floats (filter window-floating? ids))
         (plan ((@@ (minde compositor frames) prepare-layout) spec ids floats)))
    (for-each (lambda (id) (remove-float! (current-group) id)) floats)
    ((@@ (minde compositor frames) clear-float-focus!))
    ((@@ (minde compositor frames) install-layout!) plan)
    (unless (and (eq? g (current-group)) (= head (current-head-id))
                 (equal? spec (native-tree-spec (current-tree)))
                 (equal? ids (map frame-current-window (frame-leaves (current-tree)))))
      (fail 'postcondition-failed))
    (list (cons 'left left) (cons 'right right) (cons 'larger larger))))

(define (close-target! id)
  (require-window id)
  (unless (rust-call-if-bound 'wm-close-window id)
    (fail 'request-rejected `((window . ,id))))
  `((window . ,id) (completion . window-disappeared)))

(define* (parse-grid-step grid #:optional (command 'screenshot))
  (cond
   ((not grid) #f)
   ((eq? grid #t) 100)
   ((and (exact-integer? grid) (<= 25 grid 400)) grid)
   (else (fail 'invalid-argument
               `((command . ,command) (parameter . grid)
                 (reason . "grid must be #f, #t (100 px), or an integer 25..400"))))))

(define (parse-wait-quiet value)
  (cond
   ((not value) 0)
   ((eq? value #t) 2500)
   ((and (exact-integer? value) (<= 150 value 5000)) value)
   (else (fail 'invalid-argument
               '((command . send-input!)
                 (reason . "wait-quiet must be #f, #t (2500 ms), or an integer 150..5000")
                 (parameter . wait-quiet))))))

(define (validate-crop-rect rect)
  (unless (and (list? rect) (= (length rect) 4) (every exact-integer? rect)
               (>= (list-ref rect 0) 0) (>= (list-ref rect 1) 0)
               (> (list-ref rect 2) 0) (> (list-ref rect 3) 0)
               (<= (list-ref rect 0) 32768) (<= (list-ref rect 1) 32768)
               (<= (list-ref rect 2) 8192) (<= (list-ref rect 3) 8192))
    (fail 'invalid-argument
          '((command . screenshot) (reason . "rect must be (x y w h) with integer origin x,y in 0..32768 and size w,h in 1..8192")
            (parameter . rect)))))

(define (fail-invalid-step reply)
  (let ((rest (cdr reply)))
    (if (pair? rest)
        (fail 'invalid-step
              (append `((step . ,(car rest)))
                      (if (and (pair? (cdr rest)) (string? (cadr rest)))
                          `((reason . ,(cadr rest)))
                          '())))
        (fail 'invalid-step `((step . ,rest))))))

(define (all-window-ids)
  (let ((seen (make-hash-table)))
    (for-each
     (lambda (g)
       (for-each (lambda (id) (hashv-set! seen id #t)) (group-floats g))
       (for-each (lambda (entry)
                   (for-each (lambda (f)
                               (for-each (lambda (id) (hashv-set! seen id #t))
                                         (frame-window-ids f)))
                             (frame-leaves (cdr entry))))
                 (group-head-trees g)))
     (groups))
    (sort (hash-map->list (lambda (id _) id) seen) <)))

(define (window-title-digest id)
  (and (window-group id)
       (call-with-values (lambda () (window-metadata id))
         (lambda (title _app)
           (sha256-hex (string-append %session (string #\nul) title))))))

(define (input-sequence-delta ctx window captured-window)
  (if (rust-call-if-bound 'wm-session-locked?)
      '()
      (let* ((after-ids (all-window-ids))
             (before-ids (if ctx (list-ref ctx 0) after-ids))
             (before-title-hash (and ctx (list-ref ctx 1)))
             (new-ids (filter (lambda (id) (not (memv id before-ids))) after-ids))
             (closed-ids (filter (lambda (id) (not (memv id after-ids))) before-ids))
             (focused (or (focused-window-id) 'null))
             (title-changed? (and ctx
                                  (not (equal? before-title-hash (window-title-digest window))))))
        (append `((focused-window . ,focused)
                  (new-windows . ,(list->vector new-ids))
                  (closed-windows . ,(list->vector closed-ids))
                  (title-changed . ,title-changed?))
                (if captured-window
                    `((captured-window . ,captured-window))
                    '())))))

(define %locked-redacted-fields
  '(window focused-window new-windows closed-windows title-changed
    captured-window pointer-shape text-input path screenshot
    group head frame frame-count layout width before left right))

(define (redact-locked-alist alist)
  (define (omit fields keys)
    (remove (lambda (field) (and (pair? field) (memq (car field) keys))) fields))
  (if (and (pair? alist) (list? alist))
      (map (match-lambda
             ;; A typed windows or desktop-snapshot receipt may predate the
             ;; lock. Keep its original facts, with the same omissions as a
             ;; live locked query. Do not edit the cached receipt in place.
             (('windows . (? vector? windows))
              (cons 'windows
                    (vector-map (lambda (w)
                                  (if (list? w) (omit w '(title app-id)) w))
                                windows)))
             (('redacted . #f)
              (cons 'redacted (and (every pair? alist) (vector? (assq-ref alist 'windows)))))
             (entry entry))
           (omit alist %locked-redacted-fields))
      alist))

(define (redact-locked-receipt receipt)
  (if (and (rust-call-if-bound 'wm-session-locked?) (pair? receipt) (list? receipt))
      (map (lambda (entry)
             (cond
              ((and (pair? entry) (eq? (car entry) 'value))
               (cons 'value (redact-locked-alist (cdr entry))))
              ((and (pair? entry) (eq? (car entry) 'error) (pair? (cdr entry)) (list? (cdr entry)))
               (cons 'error
                     (map (lambda (e)
                            (if (and (pair? e) (eq? (car e) 'details))
                                (cons 'details (redact-locked-alist (cdr e)))
                                e))
                          (cdr entry))))
              (else entry)))
           receipt)
      receipt))

(define (send-input-target! window steps focus? settle-ms screenshot grid wait-quiet)
  (when (rust-call-if-bound 'wm-session-locked?)
    (fail 'locked))
  (let* ((step-grid (parse-grid-step grid 'send-input!))
         (wait-quiet-ms (parse-wait-quiet wait-quiet))
         (shot-arg (input-screenshot screenshot #t))
         (resolved-shot (if (pair? shot-arg) (cdr shot-arg) shot-arg)))
    (require-window window)
    (when (and focus? (not (eqv? window (focused-window-id))))
      (focus-target! window))
    (unless (eqv? window (focused-window-id))
      (fail 'not-focused
            `((window . ,window)
              (hint . "Target window is not focused; pass (focus . #t) or call focus-window! first."))))
    (unless (rust-call-if-bound 'wm-window-geometry window)
      (fail 'target-unavailable
            `((window . ,window)
              (reason . window-not-visible)
              (hint . "Window has no visible geometry; focus it first with focus-window!."))))
    (let* ((before-ids (all-window-ids))
           (before-title-hash (window-title-digest window))
           (result
            (cond
             ((> wait-quiet-ms 0)
              (rust-call-if-bound 'wm-send-input-sequence
                                  window steps settle-ms shot-arg step-grid wait-quiet-ms))
             ((and shot-arg step-grid)
              (rust-call-if-bound 'wm-send-input-sequence
                                  window steps settle-ms shot-arg step-grid))
             (shot-arg
              (rust-call-if-bound 'wm-send-input-sequence
                                  window steps settle-ms shot-arg))
             (else
              (rust-call-if-bound 'wm-send-input-sequence window steps settle-ms)))))
      (cond
       ((and (pair? result) (eq? (car result) 'invalid-step))
        (fail-invalid-step result))
       ((eq? result 'destination-exists)
        (fail 'destination-exists `((path . ,resolved-shot))))
       ((not (exact-integer? result))
        (fail 'request-rejected))
       (else
        ;; Stored into slot 3 of the receipt entry so lifetime is bounded by
        ;; the 256-receipt ring and evicted automatically.
        (set! %pending-input-context (list before-ids before-title-hash))
        (append `((token . ,result) (operation . input-sequence)
                  (window . ,window) (step-count . ,(length steps)))
                (if resolved-shot `((screenshot . ,resolved-shot)) '())
                (if (and resolved-shot step-grid) `((grid . ,step-grid)) '())))))))

(define (screenshot-target! path window grid focus? rect zoom)
  (when (and focus? (rust-call-if-bound 'wm-session-locked?))
    (fail 'locked))
  (let* ((step (parse-grid-step grid))
         (_ (when rect (validate-crop-rect rect)))
         (checked? (rust-bound? 'wm-screenshot-checked))
         (resolved (capture-path 'path path #t)))
    (when (and (not checked?) (or rect (> zoom 1) step))
      (fail 'unsupported-context
            '((reason . "grid, rect and zoom require wm-screenshot-checked"))))
    (when window
      (require-window window)
      (when (and focus? (not (eqv? window (focused-window-id))))
        (focus-target! window))
      (unless (rust-call-if-bound 'wm-window-geometry window)
        (fail 'target-unavailable
              `((window . ,window)
                (reason . window-not-visible)
                (hint . "Window has no visible geometry; pass (focus . #t), focus it first with focus-window!, or omit window to capture the output.")))))
    (let ((result (cond
                   (checked?
                    (cond
                     ((or rect (> zoom 1))
                      (rust-call-if-bound 'wm-screenshot-checked resolved window step rect zoom))
                     (step
                      (rust-call-if-bound 'wm-screenshot-checked resolved window step))
                     (window
                      (rust-call-if-bound 'wm-screenshot-checked resolved window))
                     (else
                      (rust-call-if-bound 'wm-screenshot-checked resolved))))
                   (window (rust-call-if-bound 'wm-screenshot resolved window))
                   (else (rust-call-if-bound 'wm-screenshot resolved)))))
      (cond
       ((eq? result 'destination-exists)
        (fail 'destination-exists `((path . ,resolved))))
       ((not (integer? result))
        (fail 'request-rejected))
       (else
        (append `((token . ,result) (operation . screenshot) (path . ,resolved))
                (if step `((grid . ,step)) '())
                (if rect `((rect . ,(list->vector rect))) '())
                (if (> zoom 1) `((zoom . ,zoom)) '())))))))

(define (register-control-commands!)
  "Registers the typed desktop control surface in the ordinary command registry.
Loading this module has no compositor side effects; call after legacy setup."
  (define (register name procedure parameters scope effects completion summary example)
    (register-command! name procedure #:parameters parameters #:category 'control
                       #:summary summary #:documentation summary
                       #:result-schema 'alist #:scope scope #:effects effects
                       #:completion completion #:retry 'receipt #:demo-id 'non-visual
                       #:examples (list example)))
  (define window '((name . window) (type . integer) (minimum . 0)))
  (define group '((name . group) (type . string) (min-length . 1)))
  (define head '((name . head) (type . integer) (minimum . 0)))
  (define enabled '((name . enabled) (type . boolean)))
  (register 'desktop-snapshot (lambda () (desktop-snapshot)) '()
            'desktop '() 'immediate "Inspect every group, window, frame, and output."
            '(desktop-snapshot))
  (register 'windows windows-snapshot
            '() 'desktop '() 'immediate "List windows across all groups."
            '(perform-action! 'windows '()))
  (register 'focus-window! focus-target! (list window) 'window '(focus group head)
            'immediate "Focus a window across groups and heads."
            '(perform-action! 'focus-window! '((window . 42))))
  (register 'switch-group!
            (lambda (name)
              (let ((g (require-group name)))
                (switch-to-group! g)
                (unless (eq? g (current-group)) (fail 'postcondition-failed))
                `((group . ,(group-name g)))))
            (list group) 'group '(focus group) 'immediate "Switch to an existing group, ignoring surrounding whitespace. Returns its stored name."
            '(perform-action! 'switch-group! '((group . "II"))))
  (register 'move-window-to-group! move-target! (list window group) 'window
            '(placement focus) 'immediate "Move a window to an existing group without following."
            '(perform-action! 'move-window-to-group! '((window . 42) (group . "II"))))
  (register 'set-window-floating! float-target! (list window enabled) 'window
            '(floating placement focus group) 'immediate "Set floating state; focus the target when changing it."
            '(perform-action! 'set-window-floating! '((window . 42) (enabled . #t))))
  (register 'set-window-fullscreen! fullscreen-target! (list window enabled) 'window
            '(fullscreen focus group) 'immediate "Set fullscreen in the target's group; enabling a changed state focuses the target."
            '(perform-action! 'set-window-fullscreen! '((window . 42) (enabled . #t))))
  (register 'split-frame! split-target!
            (list group head '((name . frame) (type . integer) (minimum . 0))
                  '((name . direction) (type . (enum horizontal vertical))))
            'frame '(layout focus group head) 'immediate "Split an explicitly selected manual frame."
            '(perform-action! 'split-frame! '((group . "I") (head . 0) (frame . 0) (direction . horizontal))))
  (register 'apply-layout! layout-target!
            (list group head '((name . layout) (type . string) (min-length . 1)))
            'head '(layout focus group head) 'immediate "Apply a named layout to a manual group's head."
            '(perform-action! 'apply-layout! '((group . "I") (head . 0) (layout . "wide"))))
  (register 'resize-frame-width! resize-width-target!
            (list group head '((name . frame) (type . integer) (minimum . 0))
                  '((name . width) (type . integer) (minimum . 1)))
            'frame '(layout geometry) 'immediate
            "Set the selected manual frame's width by at most 32 logical pixels."
            '(perform-action! 'resize-frame-width!
               '((group . " I ") (head . 0) (frame . 0) (width . 672))))
  (register 'arrange-pair! pair-target!
            (list group head '((name . left) (type . integer) (minimum . 0))
                  '((name . right) (type . integer) (minimum . 0))
                  '((name . larger) (type . (enum left right equal))))
            'head '(layout floating placement focus) 'immediate
            "Tile two selected windows on the current manual head with equal widths or two thirds for one."
            '(perform-action! 'arrange-pair! '((group . " I ") (head . 0) (left . 1) (right . 2) (larger . right))))
  (register 'close-window! close-target! (list window) 'window '(close)
            'window-disappeared "Request a client close; completion means its window disappeared."
            '(perform-action! 'close-window! '((window . 42))))
  (register 'screenshot screenshot-target!
            (list '((name . path) (type . (maybe string)) (default . #f))
                  '((name . window) (type . (maybe integer)) (default . #f))
                  '((name . grid) (type . any) (default . #f))
                  '((name . focus) (type . boolean) (default . #f))
                  '((name . rect) (type . (maybe list)) (default . #f))
                  '((name . zoom) (type . integer) (minimum . 1) (maximum . 4) (default . 1)))
            'desktop '(file focus) 'automation "Queue a new PNG below wm-screenshot-directory (omit path to auto-name; set grid to #t or 25..400 for a logical coordinate ruler; pass (focus . #t) to focus window first; pass (rect . (x y w h)) and (zoom . 1..4) for a cropped zoomed lens with window-relative grid labels). Reject symlinks and existing files (destination-exists); publish atomically. Observe completion with action-status or mindectl wait."
            '(perform-action! 'screenshot '((window . 0) (grid . #t))))
  (register 'send-input! send-input-target!
            (list window
                  '((name . steps) (type . (list-of list)) (min-length . 1) (max-length . 64))
                  '((name . focus) (type . boolean) (default . #f))
                  '((name . settle-ms) (type . integer) (minimum . 0) (maximum . 2000) (default . 200))
                  '((name . screenshot) (type . any) (default . #f))
                  '((name . grid) (type . any) (default . #f))
                  '((name . wait-quiet) (type . any) (default . #f)))
            'window '(input focus file) 'automation
            "Run 1..64 paced input steps relative to WINDOW. Steps include (move x y), (click [x y [btn [count]]]), (double-click x y), (right-click x y), (drag x1 y1 x2 y2 [steps]), (key \"ctrl+a\"), (type \"text\" [delay]), (replace \"text\" [delay]), (paste), (scroll [x y] dx dy) with -100..100 wheel notches per axis, and (sleep 0..2000) (max 10000 ms total). Set wait-quiet to #t (2500 ms) or 150..5000 ms to wait for repaints to stop for settle-ms (clamped to 80..1000 ms). For a trailing PNG of the target, set screenshot to #t or a path string. Use focused or (focused . path) to capture the window focused after settling. It must be the target, an eligible same-app window or a parent/child dialog. Grid accepts #t or 25..400. Settled receipts report focused-window, new-windows, closed-windows, title-changed, and (with wait-quiet) settled and visual-changed. Observe completion with --wait or action-status."
            '(perform-action! 'send-input!
               '((window . 0)
                 (focus . #t)
                 (steps . ((click 320 240) (replace "hello") (key "Return")))
                 (wait-quiet . #t)
                 (screenshot . focused)
                 (grid . #t)))))

(define* (result id status value error #:optional (session %session))
  `((schema-version . 1) (session . ,session) (request-id . ,(or id 'null))
    (status . ,status) (revision . ,%revision)
    (value . ,value) ,@(if error `((error . ,error)) '())))

(define (error-result id code stage details)
  ;; User commands can throw the same condition keys as the dispatcher, with
  ;; arbitrary irritants. Error receipts need the same writable-data guarantee
  ;; as successful ones; an opaque diagnostic must never poison later replay.
  (let* ((id (and (string? id) (<= (string-length id) 512) id))
         (code (if (and (symbol? code)
                        (<= (string-length (symbol->string code)) 128))
                   code 'execution-failed))
         (make-error
          (lambda (details)
            (result id 'error 'null
                    `((code . ,code) (stage . ,stage)
                      (effects-may-have-occurred . ,(not (eq? stage 'validation)))
                      (details . ,details))))))
    (if (and (rust-bound? 'ipc-normalize-datum) (rust-bound? 'ipc-print-datum))
        (catch #t
          (lambda ()
            (seal-result
             (make-error (if (rust-bound? 'ipc-writable-datum)
                             (rust-call 'ipc-writable-datum details)
                             '((diagnostics-unavailable . #t))))))
          (lambda _
            (seal-result (make-error '((diagnostics-exceeded-reply-budget . #t))))))
        (copy-datum (make-error '((diagnostics-unavailable . #t)))))))

(define (seal-result response)
  ;; Use the actual bounded wire encoder before publishing a receipt. A
  ;; writable result alone is insufficient: the envelope must fit too.
  ;; Reading it back also detaches receipts from user-owned mutable data.
  (let* ((normalized (rust-call 'ipc-normalize-datum response))
         (text (rust-call 'ipc-print-datum (list 'ok normalized))))
    (with-fluids ((read-eval? #f))
      (cadr (call-with-input-string text read)))))

(define (receipt-number id)
  (and (string? id)
       ;; Bound caller text before copying or parsing its numeric suffix.
       (<= (string-length id) %request-id-length)
       (string-prefix? %receipt-prefix id)
       (let* ((text (substring id %receipt-prefix-length))
              (n (string->number text)))
         ;; Only the spelling emitted by new-action-request names a receipt.
         (and (exact-integer? n) (> n 0) (<= n %issued)
              (string=? text (number->string n)) n))))

(define (allocate-receipt!)
  (set! %issued (+ %issued 1))
  (let ((floor (max 0 (- %issued %receipt-limit))))
    (do ((n (+ %receipt-floor 1) (+ n 1))) ((> n floor))
      (hash-remove! %receipts n))
    (set! %receipt-floor floor))
  (hash-set! %receipts %issued (vector #f #f #f #f))
  (let ((id (string-append %receipt-prefix (number->string %issued))))
    (set! %request-id-length (string-length id))
    id))

(define (new-action-request)
  "Allocates a server-issued receipt ID and returns session/revision preconditions.
The last 256 allocations are retained. Older IDs remain recognizably expired;
they cannot execute again. Allocate before transmitting a retryable action."
  (refresh-revision!)
  (cached-desktop-body)
  `((session . ,(string-copy %session)) (revision . ,%revision)
    (request-id . ,(allocate-receipt!))))

(define (settle-result id value)
  ;; A pending reply can grow when its status or revision changes.
  (catch 'ipc-data-error
    (lambda () (seal-result (result id 'applied value #f)))
    (lambda (_ code . details)
      (error-result id code 'result-encoding details))))

(define (input-failure-details meta)
  ;; Take each field once. Duplicate names make control-json fall back to
  ;; raw Scheme for the entire details alist. Hints contain no session data.
  (let* ((fields
          (filter-map (lambda (key)
                        (find (lambda (entry) (and (pair? entry) (eq? key (car entry))))
                              (or meta '())))
                      '(phase reason completed-steps)))
         (reason (assq-ref fields 'reason))
         (hint
          (cond
           ((eq? (assq-ref fields 'phase) 'capture)
            "Input steps already completed. Check focus and capture separately without replaying input.")
           ((eq? reason 'popup-grab)
            "An active popup or menu grab blocked input. Inspect the active popup or use a11y or keyboard navigation.")
           ((eq? reason 'focus-changed)
            "Focus moved during input. Check completed-steps and focused-window before sending only the remaining steps.")
           (else #f))))
    (if hint (append fields `((hint . ,hint))) fields)))

(define (observed-action-status id session)
  (let* ((n (receipt-number id)) (entry (and n (hash-ref %receipts n))))
    (cond
     ((not (equal? session %session)) (error-result id 'session-mismatch 'validation '()))
     ((not n) (error-result id 'invalid-request-id 'validation '()))
     ((not entry) (error-result id 'outcome-unknown 'observation '()))
     ((not (vector-ref entry 1))
      (result (string-copy id) 'ready 'null #f (string-copy %session)))
     (else
      (let* ((old (vector-ref entry 1)) (pending (vector-ref entry 2))
             (value (assq-ref old 'value))
             (updated
              (case pending
                ((window-disappeared)
                 (and (not (window-group (assq-ref value 'window)))
                      (settle-result id value)))
                ((automation)
                 (let* ((token (assq-ref value 'token))
                        (state (rust-call-if-bound 'wm-automation-status token))
                        (ctx (vector-ref entry 3)))
                   (cond
                    ((not state)
                     (vector-set! entry 3 #f)
                     (error-result id 'outcome-unknown 'observation '()))
                    ((eq? (cadr state) 'pending) #f)
                    ((memq (cadr state) '(done accepted))
                     (vector-set! entry 3 #f)
                     (let* ((captured (and (pair? (cddr state)) (exact-integer? (caddr state)) (caddr state)))
                            (settle-out (and (pair? (cddr state)) (pair? (cdddr state)) (symbol? (cadddr state)) (cadddr state)))
                            (meta (and (>= (length state) 5) (list? (list-ref state 4)) (list-ref state 4)))
                            (meta-hints
                             (if meta
                                 (filter (lambda (p) (and (pair? p) (memq (car p) '(pointer-shape text-input))))
                                         meta)
                                 '()))
                            (settled
                             (if (eq? (car state) 'input-sequence)
                                 (append value
                                         (input-sequence-delta ctx
                                                               (assq-ref value 'window)
                                                               captured)
                                         (if settle-out
                                             `((settled . ,settle-out)
                                               (visual-changed . ,(not (eq? settle-out 'no-change))))
                                             '())
                                         meta-hints)
                                 value)))
                       (settle-result id settled)))
                    (else
                     (vector-set! entry 3 #f)
                     (let* ((settle-out (and (pair? (cddr state)) (pair? (cdddr state)) (symbol? (cadddr state)) (cadddr state)))
                            (meta (and (>= (length state) 5) (list? (list-ref state 4)) (list-ref state 4)))
                            (extra (if (eq? (car state) 'input-sequence)
                                       (append (input-failure-details meta)
                                               (if settle-out
                                                   `((settled . ,settle-out)
                                                     (visual-changed . ,(not (eq? settle-out 'no-change))))
                                                   '())
                                               (input-sequence-delta ctx (assq-ref value 'window) #f))
                                       '())))
                       (error-result id 'operation-failed 'observation
                                     (append `((operation . ,(car state)) (status . ,(cadr state)))
                                             extra)))))))
                (else #f))))
        (when updated
          (vector-set! entry 1 updated)
          (vector-set! entry 2 #f))
        (if (eq? pending 'executing)
            ;; A hook can observe this provisional receipt before the action returns.
            (seal-result (redact-locked-receipt old))
            (copy-datum (redact-locked-receipt (or updated old)))))))))

(define* (action-status id #:key (session %session))
  "Returns a stored action result, refreshing asynchronous completion.
An expired receipt or missing automation token reports outcome-unknown."
  (refresh-revision!)
  (observed-action-status id session))

(define %sha256-k
  #(#x428a2f98 #x71374491 #xb5c0fbcf #xe9b5dba5 #x3956c25b #x59f111f1 #x923f82a4 #xab1c5ed5
    #xd807aa98 #x12835b01 #x243185be #x550c7dc3 #x72be5d74 #x80deb1fe #x9bdc06a7 #xc19bf174
    #xe49b69c1 #xefbe4786 #x0fc19dc6 #x240ca1cc #x2de92c6f #x4a7484aa #x5cb0a9dc #x76f988da
    #x983e5152 #xa831c66d #xb00327c8 #xbf597fc7 #xc6e00bf3 #xd5a79147 #x06ca6351 #x14292967
    #x27b70a85 #x2e1b2138 #x4d2c6dfc #x53380d13 #x650a7354 #x766a0abb #x81c2c92e #x92722c85
    #xa2bfe8a1 #xa81a664b #xc24b8b70 #xc76c51a3 #xd192e819 #xd6990624 #xf40e3585 #x106aa070
    #x19a4c116 #x1e376c08 #x2748774c #x34b0bcb5 #x391c0cb3 #x4ed8aa4a #x5b9cca4f #x682e6ff3
    #x748f82ee #x78a5636f #x84c87814 #x8cc70208 #x90befffa #xa4506ceb #xbef9a3f7 #xc67178f2))

(define (sha256-hex text)
  ;; Standard FIPS 180-4 SHA-256 over UTF-8 bytes so sensitive action receipts
  ;; fingerprint the entire canonical wire request without retaining plaintext.
  (define-syntax-rule (u32 x) (logand x #xffffffff))
  (define-syntax-rule (rotr32 x n)
    (logior (ash x (- n)) (u32 (ash x (- 32 n)))))
  (let* ((bytes (string->utf8 text))
         (len (bytevector-length bytes))
         (bit-len (* len 8))
         (padded-len (* 64 (quotient (+ len 9 63) 64)))
         (buf (make-bytevector padded-len 0))
         (w (make-vector 64 0)))
    (bytevector-copy! bytes 0 buf 0 len)
    (bytevector-u8-set! buf len #x80)
    (do ((i 0 (+ i 1))) ((= i 8))
      (bytevector-u8-set! buf (- padded-len 1 i)
                          (logand (ash bit-len (* -8 i)) #xff)))
    (let loop-blocks ((off 0)
                      (h0 #x6a09e667) (h1 #xbb67ae85)
                      (h2 #x3c6ef372) (h3 #xa54ff53a)
                      (h4 #x510e527f) (h5 #x9b05688c)
                      (h6 #x1f83d9ab) (h7 #x5be0cd19))
      (if (= off padded-len)
          (format #f "~8,'0x~8,'0x~8,'0x~8,'0x~8,'0x~8,'0x~8,'0x~8,'0x"
                  h0 h1 h2 h3 h4 h5 h6 h7)
          (begin
            (do ((i 0 (+ i 1))) ((= i 16))
              (vector-set! w i (bytevector-u32-ref buf (+ off (* i 4)) (endianness big))))
            (do ((i 16 (+ i 1))) ((= i 64))
              (let* ((w15 (vector-ref w (- i 15)))
                     (w2 (vector-ref w (- i 2)))
                     (s0 (logxor (rotr32 w15 7) (rotr32 w15 18) (ash w15 -3)))
                     (s1 (logxor (rotr32 w2 17) (rotr32 w2 19) (ash w2 -10))))
                (vector-set! w i (u32 (+ (vector-ref w (- i 16)) s0
                                         (vector-ref w (- i 7)) s1)))))
            (let loop-rounds ((i 0) (a h0) (b h1) (c h2) (d h3)
                                    (e h4) (f h5) (g h6) (h h7))
              (if (= i 64)
                  (loop-blocks (+ off 64)
                               (u32 (+ h0 a)) (u32 (+ h1 b))
                               (u32 (+ h2 c)) (u32 (+ h3 d))
                               (u32 (+ h4 e)) (u32 (+ h5 f))
                               (u32 (+ h6 g)) (u32 (+ h7 h)))
                  (let* ((s1 (logxor (rotr32 e 6) (rotr32 e 11) (rotr32 e 25)))
                         (ch (logxor (logand e f) (logand (u32 (lognot e)) g)))
                         (t1 (u32 (+ h s1 ch (vector-ref %sha256-k i) (vector-ref w i))))
                         (s0 (logxor (rotr32 a 2) (rotr32 a 13) (rotr32 a 22)))
                         (maj (logxor (logand a b) (logand a c) (logand b c)))
                         (t2 (u32 (+ s0 maj))))
                    (loop-rounds (+ i 1)
                                 (u32 (+ t1 t2)) a b c
                                 (u32 (+ d t1)) e f g)))))))))

(define* (perform-action! name arguments #:key (session %session)
                          (if-revision #f) (request-id #f))
  "Validates and executes a typed action, returning a versioned receipt.
Use new-action-request before sending if transport retries are needed. Raw
eval remains separate. Rejected requests consume their receipt too. A request
that cannot fit a bounded fingerprint stays observably rejected; subsequent
submissions with its ID conflict, so inspect action-status for that rejection.
This procedure never waits or silently retries."
  (let ((id request-id) (entry #f) (reserved? #f) (stage 'validation))
    (catch #t
      (lambda ()
        (refresh-revision!)
        (unless (equal? session %session) (fail 'session-mismatch))
        (when %performing? (fail 'reentrant-action))
        (unless (rust-call-if-bound 'wm-control-ready?) (fail 'unsupported-context))
        (unless (and (rust-bound? 'ipc-normalize-datum) (rust-bound? 'ipc-print-datum))
          (fail 'serializer-unavailable))
        (unless id (set! id (allocate-receipt!)))
        (let ((n (receipt-number id)))
          (unless n (fail 'invalid-request-id))
          (unless (> n %receipt-floor) (fail 'outcome-unknown))
          (set! id (string-copy id))
          (set! entry (hash-ref %receipts n)))
        ;; Reserve before validation so even a malformed or oversized request
        ;; cannot leave a reusable, apparently unsubmitted receipt. The marker
        ;; deliberately never matches a printable request fingerprint.
        (unless (vector-ref entry 0)
          (set! reserved? #t)
          (vector-set! entry 0 'unfingerprintable-request))
        (when (and (not reserved?)
                   (eq? (vector-ref entry 0) 'unfingerprintable-request))
          (fail 'request-id-conflict))
        (let* ((validation-error #f)
               (command (command-ref name))
               (positional
                (catch #t
                  (lambda () (validate-command-arguments name arguments))
                  (lambda (key . args)
                    (set! validation-error (cons key args)) #f)))
               (raw-fingerprint
                (rust-call 'ipc-print-datum
                           (rust-call 'ipc-normalize-datum
                                      (list name
                                            (if validation-error
                                                (list 'rejected-arguments arguments)
                                                (list 'validated-arguments positional))
                                            if-revision))))
               ;; Keyed full-request SHA-256 for send-input! so neither valid
               ;; nor malformed typed payloads remain in receipt memory while
               ;; preserving exact conflict detection.
               (fingerprint
                (if (eq? name 'send-input!)
                    (string-append "sha256:"
                                   (sha256-hex (string-append %session (string #\nul)
                                                              raw-fingerprint)))
                    raw-fingerprint)))
          (cond
           ((not reserved?)
            (unless (equal? fingerprint (vector-ref entry 0)) (fail 'request-id-conflict))
            (observed-action-status id session))
           (else
            (vector-set! entry 0 fingerprint)
            (when validation-error (apply throw validation-error))
            (unless (command-parameters command) (fail 'untyped-command))
            (when if-revision (cached-desktop-body))
            (unless (or (not if-revision)
                        (and (exact-integer? if-revision) (= if-revision %revision)))
              (fail 'stale-state `((expected . ,if-revision) (actual . ,%revision))))
            (validate-targets! name
                              (map cons (command-arguments command) positional))
            (vector-set! entry 1 (result id 'pending 'null #f))
            (vector-set! entry 2 'executing)
            (let* ((compare? (memq (command-procedure command)
                                  (list focus-target! move-target! float-target!
                                        fullscreen-target! layout-target!)))
                   (before (and compare? (cached-desktop-body)))
                   (value
                    (dynamic-wind
                      (lambda ()
                        (set! %pending-input-context #f)
                        (set! %performing? #t)
                        (set! stage 'execution))
                      (lambda () (apply (command-procedure command) positional))
                      (lambda () (set! %performing? #f)))))
              (set! stage 'result-encoding)
              (set! value (rust-call 'ipc-normalize-datum value))
              (unless (or (eq? (command-result-schema command) 'unknown)
                          (schema-value-valid? (command-result-schema command) value))
                (fail 'invalid-result))
              ;; Completion policies have their own result contract even for
              ;; extensions declaring a broad result schema. Never store a
              ;; pending receipt that action-status cannot safely inspect.
              (let ((completion (command-completion command)))
                (when (memq completion '(automation window-disappeared))
                  (unless (schema-value-valid? 'alist value) (fail 'invalid-result))
                  (let ((target (assq-ref value (if (eq? completion 'automation)
                                                   'token 'window))))
                    (unless (and (exact-integer? target)
                                 (if (eq? completion 'automation)
                                     (<= 1 target #x7fffffffffffffff)
                                     (>= target 0)))
                      (fail 'invalid-result)))))
              (refresh-revision!)
              (let* ((completion (command-completion command))
                     (pending? (memq completion '(automation window-disappeared)))
                     (status (cond (pending? 'pending)
                                   ((and compare? (equal? before (cached-desktop-body))) 'unchanged)
                                   (else 'applied)))
                     (response (seal-result (result id status value #f))))
                (vector-set! entry 1 response)
                (vector-set! entry 2 (and pending? completion))
                (vector-set! entry 3 (and pending? %pending-input-context))
                (set! %pending-input-context #f)
                (copy-datum (redact-locked-receipt response))))))))
      (lambda (key . args)
        (let* ((known? (and (memq key '(control-error command-validation-error ipc-data-error))
                            (pair? args)))
               (code (if known? (car args) 'execution-failed))
               (details (if known? (if (pair? (cdr args)) (cadr args) '())
                            `((exception . ,key))))
               (response (error-result id code stage details)))
          ;; A conflicting duplicate must not overwrite the original receipt.
          (when (and entry reserved?)
            (vector-set! entry 1 response)
            (vector-set! entry 2 #f))
          (copy-datum (redact-locked-receipt response)))))))

(define %event-cache-slots 2048)
;; A character takes at most four UTF-8 bytes. Limit each entry to 2 KiB of
;; wire text, so the slots together retain at most 4 MiB of serialized keys.
;; One assignment installs the key and its detached datum together. Concurrent
;; replacement or a hash collision only changes whether a later replay hits.
(define %event-cache-max-chars 512)
(define %event-cache (make-vector %event-cache-slots #f))
(define %event-read-options (read-options))
(define %event-read-hash-procedures (copy-datum (read-hash-procedures)))

(define-inlinable (event-cache-index line)
  (and (<= (string-length line) %event-cache-max-chars)
       (hash line %event-cache-slots)))

(define-inlinable (event-cache-ref index line)
  (let ((entry (vector-ref %event-cache index)))
    (and entry (string=? line (car entry)) (cdr entry))))

(define (cacheable-event-datum? value depth)
  ;; The normal reader also accepts arrays and other Guile-specific literals.
  ;; Give those their own freshly read values on each replay. A depth limit
  ;; also rules out cyclic values from a reader extension.
  (cond ((pair? value)
         (and (> depth 0)
              (cacheable-event-datum? (car value) (- depth 1))
              (cacheable-event-datum? (cdr value) (- depth 1))))
        ((vector? value)
         (and (> depth 0)
              (let loop ((i 0))
                (or (= i (vector-length value))
                    (and (cacheable-event-datum? (vector-ref value i) (- depth 1))
                         (loop (+ i 1)))))))
        ((symbol? value) (symbol-interned? value))
        ;; Exact exponent syntax can encode a large integer in a short line.
        ((exact-integer? value) (<= (integer-length value) 64))
        (else (or (string? value) (boolean? value) (null? value)
                  (char? value) (keyword? value) (bytevector? value)))))

(define-inlinable (cache-event! index line datum)
  (vector-set! %event-cache index (cons (string-copy line) datum)))

(define (event-cache-reader?)
  (and (equal? (read-options) %event-read-options)
       (equal? (read-hash-procedures) %event-read-hash-procedures)))

(define (read-event-datum line)
  (catch #t
    (lambda ()
      (with-fluids ((read-eval? #f))
        (let* ((port (open-input-string line))
               (datum (read port)))
          (and (pair? datum)
               ;; Use the reader for trailing input so it accepts whitespace
               ;; and comments while rejecting a second datum.
               (or (eof-object? (peek-char port)) (eof-object? (read port)))
               datum))))
    (lambda _ #f)))

(define (remember-hook-event! line datum)
  ;; The publisher's writer can use a different escape syntax from the
  ;; journal reader. Seed only with a verified round trip under its settings.
  (let ((index (event-cache-index line)))
    (when (and index (not (event-cache-ref index line)) (event-cache-reader?))
      (let ((parsed (read-event-datum line)))
        (when (and parsed (list? (cdr parsed))
                   (cacheable-event-datum? parsed 128) (equal? parsed datum))
          (cache-event! index line parsed))))))

(define-inlinable (replay-event-fields sequence name payload retain?)
  (and payload (or retain? (list? payload))
       (let ((arguments (list->vector payload)))
         (when retain?
           (do ((i 0 (+ i 1))) ((= i (vector-length arguments)))
             (vector-set! arguments i (copy-datum (vector-ref arguments i)))))
         `((sequence . ,sequence)
           (name . ,(if retain? (copy-datum name) name))
           (arguments . ,arguments)))))

(define (replay-event entry redact? cache?)
  (and (pair? entry) (pair? (cdr entry))
       (let* ((line (cadr entry))
              (index (and cache? (string? line) (event-cache-index line)))
              (cached (and index (event-cache-ref index line)))
              (datum (or cached (read-event-datum line))))
         (and datum
              (let* ((name (car datum))
                     (args (cdr datum))
                     (retain? (or cached (and index (list? args)
                                              (cacheable-event-datum? datum 128)))))
                (when (and retain? (not cached))
                  (cache-event! index line datum))
                (replay-event-fields
                 (car entry) name (if redact? (event-redact-args name args) args) retain?))))))

(define (event-page events redact?)
  (if (or (not events) (null? events))
      #()
      ;; A local reader setting can change the meaning of an identical line.
      (let ((cache? (event-cache-reader?)))
        (list->vector
         (filter-map (lambda (entry) (replay-event entry redact? cache?)) events)))))

(define* (events-since sequence #:key (session %session) (redact? #f))
  "Returns sequenced journal events or an explicit resynchronization gap.
Query-time lock redaction also applies to events recorded before locking."
  (unless (and (exact-integer? sequence) (>= sequence 0))
    (fail 'invalid-argument))
  (let* ((reply (rust-call-if-bound 'wm-events-since sequence))
         (redact? (or redact? (rust-call-if-bound 'wm-session-locked?)))
         (gap? (or (not (equal? session %session)) (not reply) (assq-ref reply 'gap)))
         (events (and reply (not gap?) (assq-ref reply 'events))))
    `((schema-version . 1) (session . ,(string-copy %session))
      (sequence . ,(if reply (assq-ref reply 'sequence) 0))
      (gap . ,gap?)
      (events . ,(event-page events redact?)))))
