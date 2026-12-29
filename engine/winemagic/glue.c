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
 * winemagic: VMMate's headless display driver (unix side). This file is only the C glue
 * Wine's ABI requires (the user_driver_funcs table and window_surface layout come from
 * Wine's headers, so the compiler guarantees them); the logic lives in Rust
 * (crates/vmmate-display), a separate dynamic library this module loads at run time and never
 * links (vmmate_display.h). Unset callbacks fall back to Wine's null driver.
 */
#include "config.h"
#include <stdarg.h>
#include <stdlib.h>
#include <unistd.h>
#include <string.h>
#include <dlfcn.h>
#include <pthread.h>
#include <time.h>
#ifdef __APPLE__
#include <mach-o/dyld.h>
#endif
#include "ntstatus.h"
#define WIN32_NO_STATUS
#include "windef.h"
#include "winbase.h"
#include "ntgdi.h"
#include "ntuser.h"
#include "wine/gdi_driver.h"
#include "wine/unixlib.h"
#include "wine/server.h"

/* vmmate's display core (closed), loaded at run time from its own dylib; this file defines the loader */
#define VMMATE_DISPLAY_LOADER
#include "vmmate_display.h"
#include "occlude.h"

struct magic_surface
{
    struct window_surface header;
    void                 *frame;
    BOOL                  shared;  /* surface bits are the frame file's pixel pages */
};

static void magic_surface_set_clip( struct window_surface *surface, const RECT *rects, UINT count )
{
}

static BOOL magic_surface_flush( struct window_surface *surface, const RECT *rect, const RECT *dirty,
                                 const BITMAPINFO *color_info, const void *color_bits, BOOL shape_changed,
                                 const BITMAPINFO *shape_info, const void *shape_bits )
{
    struct magic_surface *ms = (struct magic_surface *)surface;
    int width = color_info->bmiHeader.biWidth, height = abs( color_info->bmiHeader.biHeight );

    /* color_bits start at rect's origin; dirty is in the same (window) coordinates */
    if (ms->frame && color_info->bmiHeader.biBitCount == 32)
        vmmate_display.frame_flush( ms->frame, dirty->left - rect->left, dirty->top - rect->top,
                         dirty->right - rect->left, dirty->bottom - rect->top,
                         ms->shared ? NULL : color_bits, width * 4, width, height );
    return TRUE;
}

static void magic_surface_destroy( struct window_surface *surface )
{
    struct magic_surface *ms = (struct magic_surface *)surface;
    vmmate_display.frame_destroy( ms->frame );
    ms->frame = NULL;
}

static const struct window_surface_funcs magic_surface_funcs =
{
    magic_surface_set_clip,
    magic_surface_flush,
    magic_surface_destroy
};

/* A DIB section on the frame file (CreateDIBSection with a file mapping, as on Windows):
   the window surface draws straight into the frame, so other processes' drawing into the
   frame (Chromium's GPU process presenting into the browser window) stays part of it. */
static HBITMAP frame_bitmap( void *frame, const BITMAPINFO *info )
{
    HANDLE file = 0, section = 0;
    HBITMAP bitmap = 0;
    uint32_t offset;
    int fd = vmmate_display.frame_fd( frame, &offset );

    if (fd < 0) return 0;
    if (!wine_server_fd_to_handle( fd, GENERIC_READ | GENERIC_WRITE | SYNCHRONIZE, 0, &file ) &&
        !NtCreateSection( &section, SECTION_MAP_READ | SECTION_MAP_WRITE | SECTION_QUERY, NULL, NULL,
                          PAGE_READWRITE, SEC_COMMIT, file ))
        bitmap = NtGdiCreateDIBSection( 0, section, offset, info, DIB_RGB_COLORS, 0, 0, 0, NULL );
    if (section) NtClose( section );
    if (file) NtClose( file );
    close( fd );
    return bitmap;
}

/* An owned popup without a caption, in a process none of whose windows is drawn from outside. */
static BOOL private_surface( HWND hwnd )
{
    DWORD style = NtUserGetWindowLongW( hwnd, GWL_STYLE );

    if ((style & (WS_POPUP | WS_CHILD)) != WS_POPUP || (style & WS_CAPTION) == WS_CAPTION) return FALSE;
    if (!NtUserGetWindowRelative( hwnd, GW_OWNER )) return FALSE;
    return !vmmate_display.frames_shared_popups();
}

static BOOL magic_CreateWindowSurface( HWND hwnd, BOOL layered, const RECT *surface_rect,
                                       struct window_surface **surface )
{
    char buffer[FIELD_OFFSET( BITMAPINFO, bmiColors[256] )];
    BITMAPINFO *info = (BITMAPINFO *)buffer;
    struct window_surface *previous = *surface, *created;
    HBITMAP bitmap;
    void *frame;
    int width = surface_rect->right - surface_rect->left, height = surface_rect->bottom - surface_rect->top;

    if (previous && previous->funcs == &magic_surface_funcs &&
        EqualRect( &previous->rect, surface_rect )) return TRUE;
    if (width <= 0 || height <= 0) return FALSE;

    memset( info, 0, sizeof(*info) );
    info->bmiHeader.biSize        = sizeof(info->bmiHeader);
    info->bmiHeader.biWidth       = width;
    info->bmiHeader.biHeight      = -height; /* top-down */
    info->bmiHeader.biPlanes      = 1;
    info->bmiHeader.biBitCount    = 32;
    info->bmiHeader.biSizeImage   = width * height * 4;
    info->bmiHeader.biCompression = BI_RGB;

    frame = vmmate_display.frame_create( (UINT64)(ULONG_PTR)hwnd, width, height );
    /* Owned popups (menus, tooltips, autocomplete lists) draw into private memory that the
       flush copies into the frame: creating and destroying such a surface then costs no
       wineserver round trip, where a DIB section on the frame file costs ~7 (fd to handle,
       section, map/unmap view, closes). Top-level windows, and every
       window once another process has drawn into one of ours (its drawing must stay part
       of the surface), keep sharing the frame's pages. */
    bitmap = frame && !private_surface( hwnd ) ? frame_bitmap( frame, info ) : 0;
    if (!(created = window_surface_create( sizeof(struct magic_surface), &magic_surface_funcs,
                                           hwnd, surface_rect, info, bitmap )))
    {
        if (bitmap) NtGdiDeleteObjectApp( bitmap );
        vmmate_display.frame_destroy( frame );
        return FALSE;
    }
    ((struct magic_surface *)created)->frame = frame;
    ((struct magic_surface *)created)->shared = bitmap != 0;
    if (previous) window_surface_release( previous );
    *surface = created;
    return TRUE;
}

