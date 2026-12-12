// SPDX-License-Identifier: GPL-3.0-or-later
// Private nested Minde only. Occupies the input method slot, never grabs keys.
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include <wayland-client.h>
#include "im.h"

static struct wl_compositor *compositor;
static struct wl_shm *shm;
static struct wl_seat *seat;
static struct zwp_input_method_manager_v2 *manager;
static struct wl_surface *surface;
static struct wl_buffer *marker;
static int active, sensitive, valid, x, y, width, height;

static void global(void *data, struct wl_registry *r, uint32_t id,
                   const char *name, uint32_t version) {
#define GET(obj, type) if (!obj && !strcmp(name, #type)) \
    obj = wl_registry_bind(r, id, &type##_interface, 1)
    GET(compositor, wl_compositor);
    GET(shm, wl_shm);
    GET(seat, wl_seat);
    GET(manager, zwp_input_method_manager_v2);
#undef GET
}
static void removed(void *data, struct wl_registry *r, uint32_t id) {}
static const struct wl_registry_listener registry_events = {global, removed};

#define IM void *data, struct zwp_input_method_v2 *im
static void activate(IM) { active = 1; valid = sensitive = 0; }
static void deactivate(IM) { active = valid = 0; }
static void surrounding(IM, const char *text, uint32_t cursor, uint32_t anchor) {}
static void cause(IM, uint32_t value) {}
static void content(IM, uint32_t hint, uint32_t purpose) {
    // text-input-v3 hidden_text, sensitive_data, password and PIN.
    sensitive = (hint & (64 | 128)) || purpose == 8 || purpose == 9;
}
static void rectangle(void *data, struct zwp_input_popup_surface_v2 *popup,
                      int32_t left, int32_t top, int32_t w, int32_t h) {
    valid = active && w >= 0 && h > 0;
    x = left; y = top; width = w; height = h;
}
static void done(IM) {
    // Acknowledge the batch without editing. Chromium waits for this
    // before submitting further cursor rectangles.
    static uint32_t serial;
    ++serial;
    if (active) zwp_input_method_v2_commit(im, serial);
    int show = active && valid && !sensitive;
    wl_surface_attach(surface, show ? marker : NULL, 0, 0);
    wl_surface_damage(surface, 0, 0, 3, 16);
    wl_surface_commit(surface);
    if (show) printf("rect %d %d %d %d\n", x, y, width, height);
    else puts("hidden");
    fflush(stdout);
}
static void unavailable(IM) { fputs("Input method unavailable\n", stderr); exit(1); }
static const struct zwp_input_method_v2_listener events = {
    activate, deactivate, surrounding, cause, content, done, unavailable
};
static const struct zwp_input_popup_surface_v2_listener positions = {rectangle};

int main(void) {
    const char *runtime = getenv("XDG_RUNTIME_DIR");
    const char *nested = getenv("MINDE_CARET_TEST_RUNTIME");
    if (!nested || !runtime || strcmp(nested, runtime) || getenv("WAYLAND_SOCKET"))
        return 2;
    struct wl_display *d = wl_display_connect(NULL);
    if (!d) return 1;
    struct wl_registry *reg = wl_display_get_registry(d);
    wl_registry_add_listener(reg, &registry_events, NULL);
    if (wl_display_roundtrip(d) < 0 || !seat || !shm || !compositor || !manager)
        return 1;

    uint32_t pixels[3 * 16];
    for (size_t i = 0; i < 3 * 16; ++i) pixels[i] = 0xff00eac5;
    int fd = memfd_create("caret", MFD_CLOEXEC);
    if (fd < 0 || write(fd, pixels, sizeof pixels) != sizeof pixels) return 1;
    struct wl_shm_pool *pool = wl_shm_create_pool(shm, fd, sizeof pixels);
    close(fd);
    marker = wl_shm_pool_create_buffer(pool, 0, 3, 16, 12, WL_SHM_FORMAT_ARGB8888);
    wl_shm_pool_destroy(pool);
    surface = wl_compositor_create_surface(compositor);
    struct wl_region *empty = wl_compositor_create_region(compositor);
    wl_surface_set_input_region(surface, empty);
    wl_region_destroy(empty);
    struct zwp_input_method_v2 *im =
        zwp_input_method_manager_v2_get_input_method(manager, seat);
    zwp_input_method_v2_add_listener(im, &events, NULL);
    struct zwp_input_popup_surface_v2 *popup =
        zwp_input_method_v2_get_input_popup_surface(im, surface);
    zwp_input_popup_surface_v2_add_listener(popup, &positions, NULL);
    if (wl_display_roundtrip(d) < 0) return 1;
    puts("ready"); fflush(stdout);
    while (wl_display_dispatch(d) >= 0) {}
    return 1;
}
