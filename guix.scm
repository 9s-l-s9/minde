;;; guix.scm -- build minde as a Guix package, including the SDDM
;;; session entry.
;;;
;;; The crate graph (including the pinned smithay git checkout) is vendored
;;; rather than imported crate-by-crate. One-time step after dependency
;;; changes, from the repo root:
;;;
;;;     guix shell -m manifest.scm -- cargo vendor --locked vendor
;;;
;;; then:
;;;
;;;     guix build -f guix.scm
;;;
;;; The build is fully offline against vendor/.
;;;
;;; This package contains the compositor only. A session usually also wants
;;; runtime tools that minde spawns from `handle-startup!` rather than
;;; depending on: a wallpaper setter, a bar (eww), and for
;;; multi-monitor layouts an output daemon -- shikane (packaged in
;;; guix-channel/minde/packages.scm) or kanshi (in Guix), see
;;; doc/configuration.md "Outputs and multiple monitors". Install those in
;;; the user profile or system next to this package; there is no Guix Home
;;; service bundling them yet.

(use-modules (guix packages)
             (guix gexp)
             (guix utils)
             (guix build-system gnu)
             (srfi srfi-1)
             (ice-9 popen)
             (ice-9 ftw)
             (ice-9 textual-ports)
             ((guix licenses) #:prefix license:)
             (gnu packages base)
             (gnu packages rust)
             (gnu packages version-control)
             (gnu packages pkg-config)
             (gnu packages guile)
             (gnu packages curl)
             (gnu packages admin)
             (gnu packages freedesktop)
             (gnu packages glib)
             (gnu packages xdisorg)
             (gnu packages xorg)
             (gnu packages gl)
             (gnu packages linux)
             (gnu packages bash))

(define %source-dir (dirname (current-filename)))
(primitive-load (string-append %source-dir "/guix/runtime-libraries.scm"))
(define %project-version "1.0.0-rc1")
(define %source-archive (getenv "MINDE_SOURCE_ARCHIVE"))
(define %build-revision
  (or (getenv "MINDE_BUILD_REVISION") "local-checkout"))

;; A dirty checkout ships whatever is on disk -- including half-finished
;; edits -- straight into the system generation via local-file. Warn
;; loudly so a reconfigure never bakes in work-in-progress silently.
;; (The archive path is exempt: it builds from a fixed tarball.)
(unless %source-archive
  (let* ((port (open-input-pipe
                (string-append "git -C " %source-dir
                               " status --porcelain 2>/dev/null")))
         (dirt (get-string-all port)))
    (close-pipe port)
    (unless (or (eof-object? dirt) (string-null? (string-trim-both dirt)))
      (format (current-error-port) "~%minde guix.scm: WARNING: \
building from a DIRTY working tree:~%~a\
Uncommitted changes will be baked into this build.  Commit or stash \
first, or set MINDE_SOURCE_ARCHIVE for a known-good artifact.~%~%"
              dirt))))

(define (source-select? file stat)
  ;; Everything except top-level build/agent artifacts and VCS metadata. Only
  ;; these repo-root paths are excluded -- vendored crates legitimately contain
  ;; paths such as vendor/cc/src/target/. vendor/ itself IS included; it is the
  ;; offline crate mirror.
  (let ((rel (string-drop file (+ 1 (string-length %source-dir)))))
    (not (any (lambda (directory)
                (or (string=? rel directory)
                    (string-prefix? (string-append directory "/") rel)))
              '("target" ".git" ".local" ".cache" ".claude"
                ".agents" ".codex" "build")))))