/* Window metadata for an on-screen presenter (crates/vmmate-display/src/winmeta.rs): the title,
   styles, owner, state, activations and icon of top-level windows. Wine runs these hooks in the
   window's own thread. */
static BOOL top_level( HWND hwnd )
{
    if (!hwnd || hwnd == NtUserGetDesktopWindow()) return FALSE;
    if (NtUserGetWindowLongW( hwnd, GWL_STYLE ) & WS_CHILD) return FALSE;
    return NtUserGetAncestor( hwnd, GA_PARENT ) == NtUserGetDesktopWindow();
}

static void report_style( HWND hwnd )
{
    DWORD style = NtUserGetWindowLongW( hwnd, GWL_STYLE );
    DWORD exstyle = NtUserGetWindowLongW( hwnd, GWL_EXSTYLE );
    HWND owner = NtUserGetWindowRelative( hwnd, GW_OWNER );
    UINT state = ((style & WS_MINIMIZE) ? 1 : 0) | ((style & WS_MAXIMIZE) ? 2 : 0);
    vmmate_display.win_style( (UINT64)(ULONG_PTR)hwnd, style, exstyle, (UINT64)(ULONG_PTR)owner, state );
}

static void magic_SetWindowText( HWND hwnd, LPCWSTR text )
{
    UINT len = 0;
    if (!top_level( hwnd )) return;
    if (text) while (len < 4096 && text[len]) len++;
    vmmate_display.win_text( (UINT64)(ULONG_PTR)hwnd, (const uint16_t *)text, len );
}

static void magic_SetWindowStyle( HWND hwnd, INT offset, STYLESTRUCT *style )
{
    if (top_level( hwnd )) report_style( hwnd );
}

static void magic_ActivateWindow( HWND hwnd, HWND previous )
{
    if (top_level( hwnd )) vmmate_display.win_activated( (UINT64)(ULONG_PTR)hwnd );
}

/* The window's big icon as straight-alpha BGRA for the Dock (presented environments only): the
   colour bitmap's alpha, or the AND mask's where the icon has none. Monochrome icons are left out. */
static void magic_SetWindowIcons( HWND hwnd, HICON icon, const ICONINFO *ii, HICON icon_small,
                                  const ICONINFO *ii_small )
{
    char buffer[FIELD_OFFSET( BITMAPINFO, bmiColors[256] )];
    BITMAPINFO *info = (BITMAPINFO *)buffer;
    unsigned int *bits = NULL, *mask = NULL;
    BITMAP bm;
    HDC hdc;
    int i, n, alpha = 0;

    if (!vmmate_display.presented() || !top_level( hwnd )) return;
    if (!ii || !ii->hbmColor || !NtGdiExtGetObjectW( ii->hbmColor, sizeof(bm), &bm )) return;
    if (bm.bmWidth <= 0 || bm.bmHeight <= 0 || bm.bmWidth > 256 || bm.bmHeight > 256) return;
    n = bm.bmWidth * bm.bmHeight;
    if (!(bits = malloc( n * 4 )) || !(mask = malloc( n * 4 ))) goto done;
    if (!(hdc = NtGdiCreateCompatibleDC( 0 ))) goto done;
    memset( info, 0, sizeof(*info) );
    info->bmiHeader.biSize        = sizeof(info->bmiHeader);
    info->bmiHeader.biWidth       = bm.bmWidth;
    info->bmiHeader.biHeight      = -bm.bmHeight;
    info->bmiHeader.biPlanes      = 1;
    info->bmiHeader.biBitCount    = 32;
    info->bmiHeader.biCompression = BI_RGB;
    info->bmiHeader.biSizeImage   = n * 4;
    if (NtGdiGetDIBitsInternal( hdc, ii->hbmColor, 0, bm.bmHeight, bits, info, DIB_RGB_COLORS, 0, 0 ))
    {
        for (i = 0; i < n && !alpha; i++) alpha = (bits[i] >> 24) != 0;
        if (!alpha && ii->hbmMask &&
            NtGdiGetDIBitsInternal( hdc, ii->hbmMask, 0, bm.bmHeight, mask, info, DIB_RGB_COLORS, 0, 0 ))
            for (i = 0; i < n; i++) bits[i] = (bits[i] & 0xffffff) | ((mask[i] & 0xffffff) ? 0 : 0xff000000);
        else if (!alpha)
            for (i = 0; i < n; i++) bits[i] |= 0xff000000;
        vmmate_display.win_icon( (UINT64)(ULONG_PTR)hwnd, (const uint8_t *)bits, bm.bmWidth, bm.bmHeight );
    }
    NtGdiDeleteObjectApp( hdc );
done:
    free( bits );
    free( mask );
}

/* Presented environments (vmmate_display.presented): a window with a caption gets a Mac title bar
   (and frame) from the presenter, so Wine draws neither; win32u then makes the window's visible
   rect, and so its surface, the window less those parts (as for winemac). Without a presenter the
   frame keeps Wine's own caption, which screenshots show. */
static BOOL magic_GetWindowStyleMasks( HWND hwnd, UINT style, UINT ex_style, UINT *style_mask,
                                       UINT *ex_style_mask )
{
    if (!vmmate_display.presented()) return FALSE;
    *style_mask = *ex_style_mask = 0;
    if ((style & WS_CAPTION) == WS_CAPTION && !(ex_style & WS_EX_LAYERED))
    {
        *style_mask |= WS_CAPTION;
        *ex_style_mask |= WS_EX_TOOLWINDOW;
        if (style & WS_THICKFRAME) *style_mask |= WS_THICKFRAME;
        *style_mask |= WS_DLGFRAME;
        *ex_style_mask |= WS_EX_DLGMODALFRAME;
    }
    return TRUE;
}

static void magic_presenter_forget( HWND h );

/* A destroyed window's frame reads as hidden (the file may outlive the window); a presenting
   window leaves the presenter table, and the core forgets its visible region. */
static void magic_DestroyWindow( HWND hwnd )
{
    magic_presenter_forget( hwnd );
    vmmate_display.window_destroyed( (uint64_t)(ULONG_PTR)hwnd );
}

