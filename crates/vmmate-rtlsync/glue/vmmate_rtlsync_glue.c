/*
 * vmmate_rtlsync_glue.c: Wine ntdll's side of vmmate-rtlsync (crates/vmmate-rtlsync, docs/designs/rtl-sync.md).
 *
 * ntdll's critical-section, SRW, condition-variable, RtlWaitOnAddress/RtlWakeAddress* and RtlRunOnce* exports
 * go to the crate (default on), decided once at loader init while the process is
 * single-threaded (vmr_decide). VMMATE_RTLSYNC=0 in the process environment is the kill switch: this file then
 * does nothing and Wine's sync.c runs.
 * Calls made before the decision find no waiter queued anywhere, so the switch never splits the waiters
 * of one object between Wine's queues and the crate's hub. Sub-switches, read only with the switch on:
 *   VMMATE_RTLSYNC_CS=1        route the critical-section exports too (off: Wine's code, whose waits and wakes
 *                              still go through the routed RtlWaitOnAddress/RtlWakeAddressSingle; same lock
 *                              protocol, so the crate's condition variables share sections with it). Off by
 *                              default: slower than Wine's on the Linux bench (oracle/README.md) until profiled.
 *   VMMATE_RTLSYNC_CS_SPIN=1   spin critical sections whose SpinCount is 0 (A/B only, with VMMATE_RTLSYNC_CS=1)
 *   VMMATE_RTLSYNC_SRW_SPIN=1  spin SRW acquires and waiters (A/B only: slower than Wine's at 4 threads on the
 *                              Linux bench, oracle/README.md)
 *   VMMATE_RTLSYNC_WFE=1       wait for event in spin loops (aarch64, ARM64EC; needs the Mac probe)
 *   VMMATE_RTLSYNC_STATS=1     count, one line on stderr at process exit
 *   VMMATE_RTLSYNC_SPIN_NS=<n> the waiter spin budget in ns (default 4000, 0: no time-budgeted spin; a section
 *                              with a non-zero SpinCount still spins its count, as Wine)
 *
 * Built into ntdll.dll (the engine patch adds it as dlls/ntdll/vmmate_rtlsync.c) and, with VMR_SHIM
 * defined, into the oracle's sx.dll (crates/vmmate-rtlsync/oracle), where vmr_decide turns the crate on
 * unconditionally and the Rtl* entry points are exported as vmr_Rtl*.
 *
 * SPDX-License-Identifier: LGPL-2.1-or-later
 */

#include <stdarg.h>

#include "ntstatus.h"
#define WIN32_NO_STATUS
#include "windef.h"
#include "winternl.h"
#include "vmmate_rtlsync.h"
#include "vmmate_rtlsync_glue.h"
#include "wine/debug.h"

WINE_DEFAULT_DEBUG_CHANNEL(sync);

BOOL vmr_enabled;
BOOL vmr_cs_enabled;

/* The staticlib is panic=abort, but the precompiled core it links still names Rust's unwind personality. Weak,
 * so another Rust staticlib in the same ntdll that defines it (vmmate-heap) links beside this
 * one (checked with mingw ld on x86_64; lld for aarch64/ARM64EC not checked). */
void __attribute__((weak)) rust_eh_personality(void) {}

static unsigned int vmr_thread_id(void)
{
    return HandleToULong( NtCurrentTeb()->ClientId.UniqueThread );
}

static unsigned int vmr_wait_alert( const long long *timeout )
{
    return NtWaitForAlertByThreadId( NULL, (const LARGE_INTEGER *)timeout );
}

static void vmr_alert( unsigned int tid )
{
    NtAlertThreadByThreadId( ULongToHandle( tid ));
}

#ifndef VMR_SHIM
/* One syscall for a wake-all. Wine's version checks every id before it alerts any and refuses the whole batch
 * with STATUS_INVALID_CID on one stale id (unix/sync.c NtAlertMultipleThreadByThreadId), so a failure means
 * nothing was sent and the single retries alert no thread twice. A failure of another kind is retried singly too:
 * an extra alert is only a spurious wake, a dropped one a hang. */
