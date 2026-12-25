#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

[ "$#" -eq 2 ] || {
    echo "usage: tests/check-package-contents.sh STORE-PATH VERSION" >&2
    exit 2
}
out=$1
version=$2

fail() {
    echo "package contents: $*" >&2
    exit 1
}

for executable in minde minde-session minde-cmd minde-msg mindectl mindectl-ipc mindectl-guile minde-agent minde-a11y minde-browser; do
    [ -x "$out/bin/$executable" ] || fail "missing executable bin/$executable"
done

[ "$(od -An -N4 -tx1 "$out/bin/mindectl" | tr -d ' \n')" = 7f454c46 ] || fail "bin/mindectl is not ELF"
for name in mindectl-ipc minde-a11y minde-browser; do
    [ "$(readlink "$out/bin/$name")" = mindectl ] || fail "incorrect bin/$name symlink"
done
if LC_ALL=C grep -aEir 'python|pygobject' "$out/bin" >/dev/null; then
    fail "installed executable references Python or PyGObject"
fi

closure=$(guix gc --requisites "$out")
if printf '%s\n' "$closure" | grep -Ei -- '-(python|pygobject|at-spi2-core)'; then
    fail "unexpected accessibility or interpreter dependency in the runtime closure"
fi

# Winit loads the X11 libraries dynamically. A transitive dependency alone
# would not put them on the compositor's search path.
references=$(guix gc --references "$out")
for library in libx11 libxcb libxi libxcursor libxrandr; do
    printf '%s\n' "$references" | grep -Eq -- "-$library-[0-9]" ||
        fail "missing direct reference to $library for the nested backend"
done

for file in \
    share/wayland-sessions/minde.desktop \
    share/xdg-desktop-portal/minde-portals.conf \
    share/minde/default-config.scm \
    share/minde/scheme/init.scm \
    share/minde/scheme/minde/control-help.txt \
    share/minde/scheme/minde/control-usage.txt \
    share/minde/skills/minde-control/SKILL.md \
    share/guile/site/3.0/minde/foundation/geometry.scm \
    share/guile/site/3.0/minde/ui/prompt.scm \
    share/guile/site/3.0/minde/control.scm \
    share/guile/site/3.0/minde/control-client.scm \
    share/guile/site/3.0/minde/control-help.txt \
    share/guile/site/3.0/minde/control-usage.txt \
    share/guile/site/3.0/minde/control-json.scm \
    share/guile/site/3.0/minde/keysyms.scm \
    share/doc/minde/doc/agent-control.md \
    share/doc/minde/doc/screen-sharing.md \
    share/doc/minde/README.md \
    share/doc/minde/CHANGELOG.md \
    share/doc/minde/COPYING \
    share/doc/minde/LICENSES/GPL-3.0-or-later.txt \
    share/doc/minde/LICENSES/MIT.txt \
    share/doc/minde/doc/generated/manual.html; do
    [ -s "$out/$file" ] || fail "missing $file"
done

for interface in ScreenCast Screenshot; do
    grep -Fxq "org.freedesktop.impl.portal.$interface=wlr" \
        "$out/share/xdg-desktop-portal/minde-portals.conf" ||
        fail "missing wlr routing for $interface"
done

actual=$("$out/bin/minde" --version)
case $actual in
    "minde $version ("*")") ;;
    *) fail "unexpected --version output: $actual" ;;
esac

config_dir=$(mktemp -d)
trap 'rm -rf "$config_dir"' EXIT
trap 'exit 1' HUP INT TERM
cat >"$config_dir/keys.scm" <<'EOF'
(minde-config (version 1) (prefix () "Page_Up") (bindings ("M-C-g" windows)))
EOF
(
    # Installed validation must find its pinned library and modules without
    # inheriting a development shell or another installed session's paths.
    unset GUIX_ENVIRONMENT GUILE_LOAD_PATH GUILE_LOAD_COMPILED_PATH \
        LD_LIBRARY_PATH LTDL_LIBRARY_PATH MINDE_GUILE MINDE_SCHEME_DIR
    unset MINDE_NO_NATIVE_CTL MINDE_CTL_DELEGATED MINDE_GUILE_CLIENT
    unset MINDE_ENTRYPOINT
    "$out/bin/minde-a11y" --help | grep -q 'usage: minde-a11y'
    "$out/bin/minde-browser" --help | grep -q 'usage: minde-browser'
    "$out/bin/mindectl" browser --help | grep -q 'usage: minde-browser'
    for command in eval call wait; do
        [ "$("$out/bin/mindectl" "$command" -h)" = "$("$out/bin/mindectl-guile" "$command" --help)" ] ||
            fail "installed $command help differs between launchers"
    done
    native=$(printf '["watch"]\n' | "$out/bin/mindectl" batch)
    case $native in *'not available in batch mode'*) ;; *) fail "native batch did not run" ;; esac
    forced=$(printf '["watch"]\n' | MINDE_NO_NATIVE_CTL=1 "$out/bin/mindectl" batch --)
    [ "$forced" = "$native" ] || fail "batch dispatch differs between control clients"
    cat >"$config_dir/guile" <<'EOF'
#!/bin/sh
echo interpreter-override
EOF
    chmod 700 "$config_dir/guile"
    [ "$(MINDE_GUILE="$config_dir/guile" "$out/bin/mindectl" eval 1)" = interpreter-override ] ||
        fail "installed fallback ignored MINDE_GUILE"
    forced=$(printf '["eval","--","-h"]\n' | MINDE_GUILE="$config_dir/guile" "$out/bin/mindectl" batch)
    case $forced in *interpreter-override*) ;; *) fail "batch ignored MINDE_GUILE" ;; esac
    MINDE_NO_NATIVE_CTL=1 "$out/bin/mindectl" check-config -- "$config_dir/keys.scm"
    env -i HOME="$config_dir" PATH="$PATH" "$out/bin/mindectl" check-config "$config_dir/keys.scm"
    printf '(minde-config (version 1) (prefix () "Pritn") (bindings))\n' >"$config_dir/invalid.scm"
    if "$out/bin/mindectl" check-config "$config_dir/invalid.scm" >"$config_dir/error" 2>&1; then
        fail "standalone checker accepted an unknown XKB key"
    fi
    grep -q 'unknown XKB key name' "$config_dir/error" || fail "standalone checker could not validate keys"
)

if grep -R -F "$(pwd)" "$out/bin/minde-session" "$out/share" >/dev/null; then
    fail "installed text refers to the development checkout"
fi

echo "package contents: complete install for minde $version"
