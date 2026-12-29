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
 * vmmmedia.dll (PE side): the call gate from VMMate's media classes (vmmate_media.dll) to the
 * engine's native media library (vmmmedia.so). One export, one Wine unix call per call; the call
 * structure is pointer-width independent (crates/vmmate-media/src/abi.rs), so 32-bit (WoW64)
 * callers use it unchanged.
 */
#include <stdarg.h>
#include "ntstatus.h"
#define WIN32_NO_STATUS
#include "windef.h"
#include "winbase.h"
#include "wine/unixlib.h"

BOOL WINAPI DllMain( HINSTANCE instance, DWORD reason, void *reserved )
{
    if (reason != DLL_PROCESS_ATTACH) return TRUE;
    DisableThreadLibraryCalls( instance );
    return !__wine_init_unix_call();
}

UINT CDECL vmm_media_call( void *call )
{
    return WINE_UNIX_CALL( 0, call );
}
