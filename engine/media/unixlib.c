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
 * vmmmedia.so (unix side): Wine's unix-call table for vmmmedia.dll, forwarding every call to
 * vmmate's media library (crates/vmmate-media), loaded at run time as a separate dynamic library
 * (vmmate_media.h: never linked into this module).
 */
#include <stdarg.h>
#include "ntstatus.h"
#define WIN32_NO_STATUS
#include "windef.h"
#include "winternl.h"
#include "wine/unixlib.h"
#include "vmmate_media.h"
#define VMMATE_FFMPEG_DECODERS
#include "vmmate_ffmpeg.h"
#include "ffdec_abi.h"

static NTSTATUS media_call( void *args )
{
    const struct vmmate_media_api *api;
    const struct ffdec_call *c = args;
    void (*ffdec)( void *call );

    /* the WMV/WMA decoders: the LGPL FFmpeg subset's (engine/media/ffdec.c), loaded on first use */
    if (c->code >= FFDEC_FIRST && c->code <= FFDEC_LAST)
    {
        if (!(ffdec = vmmate_ffdec())) return STATUS_NOT_SUPPORTED;
        ffdec( args );
        return STATUS_SUCCESS;
    }
    api = vmmate_media();
    return api ? api->unix_call( args ) : STATUS_NOT_SUPPORTED;
}

const unixlib_entry_t __wine_unix_call_funcs[] = { media_call };
/* 32-bit (WoW64) callers: the call structures are UINT64-based and the same in both widths. */
const unixlib_entry_t __wine_unix_call_wow64_funcs[] = { media_call };
