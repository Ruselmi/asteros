/* asteros-input: tap/move absolut via zwlr_virtual_pointer_v1 (wlroots).
 *   asteros-input tap  X Y W H    klik kiri di (X,Y) pada output WxH
 *   asteros-input move X Y W H    gerakkan pointer ke (X,Y)
 *   asteros-input swipe X1 Y1 X2 Y2 W H MS  tekan-geser-lepas (scroll/drag)
 * Satu proses per perintah; posisi absolut jadi tidak bergantung riwayat.
 * Lisensi: MIT (kode AsterOS). Protokol: wlr-virtual-pointer-unstable-v1. */
#define _DEFAULT_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <linux/input-event-codes.h>
#include <wayland-client.h>
#include "wlr-virtual-pointer-unstable-v1-client-protocol.h"

static struct wl_seat *seat;
static struct zwlr_virtual_pointer_manager_v1 *manager;

static void registry_global(void *data, struct wl_registry *reg, uint32_t name,
                            const char *iface, uint32_t version) {
    (void)data;
    if (!strcmp(iface, wl_seat_interface.name))
        seat = wl_registry_bind(reg, name, &wl_seat_interface, version < 5 ? version : 5);
    else if (!strcmp(iface, zwlr_virtual_pointer_manager_v1_interface.name))
        manager = wl_registry_bind(reg, name,
            &zwlr_virtual_pointer_manager_v1_interface, version < 2 ? version : 2);
}
static void registry_remove(void *data, struct wl_registry *reg, uint32_t name) {
    (void)data; (void)reg; (void)name;
}
static const struct wl_registry_listener registry_listener = {
    .global = registry_global, .global_remove = registry_remove,
};

static uint32_t now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint32_t)(ts.tv_sec * 1000 + ts.tv_nsec / 1000000);
}

int main(int argc, char **argv) {
    int swipe = !strcmp(argv[1], "swipe");
    if ((swipe && argc != 9) || (!swipe && (argc != 6 ||
            (strcmp(argv[1], "tap") && strcmp(argv[1], "move"))))) {
        fprintf(stderr, "pakai: %s tap|move X Y W H | swipe X1 Y1 X2 Y2 W H MS\n", argv[0]);
        return 2;
    }
    int x = atoi(argv[2]), y = atoi(argv[3]);
    int x2 = swipe ? atoi(argv[4]) : x, y2 = swipe ? atoi(argv[5]) : y;
    int w = atoi(argv[swipe ? 6 : 4]), h = atoi(argv[swipe ? 7 : 5]);
    int ms = swipe ? atoi(argv[8]) : 0;
    if (ms < 50) ms = 50; if (ms > 3000) ms = 3000;
    struct wl_display *display = wl_display_connect(NULL);
    if (!display) { fprintf(stderr, "gagal connect Wayland\n"); return 1; }
    struct wl_registry *reg = wl_display_get_registry(display);
    wl_registry_add_listener(reg, &registry_listener, NULL);
    wl_display_roundtrip(display);
    if (!seat || !manager) {
        fprintf(stderr, "seat/virtual-pointer manager tidak ada (seat=%p manager=%p)\n",
                (void *)seat, (void *)manager);
        return 1;
    }
    struct zwlr_virtual_pointer_v1 *ptr =
        zwlr_virtual_pointer_manager_v1_create_virtual_pointer(manager, seat);
    zwlr_virtual_pointer_v1_motion_absolute(ptr, now_ms(), x, y, w, h);
    zwlr_virtual_pointer_v1_frame(ptr);
    wl_display_roundtrip(display);
    if (swipe) {
        usleep(60000);
        zwlr_virtual_pointer_v1_button(ptr, now_ms(), BTN_LEFT,
            WL_POINTER_BUTTON_STATE_PRESSED);
        zwlr_virtual_pointer_v1_frame(ptr);
        wl_display_roundtrip(display);
        int langkah = ms / 16; if (langkah < 5) langkah = 5;
        for (int i = 1; i <= langkah; i++) {
            int cx = x + (x2 - x) * i / langkah;
            int cy = y + (y2 - y) * i / langkah;
            zwlr_virtual_pointer_v1_motion_absolute(ptr, now_ms(), cx, cy, w, h);
            zwlr_virtual_pointer_v1_frame(ptr);
            wl_display_roundtrip(display);
            usleep(16000);
        }
        zwlr_virtual_pointer_v1_button(ptr, now_ms(), BTN_LEFT,
            WL_POINTER_BUTTON_STATE_RELEASED);
        zwlr_virtual_pointer_v1_frame(ptr);
        wl_display_roundtrip(display);
    } else if (!strcmp(argv[1], "tap")) {
        usleep(60000);
        zwlr_virtual_pointer_v1_button(ptr, now_ms(), BTN_LEFT,
            WL_POINTER_BUTTON_STATE_PRESSED);
        zwlr_virtual_pointer_v1_frame(ptr);
        wl_display_roundtrip(display);
        usleep(60000);
        zwlr_virtual_pointer_v1_button(ptr, now_ms(), BTN_LEFT,
            WL_POINTER_BUTTON_STATE_RELEASED);
        zwlr_virtual_pointer_v1_frame(ptr);
        wl_display_roundtrip(display);
    }
    zwlr_virtual_pointer_v1_destroy(ptr);
    wl_display_roundtrip(display);
    wl_display_disconnect(display);
    return 0;
}
