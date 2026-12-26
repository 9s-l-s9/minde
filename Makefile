SHELL := /bin/sh

# Compiled Scheme bytecode for the development/test loops (see
# compile-scheme). GUILE_LOAD_COMPILED_PATH makes every guile below load the
# .go files instead of re-interpreting (or autocompiling into ~/.cache) the
# module tree on each of the ~30 test processes. A developer's running
# session exports its installed policy bundle and personal configuration;
# the gates must exercise this checkout's files instead.
CCACHE := build/ccache
GUILE_ENV := env -u MINDE_SCHEME_DIR -u MINDE_CONFIG GUILE_LOAD_COMPILED_PATH=$(CURDIR)/$(CCACHE)$${GUILE_LOAD_COMPILED_PATH:+:$$GUILE_LOAD_COMPILED_PATH} GUILE_AUTO_COMPILE=0
GUILE := $(GUILE_ENV) guile --no-auto-compile -L scheme

SCHEME_TESTS := \
	tests/foundation-test.scm \
	tests/property-test.scm \
	tests/demo-manifest-test.scm \
	tests/ui-prompt-test.scm \
	tests/config-test.scm \
	tests/status-test.scm \
	tests/portable-keymap-test.scm \
	tests/input-test.scm \
	tests/selection-test.scm \
	tests/input-config-test.scm \
	tests/frames-test.scm \
	tests/placement-cache-test.scm \
	tests/gaps-test.scm \
	tests/groups-test.scm \
	tests/session-test.scm \
	tests/session-launcher-test.scm \
	tests/unsafe-repl-test.scm \
	tests/layouts-test.scm \
	tests/persistence-test.scm \
	tests/callbacks-test.scm \
	tests/next-pull-test.scm \
	tests/heads-test.scm \
	tests/floats-test.scm \
	tests/menu-test.scm \
	tests/winmgmt-test.scm \
	tests/placement-test.scm \
	tests/dynamic-test.scm \
	tests/ipc-reply-test.scm \
	tests/commands-test.scm \
	tests/control-test.scm \
	tests/guidance-test.scm \
	tests/voice-test.scm \
	tests/control-client-test.scm \
	tests/event-stream-test.scm \
	tests/api-introspect-test.scm

.PHONY: compile-scheme bench-scheme check check-tools check-rust check-cli check-control check-control-e2e check-scheme check-api check-config check-keymaps check-foundation check-ui check-static check-screencast check-e2e check-stress check-soak \
	check-apps check-apps-all check-apps-core check-apps-toolkits check-apps-desktop check-apps-layer check-apps-strict check-docs check-package check-all check-hardware demos \
	docs check-generated-docs check-demos check-foundation-package check-ui-package \
	release-archives check-release-archives release clean-test-output

check: check-tools check-rust check-static check-scheme check-api check-config check-keymaps check-control

check-tools:
	@command -v cargo >/dev/null 2>&1 || { \
		echo "error: cargo is required; enter: guix shell -m manifest.scm" >&2; exit 127; }
	@command -v guile >/dev/null 2>&1 || { \
		echo "error: guile is required; enter: guix shell -m manifest.scm" >&2; exit 127; }

check-rust:
	./check --rust-only

# check-rust already includes this contract; rerun it against an existing build.
check-cli:
	sh tests/check-cli.sh target/debug/minde

# Real Unix-socket clients and offline selector contracts, without a desktop
# or provider credentials. The real compositor scenario is a separate gate.
check-control: compile-scheme
	$(GUILE) tests/message-cli-test.scm
	$(GUILE) tests/control-transport-test.scm
	$(GUILE) tests/control-cli-test.scm
	@if [ -z "$${MINDE_NO_NATIVE_CTL+x}$${MINDE_GUILE+x}" ] && \
	    { [ -x scripts/mindectl-ipc ] || [ -x target/release/mindectl-ipc ] || [ -x target/debug/mindectl-ipc ]; }; then \
		MINDE_NO_NATIVE_CTL=1 $(GUILE) tests/control-cli-test.scm; \
	fi
	$(GUILE) tests/control-agent-test.scm

