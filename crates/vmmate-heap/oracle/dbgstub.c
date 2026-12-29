/* dbgstub.c: Wine's debug-channel entry points for the baseline hx.dll (the host's mingw import
 * library has none); the oracle runs with tracing off.
 * SPDX-License-Identifier: LGPL-2.1-or-later */
#include <stdarg.h>
#include "windef.h"
#include "winbase.h"
#include "wine/debug.h"

unsigned char __cdecl __wine_dbg_get_channel_flags( struct __wine_debug_channel *channel ) { return 0; }
const char * __cdecl __wine_dbg_strdup( const char *str ) { return str; }
int __cdecl __wine_dbg_output( const char *str ) { return 0; }
int __cdecl __wine_dbg_header( enum __wine_debug_class cls, struct __wine_debug_channel *channel, const char *function ) { return -1; }
