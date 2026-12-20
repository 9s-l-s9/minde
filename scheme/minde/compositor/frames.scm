;;; frames.scm -- StumpWM-style manual frame tiling.
;;;
;;; Owns all layout policy: a binary frame tree, a "current frame" pointer,
;;; and the sync step that pushes computed geometries down to Rust via
;;; `wm-place-window` / `wm-focus-window`.
;;;
;;; Important design constraint (see tests/frames-test.scm): nothing at
;;; module load time calls any `wm-*` Rust subr. Those are only ever called
;;; from `sync-frames!`, `handle-window-map!`, etc. -- i.e. in response to an
;;; event, never as a side effect of loading this file. That's what lets the
;;; unit test stub the `wm-*` procedures *before* loading this module and
;;! still have everything work.

(define-module (minde compositor frames)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:use-module (srfi srfi-11)
  #:use-module (rnrs bytevectors)
  #:use-module (ice-9 regex)
  #:use-module (minde foundation geometry)
  #:use-module ((minde foundation keys) #:prefix key:)
  #:use-module (minde compositor model)
  #:use-module (minde compositor revision)
  #:use-module (minde compositor rust)
  #:use-module (minde hooks)
  #:re-export (group-name group-floats group-float?
               frame-window-ids frame-current-window)
  #:export (split-frame-horizontal!
            split-frame-vertical!
            remove-split!
            focus-next-frame!
            focus-previous-frame!
            focus-next-window!
            focus-previous-window!
            focus-next-window-in-frame!
            focus-previous-window-in-frame!
            pull-hidden-next!
            pull-hidden-previous!
            pull-window-from-other-frame!
            other-window!
            other-frame!
            move-focus!
            move-window!
            exchange-windows!
            collapse-to-one-frame!
            clear-current-frame!
            hsplit-equally!
            vsplit-equally!
            window-number
            assign-window-number!
            forget-window-number!
            ensure-unique-window-number!
            select-window-by-number!
            pull-window-by-number!
            pull-window-by-id!
            renumber-window!
            repack-window-numbers!
            echo-windows-string
            last-message
            fullscreen!
            fullscreen-window
            set-group-fullscreen!
            group-owns-window?
            clear-fullscreen-if-window!
            kill-current-window!
            ratwarp!
            move-pointer-to-corner!
            current-frame-rect
            urgent-windows
            add-urgent-window!
            clear-urgent!
            all-window-ids
            flatten-floats!
            toggle-always-on-top!
            ontop-windows
            clear-ontop!
            rename-window!
            window-send-string
            parse-key-spec
            send-key
            meta
            send-escape
            define-remapped-keys!
            unbind-remapped-keys!
            toggle-remapped-keys!
            remap-target
            ratrelwarp
            ratclick!
            idle-ms
            show-window-properties!
            focus-sibling-frame!
            show-frame-overlays!
            clear-frame-overlays!
            frame-selection-labels
            set-frame-selection-cancel!
            cancel-frame-selection!
            focus-frame-by-index!
            dump-frames
            restore-frames!
            dump-group-frames
            restore-group-frames!
            expose-enter!
            expose-pick!
            unmaximize!
            window-unmaximized?
            set-window-gravity!
            clear-unmaximized!
            set-float-geometry!
            toggle-always-show!
            sticky-windows
            clear-sticky!
            unmark-window!
            window-app-id
            current-frame
            current-frame-window-ids
            float-this!
            float-window!
            unfloat-window!
            window-floating?
            float-geometry
            focused-window-id
            place-floats!
            update-floating-window-geometry!
            remove-float!
            mark-window-toggle!
            marked-windows
            clear-marks!
            pull-marked!
            sync-frames!
            heads
            head-mode
            current-head-id
            heads-changed!
            set-heads-mode!
            focus-head!
            focus-next-head!
            focus-previous-head!
            focus-last-head!
            head-of-window
            group-all-trees
            group-window-ids
            map-group-frame-trees!
            add-float!
            default-float-rect
            window-dialog?
            dialog-float-rect
            new-float-rect
            track-window-map!
            track-float-map!
            track-window-unmap!
            update-output-geometry!
            rust-place-float!
            mirror-drift
            remove-window-from-active-tree!
            remove-window-from-tree-in!
            current-frame-window
            close-current-window!
            frame-tree-window-count
            echo
            set-gaps!
            configure-gaps! gap-settings gaps-on! gaps-off! toggle-gaps!
            set-gap-groups-provider!
            resize-frame!
            balance-frames!
            apply-layout-spec!
            valid-layout-spec?
            dump-layout-spec
            set-sync-hook!
            window-title
            window-client-title
            remember-window-title!
            update-window-title!
            forget-window-title!
            window-ids-with-titles
            focus-window-by-id!
            ;; Opaque group operations used by (minde groups). Mutable
            ;; record access lives in the private compositor model module.
            make-empty-group
            current-group
            current-tree
            current-output-size
            activate-group!
            park-group-windows!
            group-window-count
            frame-leaves
            chain-spec
            frame-add-window!
            hide-window!))

;; ---------------------------------------------------------------------
;; Data types
;; ---------------------------------------------------------------------