check-control-e2e:
	sh tests/control-e2e.sh
	sh tests/guidance-e2e.sh
	sh tests/guide-dialog-e2e.sh
	sh tests/assist-e2e.sh
	sh tests/teach-e2e.sh
	sh tests/voice-e2e.sh

check-static:
	@command -v shellcheck >/dev/null 2>&1 || { \
		echo "error: shellcheck is required; enter: guix shell -m manifest-scheme.scm" >&2; exit 127; }
	sh tests/make-gates-test.sh
	sh tests/document-gates-test.sh
	sh tests/ci-prefetch-test.sh
	sh tests/ci-release-test.sh
	sh tests/ci-binary-retention-test.sh
	sh tests/release-notes-test.sh
	sh tests/scheme-cache-test.sh
	sh tests/lint-borrows.sh
	sh tests/lint-hook-borrows.sh
	sh tests/nested-harness-test.sh
	shellcheck -x check debug-tty.sh tests/*.sh tests/lib/*.sh \
		scripts/capture-demos scripts/generate-docs scripts/generate-testing-reference \
		scripts/generate-packaging-reference \
		scripts/minde-cmd scripts/minde-a11y scripts/minde-browser \
		scripts/minde-msg scripts/mindectl scripts/minde-agent \
		scripts/create-release-archives scripts/check-guix-package \
		scripts/ci scripts/ci-release scripts/ci-binary scripts/ci-binary-retention scripts/ci-bootstrap-guix \
		scripts/hardware-report scripts/release scripts/run-nested scripts/compile-scheme

# Compile scheme/**/*.scm (modules, init.scm and the files it loads) to
# $(CCACHE). Rebuild the entire cache when Scheme contents, paths or the
# compiler change, or an output is missing/outdated; unchanged trees are
# reused. default-config.scm is data read by the validator, not code.
compile-scheme:
	@sh scripts/compile-scheme "$(CCACHE)"

# Timing of the frame-sync hot path against stubbed primitives; prints
# numbers, asserts nothing. Arguments: windows, iterations.
# Set `MINDE_BENCH_STATUS=1` to include status generation and per-event
# file writes in a temporary runtime directory.
bench-scheme:
	guile --no-auto-compile -L scheme tests/bench-sync-frames.scm $(BENCH_WINDOWS) $(BENCH_ITERATIONS)

check-scheme: compile-scheme
	@set -eu; for test in $(SCHEME_TESTS); do \
		echo "== $$test =="; \
		$(GUILE) "$$test"; \
	done

check-api: compile-scheme
	$(GUILE) tests/api-test.scm

# tests/config-test.scm and tests/portable-keymap-test.scm belong to
# check-scheme; these two targets only add the gates check-scheme lacks.
check-config: compile-scheme
	$(GUILE_ENV) sh scripts/mindectl check-config scheme/default-config.scm

check-keymaps:
	sh tests/check-portable-defaults.sh

check-foundation: compile-scheme
	env -u DISPLAY -u WAYLAND_DISPLAY \
		$(GUILE) tests/foundation-test.scm

check-ui: compile-scheme
	env -u DISPLAY -u WAYLAND_DISPLAY \
		$(GUILE) tests/ui-prompt-test.scm
	env -u DISPLAY -u WAYLAND_DISPLAY \
		$(GUILE) tests/menu-test.scm

check-screencast:
	sh tests/screencast-e2e.sh