static void vmr_alert_many( const unsigned int *tids, unsigned int count )
{
    HANDLE handles[64];
    unsigned int i;

    if (count > ARRAY_SIZE(handles)) count = ARRAY_SIZE(handles);
    for (i = 0; i < count; i++) handles[i] = ULongToHandle( tids[i] );
    if (!NtAlertMultipleThreadByThreadId( handles, count, NULL, NULL )) return;
    for (i = 0; i < count; i++) NtAlertThreadByThreadId( handles[i] );
}
#endif

static void vmr_yield(void)
{
    NtYieldExecution();
}

static unsigned int vmr_sem_wait( void *sem, unsigned int timeout_s )
{
    LARGE_INTEGER time;

    time.QuadPart = timeout_s * (LONGLONG)-10000000;
    return NtWaitForSingleObject( sem, FALSE, &time );
}

static unsigned int vmr_sem_release( void *sem )
{
    return NtReleaseSemaphore( sem, 1, NULL );
}

static int vmr_shutdown_in_progress(void)
{
    return RtlDllShutdownInProgress();
}

static void vmr_raise_status( unsigned int status )
{
    RtlRaiseStatus( status );
}

/* sync.c's crit_section_get_name */
static const char *vmr_cs_name( const RTL_CRITICAL_SECTION *crit )
{
    if (crit->DebugInfo && crit->DebugInfo != (void *)(ULONG_PTR)-1) return (char *)crit->DebugInfo->Spare[0];
    return "?";
}

/* the lines sync.c prints in the same places */
static void vmr_log( unsigned int what, const void *obj, unsigned int a, unsigned int b )
{
    const RTL_CRITICAL_SECTION *crit = obj;

    switch (what)
    {
    case VMMATE_RTLSYNC_LOG_CS_TIMEOUT:
        ERR( "section %p %s wait timed out in thread %04x, blocked by %04x, retrying (60 sec)\n",
             crit, debugstr_a( vmr_cs_name( crit )), a, b );
        break;
    case VMMATE_RTLSYNC_LOG_CS_NOT_ACQUIRED:
        ERR( "section %p %s is not acquired\n", crit, debugstr_a( vmr_cs_name( crit )));
        break;
    case VMMATE_RTLSYNC_LOG_SRW_NOT_EXCLUSIVE:
        ERR( "Lock %p is not owned exclusive!\n", obj );
        break;
    case VMMATE_RTLSYNC_LOG_SRW_IS_EXCLUSIVE:
        ERR( "Lock %p is owned exclusive!\n", obj );
        break;
    case VMMATE_RTLSYNC_LOG_SRW_NOT_SHARED:
        ERR( "Lock %p is not owned shared!\n", obj );
        break;
    case VMMATE_RTLSYNC_LOG_CS_SHUTDOWN:
        WARN( "section %p: process is shutting down, returning STATUS_SUCCESS\n", obj );
        break;
    }
}

static struct vmmate_rtlsync_os vmr_os =
{
    vmr_thread_id, vmr_wait_alert, vmr_alert,
#ifdef VMR_SHIM
    NULL,
#else
    vmr_alert_many,
#endif
    vmr_yield, vmr_sem_wait, vmr_sem_release, vmr_shutdown_in_progress, vmr_raise_status, vmr_log,
    0, VMMATE_RTLSYNC_DEFAULT_SPIN_NS
};

/* the variable's value as a decimal number, ~0u when it is unset or not a number */
static unsigned int vmr_env( const WCHAR *nameW )
{
    WCHAR buf[12];
    UNICODE_STRING name, value;
    unsigned int i, ret = 0;

    RtlInitUnicodeString( &name, nameW );
    value.Length = 0;
    value.MaximumLength = sizeof(buf);
    value.Buffer = buf;
    if (RtlQueryEnvironmentVariable_U( NULL, &name, &value ) || !value.Length) return ~0u;
    for (i = 0; i < value.Length / sizeof(WCHAR); i++)
    {
        if (buf[i] < '0' || buf[i] > '9' || ret > 100000000) return ~0u;
        ret = ret * 10 + buf[i] - '0';
    }
    return ret;
}

