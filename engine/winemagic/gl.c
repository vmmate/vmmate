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
 * winemagic OpenGL (unix side): C glue between Wine's opengl_driver_funcs and the Rust
 * off-screen GL core (crates/vmmate-display/src/gl.rs, in libvmmate_display.dylib, loaded by
 * glue.c: vmmate_display.h). Contexts are windowless CGL contexts on the Apple GPU; each window
 * drawable renders into Rust-owned framebuffer objects that opengl32 substitutes for framebuffer
 * 0; SwapBuffers presents into the window's frame. GL apps run headless and agents see their pixels.
 */
#include "config.h"
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <dlfcn.h>
#include <limits.h>
#include "ntstatus.h"
#define WIN32_NO_STATUS
#include "windef.h"
#include "winbase.h"
#include "ntgdi.h"
#include "ntuser.h"
#include "wine/gdi_driver.h"
#include "wine/opengl_driver.h"
#include "wine/wgl.h"
#include "wine/debug.h"

#include "vmmate_display.h"  /* the display core, loaded by glue.c */

WINE_DEFAULT_DEBUG_CHANNEL(winemagic);

static void *opengl_handle;

/* Display "desktop": winemac's OpenGL driver hands its work to this one
   (vmmate_desktop_OpenGLInit). Windows then have no winemagic frame;
   SwapBuffers presents into a Metal layer of the drawable's client area instead (winemac's
   vmmate_client_layer_create, the layer Direct3D presents use: glue.c magic_window_layer). */
static BOOL desktop_layers;
extern int magic_window_layer( UINT64 hwnd, int enable );

/* Pixel formats: RGBA8 with depth 0 / 16 / 24 + stencil 8 / 24 (ascending depth within a
   kind, as wglChoosePixelFormatARB returns them; D24S8 before D24 so a 24-bit depth request
   that does not mention stencil still gets one, as from Windows drivers), double or
   single buffered, for windows and pbuffers; then the same as single-buffered bitmap formats
   (PFD_DRAW_TO_BITMAP | PFD_SUPPORT_GDI | PFD_GENERIC_FORMAT, like Windows' GDI-generic
   ones): memory DCs render through win32u's pbuffer (magic_pbuffer_create) and its
   glReadPixels / glDrawPixels of the selected bitmap. Last, multisampled double-buffered window
   formats (2x and 4x, WGL_ARB_multisample; after the others so the indices of the older formats
   stay as they were): the core renders into multisample renderbuffers and resolves them into
   the window's colour buffer at each present (gl.rs, `samples`). */
struct magic_format { BOOL double_buffer; int depth; int stencil; BOOL bitmap; int samples; };
static const struct magic_format formats[] =
{
    { TRUE, 0, 0 }, { TRUE, 16, 0 }, { TRUE, 24, 8 }, { TRUE, 24, 0 },
    { FALSE, 0, 0 }, { FALSE, 16, 0 }, { FALSE, 24, 8 }, { FALSE, 24, 0 },
    { FALSE, 0, 0, TRUE }, { FALSE, 16, 0, TRUE }, { FALSE, 24, 8, TRUE }, { FALSE, 24, 0, TRUE },
    { TRUE, 0, 0, FALSE, 2 }, { TRUE, 16, 0, FALSE, 2 }, { TRUE, 24, 8, FALSE, 2 }, { TRUE, 24, 0, FALSE, 2 },
    { TRUE, 0, 0, FALSE, 4 }, { TRUE, 16, 0, FALSE, 4 }, { TRUE, 24, 8, FALSE, 4 }, { TRUE, 24, 0, FALSE, 4 },
};
#define NB_FORMATS (sizeof(formats) / sizeof(formats[0]))
/* the largest pbuffer (and memory DC) a context renders into, per side */
#define MAX_PBUFFER_SIZE 16384

