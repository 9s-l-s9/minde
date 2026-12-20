// SPDX-License-Identifier: GPL-3.0-or-later
// Private-bus integration probe. Consume exactly the remote and node returned
// by the portal. A globally visible PipeWire node would not test permissions.
#include <gio/gio.h>
#include <gio/gunixfdlist.h>
#include <pipewire/pipewire.h>
#include <spa/param/video/format-utils.h>
#include <errno.h>
#include <linux/dma-buf.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#define DESKTOP "org.freedesktop.portal.Desktop"
#define PATH_DESKTOP "/org/freedesktop/portal/desktop"
#define CAST "org.freedesktop.portal.ScreenCast"

static GDBusConnection *bus;
static GVariant *response;
static const char *request_path;
static struct pw_main_loop *loop;
static struct pw_stream *stream;
static struct spa_video_info_raw video;
enum colors { RED = 1, GREEN = 2, BLUE = 4, BLACK = 8 };
static unsigned seen, wanted = RED | GREEN;
static gint64 started_at, first_ms;
static gboolean cancel, require_dma;
static struct {
    gint64 start, changed, longest;
    guint64 samples, switches;
    unsigned last;
} motion;

static void respond(GDBusConnection *conn, const char *sender, const char *path,
                    const char *iface, const char *signal, GVariant *value, void *data) {
    if (request_path && g_str_equal(path, request_path)) response = g_variant_ref(value);
}

static GVariant *request(const char *method, GVariant *args) {
    GError *error = NULL;
    GVariant *reply = g_dbus_connection_call_sync(bus, DESKTOP, PATH_DESKTOP, CAST,
        method, args, G_VARIANT_TYPE("(o)"), 0, 5000, NULL, &error);
    if (!reply) g_error("%s: %s", method, error->message);
    g_debug("%s requested", method);
    g_variant_get(reply, "(&o)", &request_path);
    while (!response) g_main_context_iteration(NULL, TRUE);
    guint status;
    GVariant *values;
    g_variant_get(response, "(u@a{sv})", &status, &values);
    if (cancel && status == 1 && (g_str_equal(method, "SelectSources") || g_str_equal(method, "Start"))) {
        puts("ok - chooser cancellation");
        exit(0);
    }
    if (status) g_error("%s returned %u", method, status);
    g_clear_pointer(&response, g_variant_unref);
    request_path = NULL;
    g_variant_unref(reply);
    return values;
}

static void format_changed(void *data, uint32_t id, const struct spa_pod *param) {
    if (id != SPA_PARAM_Format || !param) return;
    video = (struct spa_video_info_raw){0};
    if (spa_format_video_raw_parse(param, &video) < 0) g_error("Invalid video format");
    if (require_dma && (!(video.flags & SPA_VIDEO_FLAG_MODIFIER) || video.modifier))
        g_error("Expected a linear DMA-BUF format");
}

static void sync_dma(int fd, uint64_t phase) {
    struct dma_buf_sync sync = { .flags = DMA_BUF_SYNC_READ | phase };
    while (ioctl(fd, DMA_BUF_IOCTL_SYNC, &sync) < 0)
        if (errno != EINTR && errno != EAGAIN) g_error("DMA-BUF sync: %s", g_strerror(errno));
}

// The portal can set maxsize to zero for a DMA-BUF. Query the actual
// allocation and bracket the CPU sample with the kernel's read protocol.
static void sample_pixel(struct spa_data *d, uint64_t offset, uint8_t pixel[4]) {
    if (!require_dma) {
        if (!d->data || offset + 4 > d->maxsize) g_error("Invalid shared memory sample");
        memcpy(pixel, (uint8_t *)d->data + offset, 4);
        return;
    }
    if (d->type != SPA_DATA_DmaBuf || d->fd < 0)
        g_error("Expected a DMA-BUF file descriptor, got type %u and fd %" G_GINT64_FORMAT,
                d->type, (gint64)d->fd);
    off_t size = lseek(d->fd, 0, SEEK_END);
    if (size <= 0 || lseek(d->fd, 0, SEEK_SET) < 0 ||
        offset + d->mapoffset + 4 > (uint64_t)size) g_error("Invalid DMA-BUF sample");
    uint8_t *map = mmap(NULL, size, PROT_READ, MAP_SHARED, d->fd, 0);
    if (map == MAP_FAILED) g_error("DMA-BUF map: %s", g_strerror(errno));
    sync_dma(d->fd, DMA_BUF_SYNC_START);
    memcpy(pixel, map + d->mapoffset + offset, 4);
    sync_dma(d->fd, DMA_BUF_SYNC_END);
    munmap(map, size);
}