/* Decide once, at loader init (single-threaded then). The oracle's shim is always on and always counts. */
void vmr_decide(void)
{
    static BOOL decided;
    unsigned int ns;

    if (decided) return;
    decided = TRUE;
#ifndef VMR_SHIM
    if (!vmr_env( L"VMMATE_RTLSYNC" )) return;
    if (vmr_env( L"VMMATE_RTLSYNC_STATS" ) == 1) vmr_os.flags |= VMMATE_RTLSYNC_FLAG_STATS;
#else
    vmr_os.flags |= VMMATE_RTLSYNC_FLAG_STATS;
#endif
    if (vmr_env( L"VMMATE_RTLSYNC_CS_SPIN" ) == 1) vmr_os.flags |= VMMATE_RTLSYNC_FLAG_CS_SPIN;
    if (vmr_env( L"VMMATE_RTLSYNC_SRW_SPIN" ) == 1) vmr_os.flags |= VMMATE_RTLSYNC_FLAG_SRW_SPIN;
    if (vmr_env( L"VMMATE_RTLSYNC_WFE" ) == 1) vmr_os.flags |= VMMATE_RTLSYNC_FLAG_WFE;
    if ((ns = vmr_env( L"VMMATE_RTLSYNC_SPIN_NS" )) <= 1000000) vmr_os.spin_ns = ns;
    vmr_enabled = vmmate_rtlsync_init( &vmr_os );
#ifndef VMR_SHIM
    vmr_cs_enabled = vmr_enabled && vmr_env( L"VMMATE_RTLSYNC_CS" ) == 1;
#else
    vmr_cs_enabled = vmr_enabled;
#endif
}

/* LdrShutdownProcess: the counters, when VMMATE_RTLSYNC_STATS=1 */
void vmr_shutdown(void)
{
    static BOOL printed;
    unsigned long long c[VMMATE_RTLSYNC_STATS_COUNT] = { 0 };

    if (!vmr_enabled || !(vmr_os.flags & VMMATE_RTLSYNC_FLAG_STATS) || printed) return;
    printed = TRUE;
    vmmate_rtlsync_stats( c, VMMATE_RTLSYNC_STATS_COUNT );
    MESSAGE( "vmmate-rtlsync: pid %04lx queued=%s spin_woken=%s parked=%s wake_empty=%s alert_sent=%s "
             "alert_saved=%s timed_out=%s lock_spin_won=%s lock_spin_lost=%s\n",
             HandleToULong( NtCurrentTeb()->ClientId.UniqueProcess ),
             wine_dbgstr_longlong( c[0] ), wine_dbgstr_longlong( c[1] ), wine_dbgstr_longlong( c[2] ),
             wine_dbgstr_longlong( c[3] ), wine_dbgstr_longlong( c[4] ), wine_dbgstr_longlong( c[5] ),
             wine_dbgstr_longlong( c[6] ), wine_dbgstr_longlong( c[7] ), wine_dbgstr_longlong( c[8] ));
}

#ifdef VMR_SHIM
#define VMR_API __declspec(dllexport) WINAPI