struct magic_gl_drawable
{
    struct opengl_drawable base;
    void                  *fb;   /* Rust Framebuffer */
    void                  *ctx;  /* context the framebuffer lives in */
    int                    width, height;
    /* pbuffers (and memory DCs): no window; a fixed size and the texture they bind as */
    BOOL                   pbuffer;
    GLenum                 texture_format, texture_target;
    BOOL                   layer;  /* desktop: this drawable registered its window's layer */
    HWND                   layer_hwnd;  /* ... of this window (given back with the drawable) */
};

static const struct client_surface_funcs magic_client_funcs;
static const struct opengl_drawable_funcs magic_drawable_funcs;

static void client_noop( struct client_surface *surface ) {}
static void client_present( struct client_surface *surface, HDC hdc ) {}
static const struct client_surface_funcs magic_client_funcs =
{
    .destroy = client_noop, .detach = client_noop, .update = client_noop, .present = client_present,
};

static void drawable_size( struct magic_gl_drawable *gl, int *w, int *h )
{
    RECT rect = { 0, 0, 0, 0 };
    if (gl->pbuffer)
    {
        *w = gl->width;
        *h = gl->height;
        return;
    }
    NtUserGetClientRect( gl->base.client->hwnd, &rect, 0 );
    *w = max( rect.right - rect.left, 1 );
    *h = max( rect.bottom - rect.top, 1 );
}

/* gl_fb_ensure's flags: bit 0 double-buffered, bits 8-15 the format's samples (0: none) */
static int drawable_fb_flags( struct magic_gl_drawable *gl )
{
    int samples = 0;
    if (gl->base.format > 0 && gl->base.format <= NB_FORMATS) samples = formats[gl->base.format - 1].samples;
    return (gl->base.doublebuffer && !gl->pbuffer ? 1 : 0) | (gl->pbuffer ? 0 : samples << 8);
}

/* (Re)create the framebuffer for the current context and point opengl32 at it. */
static void drawable_ensure( struct magic_gl_drawable *gl, void *ctx )
{
    int w, h;
    GLuint fbo;
    if (!ctx) return;
    drawable_size( gl, &w, &h );
    /* pbuffers render to their one buffer: win32u never swaps them (their SwapBuffers is a
       flush) and wglBindTexImageARB reads the front buffer */
    fbo = vmmate_display.gl_fb_ensure( &gl->fb, w, h, ctx, drawable_fb_flags( gl ) );
    gl->ctx = ctx;
    gl->width = w;
    gl->height = h;
    gl->base.draw_fbo = gl->base.read_fbo = fbo;
}

static void drawable_destroy( struct opengl_drawable *base )
{
    struct magic_gl_drawable *gl = (struct magic_gl_drawable *)base;
    vmmate_display.gl_fb_free( gl->fb, FALSE );
    gl->fb = NULL;
    /* the window the layer was taken for (the client surface may be gone by now) */
    if (gl->layer) magic_window_layer( (UINT64)(ULONG_PTR)gl->layer_hwnd, 0 );
    gl->layer = FALSE;
}

/* Display "desktop": present into the drawable's own window's client-area layer (taken at the
   first swap, on the app's thread as winemac needs, and given back with the drawable: the glue
   counts the window's users, so another drawable or a swap chain of the window shares it). */
static BOOL drawable_swap_layer( struct magic_gl_drawable *gl )
{
    HWND hwnd = gl->base.client->hwnd;
    if (!gl->layer && (gl->layer = magic_window_layer( (UINT64)(ULONG_PTR)hwnd, 1 ))) gl->layer_hwnd = hwnd;
    else if (!gl->layer)
    {
        static int once;
        if (!once++) WARN( "window %p: no Metal layer (a winemac without patches-arm64/0018?): not shown\n", hwnd );
    }
    vmmate_display.gl_present( gl->fb, (UINT64)(ULONG_PTR)hwnd, 0, 0,
                               gl->base.interval == INT_MIN ? 1 : gl->base.interval );
    return TRUE;
}

static BOOL drawable_swap( struct opengl_drawable *base );

