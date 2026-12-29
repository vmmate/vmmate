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
 * winemagic.drv (PE side): connects to the unix side and registers the driver.
 * LGPL-2.1-or-later, like Wine.
 */
#include <stdarg.h>
#include "ntstatus.h"
#define WIN32_NO_STATUS
#include "windef.h"
#include "winbase.h"
#include "wine/unixlib.h"

/* unix call 0: the unix side reports how many unix calls it has (its table's length), so
   calls this PE side knows but an older unix side lacks are refused here instead of indexing
   past that table (a mixed winemagic.drv / winemagic.so install). A unix side from before
   this report leaves it 0: it has calls 0-8 (since call 8, magic_gpu_test_surface; a unix side
   older than that is not supported with this drv). */
struct init_params
{
    UINT64 calls;  /* out */
};

static UINT64 unix_calls;

#define MAGIC_CALL( code, args ) \
    ((UINT64)(code) < unix_calls ? WINE_UNIX_CALL( code, args ) : STATUS_NOT_IMPLEMENTED)

BOOL WINAPI DllMain( HINSTANCE instance, DWORD reason, void *reserved )
{
    struct init_params p = { 0 };
    if (reason != DLL_PROCESS_ATTACH) return TRUE;
    DisableThreadLibraryCalls( instance );
    if (__wine_init_unix_call()) return FALSE;
    if (WINE_UNIX_CALL( 0, &p )) return FALSE;
    unix_calls = p.calls ? p.calls : 9;
    return TRUE;
}

struct present_params
{
    UINT64 hwnd;
    UINT64 bgra;
    UINT   width;
    UINT   height;
};

/* Exported for VMMate's Direct3D (vmmate_d3d.dll): present top-down BGRA pixels of a
   window's client area into its winemagic frame. */
int CDECL magic_present_bgra( HWND hwnd, const void *bgra, UINT width, UINT height )
{
    struct present_params p = { (UINT64)(ULONG_PTR)hwnd, (UINT64)(ULONG_PTR)bgra, width, height };
    return MAGIC_CALL( 1, &p );
}

/* Exported for VMMate's Direct3D: its GPU command ring (vmmate-gpucmd) and upload heap,
   executed on Metal on the unix side. attach returns 0 when there is no executor (no
   Metal device or a rejected ring; 32-bit WoW64 processes attach too); kick returns once everything
   committed has been consumed; detach drains, then forgets the memory (called before the
   caller frees it). */
struct gpu_attach_params
{
    UINT64 ring;
    UINT64 ring_len;
    UINT64 heap;
    UINT64 heap_len;
    UINT64 handle;
};

UINT64 CDECL magic_gpu_attach( void *ring, UINT64 ring_len, void *heap, UINT64 heap_len )
{
    struct gpu_attach_params p = { (UINT64)(ULONG_PTR)ring, ring_len, (UINT64)(ULONG_PTR)heap, heap_len, 0 };
    if (MAGIC_CALL( 2, &p )) return 0;
    return p.handle;
}

void CDECL magic_gpu_kick( UINT64 handle )
{
    MAGIC_CALL( 3, &handle );
}

void CDECL magic_gpu_detach( UINT64 handle )
{
    MAGIC_CALL( 4, &handle );
}

/* Blocks until fence `value` of the ring has completed on the GPU or `timeout_ms` passed;
   returns the last completed fence (~0: no such executor, nothing pending). Callable from
   any thread, concurrently with kicks. */
struct gpu_wait_params
{
    UINT64 handle;
    UINT64 value;
    UINT32 timeout_ms;
    UINT32 pad;
    UINT64 completed;
};

/* Hands what was committed to the executor's own thread and returns at once (the
   asynchronous executor; magic_gpu_kick stays synchronous). present_hwnd: the window of a
   Present in it, 0 if none. */
struct gpu_kick_async_params
{
    UINT64 handle;
    UINT64 present_hwnd;
};

void CDECL magic_gpu_kick_async( UINT64 handle, UINT64 present_hwnd )
{
    struct gpu_kick_async_params p = { handle, present_hwnd };
    MAGIC_CALL( 6, &p );
}

UINT64 CDECL magic_gpu_wait( UINT64 handle, UINT64 value, UINT timeout_ms )
{
    struct gpu_wait_params p = { handle, value, timeout_ms, 0, ~(UINT64)0 };
    if (MAGIC_CALL( 5, &p )) return ~(UINT64)0;
    return p.completed;
}

/* Exported for VMMate's Direct3D: Presents of a winemac (desktop) window go into a Metal layer
   of its client area, drawn by the executor (no readback). enable 0 releases it. Returns
   nonzero when the executor presents there; 0: no such support (another engine or display
   driver), keep drawing the window some other way. */
struct gpu_window_layer_params
{
    UINT64 hwnd;
    UINT64 enable;
    UINT64 ok;
};

int CDECL magic_gpu_window_layer( HWND hwnd, int enable )
{
    struct gpu_window_layer_params p = { (UINT64)(ULONG_PTR)hwnd, enable != 0, 0 };
    if (MAGIC_CALL( 7, &p )) return 0;
    return p.ok != 0;
}

/* Tests only (VMMATE_TEST_SURFACES=1 in the environment, else 0): a biplanar IOSurface of
   DXGI format 103 (NV12) or 104 (P010) filled with a known pattern on the unix side; returns
   its IOSurfaceID for vmm_d3d_texture_from_surface. */
struct gpu_test_surface_params
{
    UINT64 format;
    UINT64 width;
    UINT64 height;
    UINT64 id;
};

UINT CDECL magic_gpu_test_surface( UINT format, UINT width, UINT height )
{
    struct gpu_test_surface_params p = { format, width, height, 0 };
    if (MAGIC_CALL( 8, &p )) return 0;
    return (UINT)p.id;
}

/* Whether IOSurface `surface` (an IOSurfaceID of this process's unix side) can back a
   width x height NV12 (103) / P010 (104) texture: 0 yes, 1 no such surface, 2 not of that
   format or size, 3 past the surface's memory; ~0u when the unix side cannot tell. */
struct gpu_surface_check_params
{
    UINT64 surface;
    UINT64 format;
    UINT64 width;
    UINT64 height;
    UINT64 result;
};

UINT CDECL magic_gpu_surface_check( UINT surface, UINT format, UINT width, UINT height )
{
    struct gpu_surface_check_params p = { surface, format, width, height, ~0u };
    if (MAGIC_CALL( 9, &p )) return ~0u;
    return (UINT)p.result;
}
