/*
 * vmmate_rtlsync.h: the C ABI of crates/vmmate-rtlsync (src/capi.rs; tests/ffi_header.rs checks that this
 * file declares exactly the functions capi.rs exports). Every function and every table entry uses the C
 * calling convention on every face, i386 included. Lock, variable and run-once pointers are the caller's
 * RTL_CRITICAL_SECTION, RTL_SRWLOCK, RTL_CONDITION_VARIABLE and RTL_RUN_ONCE; timeouts are the caller's
 * LARGE_INTEGER (null: forever); results are NTSTATUS codes.
 *
 * SPDX-License-Identifier: LGPL-2.1-or-later
 */
#ifndef VMMATE_RTLSYNC_H
#define VMMATE_RTLSYNC_H

#include <stddef.h>

#define VMMATE_RTLSYNC_FLAG_CS_SPIN 1 /* spin sections whose SpinCount is 0 */
#define VMMATE_RTLSYNC_FLAG_WFE     2 /* wait for event in spin loops (aarch64, ARM64EC) */
#define VMMATE_RTLSYNC_FLAG_STATS   4 /* count (src/stats.rs) */
#define VMMATE_RTLSYNC_FLAG_SRW_SPIN 8 /* SRW acquires and waiters spin */
#define VMMATE_RTLSYNC_DEFAULT_SPIN_NS 4000

/* what log() reports (src/os.rs Log) */
#define VMMATE_RTLSYNC_LOG_CS_TIMEOUT        1 /* obj: the section, a: the waiter's tid, b: the owner's */
#define VMMATE_RTLSYNC_LOG_CS_NOT_ACQUIRED   2
#define VMMATE_RTLSYNC_LOG_SRW_NOT_EXCLUSIVE 3
#define VMMATE_RTLSYNC_LOG_SRW_IS_EXCLUSIVE  4
#define VMMATE_RTLSYNC_LOG_SRW_NOT_SHARED    5
#define VMMATE_RTLSYNC_LOG_CS_SHUTDOWN       6

/* how many counters vmmate_rtlsync_stats copies: queued, spin_woken, parked, wake_empty, alert_sent,
 * alert_saved, timed_out, lock_spin_won, lock_spin_lost (src/stats.rs order) */
#define VMMATE_RTLSYNC_STATS_COUNT 9

struct vmmate_rtlsync_os
{
    unsigned int (*thread_id)(void);
    unsigned int (*wait_alert)( const long long *timeout );            /* NtWaitForAlertByThreadId( NULL, timeout ) */
    void (*alert)( unsigned int tid );                                 /* NtAlertThreadByThreadId */
    void (*alert_many)( const unsigned int *tids, unsigned int count ); /* NULL: one alert each */
    void (*yield_now)(void);                                           /* NtYieldExecution */
    unsigned int (*sem_wait)( void *sem, unsigned int timeout_s );     /* a section's semaphore handle */
    unsigned int (*sem_release)( void *sem );
    int (*shutdown_in_progress)(void);                                 /* RtlDllShutdownInProgress */
    void (*raise_status)( unsigned int status );                       /* RtlRaiseStatus: does not return */
    void (*log)( unsigned int what, const void *obj, unsigned int a, unsigned int b );
    unsigned int flags;   /* VMMATE_RTLSYNC_FLAG_* */
    unsigned int spin_ns; /* the waiter spin budget, 0: none */
};

/* once, while the process is single-threaded; the table lives for the process; returns 1 */
int vmmate_rtlsync_init( const struct vmmate_rtlsync_os *os );
/* copies up to n counters to out (null: none); returns how many exist */
unsigned int vmmate_rtlsync_stats( unsigned long long *out, unsigned int n );

unsigned int vmmate_rtlsync_cs_enter( void *crit );
int vmmate_rtlsync_cs_try_enter( void *crit );
unsigned int vmmate_rtlsync_cs_leave( void *crit );
unsigned int vmmate_rtlsync_cs_wait( void *crit );
unsigned int vmmate_rtlsync_cs_unwait( void *crit );

void vmmate_rtlsync_srw_acquire_exclusive( void *lock );
void vmmate_rtlsync_srw_acquire_shared( void *lock );
void vmmate_rtlsync_srw_release_exclusive( void *lock );
void vmmate_rtlsync_srw_release_shared( void *lock );
unsigned char vmmate_rtlsync_srw_try_acquire_exclusive( void *lock );
unsigned char vmmate_rtlsync_srw_try_acquire_shared( void *lock );

void vmmate_rtlsync_cv_wake( void *variable );
void vmmate_rtlsync_cv_wake_all( void *variable );
unsigned int vmmate_rtlsync_cv_sleep_cs( void *variable, void *crit, const long long *timeout );
unsigned int vmmate_rtlsync_cv_sleep_srw( void *variable, void *lock, const long long *timeout, unsigned int flags );

unsigned int vmmate_rtlsync_wait_on_address( const void *addr, const void *cmp, size_t size, const long long *timeout );
void vmmate_rtlsync_wake_address_single( const void *addr );
void vmmate_rtlsync_wake_address_all( const void *addr );

unsigned int vmmate_rtlsync_run_once_begin( void *once, unsigned int flags, void **context );
unsigned int vmmate_rtlsync_run_once_complete( void *once, unsigned int flags, void *context );
/* func: the caller's PRTL_RUN_ONCE_INIT_FN (WINAPI, so stdcall on i386) */
unsigned int vmmate_rtlsync_run_once_execute( void *once, void *func, void *param, void **context );

#endif /* VMMATE_RTLSYNC_H */