/* Tell the frame where the window is, so VMMate can crop window / client area. */
static void magic_WindowPosChanged( HWND hwnd, HWND insert_after, HWND owner_hint, UINT swp_flags,
                                    const struct window_rects *new_rects, struct window_surface *surface )
{
    int r[12];
    RECT window = new_rects->window, client = new_rects->client, visible = new_rects->visible, present;
    if (top_level( hwnd )) report_style( hwnd );
    /* the desktop window's frame is marked by its handle (a fullscreen window has its rect) */
    else if (hwnd == NtUserGetDesktopWindow())
        vmmate_display.win_style( (UINT64)(ULONG_PTR)hwnd, NtUserGetWindowLongW( hwnd, GWL_STYLE ),
                                  NtUserGetWindowLongW( hwnd, GWL_EXSTYLE ), 0, 4 /* STATE_DESKTOP */ );
    if (!surface || surface->funcs != &magic_surface_funcs) return;
    /* The frame records where the surface's pixel (0,0) is on the screen (its visible
       rect). For fullscreen windows win32u hands the driver a visible rect covering the
       whole monitor (map_window_rects_virt_to_raw: letterbox bars of an emulated mode of
       another aspect ratio; the present rect of a D3D fullscreen window) while the surface
       stays the size of the window or present rect. */
    if (NtUserGetPresentRect( hwnd, &present, ~0u ))
        window = client = visible = present;
    else if ((swp_flags & WINE_SWP_FULLSCREEN) && !EqualRect( &visible, &window ) &&
             visible.left <= window.left && visible.top <= window.top &&
             visible.right >= window.right && visible.bottom >= window.bottom)
        visible = window;
    r[0] = window.left;  r[1] = window.top;
    r[2] = window.right; r[3] = window.bottom;
    r[4] = client.left;  r[5] = client.top;
    r[6] = client.right; r[7] = client.bottom;
    r[8] = visible.left; r[9] = visible.top;
    r[10] = visible.right; r[11] = visible.bottom;
    vmmate_display.frame_set_rects( ((struct magic_surface *)surface)->frame, r );
    /* shown or hidden, for an on-screen presenter (vmmate-present): a hidden window keeps
       its surface and frame */
    {
        int shown = (NtUserGetWindowLongW( hwnd, GWL_STYLE ) & WS_VISIBLE) != 0;
        if (swp_flags & SWP_HIDEWINDOW) shown = 0;
        else if (swp_flags & SWP_SHOWWINDOW) shown = 1;
        vmmate_display.frame_set_shown( ((struct magic_surface *)surface)->frame, shown );
    }
}

/* One GPU, one monitor at the virtual screen size and refresh rate (Rust: VMMATE_SCREEN,
   default 1920x1080@60), reported as the only host mode. With exactly one host mode win32u
   emulates display modes itself (sysparams.c add_modes/get_virtual_modes, as for winewayland):
   the mode list is every common size up to the screen's at 8, 16 and 32 bpp, the current mode
   is kept per source in the volatile registry, monitor and window rectangles are scaled between
   it and the screen, and WM_DISPLAYCHANGE is broadcast on a change. Listing several host modes
   instead (as before 2026-10-18) made win32u take them as real: every ChangeDisplaySettings
   "succeeded" and was then overwritten by this callback's current mode, and there were no
   8/16 bpp modes. */
static UINT magic_UpdateDisplayDevices( const struct gdi_device_manager *manager, void *param )
{
    static const DWORD source_flags = DISPLAY_DEVICE_ATTACHED_TO_DESKTOP | DISPLAY_DEVICE_PRIMARY_DEVICE |
                                      DISPLAY_DEVICE_VGA_COMPATIBLE;
    struct pci_id pci_id = { 0 };
    struct gdi_monitor monitor = { 0 };
    DEVMODEW current, mode;
    uint32_t width, height, dpi;

    vmmate_display.screen_size( &width, &height );
    SetRect( &monitor.rc_monitor, 0, 0, width, height );
    monitor.rc_work = monitor.rc_monitor;
    /* a presented desktop: the Mac screen less its menu bar and Dock, where maximized windows go */
    {
        int32_t work[4];
        if (vmmate_display.screen_work( work )) SetRect( &monitor.rc_work, work[0], work[1], work[2], work[3] );
    }

    memset( &current, 0, sizeof(current) );
    current.dmSize = sizeof(current);
    current.dmFields = DM_DISPLAYORIENTATION | DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL |
                       DM_DISPLAYFLAGS | DM_DISPLAYFREQUENCY | DM_POSITION;
    current.dmBitsPerPel = 32;
    current.dmPelsWidth = width;
    current.dmPelsHeight = height;
    current.dmDisplayFrequency = vmmate_display.screen_refresh();

    mode = current;
    mode.dmFields &= ~DM_POSITION;

    /* "Wine Adapter": win32u names the GPU after the Vulkan / VMMATE_GPU device it matches (the
       Metal device's name, e.g. "Apple M2 Pro"), so the registry, WMI, SetupAPI, D3DKMT and
       VMMate's DXGI/D3D9 (crates/vmmate-d3d/src/gpuident.rs) report one honest identity */
    manager->add_gpu( "Wine Adapter", &pci_id, NULL, param );
    /* the display's DPI: 192 for a Retina screen shown at its pixel size (presented desktop),
       else the system DPI as other drivers report it */
    dpi = vmmate_display.screen_dpi();
    if (!dpi) dpi = NtUserGetSystemDpiForProcess( NULL );
    manager->add_source( "Default", source_flags, dpi, param );
    manager->add_monitor( &monitor, param );
    manager->add_modes( &current, 1, &mode, param );
    return STATUS_SUCCESS;
}

/* Mode changes are virtual: win32u has validated the modes against the emulated list and
   records the new current mode itself once this returns success; the Mac's display is never
   touched. A fullscreen window in a smaller mode is scaled up to the screen (raw) size. */
static LONG magic_ChangeDisplaySettings( LPDEVMODEW displays, LPCWSTR primary_name, HWND hwnd,
                                         DWORD flags, LPVOID lparam )
{
    return DISP_CHANGE_SUCCESSFUL;
}

static BOOL magic_CreateWindow( HWND hwnd )
{
    return TRUE;
}

/* Window DCs of other processes' windows have no surface; their drawing reaches these
   display-driver DC functions. Rust (dc.rs) writes it into the window's frame. Only
   PutImage is implemented: GDI turns blits from memory DCs into it, and converts every
   source format to the 32-bit one we ask for. */
struct magic_pdev
{
    struct gdi_physdev dev;
};

static const struct user_driver_funcs magic_funcs;

static BOOL magic_CreateDC( PHYSDEV *pdev, LPCWSTR device, LPCWSTR output, const DEVMODEW *devmode )
{
    struct magic_pdev *p = calloc( 1, sizeof(*p) );
    if (!p) return FALSE;
    push_dc_driver( pdev, &p->dev, &magic_funcs.dc_funcs );
    return TRUE;
}

static BOOL magic_DeleteDC( PHYSDEV dev )
{
    vmmate_display.dc_release( (UINT64)(ULONG_PTR)dev->hdc );
    free( dev );
    return TRUE;
}