;; A leaf frame: a rectangle plus the list of window ids assigned to it and
;; which one (if any) is currently shown.
;; Public 3-argument constructor (the last/shown fields start empty; the
;; head table starts with just the tree given, on the current head).
(define (make-group name tree current-frame)
  (make-group-record name tree current-frame #f #f #f #f
                     (make-hash-table) %current-head-id '() #f))

;; ---------------------------------------------------------------------
;; State
;; ---------------------------------------------------------------------

;; ---------------------------------------------------------------------
;; Heads (outputs/monitors). Each head is (id x y w h) -- its usable
;; rect in global coordinates. %raw-heads is what the backend reported;
;; %heads is what the frame layer works with ('span mode collapses the
;; raw list into one synthetic head covering the union).
;; ---------------------------------------------------------------------

(define %raw-heads (list (list 0 0 0 1280 720)))
(define %heads (list (list 0 0 0 1280 720)))
(define %head-mode 'per-head) ; 'per-head | 'span
(define %current-head-id 0)
(define %last-head-id 0)

;; group -> head id -> ((tree . current-frame) . returnable-window-ids).
;; These trees are snapshots, not additional owners of their windows.
;; Weak keys let deleted groups release their disconnected-head layouts.
(define %parked-heads (make-weak-key-hash-table))

;; An ID set for bulk passes. Window IDs compare with equal? throughout
;; the frame layer (member/delete), so the table hashes with equal?.
(define (id-set ids)
  (let ((set (make-hash-table)))
    (for-each (lambda (id) (hash-set! set id #t)) ids)
    set))

(define (forget-head-return! id)
  ;; An explicit placement (or close) overrides an old head assignment.
  (hash-for-each
   (lambda (g table)
     (hash-for-each
      (lambda (hid saved) (set-cdr! saved (delete id (cdr saved))))
      table))
   %parked-heads))

(define (forget-head-returns! ids)
  ;; forget-head-return! for every member of the ID set IDS, in one pass.
  (hash-for-each
   (lambda (g table)
     (hash-for-each
      (lambda (hid saved)
        (when (any (lambda (id) (hash-ref ids id)) (cdr saved))
          (set-cdr! saved (remove (lambda (id) (hash-ref ids id)) (cdr saved)))))
      table))
   %parked-heads))

(define (park-head-tree! g hid pair)
  (let* ((table (or (hashq-ref %parked-heads g)
                    (let ((new (make-hash-table)))
                      (hashq-set! %parked-heads g new)
                      new)))
         ;; A window borrowed from another absent head must retain its
         ;; original destination when this temporary host disappears too.
         (borrowed (make-hash-table)))
    (hash-for-each
     (lambda (other saved)
       (for-each (lambda (id) (hash-set! borrowed id #t)) (cdr saved)))
     table)
    (hash-set! table hid
               (cons pair (remove (lambda (id) (hash-ref borrowed id))
                                  (tree-window-ids (car pair)))))))

(define (adopt-head-windows! target ids)
  ;; Appends each of IDS not already in TARGET, in order, with one update.
  (unless (null? ids)
    (let ((present (id-set (frame-window-ids target))))
      (let loop ((rest ids) (added '()))
        (cond
         ((pair? rest)
          (let ((id (car rest)))
            (if (hash-ref present id)
                (loop (cdr rest) added)
                (begin
                  (hash-set! present id #t)
                  (loop (cdr rest) (cons id added))))))
         ((pair? added)
          (set-frame-window-ids! target
                                 (append (frame-window-ids target) (reverse! added)))))))
    (unless (frame-current-window target)
      (set-frame-current-window! target (car ids)))))

(define (take-windows-out-of-tree! tree ids)
  ;; remove-window-from-tree-in! for every member of the ID set IDS: each
  ;; frame drops them at once and, if its selection left, selects the
  ;; first survivor as the sequential removals would. Returns the ID set
  ;; of windows that were found.
  (let ((found (make-hash-table)))
    (for-each
     (lambda (frame)
       (let ((stack (frame-window-ids frame)))
         (when (any (lambda (id) (hash-ref ids id)) stack)
           (let ((keep (remove (lambda (id)
                                 (and (hash-ref ids id)
                                      (begin (hash-set! found id #t) #t)))
                               stack))
                 (current (frame-current-window frame)))
             (set-frame-window-ids! frame keep)
             (when (and current (hash-ref ids current) (member current stack))
               (set-frame-current-window! frame (and (pair? keep) (car keep))))))))
     (frame-leaves tree))
    (hash-for-each (lambda (id _) (forget-placement! id)) found)
    found))

(define (restore-head-tree! g hid)
  (let* ((table (hashq-ref %parked-heads g))
         (saved (and table (hash-ref table hid))))
    (when saved
      (hash-remove! table hid)
      ;; During head reconciliation the live globals still refer to the
      ;; previous loaded tree. Use the already-updated group records here.
      (let* ((trees (cons (group-tree g)
                         (hash-map->list (lambda (id pair) (car pair)) (group-heads g))))
             (live (id-set (tree-window-ids trees)))
             (returning (id-set (filter (lambda (id) (hash-ref live id)) (cdr saved))))
             (pair (car saved)))
        (for-each
         (lambda (frame)
           (let* ((current (frame-current-window frame))
                  (keep (filter (lambda (id) (hash-ref returning id))
                                (frame-window-ids frame))))
             (set-frame-window-ids! frame keep)
             ;; Preserve an explicitly cleared frame; only replace a
             ;; selected window that closed or was deliberately rehomed.
             (when (and current (not (member current keep)))
               (set-frame-current-window! frame (and (pair? keep) (car keep))))))
         (frame-leaves (car pair)))
        (let ((moved (make-hash-table)))
          (for-each
           (lambda (tree)
             (hash-for-each (lambda (id _) (hash-set! moved id #t))
                            (take-windows-out-of-tree! tree returning)))
           trees)
          ;; Each removal cancels any other pending return of that window.
          (forget-head-returns! moved))
        (let* ((loaded? (eqv? hid (group-loaded-head g)))
               (temporary (if loaded? (group-tree g)
                              (let ((old (hash-ref (group-heads g) hid)))
                                (and old (car old))))))
          ;; A simultaneous disconnect may have donated other windows to
          ;; the newly-created head already. Keep those available too.
          (when temporary
            (adopt-head-windows! (cdr pair) (tree-window-ids temporary)))
          (if loaded?
              (begin
                (set-group-tree! g (car pair))
                (set-group-current-frame! g (cdr pair)))
              (hash-set! (group-heads g) hid pair)))))))

(define (heads)
  "Returns the effective output heads as (id x y width height) lists."
  %heads)
(define (head-mode)
  "Returns the current output layout mode: 'per-head or 'span."
  %head-mode)
(define (current-head-id)
  "Returns the identifier of the currently focused output head."
  %current-head-id)
(define (head-rect hid) (assv hid %heads))

;; The root of the frame tree -- either a <frame> or a <split> whose leaves
;; are (transitively) <frame>s. This is always the ACTIVE group's tree ON
;; THE CURRENT HEAD; other groups' (and other heads') trees live in their
;; <group> records until activated/focused.
(define %frame-tree
  (make-frame 0 0 1280 720 '() #f))

;; The leaf <frame> that currently has input focus, within %frame-tree.
(define %current-frame %frame-tree)

;; The most recently seen usable area (output minus layer-shell exclusive
;; zones, e.g. a docked eww bar), applied to a group's tree whenever it
;; becomes active (so a group created/hidden before a resize doesn't show
;; up with stale geometry the first time it's synced).
;; The loaded head's usable rectangle (x y w h). Placement planning takes
;; each head's bounds explicitly while walking the group's trees.
(define current-head-rect (make-parameter (list 0 0 1280 720)))
(define (head-rect-x) (car (current-head-rect)))
(define (head-rect-y) (cadr (current-head-rect)))
(define (head-rect-w) (caddr (current-head-rect)))
(define (head-rect-h) (cadddr (current-head-rect)))

(define (current-output-size)
  "Returns the current head's usable (width height)."
  (list (head-rect-w) (head-rect-h)))

;; The group whose tree/current-frame are currently loaded into
;; %frame-tree/%current-frame above. (minde groups) bootstraps its
;; default group list by grabbing this one and renaming it, so nothing
;; here needs to know about groups plural.
(define %active-group (make-group "default" %frame-tree %current-frame))

;; Fullscreen belongs to a group, not the entire desktop. Weak keys let
;; deleted groups disappear without retaining their records. The value does
;; not refer back to its key. Geometry is saved when the group is parked.
(define-record-type <fullscreen-state>
  (make-fullscreen-state id shown? geometry focus)
  fullscreen-state?
  (id fullscreen-id)
  (shown? fullscreen-shown? set-fullscreen-shown?!)
  (geometry fullscreen-geometry set-fullscreen-geometry!)
  ;; An application can fullscreen a window without activating it.
  (focus fullscreen-focus set-fullscreen-focus!))
(define %group-fullscreens (make-weak-key-hash-table))

(define (current-group)
  "Returns the active group record."
  %active-group)

(define (current-tree)
  "Returns the active group's live frame tree on the current head."
  %frame-tree)

;; Creates a fresh, empty, single-frame group of the given size. Building
;; a <group>/<frame> record is pure data construction -- no wm-* calls --
;; so this is safe to use at module load time too.
(define (make-empty-group name w h)
  "Returns a new group named NAME with one empty W by H frame."
  (let ((f (make-frame 0 0 w h '() #f)))
    (make-group name f f)))

;; Writes the live %frame-tree/%current-frame back into %active-group's
;; own fields (which otherwise go stale the moment a split/remove-split
;; replaces the tree root with a new object).
(define (flush-active-group!)
  (set-group-tree! %active-group %frame-tree)
  (set-group-current-frame! %active-group %current-frame))

;; Makes G the active group: flushes the previously-active group's live
;; state into its record, loads G's stored tree/current-frame into
;; %frame-tree/%current-frame, and re-stretches G's tree to the last known
;; output size. Does not sync or touch any wm-* subr -- callers (typically
;; (minde groups)'s switch-to-group!) are expected to park the outgoing
;; group's windows first and call sync-frames! afterwards.
(define (activate-group! g)
  "Loads G into the live frame state without parking or synchronizing windows."
  (unless (eq? g %active-group)
    (cancel-frame-selection!)
    (flush-active-group!)
    (load-head-into-group! g %current-head-id)
    (set! %frame-tree (group-tree g))
    (set! %current-frame (group-current-frame g))
    (set! %active-group g)
    (resize-subtree! %frame-tree (head-rect-x) (head-rect-y)
                     (head-rect-w) (head-rect-h))))

;; ---------------------------------------------------------------------
;; Multi-head plumbing
;; ---------------------------------------------------------------------

;; Every tree of G, across all heads (the live/loaded one first).
(define (group-all-trees g)
  "Returns every frame tree owned by G, with its loaded tree first."
  (cons (if (eq? g %active-group) %frame-tree (group-tree g))
        (hash-map->list (lambda (hid pair) (car pair)) (group-heads g))))

(define (group-contains-tiled-id? group id)
  (define (contains? tree)
    (if (frame-node? tree)
        (member id (frame-window-ids tree))
        (or (contains? (split-child-a tree))
            (contains? (split-child-b tree)))))
  (or (contains? (if (eq? group %active-group) %frame-tree (group-tree group)))
      (hash-fold (lambda (head pair found) (or found (contains? (car pair))))
                 #f (group-heads group))))

(define (group-contains-id? group id)
  (or (member id (group-floats group)) (group-contains-tiled-id? group id)))

(define (for-each-tree-id proc tree)
  (cond ((null? tree) #t)
        ((pair? tree) (for-each (lambda (t) (for-each-tree-id proc t)) tree))
        ((frame-node? tree) (for-each proc (frame-window-ids tree)))
        (else
         (for-each-tree-id proc (split-child-a tree))
         (for-each-tree-id proc (split-child-b tree)))))

(define (for-each-group-id proc group)
  (for-each-tree-id proc (if (eq? group %active-group) %frame-tree (group-tree group)))
  (hash-for-each (lambda (head pair) (for-each-tree-id proc (car pair))) (group-heads group))
  (for-each proc (group-floats group)))

;; (rect . tree) pairs for every head tree of the ACTIVE group, where
;; rect is that head's (x y w h) -- used by sync-frames-now! so gap
;; math sees the right screen bounds per head.
(define (active-head-trees)
  (cons (cons (cdr (or (head-rect %current-head-id)
                       (list 0 (head-rect-x) (head-rect-y)
                             (head-rect-w) (head-rect-h))))
              %frame-tree)
        (hash-map->list (lambda (hid pair)
                          (cons (cdr (or (head-rect hid)
                                         (list hid 0 0 1280 720)))
                                (car pair)))
                        (group-heads %active-group))))

(define (group-leaves group)
  (append-map frame-leaves (group-all-trees group)))

(define (set-last-output-from-head!)
  (let ((r (head-rect %current-head-id)))
    (when r
      (current-head-rect (list (cadr r) (caddr r) (cadddr r)
                               (car (cddddr r)))))))

;; Makes G's tree/current-frame fields refer to head HID, stashing the
;; previously loaded head's pair in the heads hash. A head no group has
;; touched yet gets a fresh full-rect frame lazily.
(define (load-head-into-group! g hid)
  (when (and (head-rect hid) (not (eqv? (group-loaded-head g) hid)))
    (let ((h (group-heads g)))
      ;; Stash even if the old head no longer exists: heads-changed!'s
      ;; adoption pass picks removed heads' windows out of the hash.
      (hash-set! h (group-loaded-head g)
                 (cons (group-tree g) (group-current-frame g)))
      (let ((pair (or (hash-ref h hid)
                      (let* ((r (head-rect hid))
                             (f (make-frame (cadr r) (caddr r) (cadddr r)
                                            (car (cddddr r)) '() #f)))
                        (cons f f)))))
        (hash-remove! h hid)
        (set-group-tree! g (car pair))
        (set-group-current-frame! g (cdr pair))
        (set-group-loaded-head! g hid)))))

(define (focus-head! hid)
  "Makes head HID the current one: the active group's tree on that head
becomes the live tree (StumpWM screen focus)."
  (when (and (head-rect hid) (not (eqv? hid %current-head-id)))
    (cancel-frame-selection!)
    (flush-active-group!)
    (set! %last-head-id %current-head-id)
    (set! %current-head-id hid)
    (load-head-into-group! %active-group hid)
    (set! %frame-tree (group-tree %active-group))
    (set! %current-frame (group-current-frame %active-group))
    (set-last-output-from-head!)
    (sync-frames!)))

(define (sorted-head-ids)
  (map car (sort %heads (lambda (a b)
                          (or (< (cadr a) (cadr b))
                              (and (= (cadr a) (cadr b))
                                   (< (caddr a) (caddr b))))))))

(define (shift-head! dir)
  (let* ((ids (sorted-head-ids))
         (n (length ids)))
    (if (< n 2)
        (echo "only one head")
        (let ((idx (or (list-index (lambda (i) (eqv? i %current-head-id)) ids)
                       0)))
          (focus-head! (list-ref ids (modulo (+ idx dir) n)))))))

(define (focus-next-head!) (shift-head! 1))
(define (focus-previous-head!)
  "Focuses the previous output head in display order."
  (shift-head! -1))

(define (focus-last-head!)
  "Toggles to the previously focused head (StumpWM sother)."
  (if (eqv? %last-head-id %current-head-id)
      (echo "only one head")
      (focus-head! %last-head-id)))

;; The head beyond the current one in DIR, best perpendicular overlap
;; wins -- lets directional focus cross monitor bezels.
(define (head-in-direction dir)
  (let ((head (directional-neighbor
               (head-rect %current-head-id) %heads dir
               #:rectangle (lambda (item) (cdr item))
               #:same? (lambda (a b) (eqv? (car a) (car b)))
               #:adjacent? #f)))
    (and head (car head))))

;; The union bounding box of RAW heads, as a single head reusing the
;; first raw head's id (so that head's trees survive a mode switch).
(define (ungapped-effective-heads raw)
  (if (or (eq? %head-mode 'per-head) (null? raw) (null? (cdr raw)))
      raw
      (let ((union (rect-union (map cdr raw))))
        (list (cons (caar raw) union)))))

(define (effective-heads raw)
  (map (lambda (head)
         (cons (car head)
               (inset-gap-rect (cdr head) (active-head-gap) (active-head-gap)
                               (active-head-gap) (active-head-gap))))
       (ungapped-effective-heads raw)))

(define (heads-changed! raw groups)
  "The backend's head list changed (hotplug, resize, exclusive zones).
RAW is ((id x y w h) ...) usable rects; GROUPS is every group (the
active one may be omitted -- it is included automatically). New heads
get lazy empty trees. Removed heads retain their layouts while their
windows are borrowed by a surviving head. Reconnected heads reclaim
windows that were not closed or explicitly placed elsewhere."
  (unless (null? raw)
    (unless (equal? raw %raw-heads)
      ;; Real output changes must resize fullscreen too. Saved fullscreen
      ;; coordinates in hidden groups may now refer to a removed/moved head;
      ;; restore from their reconciled frame/float instead. Gap-only policy
      ;; updates do not pass through here and keep fullscreen untouched.
      (hash-for-each
       (lambda (group full)
         (set-fullscreen-geometry! full #f)
         (when (eq? group %active-group)
           (set-fullscreen-shown?! full #f)))
       %group-fullscreens))
    (set! %raw-heads raw)
    (apply-effective-heads! (effective-heads raw) groups)))

(define (set-heads-mode! mode groups)
  "Switches between 'per-head (a frame tree per monitor, StumpWM style)
and 'span (one tree over the union of all monitors)."
  (set! %head-mode mode)
  (apply-effective-heads! (effective-heads %raw-heads) groups))

(define* (apply-effective-heads! new groups #:key (clamp-floats? #t))
  (unless (equal? new %heads) (cancel-frame-selection!))
  (flush-active-group!)
  (forget-all-placements!)
  (let* ((old-ids (map car %heads))
         (new-ids (map car new))
         (added (filter (lambda (i) (not (memv i old-ids))) new-ids))
         (removed (filter (lambda (i) (not (memv i new-ids))) old-ids))
         (all-groups (if (memq %active-group groups)
                         groups
                         (cons %active-group groups))))
    (set! %heads new)
    ;; Float visibility follows real usable outputs even when tiling spans
    ;; their bounding box or reserves additional head gaps.
    (when clamp-floats? (clamp-floats-to-heads! %raw-heads))
    (unless (memv %current-head-id new-ids)
      (set! %current-head-id (car new-ids)))
    (unless (memv %last-head-id new-ids)
      (set! %last-head-id %current-head-id))
    (for-each
     (lambda (g)
       ;; Reconcile the loaded pair onto a surviving head first, then
       ;; adopt windows stranded on removed heads into it.
       (load-head-into-group! g %current-head-id)
       (for-each
        (lambda (hid)
          (let ((pair (hash-ref (group-heads g) hid)))
            (when pair
              (park-head-tree! g hid pair)
              (hash-remove! (group-heads g) hid)
              (adopt-head-windows! (group-current-frame g) (tree-window-ids (car pair))))))
        removed)
       (for-each (lambda (hid) (restore-head-tree! g hid)) added)
       ;; Resize every surviving tree to its head's (new) rect.
       (hash-for-each
        (lambda (hid pair)
          (let ((r (head-rect hid)))
            (when r
              (apply resize-subtree! (car pair) (cdr r)))))
        (group-heads g))
       (let ((r (head-rect (group-loaded-head g))))
         (when r
           (apply resize-subtree! (group-tree g) (cdr r)))))
     all-groups)
    ;; The active group's record may have been reloaded above; refresh
    ;; the live globals and the current-head compat vars, then sync.
    (set! %frame-tree (group-tree %active-group))
    (set! %current-frame (group-current-frame %active-group))
    (set-last-output-from-head!)
    (sync-frames!)))

;; Moves every window tracked by G (active or not) off-screen, without
;; touching focus. Used when a group is about to be hidden.
(define (park-group-windows! g)
  "Moves every tiled and floating window in G off screen."
  ;; Restore transient layouts before parking; restoring during activation
  ;; would otherwise put the outgoing group's windows back on screen.
  (when (eq? g %active-group) (cancel-frame-selection!))
  (prune-fullscreen-owners!)
  (let ((full (hashq-ref %group-fullscreens g)))
    (when full
      ;; Keep the full buffer size while parked. A game must not receive a
      ;; tiled-size configure merely because the user visits another group.
      (set-fullscreen-geometry! full
        (or (rust-call-if-bound 'wm-window-geometry (fullscreen-id full))
            (fullscreen-geometry full)))
      (set-fullscreen-shown?! full #f))
    (for-each
     (lambda (frame)
       (for-each
        (lambda (id)
          (let ((rect (and full (equal? id (fullscreen-id full))
                           (fullscreen-geometry full))))
            (wm-place-window id %offscreen-x %offscreen-y
                             (if rect (caddr rect) (frame-w frame))
                             (if rect (cadddr rect) (frame-h frame)))))
        (frame-window-ids frame)))
     (group-leaves g)))
  ;; Park the group's floats too (keeping their size; wm-place-float so
  ;; they don't pick up tiled states while hidden).
  (for-each
   (lambda (id)
     (let* ((full (hashq-ref %group-fullscreens g))
            (r (or (and full (equal? id (fullscreen-id full))
                        (fullscreen-geometry full))
                   (hash-ref %floating id))))
       (rust-place-float! id %offscreen-x %offscreen-y
                         (if r (caddr r) 100) (if r (cadddr r) 100))))
   (group-floats g)))

;; Total window count tracked by G (active or not), across all heads.
(define (group-window-count g)
  "Returns the number of tiled and floating windows owned by G."
  (+ (length (group-floats g))
     (apply + (map (lambda (f) (length (frame-window-ids f)))
                   (group-leaves g)))))

;; Parks a single window off-screen -- used when a window is moved out of
;; the active group's tree into a hidden group (so it doesn't linger
;; on-screen with stale geometry; see move-window-to-next-group! in
;; (minde groups)).
(define (hide-window! id)
  "Moves window ID off screen without changing frame bookkeeping or focus."
  (wm-place-window id %offscreen-x %offscreen-y (frame-w %current-frame) (frame-h %current-frame)))

;; ---------------------------------------------------------------------
;; Calling out to Rust (or, in tests, stubs)
;; ---------------------------------------------------------------------
;;
;; wm-place-window / wm-focus-window / wm-close-window are Rust subrs
;; defined at the top level of whichever module loads us; (minde
;; compositor rust)'s rust-call resolves them by name at call time (see
;; the comment there for why) -- a missing definition is a no-op.

;; id -> (x y w h) most recently sent through wm-place-window. Every sync
;; re-places every window of every head, but Rust treats each Place as a
;; fresh configure/map/geometry event, so an unchanged rectangle is not
;; resent. Entries are dropped whenever Rust's idea of the geometry may
;; have moved on without us: unmap, float/fullscreen transitions, a drag
;; reported by handle-window-move!, and every head change.
(define %placed-rects (make-hash-table))

((@@ (minde compositor rust) define-rust-calls) #t
 (native-place-window (wm-place-window id x y w h))
 (native-place-float (wm-place-float id x y w h))
 (native-raise-window (wm-raise-window id))
 (wm-focus-window (wm-focus-window id))
 (wm-close-window (wm-close-window id))
 (wm-clear-focus (wm-clear-focus))
 (wm-focus-rect (wm-focus-rect x y w h)))

((@@ (minde compositor rust) define-rust-calls) #f
 (native-window-title (wm-window-title id))
 (native-place-windows (wm-place-windows entries))
 (native-transient-ids (wm-transient-ids)))

(define (forget-placement! id)
  (hash-remove! %placed-rects id))

(define (forget-all-placements!)
  (hash-clear! %placed-rects))

(define (wm-place-window id x y w h)
  ;; Compare against the cache before allocating a replacement rectangle:
  ;; parking an already parked window is the common case.
  (unless (placed-at? id x y w h)
    (hash-set! %placed-rects id (list x y w h))
    (native-place-window id x y w h)))

(define (rust-place-float! id x y w h)
  "Places window ID without the tiled states (CSD corners return); the
next tiled placement is always resent since Rust's state changed."
  (forget-placement! id)
  (native-place-float id x y w h))

;; The most recent echoes, newest first (StumpWM lastmsg).
(define %message-history '())

(define (last-message)
  "Returns the most recent compositor message, or #f if none was emitted."
  (and (pair? %message-history) (car %message-history)))

(define (echo text)
  "Shows TEXT in the compositor's message overlay (StumpWM's message
window), falling back to the log when running against a binary without
wm-message (or under the test stubs)."
  (set! %message-history (cons text (take %message-history
                                           (min 19 (length %message-history)))))
  (run-event-hook! 'message text)
  (if (rust-bound? 'wm-message)
      (rust-call 'wm-message text)
      (rust-call 'wm-log text)))

;; ---------------------------------------------------------------------
;; Tree walking helpers
;; ---------------------------------------------------------------------

;; frame-leaves is walked repeatedly per key (active-leaves, all-window-ids,
;; frame-of-window, head-of-window, hidden-window-ids, window-id-by-number)
;; on trees that rarely restructure. Cache split roots by eq? identity.
;; The set-split-child-a!/b! calls (split-frame!, remove-split!,
;; split-equally!) change a node's leaves in place and clear the cache.
(define %frame-leaves-cache (make-weak-key-hash-table))

(define (invalidate-frame-leaves-cache!)
  (hash-clear! %frame-leaves-cache))

;; Collects all leaf frames, left/top-to-right/bottom-most first.
(define (frame-leaves node)
  "Returns NODE's leaf frames in top-to-bottom, left-to-right tree order."
  (or (and (frame-node? node) (list node))
      (hashq-ref %frame-leaves-cache node)
      (let ((result
             (let walk ((node node) (tail '()))
               (if (frame-node? node)
                   (cons node tail)
                   (walk (split-child-a node)
                         (walk (split-child-b node) tail))))))
        (hashq-set! %frame-leaves-cache node result)
        result)))

;; Finds the parent <split> of LEAF within NODE, or #f if LEAF is NODE
;; itself or not found. Returns (values parent side) where side is 'a or
;; 'b, or (values #f #f).
(define (find-parent node leaf)
  (cond
   ((frame-node? node) (values #f #f))
   ((eq? (split-child-a node) leaf) (values node 'a))
   ((eq? (split-child-b node) leaf) (values node 'b))
   (else
    (call-with-values (lambda () (find-parent (split-child-a node) leaf))
      (lambda (p s)
        (if p
            (values p s)
            (find-parent (split-child-b node) leaf)))))))

(define (frame-tree-window-count)
  "Total number of windows tracked across all frames (for tests)."
  (apply + (map (lambda (f) (length (frame-window-ids f))) (frame-leaves %frame-tree))))

;; ---------------------------------------------------------------------
;; Window <-> frame bookkeeping
;; ---------------------------------------------------------------------

;; id -> raw (title . app-id), remembered from map/title notifications for
;; transition detection and offline display. Survives moves between
;; frames/groups; dropped on unmap.
(define %window-titles (make-hash-table))

(define (client-title id)
  "The (title . app-id) pair the client set on window ID, straight from
the compositor (Rust owns that fact), or #f without a compositor."
  (let ((pair (native-window-title id)))
    (and (pair? pair) pair)))

(define (window-title id)
  "Returns the display title for window ID: a rename-window! override if
one exists, else the client's title as the compositor holds it right now,
falling back to remembered client metadata (tests, REPL thread)."
  (let ((e (hash-ref %window-titles id)))
    (cond
     ((hash-ref %renamed-windows id) => identity)
     ((client-title id)
      => (lambda (pair)
           (if (string-null? (car pair))
               (if (string-null? (cdr pair)) (format #f "window ~a" id) (cdr pair))
               (car pair))))
     (e (if (string-null? (car e)) (cdr e) (car e)))
     (else (format #f "window ~a" id)))))

(define (window-client-metadata id)
  (or (client-title id) (hash-ref %window-titles id)))

(define (window-client-title id)
  "Returns window ID's client title, or #f if unknown, without display
renames or app-id fallback. An explicitly empty title stays empty."
  (let ((e (window-client-metadata id)))
    (and e (car e))))

(define (window-app-id id)
  "The window's app-id (X11 class), or #f if unknown."
  (let ((e (window-client-metadata id)))
    (and e (not (string-null? (cdr e))) (cdr e))))

(define (mirror-drift)
  "Compares every fact the policy layer mirrors from the compositor with
the compositor's own answer and returns the discrepancies as a list of
(kind id expected actual) entries; () means the mirrors are in sync. Run
from the diagnostics report and the e2e suite, so a dropped hook shows up
as data instead of as a stale window list weeks later. Output comparisons
use raw usable rectangles, before layout gaps or spanning."
  (define drift '())
  (define (note! kind id expected actual)
    (set! drift (cons (list kind id expected actual) drift)))
  ;; Compare reported and live titles for windows without a user-supplied
  ;; display override.
  (hash-for-each
   (lambda (id cached)
     (unless (hash-ref %renamed-windows id)
       (let ((live (client-title id)))
         (when (and live
                    (not (string-null? (car live)))
                    (not (equal? (car cached) (car live))))
           (note! 'title id (car cached) (car live))))))
   %window-titles)
  ;; Floating: the policy's float table against the compositor's set.
  (let ((rust-ids (rust-call-if-bound 'wm-floating-ids)))
    (when (list? rust-ids)
      (let ((ours (sort (hash-map->list (lambda (id _) id) %floating) <)))
        (unless (equal? ours (sort rust-ids <))
          (note! 'floating #f ours rust-ids)))))
  ;; Output facts are mirrored before any layout-only gap/span transform.
  (let ((outputs (rust-call-if-bound 'wm-outputs)))
    (when (list? outputs)
      (let ((theirs (map (lambda (o) (list-head o 5)) outputs))
            (ours (map (lambda (h) (list-head h 5)) %raw-heads)))
        (unless (equal? (sort ours (lambda (a b) (< (car a) (car b))))
                        (sort theirs (lambda (a b) (< (car a) (car b)))))
          (note! 'heads #f ours theirs)))))
  (reverse drift))

(define (forget-window-title! id)
  "Removes window ID's remembered client and user-supplied titles."
  (hash-remove! %window-titles id)
  (hash-remove! %renamed-windows id))

(define (remember-window-title! id title app-id)
  "Stores raw client TITLE and APP-ID metadata for window ID."
  (hash-set! %window-titles id
             (cons (if (string? title) title "")
                   (if (string? app-id) app-id "")))
  (note-policy-change!))

;; Windows renamed via rename-window!: their title override sticks over
;; client-driven title changes (StumpWM title behavior).
(define %renamed-windows (make-hash-table))

(define (update-window-title! id title app-id)
  "Stores client metadata without changing a rename-window! override.
Returns the previously reported raw (title . app-id) pair, or #f."
  (let ((previous (hash-ref %window-titles id)))
    (remember-window-title! id title app-id)
    previous))

(define (window-ids-with-titles)
  "All windows of the active group, as (id . title) pairs in frame order."
  (map (lambda (id) (cons id (window-title id))) (all-window-ids)))

;; ---------------------------------------------------------------------
;; Window numbers (StumpWM: every window gets the smallest free number
;; in its group; number shortcuts select within that group).
;; ---------------------------------------------------------------------

;; id -> number. Each group shares one set of numbers across heads and floats.
(define %window-numbers (make-hash-table))

(define (window-number id)
  "Returns window ID's group-local selection number, or #f."
  (hash-ref %window-numbers id))

;; TREE may also be a list of trees, as returned by group-all-trees.
(define (tree-window-ids tree)
  (if (or (null? tree) (pair? tree))
      (append-map tree-window-ids tree)
      (append-map frame-window-ids (frame-leaves tree))))

(define (group-window-ids group)
  "Returns GROUP's tiled windows across all heads, followed by its floats."
  (fold-right (lambda (frame ids) (append (frame-window-ids frame) ids))
              (group-floats group)
              (group-leaves group)))

(define (choose-window-number id group-or-tree current)
  ;; With N resident IDs the first unused number is at most N. Check
  ;; CURRENT independently, since a move can carry a much larger number.
  (define (visit proc)
    (if (group? group-or-tree)
        (for-each-group-id proc group-or-tree)
        (for-each-tree-id proc group-or-tree)))
  (let ((count 0) (collision? #f))
    (visit (lambda (_) (set! count (1+ count))))
    (let ((used (make-bytevector (1+ count) 0)))
      (visit
       (lambda (other)
         (unless (equal? other id)
           (let ((n (window-number other)))
             (when n
               (when (eqv? n current) (set! collision? #t))
               (when (and (exact-integer? n) (<= 0 n count))
                 (bytevector-u8-set! used n 1)))))))
      (if (and current (not collision?))
          current
          (let scan ((n 0))
            (if (zero? (bytevector-u8-ref used n)) n (scan (1+ n))))))))

(define (assign-window-number! id group-or-tree)
  "Gives ID the smallest number not used by another window in GROUP-OR-TREE."
  (hash-set! %window-numbers id (choose-window-number id group-or-tree #f)))

(define (forget-window-number! id)
  "Removes the group-local selection number assigned to window ID."
  (hash-remove! %window-numbers id))

(define (ensure-unique-window-number! id group-or-tree)
  "Keeps ID's number if available in GROUP-OR-TREE, else assigns the first free one."
  (let ((n (hash-ref %window-numbers id)))
    (let ((chosen (choose-window-number id group-or-tree n)))
      (unless (eqv? n chosen)
        (hash-set! %window-numbers id chosen)))))

;; ensure-unique-window-number! for a sequence of windows entering GROUP
;; during one uninterrupted pass. (ENSURE! ID) numbers ID against GROUP's
;; windows plus every ID previously ensured with ADDING? true (the
;; default), which the caller adds to GROUP; nothing else may change
;; GROUP's membership or numbers until the pass ends. Multiplicities are
;; kept per number and per window, so IDs already in GROUP (or repeated)
;; exclude only themselves.
(define (window-number-ensurer group)
  (let ((numbers (make-hash-table)) (occurrences (make-hash-table)))
    (define (count! id delta)
      (hash-set! occurrences id (+ delta (hash-ref occurrences id 0)))
      (let ((n (hash-ref %window-numbers id)))
        (when n (hashv-set! numbers n (+ delta (hashv-ref numbers n 0))))))
    (for-each-group-id (lambda (id) (count! id 1)) group)
    (lambda* (id #:optional (adding? #t))
      (let* ((current (hash-ref %window-numbers id))
             (own (hash-ref occurrences id 0))
             (used? (lambda (n)
                      (> (- (hashv-ref numbers n 0) (if (eqv? n current) own 0))
                         0)))
             (chosen (if (and current (not (used? current)))
                         current
                         (let scan ((n 0)) (if (used? n) (scan (+ n 1)) n)))))
        ;; Move this window's occurrences to the chosen number, then
        ;; count the occurrence the caller is about to add.
        (count! id (- own))
        (unless (eqv? current chosen)
          (hash-set! %window-numbers id chosen))
        (count! id (+ own (if (and adding? (zero? own)) 1 0)))))))

;; (find (lambda (t) (remove-window-from-tree-in! t id)) TREES) for a
;; sequence of IDs during one uninterrupted pass, locating every window
;; once. Only the returned procedure may move windows out of TREES.
(define (window-remover trees)
  (let ((table (make-hash-table)))
    (for-each
     (lambda (tree)
       ;; id -> this tree's frames holding it, in reverse leaf order.
       (let ((frames (make-hash-table)))
         (for-each
          (lambda (frame)
            (for-each
             (lambda (id)
               (let ((seen (hash-ref frames id '())))
                 (unless (and (pair? seen) (eq? (car seen) frame))
                   (hash-set! frames id (cons frame seen)))))
             (frame-window-ids frame)))
          (frame-leaves tree))
         (hash-for-each
          (lambda (id seen)
            (hash-set! table id (cons (reverse seen) (hash-ref table id '()))))
          frames)))
     (reverse trees))
    (lambda (id)
      (let ((entries (hash-ref table id '())))
        (and (pair? entries)
             (begin
               (hash-set! table id (cdr entries))
               (for-each (lambda (frame)
                           (take-window-out! frame id)
                           (forget-placement! id))
                         (car entries))
               #t))))))

(define (window-id-by-number n)
  (find (lambda (id) (eqv? n (hash-ref %window-numbers id)))
        (all-window-ids)))

(define (select-window-by-number! n)
  "Jumps to the active group's window number N, wherever it lives."
  (let ((id (window-id-by-number n)))
    (if id
        (focus-window-by-id! id)
        (echo (format #f "no window ~a" n)))))

(define (pull-window-by-id! id)
  "Pulls window ID (of the active group) into the current frame."
  (cond
   ;; Pulling a float = unfloat it into the current frame.
   ((window-floating? id) (unfloat-window! id))
   (else
    (let ((f (frame-of-window id)))
      (when f
        (unless (eq? f %current-frame)
          (take-window-out! f id))
        (frame-add-window! %current-frame id)
        (sync-frames!))))))

(define (pull-window-by-number! n)
  "Pulls the active group's window number N into the current frame."
  (let ((id (window-id-by-number n)))
    (if id
        (pull-window-by-id! id)
        (echo (format #f "no window ~a" n)))))

(define (renumber-window! n)
  "Gives the focused window the number N. If another window of the group
holds N, the two swap (StumpWM renumber)."
  (let ((id (focused-window-id)))
    (when id
      (let ((holder (window-id-by-number n))
            (old (hash-ref %window-numbers id)))
        (when (and holder (not (equal? holder id)))
          (hash-set! %window-numbers holder old))
        (hash-set! %window-numbers id n)))))

(define (repack-window-numbers!)
  "Renumbers the active group's windows 0.. in current-number order."
  (let ((ids (sort (all-window-ids)
                   (lambda (a b) (< (or (window-number a) 999)
                                    (or (window-number b) 999))))))
    (let loop ((ids ids) (n 0))
      (unless (null? ids)
        (hash-set! %window-numbers (car ids) n)
        (loop (cdr ids) (+ n 1))))))

(define (echo-windows-string)
  "StumpWM's `windows` echo: \"0*Term  1-Editor  2 zen\" -- * marks the
current window, - the previous one (other-window!'s target)."
  (let ((cur (focused-window-id))
        (last (group-last-window %active-group))
        (ids (sort (all-window-ids)
                   (lambda (a b) (< (or (window-number a) 999)
                                    (or (window-number b) 999))))))
    (if (null? ids)
        "no windows"
        (string-join
         (map (lambda (id)
                (format #f "~a~a~a"
                        (or (window-number id) "?")
                        (cond ((equal? id cur) "*")
                              ((equal? id last) "-")
                              (else " "))
                        (window-title id)))
              ids)
         "  "))))

(define (select-frame-window! id frame)
  (select-fullscreen-focus! id)
  (clear-float-focus!)
  (set! %current-frame frame)
  (set-frame-current-window! frame id)
  (sync-frames!)
  #t)

(define (frame-with-id tree id)
  (find (lambda (frame) (memv id (frame-window-ids frame)))
        (frame-leaves tree)))

(define (focus-window-on-head! id head)
  ;; Switching heads synchronizes and runs user hooks. They may have
  ;; changed the group or replaced the tree, so resolve the frame anew.
  (focus-head! head)
  (let ((frame (frame-with-id %frame-tree id)))
    (and frame (select-frame-window! id frame))))

(define (focus-window-by-id! id)
  "Jumps to window ID wherever it lives in the active group -- switching
heads if needed: its frame becomes current and it is raised. A floating
window just gets float focus (and comes to the top of the float stack).
Returns #t when the jump happened (which includes a sync); #f when ID
could not be resolved in the active group (stale mirrors: a float
missing from the group's float list, or a tiled id on no known head or
frame), in which case nothing was synced and the caller decides whether
to run its own sync-frames!."
  (cond
   ((window-floating? id)
    (and (member id (group-floats %active-group))
         (begin
           (select-fullscreen-focus! id)
           (set-group-floats! %active-group
                              (cons id (delete id (group-floats %active-group))))
           (set! %focused-float id)
           (sync-frames!)
           #t)))
   ((frame-with-id %frame-tree id) => (lambda (f) (select-frame-window! id f)))
   ((saved-head-of-window id) => (lambda (head) (focus-window-on-head! id head)))
   (else #f)))

(define (frame-add-window! frame id)
  "Adds window ID to FRAME once and selects it, preserving existing order.
ID must be an exact nonnegative integer."
  (unless (and (exact-integer? id) (>= id 0))
    (error "window id must be an exact nonnegative integer" id))
  (unless (member id (frame-window-ids frame))
    (forget-head-return! id)
    (set-frame-window-ids! frame (append (frame-window-ids frame) (list id))))
  (set-frame-current-window! frame id))

;; A bulk frame-add-window! for one uninterrupted pass: (ADD! ID) records
;; an addition, (ADD!) installs the accumulated stack once. Nothing may
;; read FRAME's stack between the two. An invalid ID installs the
;; preceding additions before raising, as the sequential calls would.
(define (frame-window-adder frame)
  (let ((present #f) (added '()) (last #f))
    (define (install!)
      (when last
        (unless (null? added)
          (forget-head-returns! (id-set added))
          (set-frame-window-ids! frame (append (frame-window-ids frame)
                                               (reverse added))))
        (set-frame-current-window! frame last)
        (set! added '())
        (set! last #f)))
    (case-lambda
      (() (install!))
      ((id)
       (unless (and (exact-integer? id) (>= id 0))
         (install!)
         (error "window id must be an exact nonnegative integer" id))
       (unless present (set! present (id-set (frame-window-ids frame))))
       (unless (hash-ref present id)
         (hash-set! present id #t)
         (set! added (cons id added)))
       (set! last id)))))

;; Removes ID from every frame of TREE it appears in (there should be at
;; most one). Returns #t if it was found and removed. Generic over any
;; tree so (minde groups) can search hidden groups' trees too.
(define (remove-window-from-tree-in! tree id)
  "Removes ID from TREE and returns whether it was present."
  (let ((found #f))
    (for-each
     (lambda (frame)
       (when (member id (frame-window-ids frame))
         (set! found #t)
         (take-window-out! frame id)
         (forget-placement! id)))
     (frame-leaves tree))
    found))

;; Removes ID from the active group's trees (any head). Returns #t if
;; found, in which case the active group is re-synced.
(define (remove-window-from-active-tree! id)
  "Removes ID from any active-group head tree, synchronizing on success."
  (let ((found (any (lambda (t) (remove-window-from-tree-in! t id))
                    (group-all-trees %active-group))))
    (when found (sync-frames!))
    found))

(define (current-frame-window)
  "Returns the current frame's selected window identifier, or #f."
  (frame-current-window %current-frame))

;; The live current frame itself -- for callers ((minde groups)'
;; window moves, init.scm's frame-windowlist) that must target it;
;; the active group's group-current-frame field can be stale between
;; flushes.
(define (current-frame)
  "Returns the live current frame record."
  %current-frame)

(define (current-frame-window-ids)
  "Returns the window identifiers assigned to the live current frame."
  (frame-window-ids %current-frame))

;; ---------------------------------------------------------------------
;; Floating windows (StumpWM float-this / unfloat-this / gnew-float).
;; A floated window leaves the frame tree entirely: it keeps arbitrary
;; geometry in %floating, renders above the tiling (place-floats!
;; re-raises after every sync), and can be moved/resized with
;; super+drag (Rust reports the result via handle-window-move!).
;; ---------------------------------------------------------------------

;; id -> (x y w h), the authoritative float geometry.
(define %floating (make-hash-table))

;; The float that currently has keyboard focus, or #f when focus is in
;; the frame tree. Checked against the active group's float list, so a
;; stale id (unmapped, moved to another group) falls back to the frames.
(define %focused-float #f)

(define (window-floating? id)
  "Returns true when window ID has managed floating geometry."
  (and (hash-ref %floating id) #t))

(define (float-geometry id)
  "Returns floating window ID's (x y width height), or #f."
  (hash-ref %floating id))

(define (set-float-geometry! id rect)
  "Overrides a float's remembered (x y w h) -- desktop restore; callers
sync."
  (when (hash-ref %floating id)
    (hash-set! %floating id rect)
    (note-policy-change!)))

(define (focused-window-id)
  "The effective focus: the selection retained while fullscreen is shown,
otherwise the active group's focused float or current frame's selected window."
  (let ((full (hashq-ref %group-fullscreens %active-group)))
    (cond
     ((and full (fullscreen-shown? full))
      (let ((focus (fullscreen-focus full)))
        (if (or (not focus) (group-owns-window? %active-group focus))
            focus
            (fullscreen-id full))))
     ((and %focused-float (member %focused-float (group-floats %active-group)))
      %focused-float)
     (else (current-frame-window)))))

(define (select-fullscreen-focus! id)
  ;; Selecting the fullscreen window explicitly may activate a previously
  ;; unfocused requester. New windows mapped behind it still preserve focus.
  (let ((full (hashq-ref %group-fullscreens %active-group)))
    (when (and full (equal? id (fullscreen-id full)))
      (set-fullscreen-focus! full id))))

(define (clear-float-focus!)
  (set! %focused-float #f))

;; Default float rect: centered over the current frame at 2/3 size.
(define (default-float-rect)
  (let* ((r (frame-display-rect %current-frame))
         (w (max 100 (quotient (* 2 (caddr r)) 3)))
         (h (max 80 (quotient (* 2 (cadddr r)) 3))))
    (list (+ (car r) (quotient (- (caddr r) w) 2))
          (+ (cadr r) (quotient (- (cadddr r) h) 2))
          w h)))

;; Dialog detection and placement.  Rust reports ((parent . id|#f)
;; (type . normal|dialog|utility|splash|other) (size . (w . h)|#f)) through
;; wm-window-hints, from xdg parent / xdg-dialog on native Wayland and from
;; WM_TRANSIENT_FOR / _NET_WM_WINDOW_TYPE on XWayland.
(define (window-hints id)
  (and id (rust-call-if-bound 'wm-window-hints id)))

(define (window-dialog? id)
  "True when window ID is a dialog: it has a parent window (transient), is an
xdg-dialog, or has the X11 window type DIALOG, UTILITY or SPLASH."
  (let ((hints (window-hints id)))
    (and hints
         (or (and (assq-ref hints 'parent) #t)
             (and (memq (assq-ref hints 'type) '(dialog utility splash)) #t)))))

(define (visible-parent-rect parent)
  ;; PARENT's (x y w h) when it is visible in the active group, else #f.
  (and parent
       (group-owns-window? %active-group parent)
       (let ((r (or (float-geometry parent)
                    (rust-call-if-bound 'wm-window-geometry parent))))
         (and (list? r) (= (length r) 4)
              (let ((cx (+ (car r) (quotient (caddr r) 2)))
                    (cy (+ (cadr r) (quotient (cadddr r) 2))))
                (any (lambda (h)
                       (and (>= cx (list-ref h 1))
                            (< cx (+ (list-ref h 1) (list-ref h 3)))
                            (>= cy (list-ref h 2))
                            (< cy (+ (list-ref h 2) (list-ref h 4)))))
                     (heads)))
              r))))

(define (dialog-float-rect id)
  "Float rectangle for dialog ID: the client's own size when it reports one
(else the default float size), centered over its parent window when that is
visible in the active group (else over the current frame), and kept inside
the current head."
  (let* ((hints (window-hints id))
         (size (and hints (assq-ref hints 'size)))
         (dflt (default-float-rect))
         (hx (head-rect-x)) (hy (head-rect-y))
         (hw (head-rect-w)) (hh (head-rect-h))
         (w (min hw (if size (max 1 (car size)) (caddr dflt))))
         (h (min hh (if size (max 1 (cdr size)) (cadddr dflt))))
         (anchor (or (visible-parent-rect (and hints (assq-ref hints 'parent)))
                     (frame-display-rect %current-frame)))
         (x (+ (car anchor) (quotient (- (caddr anchor) w) 2)))
         (y (+ (cadr anchor) (quotient (- (cadddr anchor) h) 2))))
    (list (max hx (min x (- (+ hx hw) w)))
          (max hy (min y (- (+ hy hh) h)))
          w h)))

(define (new-float-rect id)
  "Initial float rectangle for newly mapped window ID."
  (if (window-dialog? id) (dialog-float-rect id) (default-float-rect)))

(define (add-float! g id rect)
  "Registers ID as a float of G at RECT (bookkeeping + the Rust flag;
callers sync)."
  (hash-set! %floating id rect)
  (set-group-floats! g (cons id (delete id (group-floats g))))
  (rust-call 'wm-set-floating id #t))

(define (remove-float! g id)
  "Drops ID from G's float list and the geometry table (and the Rust
flag). Returns #t if it was floating there. Callers re-add it to a
frame and/or sync as appropriate."
  (and (member id (group-floats g))
       (begin
         (set-group-floats! g (delete id (group-floats g)))
         (hash-remove! %floating id)
         (forget-placement! id)
         (rust-call 'wm-set-floating id #f)
         (when (equal? %focused-float id) (set! %focused-float #f))
         #t)))

(define* (float-window! id #:optional (rect #f))
  "Takes ID out of the active group's frame trees and floats it."
  (unless (window-floating? id)
    (clear-unmaximized! id) ; floating supersedes the unmaximize rect
    (let ((r (or rect (default-float-rect))))
      (any (lambda (t) (remove-window-from-tree-in! t id))
           (group-all-trees %active-group))
      (add-float! %active-group id r)
      (set! %focused-float id)
      (sync-frames!))))

(define (unfloat-window! id)
  "Puts floating window ID back into the current frame."
  (when (remove-float! %active-group id)
    (frame-add-window! %current-frame id)
    (sync-frames!)))

(define (float-this!)
  "Toggles floating on the focused window (StumpWM float-this /
unfloat-this collapsed into one command)."
  (let ((id (focused-window-id)))
    (cond
     ((not id) (echo "no window"))
     ((window-floating? id)
      (unfloat-window! id)
      (echo (format #f "unfloated ~a" (window-title id))))
     (else
      (float-window! id)
      (echo (format #f "floated ~a" (window-title id)))))))

(define (place-floats!)
  "Places and raises the active group's floats, bottom of the stacking
order first so the head of the floats list ends up on top. Called at
the end of every sync (after the focus step, whose raise would
otherwise put a tiled window above the floats)."
  (for-each
   (lambda (id)
     (let ((r (hash-ref %floating id)))
       (when (and r (not (equal? id (fullscreen-window))))
         (rust-place-float! id (car r) (cadr r) (caddr r) (cadddr r))
         (native-raise-window id))))
   (reverse (group-floats %active-group))))

(define (update-floating-window-geometry! id x y w h)
  "Rust reports where a super+drag move/resize ended; keep %floating
authoritative and treat the dragged float as focused/topmost."
  ;; A dragged tiled window must snap back on the next sync.
  (note-policy-change!)
  (forget-placement! id)
  (when (window-floating? id)
    (hash-set! %floating id (list x y w h))
    (when (member id (group-floats %active-group))
      (set-group-floats! %active-group
                         (cons id (delete id (group-floats %active-group))))
      (set! %focused-float id))))

(define (flatten-floats!)
  "Unfloats every float of the active group into the current frame
(StumpWM flatten-floats)."
  (let ((ids (list-copy (group-floats %active-group))))
    (if (null? ids)
        (echo "no floats")
        (begin
          (let ((add! (frame-window-adder %current-frame)))
            (for-each
             (lambda (id)
               (when (remove-float! %active-group id)
                 (add! id)))
             ids)
            (add!))
          (sync-frames!)
          (echo (format #f "flattened ~a float(s)" (length ids)))))))

;; ---------------------------------------------------------------------
;; Always-on-top (StumpWM toggle-always-on-top): re-raised at the very
;; end of every sync, above the floats.
;; ---------------------------------------------------------------------

(define %ontop-windows '())

(define (ontop-windows)
  "Returns the window identifiers marked always-on-top."
  %ontop-windows)

(define (toggle-always-on-top!)
  "Toggles the focused window's always-on-top flag."
  (let ((id (focused-window-id)))
    (if (not id)
        (echo "no window")
        (begin
          (if (member id %ontop-windows)
              (begin (set! %ontop-windows (delete id %ontop-windows))
                     (echo (format #f "~a: no longer on top" (window-title id))))
              (begin (set! %ontop-windows (append %ontop-windows (list id)))
                     (echo (format #f "~a: always on top" (window-title id)))))
          (sync-frames!)))))

(define (clear-ontop! id)
  "Removes window ID's always-on-top state."
  (set! %ontop-windows (delete id %ontop-windows)))

(define (raise-ontop!)
  (when (pair? %ontop-windows)
    (if (null? (cdr %ontop-windows))
        (let ((id (car %ontop-windows)))
          (when (group-contains-id? %active-group id)
            (native-raise-window id)))
        (let ((wanted (make-hash-table)))
          ;; Snapshot membership before the first raise. Only the requested
          ;; IDs need table entries, even when the group has a deep stack.
          (for-each (lambda (id) (hash-set! wanted id 'pending)) %ontop-windows)
          (for-each-group-id
           (lambda (id)
             (when (eq? (hash-ref wanted id) 'pending)
               (hash-set! wanted id #t)))
           %active-group)
          (for-each
           (lambda (id)
             (when (eq? (hash-ref wanted id) #t) (native-raise-window id)))
           %ontop-windows)))))

;; ---------------------------------------------------------------------
;; Always-show (StumpWM toggle-always-show): a sticky window follows
;; every group switch -- (minde groups)' switch-to-group! moves the
;; listed windows into the target group before parking the old one.
;; ---------------------------------------------------------------------

(define %sticky-windows '())

(define (sticky-windows)
  "Returns the window identifiers configured to follow group switches."
  %sticky-windows)

(define (toggle-always-show!)
  "Toggles whether the focused window follows every group switch
(StumpWM toggle-always-show)."
  (let ((id (focused-window-id)))
    (if (not id)
        (echo "no window")
        (if (member id %sticky-windows)
            (begin (set! %sticky-windows (delete id %sticky-windows))
                   (echo (format #f "~a: no longer always shown" (window-title id))))
            (begin (set! %sticky-windows (append %sticky-windows (list id)))
                   (echo (format #f "~a: always shown" (window-title id))))))))

(define (clear-sticky! id)
  "Removes window ID's always-show state."
  (set! %sticky-windows (delete id %sticky-windows)))

;; ---------------------------------------------------------------------
;; Small StumpWM leftovers: rename window, send string, ratclick, idle
;; ---------------------------------------------------------------------

(define (rename-window! name)
  "Overrides the focused window's display title (StumpWM title)."
  (let ((id (focused-window-id)))
    (when (and id (not (string-null? name)))
      (hash-set! %renamed-windows id name)
      (sync-frames!)   ; status line shows the title
      (echo (format #f "renamed to ~a" name)))))

(define (window-send-string text)
  "Types TEXT into the focused window (StumpWM window-send-string)."
  (rust-call 'wm-send-string text))

(define (ratclick! button)
  "Synthesizes a pointer click at the current position (1=left 2=middle
3=right)."
  (rust-call 'wm-click button))

(define (idle-ms)
  "Monotonic milliseconds since input or session resume; counts from startup."
  (or (rust-call 'wm-idle-ms) 0))

;; ---------------------------------------------------------------------
;; Key synthesis + remapped keys (StumpWM send-raw-key / meta /
;; define-remapped-keys)
;; ---------------------------------------------------------------------

(define (parse-key-spec spec)
  "Splits a binding spec (\"C-M-x\", \"Down\") into (values mods-bitmask
keysym-name), using the same prefixes as init.scm's key-spec and the
modifier bits owned by (minde foundation keys)."
  (let loop ((s spec) (mods 0))
    (define (modifier name)
      (loop (substring s 2) (logior mods (key:modifier->bit name))))
    (cond
     ((string-prefix? "C-" s) (modifier 'ctrl))
     ((string-prefix? "M-" s) (modifier 'alt))
     ((string-prefix? "S-" s) (modifier 'shift))
     ((string-prefix? "s-" s) (modifier 'super))
     (else (values mods s)))))

(define (send-key spec)
  "Synthesizes one key press/release pair for SPEC (\"C-n\", \"Down\")
into the focused window (StumpWM meta / send-raw-key building block)."
  (let-values (((mods name) (parse-key-spec spec)))
    (rust-call 'wm-send-key mods name)))

(define (meta spec)
  "StumpWM meta: sends SPEC to the focused window."
  (send-key spec))

(define (send-escape)
  "Sends a literal Escape to the focused window (StumpWM send-escape)."
  (send-key "Escape"))

;; Per-application key translation (StumpWM define-remapped-keys): a
;; list of (app-id-regex (from-spec . to-spec) ...). Consulted by
;; init.scm's dispatch for keys that reach the focused client, so the
;; app-id regexes are compiled once here rather than per keystroke:
;; %remapped-keys holds (compiled-regexp (from . to) ...) entries.
(define %remapped-keys '())
(define %remapped-keys-on #t)

(define (define-remapped-keys! specs)
  "Replaces the remap table. SPECS: ((app-id-regex (from . to) ...) ...),
e.g. '((\"zen\" (\"C-n\" . \"Down\") (\"C-p\" . \"Up\")))."
  (set! %remapped-keys
        (map (lambda (entry) (cons (make-regexp (car entry)) (cdr entry)))
             specs))
  (echo (format #f "remapped keys: ~a app pattern(s)" (length specs))))

(define (unbind-remapped-keys!)
  "Drops all remap rules (StumpWM unbind-remapped-keys)."
  (set! %remapped-keys '()))

(define (toggle-remapped-keys!)
  "Toggles remapping on/off without forgetting the table; returns the
new state."
  (set! %remapped-keys-on (not %remapped-keys-on))
  %remapped-keys-on)

(define (remap-target spec)
  "The spec SPEC translates to for the focused window's app-id, or #f
(no matching rule, remapping toggled off, or nothing focused)."
  (and %remapped-keys-on
       (pair? %remapped-keys)
       (let ((id (focused-window-id)))
         (and id
              (let ((app (window-app-id id)))
                (and app
                     ;; Most keys have no translation: test the binding
                     ;; before running the app-id regexp.
                     (any (lambda (entry)
                            (let ((target (assoc-ref (cdr entry) spec)))
                              (and target (regexp-exec (car entry) app) target)))
                          %remapped-keys)))))))

(define (ratrelwarp dx dy)
  "Warps the pointer by a relative delta (StumpWM ratrelwarp)."
  (rust-call 'wm-warp-pointer-relative dx dy))

(define (show-window-properties!)
  "Echoes the focused window's properties (StumpWM show-window-properties
/ list-window-properties collapsed): id, title, class, number, geometry
source, and flags."
  (let ((id (focused-window-id)))
    (if (not id)
        (echo "no window")
        (echo (format #f "id: ~a~%title: ~a~%class: ~a~%number: ~a~%~a~a~a~a"
                      id (window-title id) (or (window-app-id id) "?")
                      (or (window-number id) "?")
                      (if (window-floating? id)
                          (let ((r (float-geometry id)))
                            (format #f "float: ~ax~a at ~a,~a"
                                    (caddr r) (cadddr r) (car r) (cadr r)))
                          "tiled")
                      (if (member id %marked-windows) ", marked" "")
                      (if (member id %ontop-windows) ", on top" "")
                      (if (member id %sticky-windows) ", always shown" ""))))))

(define (clamp-float-rect rect bounds)
  (let* ((w (min (caddr rect) (caddr bounds)))
         (h (min (cadddr rect) (cadddr bounds)))
         (x (max (car bounds) (min (car rect) (- (rect-right bounds) w))))
         (y (max (cadr bounds) (min (cadr rect) (- (rect-bottom bounds) h)))))
    (list x y w h)))

;; Preserve bounding-box clamping for floats spanning adjacent monitors.
;; If the result is invisible in a layout hole, fit it onto the real output
;; requiring the smallest movement; output ID breaks equal-distance ties.
(define (clamp-floats-to-heads! heads)
  (unless (null? heads)
    ;; Head bounds are built on the first float; most layouts have none.
    (let ((bounds #f) (union #f))
      (hash-for-each
       (lambda (id r)
         (define (distance rect)
           (+ (expt (- (car rect) (car r)) 2) (expt (- (cadr rect) (cadr r)) 2)))
         (unless bounds
           (set! bounds (map cdr (sort heads (lambda (a b) (< (car a) (car b))))))
           (set! union (rect-union bounds)))
         (let ((candidate (clamp-float-rect r union)))
           (hash-set!
            %floating id
            (if (any (lambda (head)
                       (and (> (rect-overlap (car candidate) (rect-right candidate)
                                             (car head) (rect-right head)) 0)
                            (> (rect-overlap (cadr candidate) (rect-bottom candidate)
                                             (cadr head) (rect-bottom head)) 0)))
                     bounds)
                candidate
                (fold (lambda (head best)
                        (let ((rect (clamp-float-rect r head)))
                          (if (< (distance rect) (distance best)) rect best)))
                      (clamp-float-rect r (car bounds)) (cdr bounds))))))
       %floating))))

;; ---------------------------------------------------------------------
;; Splitting / removing
;; ---------------------------------------------------------------------

(define (split-current-frame! orientation)
  (let* ((f %current-frame)
         (x (frame-x f)) (y (frame-y f)) (w (frame-w f)) (h (frame-h f))
         (ids (frame-window-ids f))
         (cur (frame-current-window f)))
    (let-values (((ax ay aw ah bx by bw bh)
                  (if (eq? orientation 'horizontal)
                      ;; side by side: split width
                      (let ((half (quotient w 2)))
                        (values x y half h (+ x half) y (- w half) h))
                      ;; stacked: split height
                      (let ((half (quotient h 2)))
                        (values x y w half x (+ y half) w (- h half))))))
      (let ((frame-a (make-frame ax ay aw ah ids cur))
            (frame-b (make-frame bx by bw bh '() #f)))
        (let ((new-split (make-split orientation 1/2 frame-a frame-b)))
          (if (eq? f %frame-tree)
              (set! %frame-tree new-split)
              (let-values (((parent side) (find-parent %frame-tree f)))
                (if (eq? side 'a)
                    (set-split-child-a! parent new-split)
                    (set-split-child-b! parent new-split))
                (invalidate-frame-leaves-cache!)))
          (set! %current-frame frame-a))))))

(define (split-frame-horizontal!)
  "Splits the current frame into two side-by-side frames (a vertical
dividing line). The current window (if any) stays in the left frame, which
becomes the new current frame."
  (split-current-frame! 'horizontal)
  (sync-frames!))

(define (split-frame-vertical!)
  "Splits the current frame into two stacked frames (a horizontal dividing
line, StumpWM's \"vsplit\"). The current window (if any) stays in the top
frame, which becomes the new current frame."
  (split-current-frame! 'vertical)
  (sync-frames!))

(define (remove-split!)
  "Removes the current frame; its sibling absorbs the freed space and
becomes current. Any windows the removed frame held are handed to the
surviving sibling (into its first leaf, if the sibling is itself a
subtree) so removing a frame never drops a window. A no-op if the current
frame is the whole tree (nothing to remove)."
  (let-values (((parent side) (find-parent %frame-tree %current-frame)))
    (when parent
      (let* ((removed %current-frame)
             (removed-ids (frame-window-ids removed))
             (sibling (if (eq? side 'a) (split-child-b parent) (split-child-a parent)))
             (rect (subtree-rect parent))
             (gx (car rect)) (gy (cadr rect))
             (gw (caddr rect)) (gh (cadddr rect))
             ;; Sibling (which may itself be a subtree) absorbs the
             ;; parent's whole rectangle, preserving any internal splits'
             ;; proportions; the removed frame's windows land in whichever
             ;; leaf of the sibling ends up first.
             (target-leaf
              (begin
                (if (frame-node? sibling)
                    (begin
                      (set-frame-x! sibling gx) (set-frame-y! sibling gy)
                      (set-frame-w! sibling gw) (set-frame-h! sibling gh))
                    (resize-subtree! sibling gx gy gw gh))
                (car (frame-leaves sibling)))))
        (set-frame-window-ids! target-leaf (append (frame-window-ids target-leaf) removed-ids))
        (unless (frame-current-window target-leaf)
          (set-frame-current-window!
           target-leaf
           (if (null? (frame-window-ids target-leaf)) #f (car (frame-window-ids target-leaf)))))
        (if (eq? parent %frame-tree)
            (set! %frame-tree sibling)
            (let-values (((gp gs) (find-parent %frame-tree parent)))
              (if (eq? gs 'a)
                  (set-split-child-a! gp sibling)
                  (set-split-child-b! gp sibling))
              (invalidate-frame-leaves-cache!)))
        (set! %current-frame (car (frame-leaves sibling))))))
  (sync-frames!))

;; The pixel rectangle (x y w h) currently occupied by an entire subtree
;; (leaf or split), i.e. the union of its leaves' rectangles.
(define (subtree-rect node)
  (if (frame-node? node)
      (list (frame-x node) (frame-y node) (frame-w node) (frame-h node))
      (let* ((leaves (frame-leaves node))
             (x0 (apply min (map frame-x leaves)))
             (y0 (apply min (map frame-y leaves)))
             (x1 (apply max (map (lambda (f) (+ (frame-x f) (frame-w f))) leaves)))
             (y1 (apply max (map (lambda (f) (+ (frame-y f) (frame-h f))) leaves))))
        (list x0 y0 (- x1 x0) (- y1 y0)))))

;; Re-stretches a subtree (leaf or split) to occupy exactly the given
;; rectangle, preserving each split's ratio and orientation.
(define (resize-subtree! node x y w h)
  (if (frame-node? node)
      (begin
        (set-frame-x! node x) (set-frame-y! node y)
        (set-frame-w! node w) (set-frame-h! node h))
      (let ((ratio (split-ratio node)))
        (if (eq? (split-orientation node) 'horizontal)
            (let ((aw (inexact->exact (round (* w ratio)))))
              (resize-subtree! (split-child-a node) x y aw h)
              (resize-subtree! (split-child-b node) (+ x aw) y (- w aw) h))
            (let ((ah (inexact->exact (round (* h ratio)))))
              (resize-subtree! (split-child-a node) x y w ah)
              (resize-subtree! (split-child-b node) x (+ y ah) w (- h ah)))))))

;; ---------------------------------------------------------------------
;; Resizing (iresize) and balancing
;; ---------------------------------------------------------------------

;; The nearest ancestor <split> of NODE with the given orientation, or #f.
(define (find-oriented-ancestor node orientation)
  (let walk ((tree %frame-tree) (nearest #f))
    (cond ((eq? tree node) nearest)
          ((frame-node? tree) #f)
          (else
           (let ((nearest (if (eq? orientation (split-orientation tree))
                              tree nearest)))
             (or (walk (split-child-a tree) nearest)
                 (walk (split-child-b tree) nearest)))))))

(define (resize-frame! dir step)
  "Moves the divider of the nearest split in direction DIR ('left 'right
'up 'down) by STEP pixels: right/down push the divider right/down,
left/up pull it left/up. A no-op when no split of that orientation
encloses the current frame. Ratio is clamped to [1/10, 9/10]."
  (let* ((orientation (if (memq dir '(left right)) 'horizontal 'vertical))
         (split (find-oriented-ancestor %current-frame orientation)))
    (when split
      (let* ((rect (subtree-rect split))
             (span (if (eq? orientation 'horizontal) (caddr rect) (cadddr rect)))
             (delta (* (/ step span) (if (memq dir '(right down)) 1 -1)))
             (ratio (min 9/10 (max 1/10 (+ (split-ratio split) delta)))))
        (set-split-ratio! split ratio)
        (apply resize-subtree! split rect)
        (sync-frames!)))))

;; A voice step changes the selected leaf's width, independently of
;; which side of the nearest horizontal split it occupies. Use its actual
;; integer width. Odd initial splits need not equal round(span * ratio).
(define %width-step 32)

(define (frame-width-plan wanted)
  ;; Return the exact achievable width and a deferred commit, or #f.
  ;; Plan the entire subtree first. Do not disturb vertical divisions or
  ;; apply a partial change if a deeply nested sibling would disappear.
  (let ((split (find-oriented-ancestor %current-frame 'horizontal)))
    (and split
         (let* ((rect (subtree-rect split)) (span (caddr rect))
                (left? (memq %current-frame (frame-leaves (split-child-a split))))
                (old (frame-w %current-frame))
                (limit (max 1 (round (/ span 10))))
                (width (or wanted (min (- span limit) (+ old %width-step))))
                (divider (if left? width (- span width)))
                (updates '()))
           (define (plan node x w)
             (cond
              ((not (positive? w)) #f)
              ((frame-node? node)
               (set! updates (cons (list node x w) updates)) #t)
              ((eq? (split-orientation node) 'vertical)
               (and (plan (split-child-a node) x w) (plan (split-child-b node) x w)))
              (else
               (let ((a (inexact->exact (round (* w (split-ratio node))))))
                 (and (plan (split-child-a node) x a)
                      (plan (split-child-b node) (+ x a) (- w a)))))))
           (and (<= limit old (- span limit)) (<= limit width (- span limit))
                (<= 1 (abs (- width old)) %width-step)
                (plan (split-child-a split) (car rect) divider)
                (plan (split-child-b split) (+ (car rect) divider) (- span divider))
                (cons width
                      (lambda ()
                        (set-split-ratio! split (min 9/10 (max 1/10 (/ divider span))))
                        (for-each (lambda (update)
                                    (set-frame-x! (car update) (cadr update))
                                    (set-frame-w! (car update) (caddr update)))
                                  updates)
                        (sync-frames!))))))))

(define (balance-frames!)
  "Resets every split's ratio so all leaf frames get equal shares
(weighted by leaf count on each side), StumpWM's balance-frames."
  (let balance! ((node %frame-tree))
    (if (frame-node? node)
        1
        (let* ((left (balance! (split-child-a node)))
               (total (+ left (balance! (split-child-b node)))))
          (set-split-ratio! node (/ left total))
          total)))
  (resize-subtree! %frame-tree (head-rect-x) (head-rect-y)
                   (head-rect-w) (head-rect-h))
  (sync-frames!))

;; ---------------------------------------------------------------------
;; Layout specs: a pure-sexp mirror of the tree, for presets and
;; save/restore. Grammar: 'leaf | (hsplit RATIO SPEC SPEC) | (vsplit ...)
;; where hsplit puts its children side by side (like
;; split-frame-horizontal!) and RATIO is child-a's share.
;; ---------------------------------------------------------------------

(define (valid-layout-spec? spec)
  "Recognizes finite layout trees with real split ratios strictly between 0 and 1."
  (define (valid? node state)
    (cond
     ((eq? node 'leaf) #t)
     ((not (and (list? node) (= (length node) 4))) #f)
     (else
      (case (hashq-ref state node)
        ((done) #t)
        ((active) #f)
        (else
         (hashq-set! state node 'active)
         (and (memq (car node) '(hsplit vsplit))
              (real? (cadr node)) (< 0 (cadr node) 1)
              (valid? (caddr node) state)
              (valid? (cadddr node) state)
              (begin (hashq-set! state node 'done) #t)))))))
  (or (eq? spec 'leaf) (valid? spec (make-hash-table))))

(define (spec->tree spec)
  (unless (valid-layout-spec? spec) (error "bad layout spec" spec))
  (let build ((node spec))
    (if (eq? node 'leaf)
        (make-frame 0 0 100 100 '() #f)
        (make-split (if (eq? (car node) 'hsplit) 'horizontal 'vertical)
                    (cadr node) (build (caddr node)) (build (cadddr node))))))

(define* (prepare-layout spec priority #:optional (floats '()))
  "Build a detached tree and its set of assigned IDs. PRIORITY names the
windows to place first, in order. FLOATS are explicitly selected for tiling
on confirmation. Never mutate the active or parked trees."
  (let* ((tree (spec->tree spec))
         (leaves (frame-leaves tree))
         (ids (append floats (tree-window-ids %frame-tree)))
         (first (filter (lambda (id) (memv id ids)) priority))
         (ordered (if (null? first) ids
                      (append first (remove (lambda (id) (memv id first)) ids)))))
    (resize-subtree! tree (head-rect-x) (head-rect-y)
                     (head-rect-w) (head-rect-h))
    (let ((seen (make-hash-table)))
      ;; The new frames are private until the whole redistribution is
      ;; complete. Build each stack backwards using a wrapping leaf cursor.
      (let loop ((ids ordered) (cursor leaves))
        (unless (null? ids)
          (let ((id (car ids)) (f (car cursor)))
            (unless (and (exact-integer? id) (>= id 0))
              (error "window id must be an exact nonnegative integer" id))
            (set-frame-window-ids! f (cons id (frame-window-ids f)))
            (loop (cdr ids) (if (null? (cdr cursor)) leaves (cdr cursor))))))
      (for-each
       (lambda (f)
         ;; A duplicate is suppressed only within the same leaf.
         (let ((ids (filter! (lambda (id)
                               (and (not (eq? (hashv-ref seen id) f))
                                    (begin (hashv-set! seen id f) #t)))
                             (reverse! (frame-window-ids f)))))
           (set-frame-window-ids! f ids)
           (unless (null? ids) (set-frame-current-window! f (car ids)))))
       leaves)
      (cons tree seen))))

(define (install-layout! plan)
  ;; Explicit placements cancel return to an unplugged head. Only committing
  ;; the tree is allowed to discard those saved assignments.
  (let ((seen (cdr plan)))
    (hash-for-each
     (lambda (g table)
       (hash-for-each
        (lambda (hid saved)
          (set-cdr! saved (remove (lambda (id) (hashv-ref seen id)) (cdr saved))))
        table))
     %parked-heads)
    (set! %frame-tree (car plan))
    (set! %current-frame (car (frame-leaves %frame-tree)))
    (sync-frames!)))

(define (apply-layout-spec! spec)
  "Replaces the current head's frame tree with one built from SPEC, sized
to its usable area. Its tiled windows are redistributed: the current
window into the first leaf, the rest round-robin over all leaves.
Floating windows and other heads' trees are left unchanged."
  (install-layout! (prepare-layout spec (list (current-frame-window)))))

(define (tree-spec tree)
  "TREE as a layout spec; ratios are derived from the actual pixel
rectangles so manual resizes survive a dump/apply round-trip."
  (define (walk node)
    (if (frame-node? node)
        (let ((x (frame-x node)) (y (frame-y node)))
          (values 'leaf x y (+ x (frame-w node)) (+ y (frame-h node))))
        (let-values (((a ax ay ar ab) (walk (split-child-a node)))
                     ((b bx by br bb) (walk (split-child-b node))))
          (let ((x (min ax bx)) (y (min ay by))
                (right (max ar br)) (bottom (max ab bb)))
            (values (if (eq? (split-orientation node) 'horizontal)
                        (list 'hsplit (/ (- ar ax) (- right x)) a b)
                        (list 'vsplit (/ (- ab ay) (- bottom y)) a b))
                    x y right bottom)))))
  (let-values (((spec x y right bottom) (walk tree))) spec))

(define (dump-layout-spec)
  "The active group's live tree as a layout spec."
  (tree-spec %frame-tree))

;; ---------------------------------------------------------------------
;; Frame dumps with windows (StumpWM dump-desktop / expose): a layout
;; spec plus which windows sat in which leaf. Shared by expose! and
;; (minde groups)' dump-desktop.
;; ---------------------------------------------------------------------

(define (dump-tree tree cur-frame)
  (let ((leaves (frame-leaves tree)))
    (list (tree-spec tree)
          (map (lambda (f) (list-copy (frame-window-ids f))) leaves)
          (map frame-current-window leaves)
          (or (list-index (lambda (f) (eq? f cur-frame)) leaves) 0))))

(define (dump-frames)
  "Snapshot of the live tree: (spec leaf-window-lists leaf-currents
current-frame-index)."
  (dump-tree %frame-tree %current-frame))

(define (dump-group-frames g)
  "Returns a dump-frames snapshot for group G."
  (if (eq? g %active-group)
      (dump-frames)
      (dump-tree (group-tree g) (group-current-frame g))))

;; Rebuild the requested stacks in dump order. LIVE may contain repeated
;; IDs: only membership comes from the table, never the order or count.
(define* (build-tree-from-dump dump live #:optional (rect (current-head-rect)))
  (let* ((tree (spec->tree (car dump)))
         (leaves (frame-leaves tree))
         (membership (make-hash-table)))
    (apply resize-subtree! tree rect)
    (for-each (lambda (id) (hash-set! membership id 'live)) live)
    (let loop ((fs leaves) (lists (cadr dump)) (currents (caddr dump)))
      (unless (null? fs)
        (let* ((f (car fs))
               (cur (and (pair? currents) (car currents)))
               (keep (if (null? lists) '()
                         (filter (lambda (id)
                                   (and (hash-ref membership id)
                                        (begin (hash-set! membership id 'placed) #t)))
                                 (car lists)))))
          (set-frame-window-ids! f keep)
          (set-frame-current-window! f (if (and cur (member cur keep)) cur
                                           (and (pair? keep) (car keep))))
          (loop (cdr fs) (if (pair? lists) (cdr lists) '())
                (if (pair? currents) (cdr currents) '())))))
    (let ((orphans (filter (lambda (id)
                             (and (eq? (hash-ref membership id) 'live)
                                  (not (window-floating? id))))
                           live))
          (f (car leaves)))
      (unless (null? orphans)
        (set-frame-window-ids! f (append (frame-window-ids f) orphans))
        (unless (frame-current-window f) (set-frame-current-window! f (car orphans)))))
    (values tree (list-ref leaves (min (cadddr dump) (- (length leaves) 1))))))

(define (restore-frames! dump)
  "Replaces the active tree with a dump-frames snapshot (stale window
ids dropped, new windows appended to the first leaf) and re-syncs."
  (call-with-values
      (lambda () (build-tree-from-dump dump (tree-window-ids %frame-tree)))
    (lambda (tree cur)
      (set! %frame-tree tree)
      (set! %current-frame cur)
      (sync-frames!))))

(define (restore-group-frames! g dump)
  "restore-frames! for any group: the active one goes through the live
globals; a hidden one just gets its record fields rebuilt (it is resized
and synced on activation)."
  (if (eq? g %active-group)
      (restore-frames! dump)
      (call-with-values
          (lambda () (build-tree-from-dump dump (tree-window-ids (group-tree g))))
        (lambda (tree cur)
          (set-group-tree! g tree)
          (set-group-current-frame! g cur)))))

(define (map-group-frame-trees! g proc)
  "Rebuilds every head tree of G from (PROC head-id frame-dump), keeping
each head's geometry. Does not switch groups, change heads or synchronize."
  (define (rebuild hid tree cur)
    (call-with-values
        (lambda () (build-tree-from-dump (proc hid (dump-tree tree cur))
                                        (tree-window-ids tree) (subtree-rect tree)))
      cons))
  (let* ((active? (eq? g %active-group))
         (loaded (rebuild (if active? %current-head-id (group-loaded-head g))
                          (if active? %frame-tree (group-tree g))
                          (if active? %current-frame (group-current-frame g))))
         (saved (hash-map->list
                 (lambda (hid pair) (cons hid (rebuild hid (car pair) (cdr pair))))
                 (group-heads g))))
    (for-each (lambda (entry) (hash-set! (group-heads g) (car entry) (cdr entry))) saved)
    (set-group-tree! g (car loaded))
    (set-group-current-frame! g (cdr loaded))
    (when active?
      (set! %frame-tree (car loaded))
      (set! %current-frame (cdr loaded)))))

;; ---------------------------------------------------------------------
;; Frame-number overlays (fselect / expose) + sibling
;; ---------------------------------------------------------------------

(define %frame-overlay-generation 0)
(define %frame-selection-cancel (lambda () #f))

(define (set-frame-selection-cancel! proc)
  "Installs the policy callback that cancels an armed selection keymap."
  (set! %frame-selection-cancel proc))

(define (cancel-frame-selection!)
  "Cancels modal selection before a group, head, geometry or lock change."
  (%frame-selection-cancel)
  ;; Direct callers of expose-enter! need the same restoration even when no
  ;; keymap was armed. The snapshot is always consumed in its owning context.
  (expose-pick! #f)
  (clear-frame-overlays!))

(define (frame-selection-labels count)
  "Returns COUNT unique, equal-width pick labels: 0-9, then a-z."
  (let ((width (string-length (number->string (max 0 (- count 1)) 36))))
    (map (lambda (n)
           (let ((label (number->string n 36)))
             (string-append (make-string (- width (string-length label)) #\0) label)))
         (iota count))))

(define* (show-frame-overlays! #:optional labels)
  "Draws leaf indices, or supplied LABELS in leaf order, near the top-left
corners. Returns a generation token for guarded clearing."
  (set! %frame-overlay-generation (+ %frame-overlay-generation 1))
  (rust-call 'wm-clear-overlays)
  (let* ((leaves (frame-leaves %frame-tree))
         (labels (or labels (map number->string (iota (length leaves))))))
    (for-each
     (lambda (leaf label)
      (let ((r (frame-display-rect leaf)))
        (rust-call 'wm-add-overlay (+ (car r) 8) (+ (cadr r) 8)
                   label)))
     (take leaves (length labels)) labels))
  %frame-overlay-generation)

(define* (clear-frame-overlays! #:optional generation)
  "Removes frame overlays, unless GENERATION names an older set of labels."
  (when (or (not generation) (= generation %frame-overlay-generation))
    (set! %frame-overlay-generation (+ %frame-overlay-generation 1))
    (rust-call 'wm-clear-overlays)))

(define (focus-frame-by-index! n)
  "Focuses leaf N in frame-leaves order (fselect target)."
  (let ((leaves (frame-leaves %frame-tree)))
    (if (< n (length leaves))
        (begin
          (clear-float-focus!)
          (set! %current-frame (list-ref leaves n))
          (sync-frames!))
        (echo (format #f "no frame ~a" n)))))

(define (focus-sibling-frame!)
  "Focuses the sibling of the current frame's split (StumpWM sibling)."
  (let-values (((parent side) (find-parent %frame-tree %current-frame)))
    (if (not parent)
        (echo "no sibling")
        (let ((sib (if (eq? side 'a)
                       (split-child-b parent)
                       (split-child-a parent))))
          (clear-float-focus!)
          (set! %current-frame (car (frame-leaves sib)))
          (sync-frames!)))))

;; ---------------------------------------------------------------------
;; Expose (StumpWM expose): temporarily tile every window of the head
;; one-per-frame in a numbered grid, pick one, restore the layout.
;; ---------------------------------------------------------------------

(define %expose-saved (make-weak-key-hash-table)) ; group -> head -> (dump . overlays)

(define (expose-heads)
  (or (hashq-ref %expose-saved %active-group)
      (let ((table (make-hash-table)))
        (hashq-set! %expose-saved %active-group table)
        table)))

(define (chain-spec orientation k)
  "Returns a layout spec containing K leaves split along ORIENTATION."
  (if (<= k 1)
      'leaf
      (list (if (eq? orientation 'horizontal) 'hsplit 'vsplit)
            (/ 1 k) 'leaf (chain-spec orientation (- k 1)))))

(define (grid-spec n)
  (let* ((cols (max 1 (inexact->exact (ceiling (sqrt n)))))
         (rows (max 1 (inexact->exact (ceiling (/ n cols))))))
    (let vloop ((r rows))
      (if (<= r 1)
          (chain-spec 'horizontal cols)
          (list 'vsplit (/ 1 r)
                (chain-spec 'horizontal cols)
                (vloop (- r 1)))))))

(define (expose-enter!)
  "Saves the live layout and tiles this head's windows one per frame in
a labeled grid. Returns the window count, or #f when there are no windows.
Repeated entry restores the previous snapshot first. Saved layouts belong
to their group and head. Callers arm the pick keymap."
  (expose-pick! #f)
  (let ((ids (tree-window-ids %frame-tree)))
    (if (null? ids)
        (begin (echo "no windows") #f)
        (begin
          (let* ((saved (cons (dump-frames) #f))
                 (table (expose-heads))
                 (hid %current-head-id)
                 (tree (spec->tree (grid-spec (length ids))))
                 (leaves (frame-leaves tree)))
            (resize-subtree! tree (head-rect-x) (head-rect-y)
                             (head-rect-w) (head-rect-h))
            (let loop ((ids ids) (ls leaves))
              (unless (null? ids)
                (set-frame-window-ids! (car ls) (list (car ids)))
                (set-frame-current-window! (car ls) (car ids))
                (loop (cdr ids) (cdr ls))))
            (set! %frame-tree tree)
            (set! %current-frame (car leaves))
            ;; Sync runs user focus hooks. Publish the snapshot first so a
            ;; hook that changes group/head can restore it before leaving.
            (hashv-set! table hid saved)
            (sync-frames!)
            (and (eq? saved (hashv-ref table hid))
                 (begin
                   (set-cdr! saved (show-frame-overlays! (frame-selection-labels (length ids))))
                   (length ids))))))))

(define (expose-pick! n)
  "Leaves expose mode: restores the saved layout, then focuses the
window that was shown in grid cell N (#f = just restore). Does nothing
without a snapshot for the current group and head."
  (let* ((table (hashq-ref %expose-saved %active-group))
         (saved (and table (hashv-ref table %current-head-id))))
    (when saved
      (let* ((leaves (frame-leaves %frame-tree))
             (id (and (exact-integer? n) (<= 0 n) (< n (length leaves))
                      (frame-current-window (list-ref leaves n)))))
        (hashv-remove! table %current-head-id)
        (clear-frame-overlays! (cdr saved))
        (restore-frames! (car saved))
        (when id (focus-window-by-id! id))))))

;; ---------------------------------------------------------------------
;; Unmaximize + gravity (StumpWM unmaximize / gravity): an unmaximized
;; window is shown at 2/3 of its frame, positioned by its gravity, but
;; stays a tiled window of that frame.
;; ---------------------------------------------------------------------

;; id -> gravity symbol, present iff the window is unmaximized.
(define %unmaximized (make-hash-table))

(define %gravities
  '(center top bottom left right
    top-left top-right bottom-left bottom-right))

(define (window-unmaximized? id)
  "Returns true when tiled window ID is using an unmaximized gravity."
  (and (hash-ref %unmaximized id) #t))

(define (clear-unmaximized! id)
  "Removes window ID's unmaximized gravity state."
  (hash-remove! %unmaximized id))

(define (unmaximized-placement id grav x y w h)
  (let* ((uw (max 100 (quotient (* 2 w) 3)))
         (uh (max 80 (quotient (* 2 h) 3)))
         (gx (cond ((memq grav '(left top-left bottom-left)) x)
                   ((memq grav '(right top-right bottom-right)) (- (+ x w) uw))
                   (else (+ x (quotient (- w uw) 2)))))
         (gy (cond ((memq grav '(top top-left top-right)) y)
                   ((memq grav '(bottom bottom-left bottom-right)) (- (+ y h) uh))
                   (else (+ y (quotient (- h uh) 2))))))
    (list id gx gy uw uh #f)))

(define (unmaximize!)
  "Toggles the focused tiled window between filling its frame and a 2/3
rect positioned by its gravity (StumpWM unmaximize)."
  (let ((id (focused-window-id)))
    (cond
     ((not id) (echo "no window"))
     ((window-floating? id) (echo "window is floating"))
     ((hash-ref %unmaximized id)
      (hash-remove! %unmaximized id)
      (sync-frames!)
      (echo (format #f "~a fills its frame again" (window-title id))))
     (else
      (hash-set! %unmaximized id 'center)
      (sync-frames!)
      (echo (format #f "~a unmaximized (gravity: center)" (window-title id)))))))

(define (set-window-gravity! grav)
  "Sets the focused unmaximized window's gravity (StumpWM gravity)."
  (let ((id (focused-window-id)))
    (cond
     ((not id) (echo "no window"))
     ((not (memq grav %gravities))
      (echo (format #f "unknown gravity ~a" grav)))
     ((not (hash-ref %unmaximized id))
      (echo "run (unmaximize!) before setting window gravity"))
     (else
      (hash-set! %unmaximized id grav)
      (sync-frames!)
      (echo (format #f "gravity: ~a" grav))))))

;; ---------------------------------------------------------------------
;; Focus cycling
;; ---------------------------------------------------------------------

(define (focus-next-frame!)
  "Cycles %current-frame to the next leaf frame in tree order."
  (clear-float-focus!)
  (let* ((leaves (frame-leaves %frame-tree))
         (n (length leaves))
         (idx (list-index (lambda (f) (eq? f %current-frame)) leaves)))
    (when (and idx (> n 1))
      (set! %current-frame (list-ref leaves (modulo (+ idx 1) n)))))
  (sync-frames!))

(define (focus-next-window-in-frame!)
  "Cycles the current window shown within the current frame ('other
window')."
  (clear-float-focus!)
  (let ((ids (frame-window-ids %current-frame))
        (cur (frame-current-window %current-frame)))
    (when (and (pair? ids) (or (pair? (cdr ids)) (not cur)))
      (let ((tail (memv cur ids)))
        (set-frame-current-window! %current-frame
                                   (if (and tail (pair? (cdr tail)))
                                       (cadr tail) (car ids))))))
  (sync-frames!))

;; All window ids in the active group, in frame order. This is the
;; "buffer list" that focus-next-window!/pull-hidden-next! cycle through.
(define (all-window-ids)
  "Returns all active-group window identifiers in frame then float order."
  (group-window-ids %active-group))

;; The leaf frame a window currently lives in (any head of the active
;; group), or #f.
(define (frame-of-window id)
  (find (lambda (f) (member id (frame-window-ids f)))
        (group-leaves %active-group)))

;; The head id whose tree holds window ID in the active group, or #f.
(define (head-of-window id)
  "Returns the active-group head containing tiled window ID, or #f."
  (if (frame-with-id %frame-tree id) %current-head-id (saved-head-of-window id)))

(define (saved-head-of-window id)
  (hash-fold (lambda (hid entry found)
               (or found (and (frame-with-id (car entry) id) hid)))
             #f (group-heads %active-group)))

;; Visit nonempty window stacks in all-window-ids order, stopping on
;; the first true result. Saved heads keep hash-map->list's ordering.
(define (any-window-stack proc)
  (define (visit head tree)
    (any (lambda (frame)
           (let ((ids (frame-window-ids frame)))
             (and (pair? ids) (proc head frame ids))))
         (frame-leaves tree)))
  (or (visit %current-head-id %frame-tree)
      (any (lambda (entry) (visit (car entry) (cdr entry)))
           (hash-map->list (lambda (hid pair) (cons hid (car pair)))
                           (group-heads %active-group)))
      (let ((floats (group-floats %active-group)))
        (and (pair? floats) (proc #f #f floats)))))

(define (cycle-window! forward?)
  (let ((current (focused-window-id))
        (first #f) (first-head #f) (first-frame #f)
        (prev #f) (prev-head #f) (prev-frame #f)
        (matched? #f) (locations #f))
    (define (choose id head frame)
      ;; Mirrored IDs select their first loaded-head frame even when the
      ;; cycling cursor landed on a later copy. The first stack already
      ;; has its IDs available without building a table for the common
      ;; single-stack case.
      (cond
       ((window-floating? id) (focus-window-by-id! id))
       ((and first-frame (eqv? first-head %current-head-id)
             (or (eq? frame first-frame) (memv id (frame-window-ids first-frame))))
        (select-frame-window! id first-frame))
       ((and locations (hashv-ref locations id))
        => (lambda (f) (select-frame-window! id f)))
       ((and frame (eqv? head %current-head-id)) (select-frame-window! id frame))
       ((and head (= 1 (hash-count (const #t) (group-heads %active-group))))
        (focus-window-on-head! id head))
       ;; More than one saved head can mirror an ID. Resolve its owner
       ;; in head-of-window order, which differs from cycling order.
       (else (focus-window-by-id! id))))
    (define (finish id head frame)
      (unless (choose id head frame) (sync-frames!))
      #t)
    (define (visit head frame ids)
      (unless first
        (set! first (car ids)) (set! first-head head) (set! first-frame frame))
      (let ((index? (and frame (eqv? head %current-head-id)
                         (not (eq? frame first-frame)))))
        (when (and index? (not locations)) (set! locations (make-hash-table)))
        (let loop ((rest ids))
          (and (pair? rest)
               (let ((id (car rest)))
                 (when index? (hashv-create-handle! locations id frame))
                 (cond
                  ((and forward? matched?) (finish id head frame))
                  ((and (not forward?) (not matched?) (eqv? id current) prev)
                   (finish prev prev-head prev-frame))
                  (else
                   (when (eqv? id current) (set! matched? #t))
                   (set! prev id) (set! prev-head head) (set! prev-frame frame)
                   (loop (cdr rest)))))))))
    (unless (or (any-window-stack visit)
                (and first (if forward? (finish first first-head first-frame)
                               (finish prev prev-head prev-frame))))
      (sync-frames!))))

(define (focus-next-window!)
  "StumpWM's `next`: cycles through ALL windows of the group (the way
emacs cycles buffers), not just the current frame's stack. Focus moves to
wherever the next window lives -- its frame becomes current and the window
is raised in it if it was hidden."
  (cycle-window! #t))

;; Windows not currently visible: everything that isn't its frame's
;; current window.
(define (hidden-window-ids)
  (append-map
   (lambda (f)
     (filter (lambda (id) (not (equal? id (frame-current-window f))))
             (frame-window-ids f)))
   (group-leaves %active-group)))

(define (pull-hidden-next!)
  "StumpWM's `pull` (pull-hidden-next): moves the next HIDDEN window of
the group into the current frame and shows it. Never steals a window that
is visible in another frame; a no-op when nothing is hidden."
  (let ((earlier-visible #f))
    (when (any-window-stack
           (lambda (head frame ids)
             (and frame
                  (let* ((shown (frame-current-window frame))
                         (id (find (lambda (id) (not (eqv? id shown))) ids)))
                    (if id
                        (begin
                          (take-window-out! (or (and earlier-visible
                                                     (hashv-ref earlier-visible id))
                                                frame)
                                            id)
                          (frame-add-window! %current-frame id)
                          #t)
                        (begin
                          ;; A mirrored hidden ID may be visible in an
                          ;; earlier frame. Preserve first-owner selection.
                          (unless earlier-visible (set! earlier-visible (make-hash-table)))
                          (hashv-create-handle! earlier-visible shown frame)
                          #f))))))
      (sync-frames!))))

(define (pull-window-from-other-frame!)
  "Finds the next window (round-robin, starting just after the current
frame) not already in the current frame, and moves it into the current
frame as its new current window. A no-op if there is only one frame or no
other frame holds any window. A cleared source contributes its first
hidden window, leaving the remaining windows hidden."
  (let* ((leaves (frame-leaves %frame-tree))
         (here (memq %current-frame leaves)))
    (define (occupied? frame) (pair? (frame-window-ids frame)))
    (when here
      (let ((candidate
             (or (find occupied? (cdr here))
                 (let loop ((rest leaves))
                   (and (not (eq? rest here))
                        (if (occupied? (car rest)) (car rest)
                            (loop (cdr rest))))))))
        (when candidate
          (let ((id (or (frame-current-window candidate)
                        (car (frame-window-ids candidate)))))
            (take-window-out! candidate id)
            (frame-add-window! %current-frame id))))))
  (sync-frames!))

(define (focus-previous-frame!)
  "Cycles %current-frame to the previous leaf frame in tree order."
  (clear-float-focus!)
  (let* ((leaves (frame-leaves %frame-tree))
         (n (length leaves))
         (idx (list-index (lambda (f) (eq? f %current-frame)) leaves)))
    (when (and idx (> n 1))
      (set! %current-frame (list-ref leaves (modulo (- idx 1) n)))))
  (sync-frames!))

(define (focus-previous-window-in-frame!)
  "Cycles the current frame's shown window backwards."
  (clear-float-focus!)
  (let ((ids (frame-window-ids %current-frame))
        (cur (frame-current-window %current-frame)))
    (when (and (pair? ids) (or (pair? (cdr ids)) (not cur)))
      (set-frame-current-window!
       %current-frame
       (if (eqv? cur (car ids)) (last ids)
           (let loop ((rest (cdr ids)) (previous (car ids)))
             (cond ((null? rest) previous)
                   ((eqv? cur (car rest)) previous)
                   (else (loop (cdr rest) (car rest)))))))))
  (sync-frames!))

(define (focus-previous-window!)
  "StumpWM's `prev`: focus-next-window! backwards through the group."
  (cycle-window! #f))

(define (pull-hidden-previous!)
  "StumpWM's pull-hidden-previous: like pull-hidden-next! but takes the
last hidden window instead of the first."
  (let ((hidden (hidden-window-ids)))
    (unless (null? hidden)
      (let* ((id (last hidden))
             (f (frame-of-window id)))
        (take-window-out! f id)
        (frame-add-window! %current-frame id)
        (sync-frames!)))))

;; ---------------------------------------------------------------------
;; Window marks (StumpWM mark / pull-marked): tag several windows, then
;; pull them all into the current frame at once.
;; ---------------------------------------------------------------------

(define %marked-windows '())

(define (marked-windows)
  "Returns the identifiers of currently marked windows."
  %marked-windows)

(define (mark-window-toggle!)
  "Toggles the mark on the current window and echoes the result."
  (let ((id (focused-window-id)))
    (when id
      (if (member id %marked-windows)
          (begin (set! %marked-windows (delete id %marked-windows))
                 (echo (format #f "unmarked ~a" (window-title id))))
          (begin (set! %marked-windows (cons id %marked-windows))
                 (echo (format #f "marked ~a" (window-title id))))))))

(define (clear-marks!)
  "Clears every window mark and reports the change."
  (set! %marked-windows '())
  (echo "marks cleared"))

(define (unmark-window! id)
  "Removes the mark from window ID."
  (set! %marked-windows (delete id %marked-windows)))

(define (pull-marked!)
  "Pulls every marked window of the active group into the current frame
and clears the marks."
  (let* ((resident (id-set (all-window-ids)))
         (here (filter (lambda (id) (hash-ref resident id)) %marked-windows)))
    (if (null? here)
        (echo "no marked windows")
        ;; One uninterrupted pass: locate every window once and append to
        ;; the current frame in one update.
        (let ((locations (make-hash-table))
              (add! (frame-window-adder %current-frame)))
          (for-each
           (lambda (frame)
             (for-each (lambda (id)
                         (unless (hash-ref locations id)
                           (hash-set! locations id frame)))
                       (frame-window-ids frame)))
           (group-leaves %active-group))
          (for-each
           (lambda (id)
             (if (window-floating? id)
                 ;; Pulling a marked float = unfloat into the frame.
                 (when (remove-float! %active-group id)
                   (add! id))
                 (let ((f (hash-ref locations id)))
                   (unless (eq? f %current-frame)
                     (take-window-out! f id)
                     (hash-set! locations id %current-frame)
                     (add! id)))))
           (reverse here))
          (add!)
          (set! %marked-windows
                (remove (lambda (id) (hash-ref resident id)) %marked-windows))
          (sync-frames!)))))

;; ---------------------------------------------------------------------
;; Last-window / last-frame toggles (StumpWM other-window / fother)
;; ---------------------------------------------------------------------

(define (other-window!)
  "Toggles to the group's previously focused window (emacs C-x b RET)."
  (let ((lw (group-last-window %active-group)))
    (if (and lw (member lw (all-window-ids)))
        (focus-window-by-id! lw)
        (echo "no other window"))))

(define (other-frame!)
  "Toggles to the previously focused frame (StumpWM fother)."
  (clear-float-focus!)
  (let ((lf (group-last-frame %active-group)))
    (when (and lf (memq lf (frame-leaves %frame-tree))
               (not (eq? lf %current-frame)))
      (set! %current-frame lf)
      (sync-frames!))))

;; ---------------------------------------------------------------------
;; Directional navigation (StumpWM move-focus / move-window /
;; exchange-direction)
;; ---------------------------------------------------------------------

;; The leaf frame adjacent to %current-frame in direction DIR ('left
;; 'right 'up 'down), or #f at the edge. The tree tiles exactly, so
;; adjacency is exact edge equality; among frames sharing that edge the
;; one with the largest perpendicular overlap wins.
(define (frame-in-direction dir)
  (let* ((origin %current-frame)
         (x (frame-x origin)) (y (frame-y origin))
         (right (+ x (frame-w origin))) (bottom (+ y (frame-h origin))))
    (define (best-neighbor score)
      (let loop ((leaves (frame-leaves %frame-tree)) (best #f) (overlap 0))
        (if (null? leaves) best
            (let* ((frame (car leaves))
                   (n (and (not (eq? frame origin)) (score frame))))
              (if (and n (> n overlap))
                  (loop (cdr leaves) frame n)
                  (loop (cdr leaves) best overlap))))))
    (define (vertical-overlap f)
      (rect-overlap y bottom (frame-y f) (+ (frame-y f) (frame-h f))))
    (define (horizontal-overlap f)
      (rect-overlap x right (frame-x f) (+ (frame-x f) (frame-w f))))
    (case dir
      ((left) (best-neighbor (lambda (f) (and (= x (+ (frame-x f) (frame-w f)))
                                               (vertical-overlap f)))))
      ((right) (best-neighbor (lambda (f) (and (= right (frame-x f))
                                                (vertical-overlap f)))))
      ((up) (best-neighbor (lambda (f) (and (= y (+ (frame-y f) (frame-h f)))
                                             (horizontal-overlap f)))))
      ((down) (best-neighbor (lambda (f) (and (= bottom (frame-y f))
                                               (horizontal-overlap f)))))
      (else (error "unknown direction" dir)))))

(define (move-focus! dir)
  "Focuses the frame in direction DIR; at a screen edge, crosses to the
next head in that direction if there is one."
  (clear-float-focus!)
  (let ((target (frame-in-direction dir)))
    (cond
     (target
      (set! %current-frame target)
      (sync-frames!))
     ((head-in-direction dir) => focus-head!))))

;; Removes ID from FRAME's list, promoting the next window if it was
;; current. (The window is expected to be re-added elsewhere.)
(define (take-window-out! frame id)
  (forget-head-return! id)
  (set-frame-window-ids! frame (delete id (frame-window-ids frame)))
  (when (equal? (frame-current-window frame) id)
    (set-frame-current-window!
     frame
     (if (null? (frame-window-ids frame)) #f (car (frame-window-ids frame))))))

(define (move-window! dir)
  "Moves the current window into the frame in direction DIR (crossing to
the next head at a screen edge) and follows it with the focus."
  (let ((target (frame-in-direction dir))
        (id (current-frame-window)))
    (cond
     ((not id) #f)
     (target
      (take-window-out! %current-frame id)
      (frame-add-window! target id)
      (set! %current-frame target)
      (sync-frames!))
     ((head-in-direction dir)
      => (lambda (hid)
           (take-window-out! %current-frame id)
           (focus-head! hid)
           (frame-add-window! %current-frame id)
           (sync-frames!))))))

(define (exchange-windows! dir)
  "Swaps the current window with the one shown in the frame in direction
DIR (StumpWM exchange-direction). With an empty neighbor this is just a
move; focus follows the current window."
  (let ((target (frame-in-direction dir))
        (id (current-frame-window)))
    (when (and target id)
      (let ((other (frame-current-window target))
            (source %current-frame))
        (take-window-out! source id)
        (frame-add-window! target id)
        (when other
          (take-window-out! target other)
          (frame-add-window! source other))
        (set! %current-frame target)
        (sync-frames!)))))

;; ---------------------------------------------------------------------
;; Frame commands: only / fclear / split-equally
;; ---------------------------------------------------------------------

(define (collapse-to-one-frame!)
  "Collapses the current head's tiled windows into one full-area frame,
the current one visible (StumpWM only). Floats and other heads are unchanged."
  (apply-layout-spec! 'leaf))

(define (clear-current-frame!)
  "Hides the current frame's shown window (it stays in the frame's list;
the frame shows empty -- StumpWM fclear)."
  (set-frame-current-window! %current-frame #f)
  (sync-frames!))

;; Replaces the current frame by N equal frames in a row/column. The
;; current frame's windows stay in the first of them.
(define (split-equally! orientation n)
  (when (> n 1)
    (let* ((f %current-frame)
           (rect (list (frame-x f) (frame-y f) (frame-w f) (frame-h f)))
           (first-leaf (make-frame 0 0 1 1 (frame-window-ids f)
                                   (frame-current-window f)))
           (subtree
            (let chain ((k n) (leaf first-leaf))
              (if (= k 1)
                  leaf
                  (make-split orientation (/ 1 k) leaf
                              (chain (- k 1) (make-frame 0 0 1 1 '() #f)))))))
      (if (eq? f %frame-tree)
          (set! %frame-tree subtree)
          (let-values (((parent side) (find-parent %frame-tree f)))
            (if (eq? side 'a)
                (set-split-child-a! parent subtree)
                (set-split-child-b! parent subtree))
            (invalidate-frame-leaves-cache!)))
      (apply resize-subtree! subtree rect)
      (set! %current-frame first-leaf)
      (sync-frames!))))

(define (hsplit-equally! n)
  "Replaces the current frame with N equally wide frames."
  (split-equally! 'horizontal n))
(define (vsplit-equally! n)
  "Replaces the current frame with N equally tall frames."
  (split-equally! 'vertical n))

(define (close-current-window!)
  "Requests the effective focused window be closed, including fullscreen
and floating windows."
  (let ((id (focused-window-id)))
    (when id
      (wm-close-window id))))

;; ---------------------------------------------------------------------
;; Sync: push frame geometry + focus down to Rust
;; ---------------------------------------------------------------------

;; Windows not currently shown in their frame are parked off-screen rather
;; than left with stale on-screen geometry.
(define %offscreen-x -10000)
(define %offscreen-y -10000)

;; The focus border (drawn by Rust *inside* the frame rect, see
;; BORDER_WIDTH in src/render.rs) must not overlap window content, so
;; windows are placed inset by this much within their frame.
(define %border-width 3)

;; Gaps: %inner-gap of empty space between adjacent frames (each frame
;; gives up half at a shared edge), %outer-gap between frames and the
;; usable-area boundary. Both default to 0 (off); enable from init.scm
;; with e.g. (set-gaps! 8 8).
(define %inner-gap 0)
(define %outer-gap 0)

(define %gap-mode 'stumpwm)
(define %gaps-enabled? #f)
(define %swm-inner-gap 5)
(define %swm-outer-gap 10)
(define %head-gap 0)
(define %gap-groups-provider (lambda () (list %active-group)))
(define current-gap-transients (make-parameter #f))

(define (set-gap-groups-provider! proc)
  "Installs the private group registry accessor for gap relayouts."
  (set! %gap-groups-provider proc))

(define (validate-gap value)
  (unless (and (exact-integer? value) (>= value 0))
    (error "gap must be an exact nonnegative integer" value)))

(define (active-head-gap)
  (if (and %gaps-enabled? (eq? %gap-mode 'stumpwm)) %head-gap 0))

;; Reserve room for the normal border plus at least one content pixel.
;; Proportional reduction preserves asymmetric padding on tiny frames.
(define (fit-gap-pair size before after)
  (let* ((budget (max 0 (- size 7))) (total (+ before after)))
    (if (<= total budget)
        (values before after)
        (let ((first (quotient (* before budget) total)))
          (values first (- budget first))))))

(define (inset-gap-values x y w h left top right bottom)
  (let-values (((l r) (fit-gap-pair w left right))
               ((t b) (fit-gap-pair h top bottom)))
    (values (+ x l) (+ y t) (- w l r) (- h t b))))

(define (inset-gap-rect rect left top right bottom)
  (call-with-values
      (lambda ()
        (inset-gap-values (car rect) (cadr rect) (caddr rect) (cadddr rect)
                          left top right bottom))
    list))

(define (refresh-gaps!)
  ;; Always derive from backend rectangles, never from already inset heads.
  (apply-effective-heads! (effective-heads %raw-heads)
                          (%gap-groups-provider) #:clamp-floats? #f))

(define (gap-settings)
  "Returns an alist of mode, enabled?, inner, outer and head gap settings.
Sizes are requested logical pixels, before small-frame safety reduction."
  `((mode . ,%gap-mode) (enabled? . ,%gaps-enabled?)
    (inner . ,(if (eq? %gap-mode 'legacy) %inner-gap %swm-inner-gap))
    (outer . ,(if (eq? %gap-mode 'legacy) %outer-gap %swm-outer-gap))
    (head . ,(if (eq? %gap-mode 'legacy) 0 %head-gap))))

(define* (configure-gaps! #:key (inner %swm-inner-gap)
                         (outer %swm-outer-gap) (head %head-gap))
  "Configures StumpWM-style gaps in logical pixels, retaining enabled state.
INNER pads every window edge; OUTER adds padding at head edges; HEAD
insets the tiled layout. Omitted sizes retain their StumpWM settings."
  (for-each validate-gap (list inner outer head))
  (unless (and (eq? %gap-mode 'stumpwm) (= inner %swm-inner-gap)
               (= outer %swm-outer-gap) (= head %head-gap))
    (set! %gap-mode 'stumpwm)
    (set! %swm-inner-gap inner)
    (set! %swm-outer-gap outer)
    (set! %head-gap head)
    (refresh-gaps!)))

(define (gaps-on!)
  "Enables configured gaps without changing their sizes."
  (unless %gaps-enabled?
    (set! %gaps-enabled? #t)
    (refresh-gaps!)))

(define (gaps-off!)
  "Disables gaps while retaining configured sizes."
  (when %gaps-enabled?
    (set! %gaps-enabled? #f)
    (refresh-gaps!)))

(define (toggle-gaps!)
  "Toggles gaps while retaining configured sizes."
  (if %gaps-enabled? (gaps-off!) (gaps-on!)))

(define (set-gaps! inner outer)
  "Enables legacy gaps: INNER is shared spacing, OUTER is edge spacing.
Use configure-gaps! and gaps-on! for StumpWM-style per-edge padding."
  (for-each validate-gap (list inner outer))
  (set! %gap-mode 'legacy)
  (set! %gaps-enabled? #t)
  (set! %inner-gap inner)
  (set! %outer-gap outer)
  (refresh-gaps!))

(define (frame-display-values frame left top right bottom transients)
  (let* ((x (frame-x frame)) (y (frame-y frame))
         (w (frame-w frame)) (h (frame-h frame))
         (id (frame-current-window frame))
         (enabled (and %gaps-enabled?
                       (not (and (eq? %gap-mode 'stumpwm) transients
                                 (hash-ref transients id)))))
         (inner (if (not enabled) 0
                    (if (eq? %gap-mode 'legacy)
                        (quotient %inner-gap 2) %swm-inner-gap)))
         (edge (if (not enabled) 0
                   (if (eq? %gap-mode 'legacy) %outer-gap
                       (+ inner %swm-outer-gap)))))
    (if (not enabled)
        (values x y w h)
        (inset-gap-values x y w h
                          (if (= x left) edge inner)
                          (if (= y top) edge inner)
                          (if (= (+ x w) right) edge inner)
                          (if (= (+ y h) bottom) edge inner)))))

(define (current-frame-display-values frame)
  (let ((r (current-head-rect)))
    (frame-display-values frame (car r) (cadr r) (rect-right r) (rect-bottom r)
                          (current-gap-transients))))

(define (frame-display-rect frame)
  (call-with-values (lambda () (current-frame-display-values frame)) list))

;; Called (when set) at the end of every sync-frames! -- (minde
;; groups) uses it to keep the status-line file for external bars (eww)
;; current without frames.scm having to know about groups or bars.
(define %sync-hook #f)
(define (set-sync-hook! proc)
  "Sets PROC to run after every completed frame synchronization."
  (set! %sync-hook proc))

(define (placement-rect=? rect x y w h)
  (and rect (equal? (car rect) x) (equal? (cadr rect) y)
       (equal? (caddr rect) w) (equal? (cadddr rect) h)))

(define (placed-at? id x y w h)
  (placement-rect=? (hash-ref %placed-rects id) x y w h))

(define (queue-placement! pending placement)
  ;; Allocate the per-pass index only when a placement needs to be sent.
  (let ((plan (or pending (cons (make-hash-table) '()))))
    (hash-set! (car plan) (car placement) placement)
    (set-cdr! plan (cons placement (cdr plan)))
    plan))

(define (plan-tiled-placement id x y w h pending)
  (let ((previous (and pending (hash-ref (car pending) id))))
    (if (if previous
            (and (list-ref previous 5) (placement-rect=? (cdr previous) x y w h))
            (placed-at? id x y w h))
        pending
        (queue-placement! pending (list id x y w h #t)))))

(define (tiled-bounds x y w h)
  (let ((bw (min %border-width
                 (quotient (max 0 (- w 1)) 2)
                 (quotient (max 0 (- h 1)) 2))))
    (values (+ x bw) (+ y bw) (- w (* 2 bw)) (- h (* 2 bw)))))

(define (plan-visible-placement frame id left top right bottom transients pending)
  (let-values (((x y w h) (frame-display-values frame left top right bottom transients)))
    (let ((gravity (hash-ref %unmaximized id)))
      (if gravity
          (queue-placement! pending (unmaximized-placement id gravity x y w h))
          (let-values (((x y w h) (tiled-bounds x y w h)))
            (plan-tiled-placement id x y w h pending))))))

(define (plan-head-placements bounds tree fullscreen transients pending)
  ;; Accumulate changes in reverse traversal order. A queued placement
  ;; supersedes the cache for later occurrences of that ID in this pass.
  (let ((left (car bounds)) (top (cadr bounds))
        (right (rect-right bounds)) (bottom (rect-bottom bounds)))
    (let frames ((rest (frame-leaves tree)) (pending pending))
      (if (null? rest)
          pending
          (let* ((frame (car rest)) (current (frame-current-window frame))
                 (w (frame-w frame)) (h (frame-h frame)))
            (let windows ((ids (frame-window-ids frame)) (pending pending))
              (if (null? ids)
                  (frames (cdr rest) pending)
                  (let ((id (car ids)))
                    (windows
                     (cdr ids)
                     (cond ((equal? id fullscreen) pending)
                           ((equal? id current)
                            (plan-visible-placement frame id left top right bottom
                                                    transients pending))
                           (else (plan-tiled-placement id %offscreen-x %offscreen-y
                                                       w h pending))))))))))))

(define (send-placements! wanted)
  (for-each
   (lambda (p)
     (if (list-ref p 5)
         (hash-set! %placed-rects (car p)
                    (list (cadr p) (caddr p) (cadddr p) (list-ref p 4)))
         (forget-placement! (car p))))
   wanted)
  (let ((failed
         (or (native-place-windows wanted)
             ;; Unit tests and older binaries can lack the batch primitive.
             (filter-map
              (lambda (p)
                (let ((place (if (list-ref p 5) native-place-window native-place-float)))
                  (and (not (place (car p) (cadr p) (caddr p) (cadddr p) (list-ref p 4)))
                       (car p))))
              wanted))))
    (for-each forget-placement! failed)
    failed))

(define (apply-placements! placements)
  "Sends changed (id x y w h tiled?) entries to Rust, returning failed IDs.
Float entries are always sent and invalidate tiled geometry."
  (send-placements!
   (filter (lambda (p)
             (or (not (list-ref p 5))
                 (not (placed-at? (car p) (cadr p) (caddr p) (cadddr p) (list-ref p 4)))))
           placements)))

(define (with-gap-state thunk)
  (if (and %gaps-enabled? (eq? %gap-mode 'stumpwm))
      (let* ((ids (native-transient-ids))
             (transients (and (pair? ids) (make-hash-table))))
        (when transients (for-each (lambda (id) (hash-set! transients id #t)) ids))
        (parameterize ((current-gap-transients transients))
          (thunk)))
      (thunk)))

(define (prepared-layout-frames plan)
  "Describe frame, gap-adjusted outline and client bounds without placing
anything. Preserve the entire stack, including the window selected to show."
  (with-gap-state
   (lambda ()
     (let ((leaves (frame-leaves (car plan))))
       (map
        (lambda (f index)
          (let-values (((x y w h) (current-frame-display-values f)))
            (let* ((id (frame-current-window f))
                   (gravity (and id (hash-ref %unmaximized id)))
                   (client
                    (cond
                     ((not id) 'null)
                     (gravity
                      (list->vector
                       (take (cdr (unmaximized-placement id gravity x y w h)) 4)))
                     (else (call-with-values (lambda () (tiled-bounds x y w h)) vector)))))
              `((index . ,index) (head . ,(current-head-id))
                (geometry . ,(vector (frame-x f) (frame-y f) (frame-w f) (frame-h f)))
                (outline . ,(vector x y w h)) (client . ,client)
                (windows . ,(list->vector (frame-window-ids f)))
                (selected-window . ,(or id 'null))))))
        leaves (iota (length leaves)))))))

(define (sync-frames-now!)
  "Synchronizes frames with one batch of transient metadata when gaps need it."
  (with-gap-state sync-frames-with-gap-state!))

(define (sync-frames-with-gap-state!)
  "Walks every head's frame tree of the active group, placing each
frame's current window at its frame's pixel geometry, moving every other
(hidden) window off-screen, and setting input focus to the effective
focused window, including floats and fullscreen.

Runs in three phases so a policy error cannot leave the desktop half
applied: the whole placement plan is computed first (pure, so an error
surfaces before anything reaches Rust), then it is applied as one batch,
then the focus/shown bookkeeping and hooks run."
  (let* ((fullscreen (fullscreen-window))
         (transients (current-gap-transients))
         (plan (fold (lambda (head pending)
                       (plan-head-placements (car head) (cdr head) fullscreen
                                             transients pending))
                     #f (active-head-trees)))
         (focused (focused-window-id)))
    ;; Keep the border even on an empty frame. Compute it before any
    ;; native calls, whose callbacks can change the current selection.
    (let-values (((x y w h) (current-frame-display-values %current-frame)))
      (send-placements! (if plan (reverse! (cdr plan)) '()))
      (wm-focus-rect x y w h))
    (if focused
        (wm-focus-window focused)
        ;; Empty current frame: drop keyboard focus so a hidden/unmapped
        ;; window doesn't keep receiving keys.
        (wm-clear-focus))
    ;; Floats go on top of everything the placement/focus steps raised;
    ;; always-on-top windows above even those.
    (place-floats!)
    (raise-ontop!))
  ;; Remember the previous focus for the other-window!/other-frame!
  ;; toggles: whatever was shown at the end of the last sync becomes
  ;; "last" the moment something else is shown.
  (let ((g %active-group)
        (cur (focused-window-id)))
    (when cur (clear-urgent! cur))
    (let ((shown (group-shown-window g)))
      (unless (equal? shown cur)
        (when shown (set-group-last-window! g shown))
        (run-event-hook! 'focus-window cur)))
    (set-group-shown-window! g cur)
    (let ((shownf (group-shown-frame g)))
      (unless (eq? shownf %current-frame)
        (when shownf (set-group-last-frame! g shownf))
        (run-event-hook! 'focus-frame
                    (frame-x %current-frame) (frame-y %current-frame)
                    (frame-w %current-frame) (frame-h %current-frame))))
    (set-group-shown-frame! g %current-frame))
  (note-policy-change!)
  (when %sync-hook (%sync-hook)))

(define %restoring-fullscreen? (make-parameter #f))

(define (sync-frames!)
  "Synchronizes the active group's layout, keeping a displayed fullscreen
window's geometry and keyboard focus. New windows are placed behind it.
Returning to a fullscreen group restores its window and focus."
  ;; Focus helpers also sync. During restoration, select the saved window
  ;; first and leave all placement/focus work to this outer call.
  (unless (%restoring-fullscreen?)
    (prune-fullscreen-owners!)
    (let* ((full (hashq-ref %group-fullscreens %active-group))
           (restore? (and full (not (fullscreen-shown? full)))))
      (when restore?
        (parameterize ((%restoring-fullscreen? #t))
          (set-fullscreen-shown?! full #t)
          (let ((focus (focused-window-id)))
            (when focus (focus-window-by-id! focus)))))
      (sync-frames-now!)
      (when restore?
        (let ((id (fullscreen-id full)))
          ;; Re-anchor on the saved head before asking Rust for that output's
          ;; current full geometry. Otherwise an off-screen window defaults
          ;; to the first output, even if it belonged to another monitor.
          (let ((rect (or (fullscreen-geometry full)
                          (and (window-floating? id) (float-geometry id))
                          (frame-display-rect (or (frame-of-window id) %current-frame)))))
            (apply (if (window-floating? id) rust-place-float! wm-place-window)
                   id rect))
          (rust-call 'wm-set-fullscreen id #t)
          (forget-placement! id))))))

;; ---------------------------------------------------------------------
;; Fullscreen, force kill, pointer control, urgency
;; ---------------------------------------------------------------------

(define (group-owns-window? group id)
  "Whether ID can be selected from GROUP's floating list or frame trees."
  (if (window-floating? id)
      (member id (group-floats group))
      (group-contains-tiled-id? group id)))

(define (prune-fullscreen-owners!)
  ;; Explicit moves/merges/sticky transfers end fullscreen for the moved
  ;; window. Do not let an old group's record freeze layout or keep the
  ;; fullscreen protocol hint after the window changes ownership.
  (for-each
   (lambda (group)
     (let ((full (hashq-ref %group-fullscreens group)))
       (hashq-remove! %group-fullscreens group)
       (forget-placement! (fullscreen-id full))
       (rust-call 'wm-set-fullscreen (fullscreen-id full) #f)))
   (hash-fold
    (lambda (group full stale)
      (if (group-owns-window? group (fullscreen-id full))
          stale (cons group stale)))
    '() %group-fullscreens)))

(define* (fullscreen-window #:optional (group %active-group))
  "Returns GROUP's fullscreen window identifier, or #f.
GROUP defaults to the active group; hidden groups retain their own state."
  (let ((full (hashq-ref %group-fullscreens group)))
    (and full (fullscreen-id full))))

(define* (set-group-fullscreen! group id on #:key (preserve-focus? #t))
  "Sets GROUP's fullscreen owner by ID without activating the group or ID.
Hidden groups defer geometry until activation. Returns #f for unresolved IDs."
  (and (group-owns-window? group id)
       (let* ((active? (eq? group %active-group))
              (full (hashq-ref %group-fullscreens group))
              (current (and full (fullscreen-id full)))
              (focus (if active? (focused-window-id) id)))
         (cond
          ((and on (not (equal? current id)))
           (when current
             (rust-call 'wm-set-fullscreen current #f)
             (forget-placement! current))
           (hashq-set! %group-fullscreens group
                       (make-fullscreen-state id #f #f focus))
           (note-policy-change!)
           (forget-placement! id)
           (when active? (sync-frames!)))
          ((and (not on) (equal? current id))
           ;; Mapping behind fullscreen can change a frame's selection while
           ;; effective keyboard focus stays put. Carry that focus back into
           ;; the tiled/float selection before dropping the fullscreen state.
           (when (and active? preserve-focus?)
             (parameterize ((%restoring-fullscreen? #t))
               (if focus
                   (focus-window-by-id! focus)
                   (begin (clear-float-focus!) (clear-current-frame!)))))
           (rust-call 'wm-set-fullscreen id #f)
           (forget-placement! id)
           (hashq-remove! %group-fullscreens group)
           (note-policy-change!)
           (when active? (sync-frames!))))
         #t)))

(define (fullscreen!)
  "Toggles fullscreen on the active group's current window. Fullscreen
survives group switches; other groups retain their own layout and focus.
Toggling off restores this group's tiled or floating geometry."
  (let* ((full (fullscreen-window)) (id (or full (focused-window-id))))
    (if id
        (set-group-fullscreen! %active-group id (not full) #:preserve-focus? #f)
        (echo "No window to fullscreen"))))

(define (clear-fullscreen-if-window! id)
  "Drops fullscreen state for unmapped window ID, including hidden groups.
Only re-syncs if the active group's fullscreen window was removed."
  (let ((active? (equal? (fullscreen-window) id)))
    (for-each
     (lambda (group) (hashq-remove! %group-fullscreens group))
     (filter identity
             (hash-map->list
              (lambda (group full) (and (equal? (fullscreen-id full) id) group))
              %group-fullscreens)))
    (when active? (sync-frames!))))

(define (kill-current-window!)
  "Force-kills the current window's client connection (StumpWM
kill-window) -- vs. close-current-window!'s polite xdg close."
  (let ((id (focused-window-id)))
    (if id
        (rust-call 'wm-kill-window id)
        (echo "No window to kill"))))

(define (ratwarp! x y)
  "Warps the pointer to global position X Y (StumpWM ratwarp)."
  (rust-call 'wm-warp-pointer x y))

(define (move-pointer-to-corner!)
  "Warps the pointer to the bottom-right corner of the usable area
(StumpWM banish)."
  (ratwarp! (- (+ (head-rect-x) (head-rect-w)) 2)
            (- (+ (head-rect-y) (head-rect-h)) 2)))

(define (current-frame-rect)
  "The current frame's (x y w h), for the frame-flash indicator."
  (list (frame-x %current-frame) (frame-y %current-frame)
        (frame-w %current-frame) (frame-h %current-frame)))

;; Urgent windows (xdg-activation requests), oldest first. Focusing a
;; window clears it (see sync-frames-now!); next-urgent! lives in
;; (minde groups) since the window may be parked in a hidden group.
(define %urgent-windows '())

(define (urgent-windows)
  "Returns urgent window identifiers in notification order."
  %urgent-windows)

(define (add-urgent-window! id)
  "Records ID as urgent, fires the 'urgent-window hook, and echoes it.
Called from Rust as (handle-urgent-window! id) via init.scm."
  (unless (member id %urgent-windows)
    (set! %urgent-windows (append %urgent-windows (list id))))
  ;; Urgency can arrive without any geometry/focus change, so explicitly
  ;; notify the status publisher installed as the sync hook.
  (when %sync-hook (%sync-hook))
  (run-event-hook! 'urgent-window id)
  (echo (string-append "Urgent: " (or (window-title id)
                                      (number->string id)))))

(define (clear-urgent! id)
  "Removes window ID from the urgent-window set."
  (when (member id %urgent-windows)
    (set! %urgent-windows (delete id %urgent-windows))
    (note-policy-change!)))

;; ---------------------------------------------------------------------
;; Event hooks
;; ---------------------------------------------------------------------
;;
;; These are no longer the direct handle-window-map!/handle-window-unmap!/
;; handle-output-geometry! hooks Rust looks up by name -- (minde groups)
;; owns those now (it needs to route to the active group and search
;; hidden groups on unmap). These handle-* procedures are the
;; single-group-tree half of that work.

(define (track-window-map! id title app-id)
  "Adds ID to the active group's current frame as its new current window
-- or floats it right away if the active group is a float group or the
window is a dialog (transient, DIALOG/UTILITY/SPLASH; see window-dialog?)."
  (remember-window-title! id title app-id)
  (assign-window-number! id %active-group)
  (if (or (group-float? %active-group) (window-dialog? id))
      (begin
        (add-float! %active-group id (new-float-rect id))
        (set! %focused-float id))
      (frame-add-window! %current-frame id))
  (run-event-hook! 'new-window id title app-id)
  (sync-frames!))

(define (track-float-map! id title app-id)
  "Like track-window-map!, but floats the new window immediately (a
#:float? placement rule matched) instead of adding it to the current
frame -- the frame's window keeps its place and focus geometry."
  (remember-window-title! id title app-id)
  (assign-window-number! id %active-group)
  (run-event-hook! 'new-window id title app-id)
  (float-window! id))

(define (track-window-unmap! id)
  "Removes ID from the active group's tree, if present there. Returns #t
if found (and re-syncs), #f otherwise -- callers should then search other
groups' trees themselves via remove-window-from-tree-in!."
  (remove-window-from-active-tree! id))

(define (update-output-geometry! x y width height)
  "Single-head compatibility shim: treats the whole world as one head
with id 0. (minde groups)' handle-output-geometry! routes here only for
old binaries/tests; multi-head backends call handle-heads-change!."
  (when (and (> width 0) (> height 0))
    (heads-changed! (list (list 0 x y width height)) '())))
