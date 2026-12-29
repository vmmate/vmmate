/* dbgstub.c: Wine's debug-channel entry points for sx.dll (the host's mingw import library has none; the
 * oracle runs with tracing off), and NtAlertMultipleThreadByThreadId, which the host Wine 9.0 lacks: one
 * NtAlertThreadByThreadId per id, as Wine 11.0's unix side does inside its one syscall.
 * SPDX-License-Identifier: LGPL-2.1-or-later */
#include <stdarg.h>
#include "ntstatus.h"
#define WIN32_NO_STATUS
#include "windef.h"
#include "winbase.h"
#include "winternl.h"
#include "wine/debug.h"

unsigned char __cdecl __wine_dbg_get_channel_flags( struct __wine_debug_channel *channel ) { return 0; }
const char * __cdecl __wine_dbg_strdup( const char *str ) { return str; }
int __cdecl __wine_dbg_output( const char *str ) { return 0; }
int __cdecl __wine_dbg_header( enum __wine_debug_class cls, struct __wine_debug_channel *channel, const char *function ) { return -1; }

NTSTATUS WINAPI NtAlertMultipleThreadByThreadId( HANDLE *tids, ULONG count, void *unk1, void *unk2 )
{
    ULONG i;

    for (i = 0; i < count; i++) NtAlertThreadByThreadId( tids[i] );
    return 0;
}