static void process(void *data) {
    struct pw_buffer *buffer = pw_stream_dequeue_buffer(stream);
    if (!buffer) return;
    struct spa_data *d = &buffer->buffer->datas[0];
    unsigned w = video.size.width, h = video.size.height;
    // On format changes PipeWire can return a retired buffer with its
    // old pixels still mapped. It cannot prove delivery of the new frame.
    if (w && h && d->chunk->size &&
        !(d->chunk->flags & (SPA_CHUNK_FLAG_CORRUPTED | SPA_CHUNK_FLAG_EMPTY)) &&
        d->chunk->stride >= (int64_t)w * 4) {
        // The monitor includes transient compositor messages and the cursor at the center.
        uint64_t sample = d->chunk->offset + ((uint64_t)h * 3 / 8) * d->chunk->stride + (w/4)*4;
        uint8_t pixel[4];
        sample_pixel(d, sample, pixel);
        // The fixture alternates bright red and green. A frozen, black or
        // unrelated stream cannot pass by merely announcing valid dimensions.
        unsigned color = 0;
        if (pixel[2] > 220 && pixel[1] < 30 && pixel[0] < 30) color = RED;
        if (pixel[1] > 220 && pixel[2] < 30 && pixel[0] < 30) color = GREEN;
        if (pixel[0] > 220 && pixel[1] < 30 && pixel[2] < 30) color = BLUE;
        if (!(pixel[0] | pixel[1] | pixel[2])) color = BLACK;
        if (motion.start) {
            if (color == RED || color == GREEN) {
                ++motion.samples;
                if (color != motion.last) {
                    gint64 now = g_get_monotonic_time();
                    motion.longest = MAX(motion.longest, now - motion.changed);
                    motion.changed = now;
                    if (motion.last) ++motion.switches;
                    motion.last = color;
                }
            }
        } else if (color & wanted) {
            if (!seen) first_ms = (g_get_monotonic_time() - started_at) / 1000;
            seen |= color;
        }
    }
    pw_stream_queue_buffer(stream, buffer);
    if (!motion.start && seen == wanted) pw_main_loop_quit(loop);
}

static void state_changed(void *data, enum pw_stream_state old,
                          enum pw_stream_state state, const char *error) {
    if (state == PW_STREAM_STATE_ERROR) g_error("PipeWire: %s", error);
}

static const struct pw_stream_events events = {
    PW_VERSION_STREAM_EVENTS, .param_changed = format_changed,
    .process = process, .state_changed = state_changed
};

static void stalled(void *data, uint64_t expirations) {
    g_error("Timed out during %s (colors %u of %u)", (char *)data, seen, wanted);
}

// Sample changes, not just deliveries. The timer also detects a source
// that stops sending buffers entirely or freezes just before the end.
static void check_motion(void *data, uint64_t expirations) {
    gint64 now = g_get_monotonic_time();
    guint64 elapsed = (now - motion.start) / G_USEC_PER_SEC;
    guint64 duration = *(guint64 *)data;
    motion.longest = MAX(motion.longest, now - motion.changed);
    if (motion.longest >= G_USEC_PER_SEC)
        g_error("No motion for %" G_GINT64_FORMAT " ms after %" G_GUINT64_FORMAT " s",
                motion.longest / 1000, elapsed);
    if (elapsed % 60 == 0 || elapsed >= duration)
        printf("motion: %" G_GUINT64_FORMAT " s, %" G_GUINT64_FORMAT " samples, "
               "%" G_GUINT64_FORMAT " changes, longest gap %" G_GINT64_FORMAT " ms\n",
               elapsed, motion.samples, motion.switches, motion.longest / 1000);
    if (elapsed >= duration) pw_main_loop_quit(loop);
}

static void watch_motion(guint64 seconds) {
    struct pw_loop *events = pw_main_loop_get_loop(loop);
    struct spa_source *timer = pw_loop_add_timer(events, check_motion, &seconds);
    struct timespec tick = { .tv_sec = 1 };
    motion.start = motion.changed = g_get_monotonic_time();
    if (!timer || pw_loop_update_timer(events, timer, &tick, &tick, false) < 0)
        g_error("Cannot arm motion timer");
    pw_main_loop_run(loop);
    pw_loop_destroy_source(events, timer);
    if (!motion.switches || g_get_monotonic_time() - motion.start < (gint64)seconds * G_USEC_PER_SEC)
        g_error("Motion check ended early or received no color changes");
}