static void drawable_flush( struct opengl_drawable *base, UINT flags )
{
    struct magic_gl_drawable *gl = (struct magic_gl_drawable *)base;
    if ((flags & GL_FLUSH_UPDATED) && gl->ctx) drawable_ensure( gl, gl->ctx );
    /* a single-buffered window drawable shows what glFlush / glFinish completed (opengl32 sets
       GL_FLUSH_PRESENT when the context draws to the front buffer of a window), as on Windows:
       such apps never call SwapBuffers. The core coalesces these presents to one per refresh
       and presents a coalesced last one when the refresh ends (glpresent.rs defer_flush). */
    if ((flags & GL_FLUSH_PRESENT) && !base->doublebuffer && gl->fb) drawable_swap( base );
}

static BOOL drawable_swap( struct opengl_drawable *base )
{
    struct magic_gl_drawable *gl = (struct magic_gl_drawable *)base;
    HWND hwnd = base->client->hwnd, root = NtUserGetAncestor( hwnd, GA_ROOT );
    POINT origin = { 0, 0 };

    RECT client;
    UINT dpi;

    if (!gl->fb) return TRUE;
    if (desktop_layers) return drawable_swap_layer( gl );
    dpi = NtUserGetDpiForWindow( hwnd );  /* as in magic_place */
    NtUserMapWindowPoints( hwnd, 0, &origin, 1, dpi );
    /* the root's client rect in the app's (virtual) coordinates, as Direct3D presents record
       it (glue.c magic_place): while win32u emulates a display mode smaller than the screen
       (a fullscreen game's ChangeDisplaySettings) the frame scales the present to the screen
       pixels the window covers instead of drawing it into a corner */
    if (NtUserGetClientRect( root ? root : hwnd, &client, dpi ))
    {
        int32_t v[4];
        NtUserMapWindowPoints( root ? root : hwnd, 0, (POINT *)&client, 2, dpi );
        v[0] = client.left;  v[1] = client.top;
        v[2] = client.right; v[3] = client.bottom;
        vmmate_display.frame_set_virtual_client( (UINT64)(ULONG_PTR)(root ? root : hwnd), v );
    }
    /* base->interval: the window's swap interval (wglSwapIntervalEXT; Wine's default is 1,
       like a Windows driver's vsync), set by win32u's flush right before every swap */
    vmmate_display.gl_present( gl->fb, (UINT64)(ULONG_PTR)(root ? root : hwnd), origin.x, origin.y,
                    base->interval == INT_MIN ? 1 : base->interval );
    return TRUE;
}

static void drawable_set_context( struct opengl_drawable *base, void *private )
{
    if (private) drawable_ensure( (struct magic_gl_drawable *)base, private );
}

static const struct opengl_drawable_funcs magic_drawable_funcs =
{
    .destroy = drawable_destroy,
    .flush = drawable_flush,
    .swap = drawable_swap,
    .set_context = drawable_set_context,
};

/* pbuffers: an off-screen framebuffer of a fixed size; nothing to present */
static BOOL pbuffer_swap( struct opengl_drawable *base )
{
    return TRUE;
}

static void pbuffer_flush( struct opengl_drawable *base, UINT flags )
{
}

static const struct opengl_drawable_funcs magic_pbuffer_funcs =
{
    .destroy = drawable_destroy,
    .flush = pbuffer_flush,
    .swap = pbuffer_swap,
    .set_context = drawable_set_context,
};

static void set_buffer_map( struct magic_gl_drawable *gl )
{
    /* opengl32 maps GL_FRONT/GL_BACK onto our colour attachments: 0 = front, 1 = back */
    gl->base.buffer_map[0] = GL_COLOR_ATTACHMENT0;
    gl->base.buffer_map[1] = GL_NONE;
    gl->base.buffer_map[2] = gl->pbuffer ? GL_COLOR_ATTACHMENT0
                           : gl->base.doublebuffer ? GL_COLOR_ATTACHMENT1 : GL_NONE;
    gl->base.buffer_map[3] = GL_NONE;
    gl->base.buffer_map[GL_FRONT - GL_FRONT_LEFT] = gl->base.buffer_map[0];
    gl->base.buffer_map[GL_BACK - GL_FRONT_LEFT] = gl->base.buffer_map[2];
    gl->base.buffer_map[GL_LEFT - GL_FRONT_LEFT] = gl->base.buffer_map[0];
    gl->base.buffer_map[GL_RIGHT - GL_FRONT_LEFT] = GL_NONE;
    gl->base.buffer_map[GL_FRONT_AND_BACK - GL_FRONT_LEFT] = gl->base.buffer_map[0];
}

