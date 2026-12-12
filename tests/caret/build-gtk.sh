#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build an isolated, uninstalled GTK 3 input module with immediate updates.
set -eu
dest=${1:?pass a private build directory}
mkdir -p "$dest"
cd "$dest"
if [ -n "${GTK_WAYLAND_SOURCE:-}" ]; then
    cp "$GTK_WAYLAND_SOURCE" upstream.c
else
    curl -fsSL https://raw.githubusercontent.com/GNOME/gtk/3.24.51/modules/input/imwayland.c -o upstream.c
fi
echo '7f5bf63f9ad71da36d625d0870692f49bc6351a71757c0f8ac1fcec38c613c37  upstream.c' | sha256sum -c -
# Replace private build-tree includes with installed headers. Keep the LGPL
# copyright notice and mark this local modification in the generated file.
sed -e '/#include "config.h"/d' \
    -e "s|gdk/wayland/gdkwayland.h|gdk/gdkwayland.h|" \
    -e 's|"gtk/gtkintl.h"|<glib/gi18n.h>|' \
    -e '/context_wayland->cursor_rect = \*rect;/a\
  /* Minde experiment: publish a changed position even after a reset. */\
  if (global && global->text_input && context_wayland->enabled &&\
      global->current == context && context_wayland->window) {\
    notify_cursor_location (context_wayland);\
    commit_state (context_wayland);\
  }' upstream.c >imwayland.c
xml=$(pkg-config --variable=pkgdatadir wayland-protocols)/unstable/text-input/text-input-unstable-v3.xml
wayland-scanner client-header "$xml" text-input-unstable-v3-client-protocol.h
wayland-scanner private-code "$xml" text-input.c
gcc -shared -fPIC -O2 -Wall -Wl,-z,defs -DGETTEXT_PACKAGE='"gtk30"' -DGTK_LOCALEDIR='""' \
    imwayland.c text-input.c -o im-wayland.so $(pkg-config --cflags --libs gtk+-3.0 wayland-client)
