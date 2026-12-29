/*
 * sx.c: the oracle's sync DLL front (crates/vmmate-rtlsync/oracle). Built three times into a DLL named sx.dll:
 *   w11  -DSX=w11_          Wine 11.0's dlls/ntdll/sync.c (CrossOver 26.3 sources) with its routed exports renamed
 *   vmr  -DSX=vmr_ -DSX_VMR the crate through the glue's vmr_Rtl* entry points (glue built with VMR_SHIM)
 *   vmp  -DSX=w11_ -DSX_VMP that sync.c patched as the engine patch patches it (glue/mkpatch.py), over the same
 *                           glue and crate: sync.c's own exports route to the crate, vmr_decide at attach
 * The kernel32 wrappers follow Wine 11.0 dlls/kernelbase/sync.c. Wine's ntdll and kernel32 sync tests are
 * compiled once with redirect.h, so the runs differ only in the family's implementation.
 *
 * SPDX-License-Identifier: LGPL-2.1-or-later
 */
#include <stdarg.h>
#include <string.h>

#include "ntstatus.h"
#define WIN32_NO_STATUS
#include "windef.h"
#include "winbase.h"
#include "winternl.h"

#define CAT2(a, b) a##b
#define CAT(a, b) CAT2(a, b)
#define R(f) CAT(SX, f)

DWORD WINAPI R(RtlRunOnceBeginInitialize)( RTL_RUN_ONCE *, ULONG, void ** );
DWORD WINAPI R(RtlRunOnceComplete)( RTL_RUN_ONCE *, ULONG, void * );
DWORD WINAPI R(RtlRunOnceExecuteOnce)( RTL_RUN_ONCE *, PRTL_RUN_ONCE_INIT_FN, void *, void ** );
NTSTATUS WINAPI R(RtlEnterCriticalSection)( RTL_CRITICAL_SECTION * );
BOOL WINAPI R(RtlTryEnterCriticalSection)( RTL_CRITICAL_SECTION * );
NTSTATUS WINAPI R(RtlLeaveCriticalSection)( RTL_CRITICAL_SECTION * );
void WINAPI R(RtlAcquireSRWLockExclusive)( RTL_SRWLOCK * );
void WINAPI R(RtlAcquireSRWLockShared)( RTL_SRWLOCK * );
void WINAPI R(RtlReleaseSRWLockExclusive)( RTL_SRWLOCK * );
void WINAPI R(RtlReleaseSRWLockShared)( RTL_SRWLOCK * );
BOOLEAN WINAPI R(RtlTryAcquireSRWLockExclusive)( RTL_SRWLOCK * );
BOOLEAN WINAPI R(RtlTryAcquireSRWLockShared)( RTL_SRWLOCK * );
void WINAPI R(RtlWakeConditionVariable)( RTL_CONDITION_VARIABLE * );
void WINAPI R(RtlWakeAllConditionVariable)( RTL_CONDITION_VARIABLE * );
NTSTATUS WINAPI R(RtlSleepConditionVariableCS)( RTL_CONDITION_VARIABLE *, RTL_CRITICAL_SECTION *, const LARGE_INTEGER * );
NTSTATUS WINAPI R(RtlSleepConditionVariableSRW)( RTL_CONDITION_VARIABLE *, RTL_SRWLOCK *, const LARGE_INTEGER *, ULONG );
NTSTATUS WINAPI R(RtlWaitOnAddress)( const void *, const void *, SIZE_T, const LARGE_INTEGER * );
void WINAPI R(RtlWakeAddressAll)( const void * );
void WINAPI R(RtlWakeAddressSingle)( const void * );

#if defined(SX_VMR) || defined(SX_VMP)
#include <stdio.h>
#include "vmmate_rtlsync.h"
void vmr_decide(void);

/* the crate's counters on stderr at exit: proof that the run went through it */
static void print_stats(void)
{
    unsigned long long c[VMMATE_RTLSYNC_STATS_COUNT] = { 0 };
    char line[512];
    DWORD written;
    int len;

    vmmate_rtlsync_stats( c, VMMATE_RTLSYNC_STATS_COUNT );
    len = snprintf( line, sizeof(line), "vmmate-rtlsync: queued=%I64u spin_woken=%I64u parked=%I64u wake_empty=%I64u "
                    "alert_sent=%I64u alert_saved=%I64u timed_out=%I64u lock_spin_won=%I64u lock_spin_lost=%I64u\r\n",
                    c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7], c[8] );
    if (len > 0) WriteFile( GetStdHandle( STD_ERROR_HANDLE ), line, len, &written, NULL );
}
#endif

#define EXPORT __declspec(dllexport)

BOOL WINAPI DllMain( HINSTANCE inst, DWORD reason, void *reserved )
{
#if defined(SX_VMR) || defined(SX_VMP)
    if (reason == DLL_PROCESS_ATTACH) vmr_decide();
    if (reason == DLL_PROCESS_DETACH) print_stats();
#endif
    return TRUE;
}

static BOOL set_ntstatus( NTSTATUS status )
{
    if (status) SetLastError( RtlNtStatusToDosError( status ));
    return !status;
}

static LARGE_INTEGER *get_nt_timeout( LARGE_INTEGER *time, DWORD timeout )
{
    if (timeout == INFINITE) return NULL;
    time->QuadPart = (ULONGLONG)timeout * -10000;
    return time;
}