static BOOL magic_surface_create( HWND hwnd, int format, struct opengl_drawable **drawable )
{
    struct client_surface *client;
    struct magic_gl_drawable *gl;

    if (!(client = client_surface_create( sizeof(*client), &magic_client_funcs, hwnd ))) return FALSE;
    gl = opengl_drawable_create( sizeof(*gl), &magic_drawable_funcs, format, client );
    client_surface_release( client );
    if (!gl) return FALSE;

    set_buffer_map( gl );
    *drawable = &gl->base;
    return TRUE;
}

/* Windows semantics: a driver returns the newest compatible context it has, so
   - compatibility profiles (3.2+, and 3.0 without the forward-compatible bit, which has
     every legacy feature) get 4.1 core behind VMMate's Rust compatibility layer
     (crates/vmmate-display/src/glcompat.rs), what Luanti's OpenGL 3 renderer needs;
   - 3.1 and core-profile requests get plain 4.1 core (profiles do not exist below 3.2);
     refusing 3.0/3.1 sent apps like Endless Sky (SDL2, GL 3.0) to broken GL2 fallbacks;
   - core contexts never need the forward-compatible bit (engine patch 0003);
   - versions above 4.1 are refused, so apps fall back exactly as they do on a Windows
     driver without them;
   - legacy requests (< 3.0) get 4.1 core + the compatibility layer too (it emulates
     fixed function), so GL 3+ functions and Wine's extension queries work as on Windows;
     VMMATE_GL_LEGACY=apple (engine env) gives them Apple's 2.1 legacy context instead. */
static BOOL magic_context_create( int format, void *share, const int *attribs, void **private )
{
    int major = 1, minor = 0, profile = WGL_CONTEXT_CORE_PROFILE_BIT_ARB, flags = 0;
    int mode = vmmate_display.gl_legacy_mode();
    void *ctx;

    for (; attribs && attribs[0]; attribs += 2)
    {
        switch (attribs[0])
        {
        case WGL_CONTEXT_MAJOR_VERSION_ARB: major = attribs[1]; break;
        case WGL_CONTEXT_MINOR_VERSION_ARB: minor = attribs[1]; break;
        case WGL_CONTEXT_PROFILE_MASK_ARB: profile = attribs[1]; break;
        case WGL_CONTEXT_FLAGS_ARB: flags = attribs[1]; break;
        default: break; /* layer plane, reset notification, ...: no effect here */
        }
    }
    if (major >= 3)
    {
        BOOL profiles = major > 3 || minor >= 2;
        if (major > 4 || (major == 4 && minor > 1)) return FALSE;
        if (profiles ? (profile & WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT_ARB) != 0
                     : minor == 0 && !(flags & WGL_CONTEXT_FORWARD_COMPATIBLE_BIT_ARB))
            mode = 2; /* compatibility layer over 4.1 core */
        else
            mode = 1; /* 4.1 core */
    }
    TRACE( "format %d: requested %d.%d profile %#x flags %#x -> %s\n", format, major, minor, profile, flags,
           mode == 2 ? "4.1 core + compatibility layer" : mode == 1 ? "4.1 core" : "2.1 legacy" );
    if (!(ctx = vmmate_display.gl_context_create( mode, share ))) return FALSE;
    *private = ctx;
    return TRUE;
}

static BOOL magic_context_destroy( void *private )
{
    vmmate_display.gl_context_destroy( private );
    return TRUE;
}

static BOOL magic_make_current( struct opengl_drawable *draw, struct opengl_drawable *read, void *private )
{
    return vmmate_display.gl_make_current( private );
}

