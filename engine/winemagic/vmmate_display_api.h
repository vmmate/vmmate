/* SPDX-License-Identifier: LGPL-2.1-or-later
 * Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors
 *
 * This library is free software; you can redistribute it and/or modify it under the terms of the
 * GNU Lesser General Public License as published by the Free Software Foundation; either version
 * 2.1 of the License, or (at your option) any later version. It is distributed in the hope that
 * it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Lesser General Public License
 * (COPYING.LIB in the engine source drop) for more details.
 */
/*
 * The entry points of vmmate's display core (crates/vmmate-display, closed), which the LGPL
 * winemagic glue (glue.c, gl.c) calls. The core is its own dynamic library,
 * libvmmate_display.dylib; the glue never links it but loads it at run time (vmmate_display.h).
 * scripts/check-ffi.py verifies this list against the Rust exports on every check (a mismatch
 * once passed screen coordinates as a window handle). Booleans cross the boundary as int
 * (Wine's BOOL), never Rust bool.
 *
 * Each entry is VMM_FN( return type, name without its vmm_ prefix, ( parameters ) ). The includer
 * defines VMM_FN, and may include this file several times; changing an entry means bumping
 * VMMATE_DISPLAY_ABI (vmmate_display.h) and GLUE_ABI (crates/vmmate-display/src/lib.rs).
 */
#ifndef VMMATE_DISPLAY_API_H
#define VMMATE_DISPLAY_API_H
#include <stdint.h>
/* Direct3D 11 on Metal (gpu.rs): the glue's window placement callback, which the core calls back
   (gpu.rs PlaceFn; check-ffi.py maps it by name, keep the two in sync by hand). */
typedef void (*vmm_place_fn)( uint64_t hwnd, uint64_t *root, int32_t *x, int32_t *y );
/* Game Mode (crates/vmmate-display gamemode.rs): not VMM_FN entries, winemagic never
   calls them; winemac's lane glue (engine/patches-lane) dlopens the core with VMMATE_GAMEMODE=1
   and finds them with dlsym. report: a window's fullscreen state (covers, shown, active,
   captured as 0/1); event: 1 entered a Space, 2 left it, 3 failed to enter, 4 closing; holds: 1
   while the window is kept in a Space. AppKit main thread only. */
void vmm_gm_report( void *win, int32_t covers, int32_t shown, int32_t active, int32_t captured );
void vmm_gm_event( void *win, int32_t code );
int32_t vmm_gm_holds( void *win );
#endif

VMM_FN( void, screen_size, ( uint32_t *width, uint32_t *height ) )
VMM_FN( uint32_t, screen_refresh, ( void ) )
VMM_FN( void *, frame_create, ( uint64_t hwnd, uint32_t width, uint32_t height ) )
VMM_FN( void, frame_flush, ( void *frame, int32_t left, int32_t top, int32_t right, int32_t bottom, const uint8_t *bits, int32_t src_stride, uint32_t src_w, uint32_t src_h ) )
VMM_FN( void, frame_set_rects, ( void *frame, const int32_t *rects ) )
VMM_FN( void, frame_set_shown, ( void *frame, int32_t shown ) )
VMM_FN( int32_t, frames_shared_popups, ( void ) )
VMM_FN( void, window_destroyed, ( uint64_t hwnd ) )
VMM_FN( void, frame_destroy, ( void *frame ) )
VMM_FN( int32_t, frame_fd, ( void *frame, uint32_t *pixel_offset ) )
VMM_FN( void, frame_blit, ( uint64_t root, int32_t sx, int32_t sy, uint32_t w, uint32_t h, const uint8_t *bgra ) )
/* frame_blit of a present of window hwnd: only its visible region (frame_set_clip) */
VMM_FN( void, frame_blit_of, ( uint64_t hwnd, uint64_t root, int32_t sx, int32_t sy, uint32_t w, uint32_t h, const uint8_t *bgra ) )
/* the visible region of window hwnd's client area for its Direct3D presents: count screen
   rectangles (4 x i32 each, Wine's region data; at most 32); count < 0: presented whole */