check-e2e:
	@command -v Xvfb >/dev/null 2>&1 || { \
		echo "error: Xvfb is required; add xorg-server to the Guix shell" >&2; exit 127; }
	@command -v xdotool >/dev/null 2>&1 || { \
		echo "error: xdotool is required; add it to the Guix shell" >&2; exit 127; }
	@command -v import >/dev/null 2>&1 || { \
		echo "error: ImageMagick 'import' is required" >&2; exit 127; }
	@command -v jq >/dev/null 2>&1 || { \
		echo "error: jq is required by the portable nested scenario" >&2; exit 127; }
	@command -v foot >/dev/null 2>&1 || { \
		echo "error: foot is required by the run-prompt and portable scenarios" >&2; exit 127; }
	@command -v grim >/dev/null 2>&1 || { \
		echo "error: grim is required by the screen-capture scenario" >&2; exit 127; }
	@command -v identify >/dev/null 2>&1 || { \
		echo "error: ImageMagick 'identify' is required by the screen-capture scenario" >&2; exit 127; }
	@command -v wl-paste >/dev/null 2>&1 || { \
		echo "error: wl-clipboard is required by the clipboard scenario" >&2; exit 127; }
	@command -v wayland-info >/dev/null 2>&1 || { \
		echo "error: wayland-utils (wayland-info) is required by the clipboard/foreign-toplevel scenarios" >&2; exit 127; }
	@command -v wlr-randr >/dev/null 2>&1 || { \
		echo "error: wlr-randr is required by the output-management scenario" >&2; exit 127; }
	@command -v wlopm >/dev/null 2>&1 || { \
		echo "error: wlopm is required by the output-power scenario" >&2; exit 127; }
	@command -v swayidle >/dev/null 2>&1 || { \
		echo "error: swayidle is required by the idle scenario" >&2; exit 127; }
	sh tests/nested-harness-test.sh display
	sh tests/nested-harness-test.sh scenario
	sh tests/init-bytecode-e2e.sh
	sh tests/init-recovery-e2e.sh
	sh tests/winit-errors-e2e.sh
	sh tests/persistence-e2e.sh
	sh tests/gaps-e2e.sh
	sh tests/resize-e2e.sh
	sh tests/guile-boundary-e2e.sh
	sh tests/e2e.sh
	sh tests/portable-e2e.sh
	sh tests/screencapture-e2e.sh
	sh tests/clipboard-e2e.sh
	sh tests/foreign-toplevel-e2e.sh
	sh tests/frame-callbacks-e2e.sh
	sh tests/event-subscribe-e2e.sh
	sh tests/control-e2e.sh
	sh tests/guidance-e2e.sh
	sh tests/guide-dialog-e2e.sh
	sh tests/assist-e2e.sh
	sh tests/teach-e2e.sh
	sh tests/voice-e2e.sh
	sh tests/session-lock-e2e.sh
	sh tests/output-management-e2e.sh
	sh tests/output-scheme-e2e.sh
	sh tests/keyboard-layout-e2e.sh
	sh tests/output-power-e2e.sh
	sh tests/pointer-constraints-e2e.sh
	sh tests/fullscreen-pointer-e2e.sh
	sh tests/fractional-scale-e2e.sh
	sh tests/idle-e2e.sh
	sh tests/cursor-shape-e2e.sh
	sh tests/text-input-e2e.sh
	sh tests/virtual-input-e2e.sh
	sh tests/presentation-tearing-e2e.sh
	sh tests/input-config-e2e.sh
	sh tests/touch-e2e.sh
	sh tests/tablet-e2e.sh

check-stress:
	@command -v Xvfb >/dev/null 2>&1 || { echo "error: Xvfb is required" >&2; exit 127; }
	@command -v xdotool >/dev/null 2>&1 || { echo "error: xdotool is required" >&2; exit 127; }
	@command -v import >/dev/null 2>&1 || { echo "error: ImageMagick 'import' is required" >&2; exit 127; }
	MINDE_E2E_STRESS=1 sh tests/e2e.sh

check-apps: check-apps-core

check-apps-all:
	sh tests/applications.sh

check-apps-core:
	MINDE_APPS_FILTER=foot,wl-clipboard,xterm sh tests/applications.sh

check-apps-toolkits:
	MINDE_APPS_FILTER=gtk3,gtk4,qt5,qt6,sdl2 sh tests/applications.sh

