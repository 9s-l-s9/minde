#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Assert that the initialized keyboard and IPC policy came from the compiled
# cache. Covers the absolute-load/package-cache naming regression.
set -eu
cd "$(dirname "$0")/.."
. tests/lib/nested-compositor.sh
nested_output_directory "${MINDE_INIT_E2E_OUT:-}" init-bytecode-e2e
nested_install_cleanup nested_stop
if [ -z "${MINDE_NESTED_PACKAGE:-}" ]; then
    make compile-scheme
    # Child-only package overrides in nested_start are intentionally isolated.
    # shellcheck disable=SC2031
    export GUILE_LOAD_COMPILED_PATH="$PWD/build/ccache"
    # shellcheck disable=SC2031
    export GUILE_AUTO_COMPILE=0
fi
nested_start "$OUT" "${MINDE_INIT_E2E_DISPLAY:-:94}"
compiled=$(scripts/mindectl eval '(begin
  (use-modules (system vm program))
  (map (lambda (procedure name)
         (any (lambda (source)
                (and (string? (cadr source))
                     (string-suffix? name (cadr source))))
              (program-sources procedure)))
       (list wm-handle-key ipc-print-datum event->line describe-api)
       (list "init.scm" "ipc-reply.scm" "event-stream.scm" "api-introspect.scm")))')
[ "$compiled" = '(#t #t #t #t)' ] || {
    echo "error: expected compiled keyboard, IPC, event and API procedures, got $compiled" >&2
    exit 1
}
echo "ok - keyboard, IPC, event and API procedures loaded from compiled bytecode"

keys=$(scripts/mindectl eval '(begin
  (define bytecode-prompt-result #f)
  (read-one-line "test: " (lambda (text) (set! bytecode-prompt-result text)))
  (list (wm-handle-key 0 97 "a")
        (wm-handle-key 0 98 "b" "b")
        (wm-handle-key 0 99 "c" "c" "ignored")
        (wm-handle-key 0 0 "Return" "")
        bytecode-prompt-result
        (procedure-minimum-arity wm-handle-key)))')
[ "$keys" = '(#t #t #t #t "bc" (3 0 #t))' ] || {
    echo "error: unexpected three-, four- or extra-argument key behavior: $keys" >&2
    exit 1
}
echo "ok - compiled key callback accepts all supported argument forms"
# Custom init files must retain their exact-path semantics even if named
# init.scm; they must not accidentally select the bundled init.go instead.
nested_stop
mkdir -p "$OUT/custom"
cat > "$OUT/custom/init.scm" <<'SCM'
(load-from-path "init")
(define minde-custom-init-marker 'custom-init-loaded)
SCM
export MINDE_NESTED_INIT="$OUT/custom/init.scm"
export MINDE_NESTED_LEGACY_KEYMAP=1
nested_start "$OUT/custom-session" "${MINDE_INIT_E2E_DISPLAY:-:94}"
marker=$(scripts/mindectl eval 'minde-custom-init-marker')
[ "$marker" = 'custom-init-loaded' ] || exit 1
echo "ok - custom init.scm still loads the explicitly selected file"
legacy=$(scripts/mindectl eval '(begin
  (use-modules (system vm program))
  (any (lambda (source)
         (and (string? (cadr source))
              (string-suffix? "keymaps/stumpwm.scm" (cadr source))))
       (program-sources (hash-ref %prefix-bindings "r"))))')
[ "$legacy" = '#t' ] || {
    echo "error: optional StumpWM keymap did not load from compiled bytecode" >&2
    exit 1
}
echo "ok - optional StumpWM keymap loaded from compiled bytecode"