VMM_FN( void, frame_set_clip, ( uint64_t hwnd, const int32_t *rects, int32_t count ) )
/* the client rect of top-level window hwnd in its app's (virtual) coordinates (4 x i32) */
VMM_FN( void, frame_set_virtual_client, ( uint64_t hwnd, const int32_t *rect ) )
/* window metadata for an on-screen presenter (winmeta.rs): top-level windows only */
VMM_FN( void, win_text, ( uint64_t hwnd, const uint16_t *text, uint32_t len ) )
VMM_FN( void, win_style, ( uint64_t hwnd, uint32_t style, uint32_t exstyle, uint64_t owner, uint32_t state ) )
VMM_FN( void, win_activated, ( uint64_t hwnd ) )
VMM_FN( void, win_icon, ( uint64_t hwnd, const uint8_t *bgra, uint32_t w, uint32_t h ) )
/* 1: an on-screen presenter is the environment's desktop (Mac title bars, icons) */
VMM_FN( int32_t, presented, ( void ) )
/* the display's DPI (0: the system DPI) and work area (4 x i32; returns 0 when unset) */
VMM_FN( uint32_t, screen_dpi, ( void ) )
VMM_FN( int32_t, screen_work, ( int32_t *rect ) )

VMM_FN( void, dc_set, ( uint64_t hdc, uint64_t top, int32_t origin_x, int32_t origin_y ) )
VMM_FN( void, dc_release, ( uint64_t hdc ) )
VMM_FN( void, dc_put, ( uint64_t hdc, const int32_t *rects, uint32_t count, const uint8_t *bits, int32_t stride, uint32_t src_w, uint32_t src_h, int32_t src_x, int32_t src_y, int32_t dst_x, int32_t dst_y, uint32_t w, uint32_t h ) )

/* mode: 0 legacy 2.1, 1 core 4.1, 2 core 4.1 + compatibility layer (glcompat.rs) */
VMM_FN( void *, gl_context_create, ( int32_t mode, void *share ) )
VMM_FN( void, gl_context_destroy, ( void *ctx ) )
VMM_FN( int32_t, gl_make_current, ( void *ctx ) )
VMM_FN( uint32_t, gl_fb_ensure, ( void **slot, int32_t width, int32_t height, void *ctx, int32_t flags ) )
VMM_FN( void, gl_fb_free, ( void *fb, int32_t ctx_is_current ) )
VMM_FN( void, gl_present, ( void *fb, uint64_t root, int32_t screen_x, int32_t screen_y, int32_t interval ) )
/* wglBindTexImageARB of a pbuffer: its colour buffer `index` (0 front, 1 back) into the texture
   bound to `target` in the current context; 0 if that context cannot see it */
VMM_FN( int32_t, gl_fb_copy_to_texture, ( void *fb, uint32_t target, uint32_t internal_format, uint32_t index ) )
VMM_FN( void *, gl_get_proc_address, ( const uint8_t *name ) )
VMM_FN( void, gl_set_debug, ( int32_t on ) )
/* mode for legacy (< 3.0) requests: 2 (4.1 core + layer) unless VMMATE_GL_LEGACY=apple */
VMM_FN( int32_t, gl_legacy_mode, ( void ) )

/* Direct3D 11 on Metal (gpu.rs): run vmmate-d3d's command ring; presents go to the frame
   of place()'s root window at its client origin (screen coordinates). attach returns 0
   on failure. Nothing may touch the ring or heap during attach (attach before the producer
   publishes them to another thread): the GPU process path replaces their pages in place. */
VMM_FN( uint64_t, gpu_attach, ( void *ring, uint64_t ring_len, void *heap, uint64_t heap_len, vmm_place_fn place ) )
VMM_FN( void, gpu_kick, ( uint64_t handle ) )
/* wakes the executor's own thread for what was committed and returns at once; present_hwnd
   (0: none) is placed with place() on the calling thread first */
