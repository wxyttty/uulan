//! Wayland pointer lock for the viewer's game mode: locks the pointer to the session surface
//! and reports relative motion (`zwp_relative_pointer_v1`). Uses GDK's own Wayland connection
//! and surface; events are dispatched on a private queue drained from the GTK main loop.
//!
//! Built against the generated protocol files in native/proto/.

#include <gdk/gdk.h>
#include <gdk/wayland/gdkwayland.h>
#include <wayland-client.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include "proto/pointer-constraints-unstable-v1-client-protocol.h"
#include "proto/relative-pointer-unstable-v1-client-protocol.h"

typedef struct LockCtx {
    struct wl_display *display;
    struct wl_event_queue *queue;
    struct wl_registry *registry;
    struct zwp_pointer_constraints_v1 *constraints;
    struct zwp_relative_pointer_manager_v1 *rel_mgr;
    struct wl_pointer *pointer;
    struct zwp_relative_pointer_v1 *relative;
    struct zwp_locked_pointer_v1 *locked;
    double dx, dy;
    int is_locked;
    int rel_seen;
} LockCtx;

static void rel_relative_motion(void *data, struct zwp_relative_pointer_v1 *p, uint32_t uh, uint32_t ul,
                                wl_fixed_t dx, wl_fixed_t dy, wl_fixed_t dxu, wl_fixed_t dyu) {
    (void)p; (void)uh; (void)ul; (void)dxu; (void)dyu;
    LockCtx *c = data;
    c->dx += wl_fixed_to_double(dx);
    c->dy += wl_fixed_to_double(dy);
    c->rel_seen++;
}

static const struct zwp_relative_pointer_v1_listener rel_listener = {
    .relative_motion = rel_relative_motion,
};

static void locked_locked(void *data, struct zwp_locked_pointer_v1 *l) {
    (void)l;
    ((LockCtx *)data)->is_locked = 1;
}
static void locked_unlocked(void *data, struct zwp_locked_pointer_v1 *l) {
    (void)l;
    ((LockCtx *)data)->is_locked = 0;
}
static const struct zwp_locked_pointer_v1_listener locked_listener = {
    .locked = locked_locked,
    .unlocked = locked_unlocked,
};

static void reg_global(void *data, struct wl_registry *r, uint32_t name, const char *iface, uint32_t ver) {
    LockCtx *c = data;
    if (strcmp(iface, zwp_pointer_constraints_v1_interface.name) == 0) {
        c->constraints = wl_registry_bind(r, name, &zwp_pointer_constraints_v1_interface, ver < 1 ? ver : 1);
    } else if (strcmp(iface, zwp_relative_pointer_manager_v1_interface.name) == 0) {
        c->rel_mgr = wl_registry_bind(r, name, &zwp_relative_pointer_manager_v1_interface, ver < 1 ? ver : 1);
    }
}
static void reg_remove(void *data, struct wl_registry *r, uint32_t name) { (void)data; (void)r; (void)name; }
static const struct wl_registry_listener reg_listener = { .global = reg_global, .global_remove = reg_remove };

static void lock_free(LockCtx *c) {
    if (!c) return;
    if (c->locked) zwp_locked_pointer_v1_destroy(c->locked);
    if (c->relative) zwp_relative_pointer_v1_destroy(c->relative);
    if (c->pointer) {
        if (wl_pointer_get_version(c->pointer) >= WL_POINTER_RELEASE_SINCE_VERSION) wl_pointer_release(c->pointer);
        else wl_pointer_destroy(c->pointer);
    }
    if (c->rel_mgr) zwp_relative_pointer_manager_v1_destroy(c->rel_mgr);
    if (c->constraints) zwp_pointer_constraints_v1_destroy(c->constraints);
    if (c->registry) wl_registry_destroy(c->registry);
    if (c->queue) wl_event_queue_destroy(c->queue);
    if (c->display) wl_display_flush(c->display);
    free(c);
}

void *uulan_pointer_lock_start(void *gdk_display_ptr, void *gdk_surface_ptr, void *gdk_seat_ptr) {
    GdkDisplay *gdisp = (GdkDisplay *)gdk_display_ptr;
    GdkSurface *gsurf = (GdkSurface *)gdk_surface_ptr;
    GdkSeat *gseat = (GdkSeat *)gdk_seat_ptr;
    if (!gdisp || !gsurf || !gseat) return NULL;
    struct wl_display *display = gdk_wayland_display_get_wl_display(gdisp);
    struct wl_surface *surface = gdk_wayland_surface_get_wl_surface(gsurf);
    struct wl_seat *seat = gdk_wayland_seat_get_wl_seat(gseat);
    if (!display || !surface || !seat) return NULL;

    LockCtx *c = calloc(1, sizeof(LockCtx));
    if (!c) return NULL;
    c->display = display;
    c->queue = wl_display_create_queue(display);
    if (!c->queue) { lock_free(c); return NULL; }
    c->registry = wl_display_get_registry(display);
    wl_proxy_set_queue((struct wl_proxy *)c->registry, c->queue);
    wl_registry_add_listener(c->registry, &reg_listener, c);
    if (wl_display_roundtrip_queue(display, c->queue) < 0) { lock_free(c); return NULL; }
    if (!c->constraints || !c->rel_mgr) {
        // The compositor does not implement pointer constraints / relative pointer.
        lock_free(c);
        return NULL;
    }
    c->pointer = wl_seat_get_pointer(seat);
    if (!c->pointer) { lock_free(c); return NULL; }
    wl_proxy_set_queue((struct wl_proxy *)c->pointer, c->queue);
    c->relative = zwp_relative_pointer_manager_v1_get_relative_pointer(c->rel_mgr, c->pointer);
    zwp_relative_pointer_v1_add_listener(c->relative, &rel_listener, c);
    c->locked = zwp_pointer_constraints_v1_lock_pointer(c->constraints, surface, c->pointer, NULL,
                                                       ZWP_POINTER_CONSTRAINTS_V1_LIFETIME_PERSISTENT);
    zwp_locked_pointer_v1_add_listener(c->locked, &locked_listener, c);
    wl_display_flush(display);
    return c;
}

/// Drains pending events on the lock's own queue and returns the accumulated relative motion.
/// `status` bit0: locked, bit1: at least one relative event arrived.
void uulan_pointer_lock_poll(void *ctx, int *dx, int *dy, int *status) {
    LockCtx *c = (LockCtx *)ctx;
    *dx = 0;
    *dy = 0;
    *status = 0;
    if (!c) return;
    wl_display_dispatch_queue_pending(c->display, c->queue);
    *dx = (int)(c->dx >= 0 ? c->dx + 0.5 : c->dx - 0.5);
    *dy = (int)(c->dy >= 0 ? c->dy + 0.5 : c->dy - 0.5);
    c->dx -= (double)*dx;
    c->dy -= (double)*dy;
    *status = (c->is_locked ? 1 : 0) | (c->rel_seen ? 2 : 0);
    c->rel_seen = 0;
}

void uulan_pointer_lock_stop(void *ctx) {
    lock_free((LockCtx *)ctx);
}