static DWORD magic_PutImage( PHYSDEV dev, HRGN clip, BITMAPINFO *info, const struct gdi_image_bits *bits,
                             struct bitblt_coords *src, struct bitblt_coords *dst, DWORD rop )
{
    const DWORD *masks = (const DWORD *)info->bmiColors;
    RGNDATA *data = NULL;
    int width, height, stride;

    if (info->bmiHeader.biPlanes != 1 || info->bmiHeader.biBitCount != 32 ||
        (info->bmiHeader.biCompression != BI_RGB &&
         !(info->bmiHeader.biCompression == BI_BITFIELDS &&
           masks[0] == 0xff0000 && masks[1] == 0x00ff00 && masks[2] == 0x0000ff)))
    {
        info->bmiHeader.biPlanes      = 1;
        info->bmiHeader.biBitCount    = 32;
        info->bmiHeader.biCompression = BI_RGB;
        info->bmiHeader.biClrUsed     = 0;
        return ERROR_BAD_FORMAT;
    }
    if (!bits) return ERROR_SUCCESS;  /* format query */
    width  = src->visrect.right - src->visrect.left;
    height = src->visrect.bottom - src->visrect.top;
    if (width != dst->visrect.right - dst->visrect.left || height != dst->visrect.bottom - dst->visrect.top)
        return ERROR_TRANSFORM_NOT_SUPPORTED;  /* GDI stretches, then calls again */
    if (rop != SRCCOPY || width <= 0 || height <= 0) return ERROR_SUCCESS;

    if (clip)
    {
        DWORD size = NtGdiGetRegionData( clip, 0, NULL );
        if (size && (data = malloc( size )) && !NtGdiGetRegionData( clip, size, data ))
        {
            free( data );
            data = NULL;
        }
        if (!data) return ERROR_OUTOFMEMORY;
    }
    stride = info->bmiHeader.biWidth * 4;
    vmmate_display.dc_put( (UINT64)(ULONG_PTR)dev->hdc, data ? (const int32_t *)data->Buffer : NULL,
                data ? data->rdh.nCount : 0, bits->ptr,
                info->bmiHeader.biHeight > 0 ? -stride : stride,
                info->bmiHeader.biWidth, abs( info->bmiHeader.biHeight ),
                src->visrect.left, src->visrect.top, dst->visrect.left, dst->visrect.top, width, height );
    free( data );
    return ERROR_SUCCESS;
}

/* Gamma ramps (board-fix5): Windows keeps one per display and Get/SetDeviceGammaRamp on a display DC
   succeed; the null driver refused both (gdi32:dc 565, 1285), so games that save, change and restore the
   gamma saw failures. The display is virtual, so the ramp is kept, not applied: per process, starting as
   the identity ramp (win32u's check_gamma_ramps has already rejected flat, inverted and too bright ones). */
static WORD magic_gamma[3][256];
static pthread_once_t magic_gamma_once = PTHREAD_ONCE_INIT;
static pthread_mutex_t magic_gamma_lock = PTHREAD_MUTEX_INITIALIZER;

static void magic_gamma_init(void)
{
    int c, i;
    for (c = 0; c < 3; c++) for (i = 0; i < 256; i++) magic_gamma[c][i] = i * 257;
}

static BOOL magic_GetDeviceGammaRamp( PHYSDEV dev, void *ramp )
{
    pthread_once( &magic_gamma_once, magic_gamma_init );
    pthread_mutex_lock( &magic_gamma_lock );
    memcpy( ramp, magic_gamma, sizeof(magic_gamma) );
    pthread_mutex_unlock( &magic_gamma_lock );
    return TRUE;
}

static BOOL magic_SetDeviceGammaRamp( PHYSDEV dev, void *ramp )
{
    pthread_once( &magic_gamma_once, magic_gamma_init );
    pthread_mutex_lock( &magic_gamma_lock );
    memcpy( magic_gamma, ramp, sizeof(magic_gamma) );
    pthread_mutex_unlock( &magic_gamma_lock );
    return TRUE;
}

static void magic_GetDC( HDC hdc, HWND hwnd, HWND top, const RECT *win_rect, const RECT *top_rect, DWORD flags )
{
    vmmate_display.dc_set( (UINT64)(ULONG_PTR)hdc, (UINT64)(ULONG_PTR)top, win_rect->left, win_rect->top );
}

static void magic_ReleaseDC( HWND hwnd, HDC hdc )
{
    vmmate_display.dc_release( (UINT64)(ULONG_PTR)hdc );
}

struct opengl_funcs;
struct opengl_driver_funcs;
extern UINT magic_OpenGLInit( UINT version, const struct opengl_funcs *opengl_funcs,
                              const struct opengl_driver_funcs **driver_funcs );

static const struct user_driver_funcs magic_funcs =
{
    .dc_funcs.pCreateDC   = magic_CreateDC,
    .dc_funcs.pDeleteDC   = magic_DeleteDC,
    .dc_funcs.pPutImage   = magic_PutImage,
    .dc_funcs.pGetDeviceGammaRamp = magic_GetDeviceGammaRamp,
    .dc_funcs.pSetDeviceGammaRamp = magic_SetDeviceGammaRamp,
    .dc_funcs.priority    = GDI_PRIORITY_GRAPHICS_DRV,
    .pGetDC               = magic_GetDC,
    .pReleaseDC           = magic_ReleaseDC,
    .pOpenGLInit          = magic_OpenGLInit,
    .pCreateWindow        = magic_CreateWindow,
    .pDestroyWindow       = magic_DestroyWindow,
    .pSetWindowText       = magic_SetWindowText,
    .pSetWindowStyle      = magic_SetWindowStyle,
    .pActivateWindow      = magic_ActivateWindow,
    .pSetWindowIcons      = magic_SetWindowIcons,
    .pGetWindowStyleMasks = magic_GetWindowStyleMasks,
    .pCreateWindowSurface = magic_CreateWindowSurface,
    .pWindowPosChanged    = magic_WindowPosChanged,
    .pUpdateDisplayDevices = magic_UpdateDisplayDevices,
    .pChangeDisplaySettings = magic_ChangeDisplaySettings,
};

/* unix call 1: present a Direct3D back buffer (top-down BGRA, client-sized) into the
   frame of the window's top-level ancestor at the window's client origin */
struct present_params
{
    UINT64 hwnd;
    UINT64 bgra;
    UINT   width;
    UINT   height;
};