/* every format is listed by DescribePixelFormat (Windows lists its GDI-generic bitmap
   formats there too); none is pbuffer-only */
static UINT magic_init_pixel_formats( UINT *onscreen_count )
{
    *onscreen_count = NB_FORMATS;
    return NB_FORMATS;
}

static BOOL magic_describe_pixel_format( int format, struct wgl_pixel_format *descr )
{
    const struct magic_format *f;
    if (format <= 0 || format > NB_FORMATS) return FALSE;
    f = &formats[format - 1];

    memset( descr, 0, sizeof(*descr) );
    descr->pfd.nSize = sizeof(descr->pfd);
    descr->pfd.nVersion = 1;
    if (f->bitmap)
        descr->pfd.dwFlags = PFD_SUPPORT_OPENGL | PFD_DRAW_TO_BITMAP | PFD_SUPPORT_GDI | PFD_GENERIC_FORMAT;
    else
        descr->pfd.dwFlags = PFD_SUPPORT_OPENGL | PFD_DRAW_TO_WINDOW | PFD_SUPPORT_COMPOSITION |
                             (f->double_buffer ? PFD_DOUBLEBUFFER : 0);
    descr->pfd.iPixelType = PFD_TYPE_RGBA;
    descr->pfd.cColorBits = 32;
    descr->pfd.cRedBits = 8;   descr->pfd.cRedShift = 16;
    descr->pfd.cGreenBits = 8; descr->pfd.cGreenShift = 8;
    descr->pfd.cBlueBits = 8;  descr->pfd.cBlueShift = 0;
    descr->pfd.cAlphaBits = 8; descr->pfd.cAlphaShift = 24;
    descr->pfd.cDepthBits = f->depth;
    descr->pfd.cStencilBits = f->stencil;
    descr->pfd.iLayerType = PFD_MAIN_PLANE;
    descr->swap_method = WGL_SWAP_EXCHANGE_ARB;
    descr->pixel_type = WGL_TYPE_RGBA_ARB;
    descr->sample_buffers = f->samples ? 1 : 0;
    descr->samples = f->samples;
    if (!f->bitmap && !f->samples)
    {
        descr->draw_to_pbuffer = TRUE;
        descr->max_pbuffer_width = MAX_PBUFFER_SIZE;
        descr->max_pbuffer_height = MAX_PBUFFER_SIZE;
        descr->max_pbuffer_pixels = MAX_PBUFFER_SIZE * MAX_PBUFFER_SIZE;
        descr->bind_to_texture_rgb = descr->bind_to_texture_rgba = GL_TRUE;
        descr->bind_to_texture_rectangle_rgb = descr->bind_to_texture_rectangle_rgba = GL_TRUE;
    }
    return TRUE;
}

static const char *magic_init_wgl_extensions( struct opengl_funcs *funcs )
{
    /* win32u registers the core WGL extensions itself; multisampled pixel formats are ours */
    return "WGL_ARB_multisample";
}

/* Every GL entry point Wine resolves comes through here: the Rust compatibility layer
   replaces a few, the framework provides the rest. */
static void *magic_get_proc_address( const char *name )
{
    void *proc = vmmate_display.gl_get_proc_address( (const uint8_t *)name );
    return proc ? proc : dlsym( opengl_handle, name );
}

/* A pbuffer (wglCreatePbufferARB, and win32u's drawable of a memory DC): an off-screen
   framebuffer of the requested size in the context it is made current with (renderbuffers
   shared with that context's share group); no window, nothing presented. */