// Drive the private compositor between phases. Keep the same portal
// session, PipeWire node and consumer throughout the presentation.
static void change_frame(const char *id, unsigned colors) {
    guint64 number = 0;
    if (id && !g_ascii_string_to_unsigned(id, 10, 0, G_MAXUINT, &number, NULL))
        g_error("Invalid fixture window");
    g_autofree char *expr = id
        ? g_strdup_printf("(focus-window-by-id! %u)", (unsigned)number)
        : g_strdup("(clear-current-frame!)");
    char *args[] = {"mindectl", "eval", expr, NULL};
    int status;
    GError *error = NULL;
    seen = 0;
    wanted = colors;
    started_at = g_get_monotonic_time();
    if (!g_spawn_sync(NULL, args, NULL, G_SPAWN_SEARCH_PATH | G_SPAWN_STDOUT_TO_DEV_NULL,
                      NULL, NULL, NULL, NULL, &status, &error) ||
        !g_spawn_check_wait_status(status, &error)) g_error("%s", error->message);
    struct pw_loop *events_loop = pw_main_loop_get_loop(loop);
    struct spa_source *timer = pw_loop_add_timer(events_loop, stalled, expr);
    struct timespec deadline = { .tv_sec = 3 };
    if (!timer || pw_loop_update_timer(events_loop, timer, &deadline, NULL, false) < 0)
        g_error("Cannot arm frame timeout");
    pw_main_loop_run(loop);
    pw_loop_destroy_source(events_loop, timer);
    if (seen != wanted || first_ms > 3000) g_error("Stalled during %s", expr);
    printf("ok - frame %s, %ux%u in %" G_GINT64_FORMAT " ms\n",
           expr, video.size.width, video.size.height, first_ms);
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IOLBF, 0);
    gboolean frame = argc == 4 && g_str_equal(argv[1], "frame");
    const char *runtime = g_getenv("MINDE_PRIVATE_PORTAL_TEST");
    if ((!frame && argc != 2) || !runtime || g_strcmp0(runtime, g_getenv("XDG_RUNTIME_DIR"))) return 2;
    cancel = g_str_equal(argv[1], "cancel");
    require_dma = g_strcmp0(g_getenv("MINDE_SCREENCAST_DMABUF"), "1") == 0;
    guint type = cancel ? 3 : frame ? 2 : atoi(argv[1]);
    GError *error = NULL;
    bus = g_bus_get_sync(G_BUS_TYPE_SESSION, NULL, &error);
    if (!bus) g_error("%s", error->message);
    g_dbus_connection_signal_subscribe(bus, DESKTOP, "org.freedesktop.portal.Request",
        "Response", NULL, NULL, 0, respond, NULL, NULL);
    GVariantBuilder create;
    g_variant_builder_init(&create, G_VARIANT_TYPE_VARDICT);
    g_variant_builder_add(&create, "{sv}", "session_handle_token", g_variant_new_string("minde"));
    GVariant *created = request("CreateSession", g_variant_new("(a{sv})", &create));
    const char *session;
    if (!g_variant_lookup(created, "session_handle", "&s", &session))
        g_error("Missing portal session");
    GVariantBuilder opts;
    g_variant_builder_init(&opts, G_VARIANT_TYPE_VARDICT);
    g_variant_builder_add(&opts, "{sv}", "types", g_variant_new_uint32(type));
    g_variant_builder_add(&opts, "{sv}", "cursor_mode", g_variant_new_uint32(2));
    started_at = g_get_monotonic_time();
    g_variant_unref(request("SelectSources", g_variant_new("(oa{sv})", session, &opts)));
    GVariant *started = request("Start", g_variant_new("(osa{sv})", session, "", NULL));
    if (cancel) g_error("Portal unexpectedly started a stream after cancellation");
    GVariant *streams = g_variant_lookup_value(started, "streams", G_VARIANT_TYPE("a(ua{sv})"));
    if (!streams || g_variant_n_children(streams) != 1) g_error("Expected one stream");
    guint node, source_type;
    GVariant *props;
    g_variant_get_child(streams, 0, "(u@a{sv})", &node, &props);
    if (!g_variant_lookup(props, "source_type", "u", &source_type) || source_type != type)
        g_error("Portal selected wrong source type");
    GUnixFDList *fds = NULL;
    GVariant *remote = g_dbus_connection_call_with_unix_fd_list_sync(bus, DESKTOP,
        PATH_DESKTOP, CAST, "OpenPipeWireRemote", g_variant_new("(oa{sv})", session, NULL),
        G_VARIANT_TYPE("(h)"), 0, 5000, NULL, &fds, NULL, &error);
    if (!remote) g_error("%s", error->message);
    int index;
    g_variant_get(remote, "(h)", &index);
    int fd = g_unix_fd_list_get(fds, index, &error);
    if (fd < 0) g_error("%s", error->message);
    pw_init(NULL, NULL);
    loop = pw_main_loop_new(NULL);
    struct pw_context *context = pw_context_new(pw_main_loop_get_loop(loop), NULL, 0);
    struct pw_core *core = pw_context_connect_fd(context, fd, NULL, 0);
    if (!core) g_error("Cannot connect to portal remote");
    stream = pw_stream_new(core, "minde-screencast-test", pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Video", PW_KEY_MEDIA_CATEGORY, "Capture", NULL));
    struct spa_hook hook = {0};
    pw_stream_add_listener(stream, &hook, &events, NULL);
    uint8_t storage[1024];
    struct spa_pod_builder builder = SPA_POD_BUILDER_INIT(storage, sizeof(storage));
    const struct spa_pod *params[2];
    struct spa_video_info_raw preferred = {
        .format = SPA_VIDEO_FORMAT_BGRx,
        .flags = require_dma ? SPA_VIDEO_FLAG_MODIFIER : 0,
        .modifier = 0, // DRM_FORMAT_MOD_LINEAR
    };
    params[0] = spa_format_video_raw_build(&builder, SPA_PARAM_EnumFormat, &preferred);
    preferred.format = SPA_VIDEO_FORMAT_BGRA;
    params[1] = spa_format_video_raw_build(&builder, SPA_PARAM_EnumFormat, &preferred);
    if (pw_stream_connect(stream, PW_DIRECTION_INPUT, node,
        PW_STREAM_FLAG_AUTOCONNECT | (require_dma ? 0 : PW_STREAM_FLAG_MAP_BUFFERS), params, 2) < 0)
        g_error("Cannot connect stream");
    pw_main_loop_run(loop);
    gint64 initial_ms = first_ms;
    if (frame) {
        struct spa_rectangle original = video.size;
        guint64 repeats = 1;
        const char *value = g_getenv("MINDE_PORTAL_RESIZES");
        if (value && !g_ascii_string_to_unsigned(value, 10, 1, 100, &repeats, NULL))
            g_error("MINDE_PORTAL_RESIZES must be between 1 and 100");
        for (guint64 i = 0; i < repeats; ++i) {
            change_frame(argv[3], BLUE);
            if (video.size.width != 640 || video.size.height != 360)
                g_error("Wrong slide dimensions");
            change_frame(NULL, BLACK);
            change_frame(argv[2], RED | GREEN);
            if (video.size.width != original.width || video.size.height != original.height)
                g_error("Did not return to the original size");
        }
        guint64 seconds = 0;
        value = g_getenv("MINDE_PORTAL_SOAK_SECONDS");
        if (value && !g_ascii_string_to_unsigned(value, 10, 0, 86400, &seconds, NULL))
            g_error("Invalid MINDE_PORTAL_SOAK_SECONDS");
        if (seconds) watch_motion(seconds);
    }
    pw_stream_destroy(stream);
    pw_core_disconnect(core);
    pw_context_destroy(context);
    pw_main_loop_destroy(loop);
    pw_deinit();
    if (!g_dbus_connection_call_sync(bus, DESKTOP, session, "org.freedesktop.portal.Session",
        "Close", NULL, NULL, 0, 5000, NULL, &error)) g_error("%s", error->message);
    printf("ok - portal type %u, %ux%u, first color in %" G_GINT64_FORMAT " ms, both colors received, session closed (%s)\n",
           type, video.size.width, video.size.height, initial_ms, require_dma ? "DMA-BUF" : "SHM");
    return seen != wanted || initial_ms > 3000;
}