/* Windows of this process that present Direct3D (every window magic_place was asked about), with
   the top-level window their presents go to. Windows composes such windows like DWM does: each
   swap-chain window in z-order (a child over its parent, the upper sibling over the lower one),
   whatever its clip styles. Chromium shows its web views (Steam's store page) as child
   swap-chain windows over the browser's own one (WS_CLIPSIBLINGS not set, so a GDI visible region
   does not exclude them); every full present of the browser's window overwrote the web view in the
   root frame. Each entry caches its last clip: the clip is
   computed again when a presenter of the root moved, resized, was shown or hidden, appeared or
   went away (the key), and at least every MAGIC_CLIP_REFRESH_MS for z-order changes, which
   win32u has no cheap signal for. The lock covers only copies in and out of this table; window
   queries run outside it. */
#define MAGIC_PRESENTERS 32
#define MAGIC_CLIP_MAX 32
#define MAGIC_CLIP_REFRESH_MS 250
struct magic_presenter
{
    HWND     hwnd, root;
    uint64_t key;                        /* the inputs of the cached clip; 0: none yet */
    uint64_t when_ms;                    /* when it was computed */
    int32_t  count;                      /* -1: presented whole; else rectangles in rects */
    int32_t  rects[MAGIC_CLIP_MAX * 4];
};
static struct magic_presenter magic_presenters[MAGIC_PRESENTERS];
static unsigned int magic_presenter_count;
static pthread_mutex_t magic_presenter_lock = PTHREAD_MUTEX_INITIALIZER;

