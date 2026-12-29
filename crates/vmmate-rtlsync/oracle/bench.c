/* bench.c: contended-lock throughput through sx.dll (oracle/README.md): <threads> threads each loop
 * { lock; hold for <hold> busy iterations; unlock; work outside for <hold> iterations } for <ms> ms, on one critical
 * section, one SRW lock (exclusive) and one condition-variable ping-pong pair. Prints ops/ms per case.
 *   bench.exe <threads> <hold> <ms> [cs|srw|cv]   (the last: only that case)
 * SPDX-License-Identifier: LGPL-2.1-or-later */
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "windef.h"
#include "winbase.h"
#include "redirect.h"

SX_IMPORT void WINAPI sx_AcquireSRWLockExclusive( SRWLOCK * );
SX_IMPORT void WINAPI sx_ReleaseSRWLockExclusive( SRWLOCK * );
SX_IMPORT BOOL WINAPI sx_SleepConditionVariableCS( CONDITION_VARIABLE *, CRITICAL_SECTION *, DWORD );
SX_IMPORT void WINAPI sx_WakeConditionVariable( CONDITION_VARIABLE * );

static CRITICAL_SECTION cs;
static SRWLOCK srw = SRWLOCK_INIT;
static CONDITION_VARIABLE cv = CONDITION_VARIABLE_INIT;
static volatile LONG stop, turn;
static int hold;
static LONG64 ops[64];

static void spin( int n )
{
    volatile int i;
    for (i = 0; i < n; i++);
}

static DWORD WINAPI cs_thread( void *arg )
{
    LONG64 n = 0;
    while (!stop) { EnterCriticalSection( &cs ); spin( hold ); LeaveCriticalSection( &cs ); spin( hold ); n++; }
    ops[(INT_PTR)arg] = n;
    return 0;
}

static DWORD WINAPI srw_thread( void *arg )
{
    LONG64 n = 0;
    while (!stop) { sx_AcquireSRWLockExclusive( &srw ); spin( hold ); sx_ReleaseSRWLockExclusive( &srw ); spin( hold ); n++; }
    ops[(INT_PTR)arg] = n;
    return 0;
}

/* two threads pass a token through one condition variable */
static DWORD WINAPI cv_thread( void *arg )
{
    LONG me = (LONG)(INT_PTR)arg & 1;
    LONG64 n = 0;
    EnterCriticalSection( &cs );
    while (!stop)
    {
        while (turn != me && !stop) sx_SleepConditionVariableCS( &cv, &cs, 100 );
        turn = !me;
        sx_WakeConditionVariable( &cv );
        n++;
    }
    sx_WakeConditionVariable( &cv );
    LeaveCriticalSection( &cs );
    ops[(INT_PTR)arg] = n;
    return 0;
}

static void run( const char *name, LPTHREAD_START_ROUTINE fn, int threads, int ms )
{
    HANDLE h[64];
    LONG64 total = 0;
    int i;

    stop = 0;
    turn = 0;
    for (i = 0; i < threads; i++) h[i] = CreateThread( NULL, 0, fn, (void *)(INT_PTR)i, 0, NULL );
    Sleep( ms );
    stop = 1;
    WaitForMultipleObjects( threads, h, TRUE, INFINITE );
    for (i = 0; i < threads; i++) { total += ops[i]; CloseHandle( h[i] ); }
    printf( "%s threads=%d hold=%d ops/ms=%.1f\n", name, threads, hold, (double)total / ms );
}

int main( int argc, char **argv )
{
    int threads = argc > 1 ? atoi( argv[1] ) : 4, ms = argc > 3 ? atoi( argv[3] ) : 1000;
    hold = argc > 2 ? atoi( argv[2] ) : 0;
    if (threads < 1 || threads > 64) return 1;
    const char *only = argc > 4 ? argv[4] : NULL;
    InitializeCriticalSection( &cs );
    if (!only || !strcmp( only, "cs" )) run( "cs", cs_thread, threads, ms );
    if (!only || !strcmp( only, "srw" )) run( "srw", srw_thread, threads, ms );
    if (!only || !strcmp( only, "cv" )) run( "cv-pingpong", cv_thread, 2, ms );
    fflush( stdout );
    return 0;
}