EXPORT void WINAPI sx_EnterCriticalSection( CRITICAL_SECTION *crit ) { R(RtlEnterCriticalSection)( crit ); }
EXPORT void WINAPI sx_LeaveCriticalSection( CRITICAL_SECTION *crit ) { R(RtlLeaveCriticalSection)( crit ); }
EXPORT BOOL WINAPI sx_TryEnterCriticalSection( CRITICAL_SECTION *crit ) { return R(RtlTryEnterCriticalSection)( crit ); }

EXPORT BOOL WINAPI sx_InitOnceBeginInitialize( INIT_ONCE *once, DWORD flags, BOOL *pending, void **context )
{
    NTSTATUS status = R(RtlRunOnceBeginInitialize)( once, flags, context );
    if (status >= 0) *pending = (status == STATUS_PENDING);
    else SetLastError( RtlNtStatusToDosError( status ));
    return status >= 0;
}

EXPORT BOOL WINAPI sx_InitOnceComplete( INIT_ONCE *once, DWORD flags, void *context )
{
    return set_ntstatus( R(RtlRunOnceComplete)( once, flags, context ));
}

EXPORT BOOL WINAPI sx_InitOnceExecuteOnce( INIT_ONCE *once, PINIT_ONCE_FN func, void *param, void **context )
{
    return !R(RtlRunOnceExecuteOnce)( once, (PRTL_RUN_ONCE_INIT_FN)func, param, context );
}

EXPORT BOOL WINAPI sx_SleepConditionVariableCS( CONDITION_VARIABLE *variable, CRITICAL_SECTION *crit, DWORD timeout )
{
    LARGE_INTEGER time;
    return set_ntstatus( R(RtlSleepConditionVariableCS)( variable, crit, get_nt_timeout( &time, timeout )));
}

EXPORT BOOL WINAPI sx_SleepConditionVariableSRW( RTL_CONDITION_VARIABLE *variable, RTL_SRWLOCK *lock, DWORD timeout,
                                                 ULONG flags )
{
    LARGE_INTEGER time;
    return set_ntstatus( R(RtlSleepConditionVariableSRW)( variable, lock, get_nt_timeout( &time, timeout ), flags ));
}

EXPORT void WINAPI sx_WakeConditionVariable( CONDITION_VARIABLE *v ) { R(RtlWakeConditionVariable)( v ); }
EXPORT void WINAPI sx_WakeAllConditionVariable( CONDITION_VARIABLE *v ) { R(RtlWakeAllConditionVariable)( v ); }
EXPORT void WINAPI sx_AcquireSRWLockExclusive( SRWLOCK *l ) { R(RtlAcquireSRWLockExclusive)( l ); }
EXPORT void WINAPI sx_AcquireSRWLockShared( SRWLOCK *l ) { R(RtlAcquireSRWLockShared)( l ); }
EXPORT void WINAPI sx_ReleaseSRWLockExclusive( SRWLOCK *l ) { R(RtlReleaseSRWLockExclusive)( l ); }
EXPORT void WINAPI sx_ReleaseSRWLockShared( SRWLOCK *l ) { R(RtlReleaseSRWLockShared)( l ); }
EXPORT BOOLEAN WINAPI sx_TryAcquireSRWLockExclusive( SRWLOCK *l ) { return R(RtlTryAcquireSRWLockExclusive)( l ); }
EXPORT BOOLEAN WINAPI sx_TryAcquireSRWLockShared( SRWLOCK *l ) { return R(RtlTryAcquireSRWLockShared)( l ); }

/* the tests' GetProcAddress lookups of the family resolve here */
EXPORT FARPROC WINAPI sx_GetProcAddress( HMODULE module, LPCSTR name )
{
    static const struct { const char *name; FARPROC proc; } map[] =
    {
#define M(n, p) { n, (FARPROC)p }
        M( "InitOnceBeginInitialize", sx_InitOnceBeginInitialize ),
        M( "InitOnceComplete", sx_InitOnceComplete ),
        M( "InitOnceExecuteOnce", sx_InitOnceExecuteOnce ),
        M( "SleepConditionVariableCS", sx_SleepConditionVariableCS ),
        M( "SleepConditionVariableSRW", sx_SleepConditionVariableSRW ),
        M( "WakeConditionVariable", sx_WakeConditionVariable ),
        M( "WakeAllConditionVariable", sx_WakeAllConditionVariable ),
        M( "AcquireSRWLockExclusive", sx_AcquireSRWLockExclusive ),
        M( "AcquireSRWLockShared", sx_AcquireSRWLockShared ),
        M( "ReleaseSRWLockExclusive", sx_ReleaseSRWLockExclusive ),
        M( "ReleaseSRWLockShared", sx_ReleaseSRWLockShared ),
        M( "TryAcquireSRWLockExclusive", sx_TryAcquireSRWLockExclusive ),
        M( "TryAcquireSRWLockShared", sx_TryAcquireSRWLockShared ),
        M( "RtlWaitOnAddress", R(RtlWaitOnAddress) ),
        M( "RtlWakeAddressAll", R(RtlWakeAddressAll) ),
        M( "RtlWakeAddressSingle", R(RtlWakeAddressSingle) ),
#undef M
    };
    unsigned int i;

    if (HIWORD( name ))
        for (i = 0; i < ARRAY_SIZE( map ); i++)
            if (!strcmp( name, map[i].name )) return map[i].proc;
    return GetProcAddress( module, name );
}