static uint64_t magic_now_ms(void)
{
    struct timespec ts;
    clock_gettime( CLOCK_MONOTONIC, &ts );
    return (uint64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static BOOL magic_client_screen( HWND h, RECT *rc, UINT dpi )
{
    if (!NtUserGetClientRect( h, rc, dpi )) return FALSE;
    NtUserMapWindowPoints( h, 0, (POINT *)rc, 2, dpi );
    return rc->right > rc->left && rc->bottom > rc->top;
}

/* occlude.h's window tree: the parent (0 at the desktop) and the sibling above */
static occlude_hwnd magic_tree_parent( occlude_hwnd w )
{
    HWND p = NtUserGetAncestor( (HWND)w, GA_PARENT );
    return p == NtUserGetDesktopWindow() ? 0 : (occlude_hwnd)p;
}
static occlude_hwnd magic_tree_prev( occlude_hwnd w )
{
    return (occlude_hwnd)NtUserGetWindowRelative( (HWND)w, GW_HWNDPREV );
}

static uint64_t magic_key_mix( uint64_t k, uint64_t v )
{
    k ^= v;
    return k * 0x100000001b3ull;  /* FNV-1a step over 64-bit words */
}

/* A new presenter h of root: forget the windows that are gone (queried outside the lock), then
   remember it; the oldest makes room in a full table. */
static void magic_presenter_add( HWND h, HWND root )
{
    HWND seen[MAGIC_PRESENTERS];
    BOOL gone[MAGIC_PRESENTERS];
    unsigned int i, j, n, k;

    pthread_mutex_lock( &magic_presenter_lock );
    for (n = 0; n < magic_presenter_count; n++) seen[n] = magic_presenters[n].hwnd;
    pthread_mutex_unlock( &magic_presenter_lock );
    for (i = 0; i < n; i++) gone[i] = !NtUserIsWindow( seen[i] );

    pthread_mutex_lock( &magic_presenter_lock );
    for (i = k = 0; i < magic_presenter_count; i++)
    {
        BOOL drop = FALSE;
        for (j = 0; j < n; j++) if (seen[j] == magic_presenters[i].hwnd) { drop = gone[j]; break; }
        if (!drop)
        {
            if (k != i) magic_presenters[k] = magic_presenters[i];
            k++;
        }
    }
    magic_presenter_count = k;
    for (i = 0; i < magic_presenter_count; i++)
        if (magic_presenters[i].hwnd == h) break;  /* another thread added it meanwhile */
    if (i == magic_presenter_count)
    {
        if (magic_presenter_count == MAGIC_PRESENTERS)
        {
            memmove( magic_presenters, magic_presenters + 1, sizeof(magic_presenters[0]) * (MAGIC_PRESENTERS - 1) );
            magic_presenter_count--;
        }
        i = magic_presenter_count++;
        magic_presenters[i].root = 0;
    }
    if (magic_presenters[i].root != root)
    {
        /* new, or moved to another top-level window: no cached clip */
        magic_presenters[i].key = 0;
        magic_presenters[i].count = -1;
    }
    magic_presenters[i].hwnd = h;
    magic_presenters[i].root = root;
    pthread_mutex_unlock( &magic_presenter_lock );
}

static void magic_presenter_forget( HWND h )
{
    unsigned int i;

    pthread_mutex_lock( &magic_presenter_lock );
    for (i = 0; i < magic_presenter_count; i++)
        if (magic_presenters[i].hwnd == h)
        {
            memmove( magic_presenters + i, magic_presenters + i + 1,
                     sizeof(magic_presenters[0]) * (magic_presenter_count - i - 1) );
            magic_presenter_count--;
            break;
        }
    pthread_mutex_unlock( &magic_presenter_lock );
}

/* The parts of h's client area (screen coordinates) not covered by another visible presenting
   window of the same top-level window that is composed above it (occlude.h), recorded in the
   core (frame_set_clip); none recorded (presented whole) when nothing covers it or the region
   has more than MAGIC_CLIP_MAX rectangles. */
static void magic_clip( HWND h, HWND root )
{
    HWND other[MAGIC_PRESENTERS];
    RECT orc[MAGIC_PRESENTERS], client;
    BOOL oshown[MAGIC_PRESENTERS], known = FALSE, have_client;
    struct magic_presenter cached = { 0 };
    unsigned int i, n = 0;
    uint64_t key = 0xcbf29ce484222325ull, now = magic_now_ms();
    int32_t count = -1, rects[MAGIC_CLIP_MAX * 4];
    UINT dpi = NtUserGetDpiForWindow( h );

    pthread_mutex_lock( &magic_presenter_lock );
    for (i = 0; i < magic_presenter_count; i++)
    {
        if (magic_presenters[i].hwnd == h)
        {
            known = magic_presenters[i].root == root;
            if (known) cached = magic_presenters[i];
        }
        else if (magic_presenters[i].root == root) other[n++] = magic_presenters[i].hwnd;
    }
    pthread_mutex_unlock( &magic_presenter_lock );
    if (!known)
    {
        /* a present racing magic_DestroyWindow: neither the table nor the core keeps the window */
        if (!NtUserIsWindow( h ))
        {
            vmmate_display.frame_set_clip( (ULONG_PTR)h, NULL, -1 );
            return;
        }
        magic_presenter_add( h, root );
    }
    if (!n)
    {
        vmmate_display.frame_set_clip( (ULONG_PTR)h, NULL, -1 );
        return;
    }

    /* the key: where h and every other presenter of root are, and which of them are shown */
    have_client = magic_client_screen( h, &client, dpi );
    if (have_client)
    {
        key = magic_key_mix( key, (uint32_t)client.left | (uint64_t)(uint32_t)client.top << 32 );
        key = magic_key_mix( key, (uint32_t)client.right | (uint64_t)(uint32_t)client.bottom << 32 );
    }
    for (i = 0; i < n; i++)
    {
        BOOL r = magic_client_screen( other[i], &orc[i], dpi );
        oshown[i] = r && NtUserIsWindowVisible( other[i] );
        key = magic_key_mix( key, (ULONG_PTR)other[i] );
        if (!oshown[i]) continue;
        key = magic_key_mix( key, (uint32_t)orc[i].left | (uint64_t)(uint32_t)orc[i].top << 32 );
        key = magic_key_mix( key, (uint32_t)orc[i].right | (uint64_t)(uint32_t)orc[i].bottom << 32 );
    }
    if (!key) key = 1;
    if (known && cached.key == key && now - cached.when_ms < MAGIC_CLIP_REFRESH_MS)
    {
        /* nothing moved: the cached region (the core keeps an unchanged one without allocating) */
        vmmate_display.frame_set_clip( (ULONG_PTR)h, cached.count >= 0 ? cached.rects : NULL, cached.count );
        return;
    }

    if (have_client)
    {
        HRGN rgn = NtGdiCreateRectRgn( client.left, client.top, client.right, client.bottom ), sub;
        BOOL covered = FALSE;
        RECT part;

        for (i = 0; rgn && i < n; i++)
        {
            if (!oshown[i]) continue;
            part.left = max( orc[i].left, client.left );
            part.top = max( orc[i].top, client.top );
            part.right = min( orc[i].right, client.right );
            part.bottom = min( orc[i].bottom, client.bottom );
            if (part.left >= part.right || part.top >= part.bottom) continue;
            if (!occlude_above( (occlude_hwnd)other[i], (occlude_hwnd)h, magic_tree_parent, magic_tree_prev )) continue;
            if ((sub = NtGdiCreateRectRgn( part.left, part.top, part.right, part.bottom )))
            {
                NtGdiCombineRgn( rgn, rgn, sub, RGN_DIFF );
                NtGdiDeleteObjectApp( sub );
                covered = TRUE;
            }
        }
        if (rgn && covered)
        {
            DWORD size = NtGdiGetRegionData( rgn, 0, NULL );
            RGNDATA *data;
            if (size && (data = malloc( size )))
            {
                if (NtGdiGetRegionData( rgn, size, data ) && data->rdh.nCount <= MAGIC_CLIP_MAX)
                {
                    count = data->rdh.nCount;
                    memcpy( rects, data->Buffer, count * sizeof(RECT) );
                }
                free( data );
            }
        }
        if (rgn) NtGdiDeleteObjectApp( rgn );
    }

    pthread_mutex_lock( &magic_presenter_lock );
    for (i = 0; i < magic_presenter_count; i++)
        if (magic_presenters[i].hwnd == h && magic_presenters[i].root == root)
        {
            magic_presenters[i].key = key;
            magic_presenters[i].when_ms = now;
            magic_presenters[i].count = count;
            if (count > 0) memcpy( magic_presenters[i].rects, rects, count * 4 * sizeof(int32_t) );
            break;
        }
    pthread_mutex_unlock( &magic_presenter_lock );
    vmmate_display.frame_set_clip( (ULONG_PTR)h, count >= 0 ? rects : NULL, count );
}

/* The window lookup Direct3D presents use (also Rust's vmm_place_fn): the top-level
   ancestor whose frame receives the pixels, and the client origin in screen coordinates. */
static void magic_place( uint64_t hwnd, uint64_t *root, int32_t *x, int32_t *y )
{
    HWND h = (HWND)(ULONG_PTR)hwnd, r = NtUserGetAncestor( h, GA_ROOT );
    POINT origin = { 0, 0 };

    RECT client;
    /* h's own dpi throughout: with dpi 0 win32u gives a client rect's size in the window's dpi and
       its place in the monitor's, which puts a child of a program that isn't dpi aware (VLC 2's
       video) at a multiple of its distance from the client area's corner */
    UINT dpi = NtUserGetDpiForWindow( h );

    NtUserMapWindowPoints( h, 0, &origin, 1, dpi );
    magic_clip( h, r );
    *root = (ULONG_PTR)(r ? r : h);
    *x = origin.x;
    *y = origin.y;
    /* the root's client rect in the same (virtual) coordinates: its frame scales presents
       while win32u emulates a display mode smaller than the screen */
    if (NtUserGetClientRect( r ? r : h, &client, dpi ))
    {
        int32_t v[4];
        NtUserMapWindowPoints( r ? r : h, 0, (POINT *)&client, 2, dpi );
        v[0] = client.left;  v[1] = client.top;
        v[2] = client.right; v[3] = client.bottom;
        vmmate_display.frame_set_virtual_client( *root, v );
    }
}

static NTSTATUS magic_present( void *arg )
{
    const struct present_params *p = arg;
    uint64_t root;
    int32_t x, y;

    magic_place( p->hwnd, &root, &x, &y );
    /* clipped like the GPU presents: the parts other presenters above it cover are not drawn */
    vmmate_display.frame_blit_of( p->hwnd, root, x, y, p->width, p->height, (const uint8_t *)(ULONG_PTR)p->bgra );
    return STATUS_SUCCESS;
}

/* unix calls 2-4: vmmate-d3d's GPU command ring, executed on Metal by Rust (gpu.rs).
   The ring and heap are PE memory of this process (same address space). */
struct gpu_attach_params
{
    UINT64 ring;
    UINT64 ring_len;
    UINT64 heap;
    UINT64 heap_len;
    UINT64 handle;  /* out: 0 = no executor */
};

static NTSTATUS magic_gpu_attach( void *arg )
{
    struct gpu_attach_params *p = arg;
    p->handle = vmmate_display.gpu_attach( (void *)(ULONG_PTR)p->ring, p->ring_len, (void *)(ULONG_PTR)p->heap,
                                p->heap_len, magic_place );
    return p->handle ? STATUS_SUCCESS : STATUS_UNSUCCESSFUL;
}

static NTSTATUS magic_gpu_kick( void *arg )
{
    vmmate_display.gpu_kick( *(const UINT64 *)arg );
    return STATUS_SUCCESS;
}

static NTSTATUS magic_gpu_detach( void *arg )
{
    vmmate_display.gpu_detach( *(const UINT64 *)arg );
    return STATUS_SUCCESS;
}

/* unix call 5: block until a fence of the ring has completed on the GPU */
struct gpu_wait_params
{
    UINT64 handle;
    UINT64 value;
    UINT32 timeout_ms;
    UINT32 pad;
    UINT64 completed;  /* out */
};

static NTSTATUS magic_gpu_wait( void *arg )
{
    struct gpu_wait_params *p = arg;
    p->completed = vmmate_display.gpu_wait( p->handle, p->value, p->timeout_ms );
    return STATUS_SUCCESS;
}

/* unix call 6: hand what was committed to the executor's own thread and return at once.
   present_hwnd (0: none) is the window of a Present in it: its placement is looked up here,
   on the app thread (win32u needs a Wine thread), for the executor thread to use. */
struct gpu_kick_async_params
{
    UINT64 handle;
    UINT64 present_hwnd;
};

static NTSTATUS magic_gpu_kick_async( void *arg )
{
    const struct gpu_kick_async_params *p = arg;
    vmmate_display.gpu_kick_async( p->handle, p->present_hwnd );
    return STATUS_SUCCESS;
}

/* unix call 7: Presents of a winemac (desktop) window into a CAMetalLayer of its client area.
   winemac.so exports vmmate_client_layer_create/_release on engines with
   engine/patches-arm64/0018; they create (and release) a client surface with a Metal view,
   like winemac's Vulkan surfaces. enable: create and register the layer (out ok: 1 when the
   executor presents there from now on); 0: unregister and release it. Runs on the app
   thread (winemac needs a Wine thread). */
struct gpu_window_layer_params
{
    UINT64 hwnd;
    UINT64 enable;
    UINT64 ok;  /* out */
};

typedef void *(*client_layer_create_fn)( HWND hwnd, void **layer );
typedef void (*client_layer_release_fn)( void *client );
static client_layer_create_fn client_layer_create;
static client_layer_release_fn client_layer_release;
static pthread_once_t client_layer_once = PTHREAD_ONCE_INIT;
static int winemac_loaded;  /* winemac.so is in the process: it is the display driver */

static void find_client_layer( void )
{
#ifdef __APPLE__
    uint32_t i, n = _dyld_image_count();
    for (i = 0; i < n; i++)
    {
        const char *name = _dyld_get_image_name( i );
        size_t len = name ? strlen( name ) : 0;
        void *h;
        if (len < 11 || strcmp( name + len - 11, "/winemac.so" )) continue;
        winemac_loaded = 1;
        if (!(h = dlopen( name, RTLD_NOLOAD | RTLD_LAZY ))) continue;
        client_layer_create = (client_layer_create_fn)dlsym( h, "vmmate_client_layer_create" );
        client_layer_release = (client_layer_release_fn)dlsym( h, "vmmate_client_layer_release" );
        if (!client_layer_create || !client_layer_release) client_layer_create = NULL;
        break;  /* the handle stays open: winemac.so is loaded for the process's lifetime */
    }
#endif
}

/* hwnd -> winemac client surface, released when the last user lets go of the window: each enable
   that returned ok is paired with one disable (a Direct3D swap chain, an OpenGL drawable, a
   Vulkan surface; several can share a window, e.g. a D3D12 attempt's surface and the app's own) */
static struct { UINT64 hwnd; void *client; unsigned int refs; } client_layers[64];
static pthread_mutex_t client_layers_lock = PTHREAD_MUTEX_INITIALIZER;

static NTSTATUS magic_gpu_window_layer( void *arg )
{
    struct gpu_window_layer_params *p = arg;
    void *client = NULL, *layer = NULL;
    int i, slot = -1;

    p->ok = 0;
    pthread_once( &client_layer_once, find_client_layer );
    if (!client_layer_create) return STATUS_NOT_SUPPORTED;
    pthread_mutex_lock( &client_layers_lock );
    for (i = 0; i < 64; i++)
    {
        if (client_layers[i].client && client_layers[i].hwnd == p->hwnd) slot = i;
    }
    if (slot >= 0 && !p->enable)
    {
        if (!--client_layers[slot].refs)
        {
            vmmate_display.gpu_window_layer( p->hwnd, NULL );
            client = client_layers[slot].client;
            client_layers[slot].client = NULL;
        }
    }
    else if (slot >= 0)  /* already presenting there: one more user */
    {
        client_layers[slot].refs++;
        p->ok = 1;
    }
    else if (p->enable)
    {
        for (i = 0; i < 64 && slot < 0; i++) if (!client_layers[i].client) slot = i;
        if (slot >= 0 && (client = client_layer_create( (HWND)(ULONG_PTR)p->hwnd, &layer )))
        {
            if (layer && vmmate_display.gpu_window_layer( p->hwnd, layer ))
            {
                client_layers[slot].hwnd = p->hwnd;
                client_layers[slot].client = client;
                client_layers[slot].refs = 1;
                client = NULL;
                p->ok = 1;
            }
        }
    }
    pthread_mutex_unlock( &client_layers_lock );
    if (client) client_layer_release( client );
    return STATUS_SUCCESS;
}

/* For gl.c's desktop drawables (winemac's GL driver delegated to winemagic's): unix call 7 on the
   calling (Wine) thread. Returns 1 when the window's presents go into its layer. */
int magic_window_layer( UINT64 hwnd, int enable )
{
    struct gpu_window_layer_params p = { hwnd, enable != 0, 0 };
    if (!vmmate_display_ready()) return 0;  /* the core's gpu_window_layer is needed below */
    magic_gpu_window_layer( &p );
    return p.ok != 0;
}

/* For win32u's Vulkan on display "desktop" (vmmate engine patch), found by
   dlsym on this module: swapchains render into MoltenVK headless images and present into a Metal
   layer of the window's client area through the core's feed, so the app never waits in
   CAMetalLayer nextDrawable. vmmate_vk_layer: register (enable) or release window hwnd's layer
   (on a Wine thread; 0 when there is none: no winemac client layer, no core). */
/* gfx-v2: without winemac in the process, winemagic is the display driver (display "desktop"
   through vmmate's presenter, or headless): there is no layer, and the window's presents go into
   its winemagic frame instead, which the presenter shows (win32u's headless host surface of such
   a window presented nothing before: Vulkan games were black). */
static int vk_to_frames( void )
{
    pthread_once( &client_layer_once, find_client_layer );
    return !winemac_loaded;
}

__attribute__((visibility("default")))
int vmmate_vk_layer( UINT64 hwnd, int enable )
{
    if (!vmmate_display_load()) return 0;
    if (vk_to_frames()) return vmmate_display.vk_frame( hwnd, enable != 0 ) != 0;
    return magic_window_layer( hwnd, enable );
}

/* An image (MTLTexture) MoltenVK rendered on queue (its MTLCommandQueue) into hwnd's layer, or
   its frame (placed here, on the presenting Wine thread), of a swapchain of colour space
   color_space (VkColorSpaceKHR); returns the copy's number for vmmate_vk_wait (0: not
   presented), or a VkResult error as a negative INT64 (win32u returns it from
   vkQueuePresentKHR: vmmate_display_api.h). win32u looks this export up first (gfx-v3b). */
__attribute__((visibility("default")))
UINT64 vmmate_vk_present_cs( UINT64 hwnd, void *queue, void *texture, UINT sync_interval, UINT color_space )
{
    if (!vmmate_display_ready()) return 0;
    if (vk_to_frames())
    {
        uint64_t root;
        int32_t x, y;

        magic_place( hwnd, &root, &x, &y );
        return vmmate_display.vk_frame_present( hwnd, root, x, y, queue, texture, sync_interval, color_space );
    }
    return vmmate_display.vk_layer_present( hwnd, queue, texture, sync_interval, color_space );
}

/* vmmate_vk_present_cs for a win32u that does not know it: VK_COLOR_SPACE_SRGB_NONLINEAR_KHR.
 * That win32u stores the result as its last copy number, so an error (negative) becomes 0. */
__attribute__((visibility("default")))
UINT64 vmmate_vk_present( UINT64 hwnd, void *queue, void *texture, UINT sync_interval )
{
    UINT64 n = vmmate_vk_present_cs( hwnd, queue, texture, sync_interval, 0 /* VK_COLOR_SPACE_SRGB_NONLINEAR_KHR */ );
    return (INT64)n < 0 ? 0 : n;
}

/* Waits until copy n (and those before it) completed; 1 when they did within timeout_ms each. */
__attribute__((visibility("default")))
int vmmate_vk_wait( UINT64 n, UINT timeout_ms )
{
    return vmmate_display_ready() ? vmmate_display.vk_layer_wait( n, timeout_ms ) : 1;
}

/* unix call 8 (tests): a filled biplanar IOSurface, see vmm_gpu_test_surface */
struct gpu_test_surface_params
{
    UINT64 format;
    UINT64 width;
    UINT64 height;
    UINT64 id;  /* out */
};

static NTSTATUS magic_gpu_test_surface( void *arg )
{
    struct gpu_test_surface_params *p = arg;
    p->id = vmmate_display.gpu_test_surface( (uint32_t)p->format, (uint32_t)p->width, (uint32_t)p->height );
    return STATUS_SUCCESS;
}

/* unix call 9: vmm_gpu_surface_check (a zero-copy import checked before it is made) */
struct gpu_surface_check_params
{
    UINT64 surface;
    UINT64 format;
    UINT64 width;
    UINT64 height;
    UINT64 result;  /* out */
};

static NTSTATUS magic_gpu_surface_check( void *arg )
{
    struct gpu_surface_check_params *p = arg;
    p->result = vmmate_display.gpu_surface_check( (uint32_t)p->surface, (uint32_t)p->format,
                                                   (uint32_t)p->width, (uint32_t)p->height );
    return STATUS_SUCCESS;
}

/* unix call 0 (winemagic.drv's DllMain, 64-bit and WoW64): load the display core, then register
   the driver. Without the core the call fails, so winemagic.drv does not load and Wine keeps its
   null driver; the reason is on stderr (vmmate_display.h). */
struct init_params
{
    UINT64 calls;  /* out: the unix call table's length (dllmain.c refuses calls past it) */
};

/* the unix call tables' length (both tables below; checked there) */
#define MAGIC_UNIX_CALLS 10

static NTSTATUS magic_init( void *arg )
{
    struct init_params *p = arg;
    if (!vmmate_display_load()) return STATUS_DLL_NOT_FOUND;
    __wine_set_user_driver( &magic_funcs, WINE_GDI_DRIVER_VERSION );
    if (p) p->calls = MAGIC_UNIX_CALLS;
    return STATUS_SUCCESS;
}

/* Unix calls 1-9 run only in a process whose winemagic.drv loaded, so after magic_init
   succeeded; they refuse anyway when the core is not loaded (one load and branch per call). */
#define LOADED( fn ) \
    static NTSTATUS fn##_loaded( void *arg ) { return vmmate_display_ready() ? fn( arg ) : STATUS_DLL_NOT_FOUND; }
LOADED( magic_present )
LOADED( magic_gpu_attach )
LOADED( magic_gpu_kick )
LOADED( magic_gpu_detach )
LOADED( magic_gpu_wait )
LOADED( magic_gpu_kick_async )
LOADED( magic_gpu_window_layer )
LOADED( magic_gpu_test_surface )
LOADED( magic_gpu_surface_check )
#undef LOADED

/* both tables hold these, in this order (magic_init reports the count) */
const unixlib_entry_t __wine_unix_call_funcs[] =
    { magic_init, magic_present_loaded, magic_gpu_attach_loaded, magic_gpu_kick_loaded, magic_gpu_detach_loaded,
      magic_gpu_wait_loaded, magic_gpu_kick_async_loaded, magic_gpu_window_layer_loaded, magic_gpu_test_surface_loaded,
      magic_gpu_surface_check_loaded };
/* 32-bit (WoW64) processes: the same entries. Every parameter struct above is made of
   UINT64 fields only (the PE side widens pointers and handles), so its 32-bit layout is the
   64-bit one; the ring and heap are VirtualAlloc memory below 4 GiB in the same address
   space. VMMate's Direct3D 9/11 in 32-bit games use the Metal executor this way. */
const unixlib_entry_t __wine_unix_call_wow64_funcs[] =
    { magic_init, magic_present_loaded, magic_gpu_attach_loaded, magic_gpu_kick_loaded, magic_gpu_detach_loaded,
      magic_gpu_wait_loaded, magic_gpu_kick_async_loaded, magic_gpu_window_layer_loaded, magic_gpu_test_surface_loaded,
      magic_gpu_surface_check_loaded };
_Static_assert( sizeof(__wine_unix_call_funcs) / sizeof(__wine_unix_call_funcs[0]) == MAGIC_UNIX_CALLS,
                "MAGIC_UNIX_CALLS is the unix call table's length" );
_Static_assert( sizeof(__wine_unix_call_wow64_funcs) / sizeof(__wine_unix_call_wow64_funcs[0]) == MAGIC_UNIX_CALLS,
                "MAGIC_UNIX_CALLS is the WoW64 unix call table's length" );
