#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Exercise Guix's real checkout cache without contacting a remote server.
set -eu
cd "$(dirname "$0")/.."
scratch=$(mktemp -d "${TMPDIR:-/tmp}/minde-ci-prefetch.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
trap 'exit 1' HUP INT TERM
export XDG_CACHE_HOME="$scratch/cache" GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES
repo=$scratch/channel
git init -q -b master "$repo"
git -C "$repo" config user.name 'minde CI test'
git -C "$repo" config user.email 'minde-test@example.invalid'
git -C "$repo" commit -q --allow-empty -m 'Pinned revision'
pin=$(git -C "$repo" rev-parse HEAD)
git -C "$repo" commit -q --allow-empty -m 'Newer revision'
export CHANNEL_URL="file://$repo" CHANNEL_PIN="$pin"
cat > "$scratch/channels.scm" <<'SCM'
(list (channel (name 'guix) (url (getenv "CHANNEL_URL")) (commit (getenv "CHANNEL_PIN"))))
SCM
prefetch() { guix repl -q -- guix/ci-prefetch.scm "$scratch/channels.scm"; }

if prefetch >"$scratch/log" 2>&1; then
    echo 'prefetch accepted a Guix channel without a keyring' >&2
    exit 1
fi
grep -Fq 'origin/keyring' "$scratch/log" || { cat "$scratch/log" >&2; exit 1; }
git -C "$repo" branch keyring
prefetch
mv "$repo" "$repo.offline"
# The same lookup that time-machine performs must now work offline, even
# when the pinned commit differs from both branch tips.
guix repl -q -- /dev/stdin "$scratch/channels.scm" <<'SCM'
(use-modules (guix channels) (guix git))
(define ch (car (load (cadr (command-line)))))
(define-values (dir commit relation)
  (update-cached-checkout (channel-url ch) #:ref (channel-reference ch)))
(unless (and (equal? commit (channel-commit ch))
             (zero? (system* "git" "-C" dir "show-ref" "--verify" "--quiet"
                             "refs/remotes/origin/keyring")))
  (error "missing pinned commit or keyring in the Guix cache"))
SCM
echo 'ok - Guix requires the keyring and can check out the pinned commit offline'