NTSTATUS VMR_API vmr_RtlEnterCriticalSection( RTL_CRITICAL_SECTION *crit ) { return vmmate_rtlsync_cs_enter( crit ); }
BOOL VMR_API vmr_RtlTryEnterCriticalSection( RTL_CRITICAL_SECTION *crit ) { return vmmate_rtlsync_cs_try_enter( crit ); }
NTSTATUS VMR_API vmr_RtlLeaveCriticalSection( RTL_CRITICAL_SECTION *crit ) { return vmmate_rtlsync_cs_leave( crit ); }
NTSTATUS VMR_API vmr_RtlpWaitForCriticalSection( RTL_CRITICAL_SECTION *crit ) { return vmmate_rtlsync_cs_wait( crit ); }
NTSTATUS VMR_API vmr_RtlpUnWaitCriticalSection( RTL_CRITICAL_SECTION *crit ) { return vmmate_rtlsync_cs_unwait( crit ); }
void VMR_API vmr_RtlAcquireSRWLockExclusive( RTL_SRWLOCK *lock ) { vmmate_rtlsync_srw_acquire_exclusive( lock ); }
void VMR_API vmr_RtlAcquireSRWLockShared( RTL_SRWLOCK *lock ) { vmmate_rtlsync_srw_acquire_shared( lock ); }
void VMR_API vmr_RtlReleaseSRWLockExclusive( RTL_SRWLOCK *lock ) { vmmate_rtlsync_srw_release_exclusive( lock ); }
void VMR_API vmr_RtlReleaseSRWLockShared( RTL_SRWLOCK *lock ) { vmmate_rtlsync_srw_release_shared( lock ); }
BOOLEAN VMR_API vmr_RtlTryAcquireSRWLockExclusive( RTL_SRWLOCK *lock ) { return vmmate_rtlsync_srw_try_acquire_exclusive( lock ); }
BOOLEAN VMR_API vmr_RtlTryAcquireSRWLockShared( RTL_SRWLOCK *lock ) { return vmmate_rtlsync_srw_try_acquire_shared( lock ); }
void VMR_API vmr_RtlWakeConditionVariable( RTL_CONDITION_VARIABLE *variable ) { vmmate_rtlsync_cv_wake( variable ); }
void VMR_API vmr_RtlWakeAllConditionVariable( RTL_CONDITION_VARIABLE *variable ) { vmmate_rtlsync_cv_wake_all( variable ); }
NTSTATUS VMR_API vmr_RtlSleepConditionVariableCS( RTL_CONDITION_VARIABLE *variable, RTL_CRITICAL_SECTION *crit,
                                                  const LARGE_INTEGER *timeout )
{
    return vmmate_rtlsync_cv_sleep_cs( variable, crit, (const long long *)timeout );
}
NTSTATUS VMR_API vmr_RtlSleepConditionVariableSRW( RTL_CONDITION_VARIABLE *variable, RTL_SRWLOCK *lock,
                                                   const LARGE_INTEGER *timeout, ULONG flags )
{
    return vmmate_rtlsync_cv_sleep_srw( variable, lock, (const long long *)timeout, flags );
}
NTSTATUS VMR_API vmr_RtlWaitOnAddress( const void *addr, const void *cmp, SIZE_T size, const LARGE_INTEGER *timeout )
{
    return vmmate_rtlsync_wait_on_address( addr, cmp, size, (const long long *)timeout );
}
void VMR_API vmr_RtlWakeAddressSingle( const void *addr ) { vmmate_rtlsync_wake_address_single( addr ); }
void VMR_API vmr_RtlWakeAddressAll( const void *addr ) { vmmate_rtlsync_wake_address_all( addr ); }
DWORD VMR_API vmr_RtlRunOnceBeginInitialize( RTL_RUN_ONCE *once, ULONG flags, void **context )
{
    return vmmate_rtlsync_run_once_begin( once, flags, context );
}
DWORD VMR_API vmr_RtlRunOnceComplete( RTL_RUN_ONCE *once, ULONG flags, void *context )
{
    return vmmate_rtlsync_run_once_complete( once, flags, context );
}
DWORD VMR_API vmr_RtlRunOnceExecuteOnce( RTL_RUN_ONCE *once, PRTL_RUN_ONCE_INIT_FN func, void *param, void **context )
{
    return vmmate_rtlsync_run_once_execute( once, (void *)func, param, context );
}
#endif