static BOOL magic_pbuffer_create( HDC hdc, int format, BOOL largest, GLenum texture_format, GLenum texture_target,
                                  GLint max_level, GLsizei *width, GLsizei *height, struct opengl_drawable **drawable )
{
    struct magic_gl_drawable *gl;

    TRACE( "hdc %p, format %d, largest %u, texture %#x/%#x, max_level %d, %dx%d\n", hdc, format, largest,
           texture_format, texture_target, max_level, *width, *height );
    if (*width > MAX_PBUFFER_SIZE || *height > MAX_PBUFFER_SIZE)
    {
        if (!largest) return FALSE;
        *width = min( *width, MAX_PBUFFER_SIZE );
        *height = min( *height, MAX_PBUFFER_SIZE );
    }
    if (!(gl = opengl_drawable_create( sizeof(*gl), &magic_pbuffer_funcs, format, NULL ))) return FALSE;
    gl->pbuffer = TRUE;
    gl->width = *width;
    gl->height = *height;
    gl->texture_format = texture_format;
    gl->texture_target = texture_target;
    set_buffer_map( gl );
    *drawable = &gl->base;
    return TRUE;
}

static BOOL magic_pbuffer_updated( HDC hdc, struct opengl_drawable *drawable, GLenum cube_face, GLint mipmap_level )
{
    return TRUE;
}

/* wglBindTexImageARB: the pbuffer's colour buffer is copied into the texture bound in the
   current context (it must share with the pbuffer's: Windows requires that too); release
   (GL_NONE) has nothing to undo. win32u's own fallback reads framebuffer 0 of an internal
   context, which off-screen drawables do not have. */
static UINT magic_pbuffer_bind( HDC hdc, struct opengl_drawable *drawable, GLenum buffer )
{
    struct magic_gl_drawable *gl = (struct magic_gl_drawable *)drawable;
    if (buffer == GL_NONE) return GL_TRUE;
    if (!gl->fb) return GL_TRUE; /* never rendered: nothing to copy (the texture keeps its contents) */
    if (!vmmate_display.gl_fb_copy_to_texture( gl->fb, gl->texture_target, gl->texture_format, 0 ))
    {
        WARN( "pbuffer %p: cannot bind its colour buffer as a texture in this context\n", drawable );
        RtlSetLastWin32Error( ERROR_INVALID_OPERATION );
        return GL_FALSE;
    }
    return GL_TRUE;
}

static const struct opengl_driver_funcs magic_gl_funcs =
{
    .p_get_proc_address = magic_get_proc_address,
    .p_init_pixel_formats = magic_init_pixel_formats,
    .p_describe_pixel_format = magic_describe_pixel_format,
    .p_init_wgl_extensions = magic_init_wgl_extensions,
    .p_surface_create = magic_surface_create,
    .p_context_create = magic_context_create,
    .p_context_destroy = magic_context_destroy,
    .p_make_current = magic_make_current,
    .p_pbuffer_create = magic_pbuffer_create,
    .p_pbuffer_updated = magic_pbuffer_updated,
    .p_pbuffer_bind = magic_pbuffer_bind,
};

UINT magic_OpenGLInit( UINT version, const struct opengl_funcs *opengl_funcs,
                       const struct opengl_driver_funcs **driver_funcs )
{
    if (version != WINE_OPENGL_DRIVER_VERSION) return STATUS_INVALID_PARAMETER;
    if (!opengl_handle &&
        !(opengl_handle = dlopen( "/System/Library/Frameworks/OpenGL.framework/OpenGL", RTLD_LAZY | RTLD_LOCAL )))
        return STATUS_NOT_SUPPORTED;
    vmmate_display.gl_set_debug( TRACE_ON(winemagic) );  /* +winemagic: log GL errors around compat draws */
    *driver_funcs = &magic_gl_funcs;
    return STATUS_SUCCESS;
}

/* Display "desktop" (winemac.drv's macdrv_OpenGLInit, vmmate engine patch): winemac hands
   OpenGL to this driver, so desktop and headless GL are one path. Loads
   the display core (winemagic.drv's DllMain may not have run in this process) without
   registering winemagic as the display driver. */
__attribute__((visibility("default")))
UINT vmmate_desktop_OpenGLInit( UINT version, const struct opengl_funcs *opengl_funcs,
                                 const struct opengl_driver_funcs **driver_funcs )
{
    UINT status;
    if (!vmmate_display_load()) return STATUS_DLL_NOT_FOUND;
    if (!(status = magic_OpenGLInit( version, opengl_funcs, driver_funcs ))) desktop_layers = TRUE;
    return status;
}