VMM_FN( void, gpu_kick_async, ( uint64_t handle, uint64_t present_hwnd ) )
/* blocks until fence `value` completed on the GPU or timeout_ms passed; returns the last
   completed fence (UINT64_MAX: unknown or detached executor) */
VMM_FN( uint64_t, gpu_wait, ( uint64_t handle, uint64_t value, uint32_t timeout_ms ) )
VMM_FN( void, gpu_detach, ( uint64_t handle ) )
/* rev 2.9 (the WoW64 native D3D front, called from the PE side): as gpu_kick, gpu_kick_async and
   gpu_detach, but never calling place(); a window's placement is the last one a Wine-thread call
   looked up. Not VMM_FN entries: winemagic never calls them (only vmmate-d3d-ndll resolves them),
   so its loader neither needs them nor refuses an older library for lacking them; the prototypes
   are declared for check-ffi only (VMM_KNOWN_PROTOTYPES is never defined) */
#ifdef VMM_KNOWN_PROTOTYPES
void vmm_gpu_kick_known(uint64_t handle);
void vmm_gpu_kick_async_known(uint64_t handle);
void vmm_gpu_detach_known(uint64_t handle);
#endif
/* Presents of window hwnd go into layer (a CAMetalLayer: winemac's client-surface Metal view of
   a desktop window), retained by Rust; NULL: back to the window's frame. Returns 1 when
   registered. */
VMM_FN( int32_t, gpu_window_layer, ( uint64_t hwnd, void *layer ) )
/* Vulkan on display "desktop" (win32u's vmmate patch): swapchain image `texture` (an MTLTexture
   MoltenVK rendered on `queue`, its MTLCommandQueue) into window hwnd's registered layer; returns
   the copy's number (0: not presented), which vk_layer_wait waits for before the image is
   written again (returns 1 when done in time), or a VkResult error as a negative int64_t (gfx-v3:
   VK_ERROR_SURFACE_LOST_KHR for an image format the window cannot show, VK_ERROR_OUT_OF_DATE_KHR
   when an earlier image's copy did not complete in time, at most once a second; win32u returns it
   from vkQueuePresentKHR). color_space is the swapchain's VkColorSpaceKHR (gfx-v3b, ABI 6): a
   half-float image of VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT is linear light, sRGB-encoded on the
   way; of any other colour space it is shown as stored */
VMM_FN( uint64_t, vk_layer_present, ( uint64_t hwnd, void *queue, void *texture, uint32_t sync_interval, uint32_t color_space ) )
VMM_FN( int32_t, vk_layer_wait, ( uint64_t n, uint32_t timeout_ms ) )
/* Vulkan of a window without a winemac layer (display "desktop" through the presenter, and
   headless): vk_frame registers (enable) or drops one Vulkan surface of window hwnd, whose
   presents then go into its frame (returns 1 when they do); vk_frame_present copies image
   `texture` on `queue` into the window's frame feed, the window's client origin at screen
   (x, y) in top-level window root's frame (placed by the caller); returns the copy's number
   for vk_layer_wait (0: not presented) or a VkResult error as vk_layer_present does */
VMM_FN( int32_t, vk_frame, ( uint64_t hwnd, int32_t enable ) )
VMM_FN( uint64_t, vk_frame_present, ( uint64_t hwnd, uint64_t root, int32_t x, int32_t y, void *queue, void *texture, uint32_t sync_interval, uint32_t color_space ) )
/* test hook (VMMATE_TEST_SURFACES=1, else 0): a biplanar IOSurface of DXGI format 103/104,
   filled with gpu.rs's test pattern, kept alive; returns its IOSurfaceID (0: failed) */
VMM_FN( uint32_t, gpu_test_surface, ( uint32_t format, uint32_t width, uint32_t height ) )
/* whether IOSurface `surface` can back a width x height NV12 (103) / P010 (104) texture:
   0 yes, 1 no such surface, 2 not of that format or size, 3 past the surface's memory */
VMM_FN( uint32_t, gpu_surface_check, ( uint32_t surface, uint32_t format, uint32_t width, uint32_t height ) )