check-apps-desktop:
	MINDE_APPS_FILTER=electron,chromium,firefox,emacs-pgtk sh tests/applications.sh

check-apps-layer:
	MINDE_APPS_FILTER=swaybg,fuzzel,swaylock,eww sh tests/applications.sh

# Release/CI gate: every matrix entry must be installed and pass. The normal
# target records explicit skips so contributors can run a useful subset.
check-apps-strict:
	MINDE_APPS_STRICT=1 sh tests/applications.sh

check-soak:
	sh tests/soak.sh

docs: compile-scheme
	$(GUILE_ENV) sh scripts/generate-docs

check-generated-docs: compile-scheme
	$(GUILE_ENV) sh tests/check-generated-docs.sh

check-docs: check-generated-docs
	@test -s README.md
	@test -s doc/release-roadmap.md
	@test -s doc/api.md
	@test -s doc/tutorial.md
	@test -s doc/configuration.md
	@test -s doc/concepts.md
	@test -s doc/keybindings.md
	@test -s doc/ipc-eww.md
	@test -s doc/agent-control.md
	@test -s doc/debugging.md
	@test -s doc/testing.md
	@test -s doc/architecture.md
	@test -s doc/security.md
	@test -s doc/hardware-validation.md
	@test -s doc/support.md
	@test -s doc/diagnostics.md
	@test -s doc/application-testing.md
	@test -s doc/demonstrations.md
	@test -s doc/releasing.md
	@test -s doc/generated/api-reference.md
	@test -s doc/generated/api-browser.html
	@test -s doc/generated/keybindings.md
	@test -s doc/generated/demo-manifest.json
	@test -s doc/generated/manual.html
	@test -s doc/reusable-packages.md
	sh tests/check-doc-links.sh
	sh tests/check-release-metadata.sh

check-package:
	@command -v guix >/dev/null 2>&1 || { echo "error: guix is required" >&2; exit 127; }
	sh scripts/check-guix-package guix.scm

release-archives:
	@test -n "$(VERSION)" || { echo "error: VERSION is required" >&2; exit 2; }
	sh scripts/create-release-archives "$(VERSION)"

check-release-archives:
	@set -eu; version="$(VERSION)"; \
	if [ -z "$$version" ]; then \
		version=$$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1); \
	fi; \
	rm -rf build/release-check; \
	sh scripts/create-release-archives "$$version" build/release-check/one >/dev/null; \
	sh scripts/create-release-archives "$$version" build/release-check/two >/dev/null; \
	cmp build/release-check/one/minde-$$version.tar.gz \
		build/release-check/two/minde-$$version.tar.gz; \
	cmp build/release-check/one/minde-$$version-vendored.tar.gz \
		build/release-check/two/minde-$$version-vendored.tar.gz; \
	guix shell -m manifest.scm -- sh tests/check-release-archives.sh "$$version" \
		build/release-check/one/minde-$$version.tar.gz \
		build/release-check/one/minde-$$version-vendored.tar.gz

release:
	@test -n "$(VERSION)" || { echo "error: VERSION is required" >&2; exit 2; }
	sh scripts/release "$(VERSION)"

check-foundation-package:
	guix build -f guix/foundation.scm

check-ui-package:
	guix build -f guix/ui.scm

check-all: check check-e2e check-apps check-docs

check-hardware:
	@set -eu; report=$$(sh scripts/hardware-report); \
	echo "hardware snapshot: $$report"; \
	echo "complete it from a spare VT using doc/hardware-validation.md"

demos:
	sh scripts/capture-demos

check-demos: check-generated-docs
	sh tests/check-demos.sh

# Nested gates remove their own directory after success. This removes the
# caller's logs of failed runs and retained benchmark, application and soak
# results.
clean-test-output:
	find "$${TMPDIR:-/tmp}" -maxdepth 1 -name 'minde-test-*' \
		-user "$$(id -un)" -exec rm -rf {} +