(with-runtime-libraries
 (package
  (name "minde")
  (version (or (getenv "MINDE_VERSION") %project-version))
  (source
   (if %source-archive
       (local-file %source-archive
                   (string-append "minde-" version "-vendored.tar.gz"))
       (local-file %source-dir "minde-source"
                   #:recursive? #t
                   #:select? source-select?)))
  (build-system gnu-build-system)
  (arguments
   (list
    #:tests? #t
    ;; Host-side imports do not enter the isolated builder. The bytecode
    ;; install phase uses SRFI-1's append-map to enumerate Scheme sources.
    #:modules '((guix build gnu-build-system)
                (guix build utils)
                (srfi srfi-1))
    #:phases
    #~(modify-phases %standard-phases
        (delete 'configure)
        ;; Shebang patching rewrites scripts inside vendor/, invalidating
        ;; cargo's .cargo-checksum.json for those crates.
        (delete 'patch-source-shebangs)
        (delete 'patch-generated-file-shebangs)
        (add-after 'unpack 'pin-ipc-test-shell
          (lambda _
            ;; The IPC tests exec the source launcher and generate executable
            ;; fixtures, before the standard installed shebang patching phase.
            (substitute* '("scripts/mindectl" "scripts/minde-a11y" "scripts/minde-browser"
                           "tests/mindectl_ipc_helpers.rs"
                           "tests/mindectl_ipc_parity.rs")
              (("#!/bin/sh")
               (string-append "#!" #$(this-package-input "bash-minimal") "/bin/sh")))))
        (add-after 'unpack 'pin-keysym-library
          (lambda _
            ;; Standalone mindectl checks also need XKB, without relying on
            ;; a development shell or the compositor's linked libraries.
            (substitute* "scheme/minde/keysyms.scm"
              (("\"libxkbcommon\"")
               (string-append "\"" #$(this-package-input "libxkbcommon")
                              "/lib/libxkbcommon.so.0\"")))))
        (add-after 'unpack 'check-vendor
          (lambda _
            (unless (file-exists? "vendor")
              (error "vendor/ missing -- run: guix shell -m manifest.scm -- cargo vendor --locked vendor"))))
        (replace 'build
          (lambda _
            (setenv "HOME" (getcwd)) ; cargo wants a writable home
            (setenv "MINDE_BUILD_REVISION" #$%build-revision)
            ;; Honor the Guix builder's core limit for Cargo and libtest.
            (setenv "CARGO_BUILD_JOBS" (number->string (parallel-job-count)))
            (setenv "RUST_TEST_THREADS" (number->string (parallel-job-count)))
            ;; wayland-backend (libwayland-server.so.0), smithay's EGL
            ;; loader (libEGL.so.1 via glvnd) and friends are dlopened at
            ;; runtime, so the linker never records them and Guix's
            ;; automatic rpath doesn't cover them. Bake the search path in
            ;; -- a login session (SDDM) has no LD_LIBRARY_PATH to help.
            (setenv "RUSTFLAGS"
                    (string-join
                     (map (lambda (dir)
                            (string-append "-C link-arg=-Wl,-rpath=" dir "/lib"))
                          (list #$(this-package-input "wayland")
                                #$(this-package-input "libglvnd")
                                #$(this-package-input "mesa")
                                #$(this-package-input "libxkbcommon")
                                #$(this-package-input "libseat")
                                #$(this-package-input "libinput-runtime")
                                #$(this-package-input "eudev")
                                ;; Winit opens these at runtime on the
                                ;; isolated X11 host used for screencasting.
                                #$(this-package-input "libx11")
                                #$(this-package-input "libxcb")
                                #$(this-package-input "libxi")
                                #$(this-package-input "libxcursor")
                                #$(this-package-input "libxrandr")))
                     " "))
            (mkdir-p ".cargo")
            (copy-file "guix/cargo-config.toml" ".cargo/config.toml")
            (invoke "cargo" "build" "--release" "--offline")))
        (replace 'check
          (lambda* (#:key tests? #:allow-other-keys)
            (when tests?
              (invoke "cargo" "test" "--locked" "--release" "--offline")
              (invoke "cargo" "clippy" "--locked" "--release" "--offline"
                      "--all-targets" "--" "-D" "warnings")
              (setenv "GUILE_AUTO_COMPILE" "0")
              (for-each
               (lambda (test)
                 (invoke "guile" "--no-auto-compile" "-L" "scheme" test))
               '("tests/frames-test.scm"
                 "tests/next-pull-test.scm"
                 "tests/groups-test.scm"
                 "tests/layouts-test.scm"
                 "tests/persistence-test.scm"
                 "tests/portable-keymap-test.scm"
                 "tests/selection-test.scm"
                 "tests/unsafe-repl-test.scm"
                 "tests/ipc-reply-test.scm"
                 "tests/commands-test.scm"
                 "tests/control-test.scm"
                 "tests/control-client-test.scm"))
              (invoke "guile" "--no-auto-compile" "-L" "scheme" "tests/control-agent-test.scm"))))
        (replace 'install
          (lambda* (#:key inputs #:allow-other-keys)
            (let* ((out #$output)
                   (bin (string-append out "/bin"))
                   (share (string-append out "/share/minde"))
                   (guile-site (string-append out "/share/guile/site/3.0"))
                   (doc-out (string-append out "/share/doc/minde"))
                   (sessions (string-append out "/share/wayland-sessions"))
                   (mesa #$(this-package-input "mesa")))
              (install-file "target/release/minde" bin)
              ;; Native control client; `cargo build --release` builds every [[bin]].
              (copy-file "target/release/mindectl-ipc" (string-append bin "/mindectl"))
              (chmod (string-append bin "/mindectl") #o755)
              (for-each (lambda (name) (symlink "mindectl" (string-append bin "/" name)))
                        '("mindectl-ipc" "minde-a11y" "minde-browser"))
              (let ((dest (string-append bin "/mindectl-guile")))
                (copy-file "scripts/mindectl" dest)
                (substitute* dest
                  (("^set -eu") "set -eu\nexport MINDE_NO_NATIVE_CTL=1")
                  (("^    revision=.*")
                   (string-append "    revision='"
                                  (string-join (string-split #$%build-revision #\') "'\\''")
                                  "'\n"))
                  (("^GUILE=\\$\\{MINDE_GUILE:-guile\\}")
                   (string-append "GUILE=${MINDE_GUILE:-" #$(this-package-input "guile")
                                  "/bin/guile}")))
                (chmod dest #o755))
              (copy-recursively "scheme" (string-append share "/scheme"))
              (copy-recursively "scheme/minde"
                                (string-append guile-site "/minde"))
              (install-file "scheme/default-config.scm" share)
              (copy-recursively "skills" (string-append share "/skills"))
              ;; Bytecode cache: mirrors `make compile-scheme` (Makefile) so
              ;; a packaged login loads compiled .go files instead of
              ;; autocompiling the module tree into ~/.cache/guile/ccache
              ;; on the compositor main thread before the first output is
              ;; usable. default-config.scm is data read
              ;; by the validator, not code, and is skipped like the
              ;; Makefile target skips it.
              (let* ((ccache (string-append out "/lib/guile/3.0/site-ccache"))
                     (scheme-src (string-append share "/scheme")))
                (define (directory-entries dir)
                  (let ((port (opendir dir)))
                    (let loop ((entry (readdir port)) (acc '()))
                      (if (eof-object? entry)
                          (begin (closedir port) (reverse acc))
                          (loop (readdir port)
                                (if (member entry '("." ".."))
                                    acc
                                    (cons entry acc)))))))
                (define (scheme-files dir prefix)
                  ;; Recursively list *.scm files under DIR, as paths
                  ;; relative to PREFIX's starting point (mirrors the
                  ;; Makefile's `find scheme -name '*.scm'`).
                  (append-map
                   (lambda (name)
                     (let* ((path (string-append dir "/" name))
                            (rel (if (string-null? prefix)
                                     name
                                     (string-append prefix "/" name))))
                       (cond
                        ((eq? 'directory (stat:type (stat path)))
                         (scheme-files path rel))
                        ((string-suffix? ".scm" name)
                         (list rel))
                        (else '()))))
                   (directory-entries dir)))
                (setenv "GUILE_AUTO_COMPILE" "0")
                (for-each
                 (lambda (relpath)
                   (unless (string=? relpath "default-config.scm")
                     (let* ((src (string-append scheme-src "/" relpath))
                            (go (string-append ccache "/"
                                                (string-drop-right relpath 4)
                                                ".go"))
                            (warn (if (string-prefix? "minde/" relpath) '() '("-W0"))))
                       (mkdir-p (dirname go))
                       (apply invoke "guild" "compile" "-L" scheme-src
                              "-o" go (append warn (list src))))))
                 (scheme-files scheme-src "")))
              (mkdir-p doc-out)
              (for-each
               (lambda (file) (install-file file doc-out))
               '("README.md" "CHANGELOG.md" "CONTRIBUTING.md" "SECURITY.md"
                 "SUPPORT.md" "NOTICE" "COPYING"))
              (copy-recursively "LICENSES" (string-append doc-out "/LICENSES"))
              (copy-recursively "doc" (string-append doc-out "/doc"))
              (copy-recursively "release" (string-append doc-out "/release"))
              ;; Session wrapper: environment for a bare-TTY login.
              (mkdir-p sessions)
              (call-with-output-file (string-append bin "/minde-session")
                (lambda (port)
                  (format port "#!~a/bin/sh
# minde login session wrapper.
# The ':wlroots' suffix lets xdg-desktop-portal match wlr.portal's UseIn=
# list on versions that predate portals.conf (and is what sway does too).
export XDG_CURRENT_DESKTOP=minde:wlroots
export PATH=~a/bin:~a/bin:$PATH
export MINDE_SCHEME_DIR=~a/scheme
export GUILE_LOAD_PATH=~a:${GUILE_LOAD_PATH:-}
# Compiled bytecode cache installed above (mirrors `make compile-scheme`):
# load .go files instead of autocompiling the module tree into
# ~/.cache/guile/ccache on the compositor main thread before the first
# output is usable, and never recompile on a store mtime mismatch.
export GUILE_LOAD_COMPILED_PATH=~a:${GUILE_LOAD_COMPILED_PATH:-}
export GUILE_AUTO_COMPILE=0
# EGL vendor discovery on Guix (glvnd needs pointing at mesa).
export __EGL_VENDOR_LIBRARY_DIRS=~a/share/glvnd/egl_vendor.d
if [ ! -f \"$HOME/.config/minde/init.scm\" ]; then
  export MINDE_INIT=~a/scheme/init.scm
fi
# Keep full compositor output somewhere readable (SDDM's session log
# tends to lose stdout); panics additionally land in crash.log via the
# binary's own panic hook.
LOGDIR=\"${XDG_STATE_HOME:-$HOME/.local/state}/minde\"
mkdir -p \"$LOGDIR\"
# Keep the current session plus five older generations: a problem is
# often noticed only after a logout or reboot or two, and one previous
# log is then already gone.  session.previous.log stays the newest older
# one; session.previous.2.log .. session.previous.5.log age out.
if [ -f \"$LOGDIR/session.log\" ]; then
  for i in 4 3 2; do
    if [ -f \"$LOGDIR/session.previous.$i.log\" ]; then
      mv -f \"$LOGDIR/session.previous.$i.log\" \"$LOGDIR/session.previous.$((i + 1)).log\"
    fi
  done
  if [ -f \"$LOGDIR/session.previous.log\" ]; then
    mv -f \"$LOGDIR/session.previous.log\" \"$LOGDIR/session.previous.2.log\"
  fi
  mv -f \"$LOGDIR/session.log\" \"$LOGDIR/session.previous.log\"
fi
export RUST_BACKTRACE=1
exec ~a/minde --tty \"$@\" > \"$LOGDIR/session.log\" 2>&1
"
                          #$(this-package-input "bash-minimal")
                          #$(this-package-input "coreutils") #$(this-package-input "dbus")
                          share guile-site
                          (string-append out "/lib/guile/3.0/site-ccache")
                          mesa share bin)))
              (chmod (string-append bin "/minde-session") #o755)
              ;; xdg-desktop-portal picks its backend from
              ;; <XDG_CURRENT_DESKTOP>-portals.conf; wlr.portal's UseIn list
              ;; does not know "minde", so without this file the portal
              ;; exposes no ScreenCast/Screenshot interface and browser
              ;; screen sharing silently finds nothing.
              (let ((portals (string-append out "/share/xdg-desktop-portal")))
                (mkdir-p portals)
                (call-with-output-file
                    (string-append portals "/minde-portals.conf")
                  (lambda (port)
                    (display "[preferred]\norg.freedesktop.impl.portal.ScreenCast=wlr\norg.freedesktop.impl.portal.Screenshot=wlr\n" port))))
              ;; REPL-socket helper scripts (used by prompt/message
              ;; workflows spawned from bindings). Pin their guile.
              ;; Pin the interpreter in mindectl and minde-agent.
              ;; minde-cmd and minde-msg delegate to mindectl, so the
              ;; substitution is currently a no-op for those launchers.
              (for-each
               (lambda (script)
                 (let ((dest (string-append bin "/" script)))
                   (copy-file (string-append "scripts/" script) dest)
                   (substitute* dest
                     (("^GUILE=\\$\\{MINDE_GUILE:-guile\\}")
                      (string-append "GUILE=" #$(this-package-input "guile")
                                     "/bin/guile")))
                   (chmod dest #o755)))
               '("minde-cmd" "minde-msg" "minde-agent"))
              (let ((dest (string-append bin "/minde-agent")))
                (wrap-program dest
                  `("GUILE_LOAD_PATH" prefix
                    (,(string-append #$(this-package-input "guile-json") "/share/guile/site/3.0")))
                  `("GUILE_LOAD_COMPILED_PATH" prefix
                    (,(string-append #$(this-package-input "guile-json") "/lib/guile/3.0/site-ccache")))
                  `("MINDE_CURL" = (,(string-append #$(this-package-input "curl") "/bin/curl")))
                  `("PATH" prefix (,(string-append #$(this-package-input "coreutils") "/bin")))))
              (call-with-output-file (string-append sessions "/minde.desktop")
                (lambda (port)
                  (display "[Desktop Entry]
Name=minde
Comment=StumpWM-style Guile Scheme Wayland compositor
Exec=minde-session
Type=Application
" port)))))))))
  ;; Git is needed by the isolated build-stamp regression repositories.
  (native-inputs
   (list rust
         (list rust "cargo")
         (list rust "tools")
         git-minimal
         pkg-config
         guile-3.0))
  (inputs
   (list bash-minimal
         guile-3.0
         guile-json-4
         curl
         coreutils
         dbus
         wayland
         libxkbcommon
         libinput-runtime
         eudev
         libseat
         mesa
         libglvnd
         libx11
         libxcb
         libxi
         libxcursor
         libxrandr))
  ;; smithay execs "Xwayland" from PATH at runtime; propagation puts it
  ;; into the same profile as minde (system profile via SDDM).
  (propagated-inputs
   (list xorg-server-xwayland))
  (home-page "https://github.com/9s-l-s9/minde")
  (synopsis "StumpWM-style Wayland compositor scripted in Guile Scheme")
  (description
   "minde is a Wayland compositor built on Smithay whose entire policy
layer (frames, groups, keybindings) lives in embedded Guile Scheme, with a
live REPL for runtime reconfiguration.")
  (license license:gpl3+)))
