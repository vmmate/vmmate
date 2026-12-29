/* bench.c: alloc/free throughput of hx.dll (oracle/README.md): run from w11/ for Wine 11.0's heap.c and
 * from vmh/ for vmmate-heap; same exe, same harness. Usage: bench.exe [threads] [millions of ops]
 * SPDX-License-Identifier: LGPL-2.1-or-later */
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include "windef.h"
#include "winbase.h"
#include "winternl.h"
#include "redirect.h"

#define WINDOW 1024

struct job { HANDLE heap; int kind; unsigned ops; unsigned seed; HANDLE go; };

static unsigned rnd( unsigned *s ) { *s = *s * 1103515245 + 12345; return *s >> 8; }

/* kind 0: small mixed sizes 8..512 with a 1024-block live window; 1: 16..16 KiB; 2: realloc growth */
static DWORD WINAPI worker( void *arg )
{
    struct job *j = arg;
    void *live[WINDOW] = {0};
    unsigned i, s = j->seed;

    if (!j->heap) j->heap = HeapCreate( 0, 0, 0 );
    WaitForSingleObject( j->go, INFINITE );
    for (i = 0; i < j->ops; i++)
    {
        unsigned k = rnd( &s ) % WINDOW;
        if (j->kind == 2)
        {
            SIZE_T sz = 16 + (rnd( &s ) % 4096);
            void *p = live[k] ? HeapReAlloc( j->heap, 0, live[k], sz ) : HeapAlloc( j->heap, 0, sz );
            if (p) live[k] = p;
            continue;
        }
        if (live[k]) HeapFree( j->heap, 0, live[k] );
        live[k] = HeapAlloc( j->heap, 0, j->kind ? 16 + rnd( &s ) % 16384 : 8 + rnd( &s ) % 505 );
        if (live[k]) *(volatile char *)live[k] = 1;
    }
    for (i = 0; i < WINDOW; i++) if (live[i]) HeapFree( j->heap, 0, live[i] );
    return 0;
}

static double run( HANDLE heap, int kind, int threads, unsigned ops )
{
    struct job jobs[64];
    HANDLE th[64], go = CreateEventW( NULL, TRUE, FALSE, NULL );
    LARGE_INTEGER f, a, b;
    int t;

    for (t = 0; t < threads; t++)
    {
        jobs[t].heap = heap; jobs[t].kind = kind; jobs[t].ops = ops; jobs[t].seed = 7 + t; jobs[t].go = go;
        th[t] = CreateThread( NULL, 0, worker, &jobs[t], 0, NULL );
    }
    Sleep( 50 );
    QueryPerformanceFrequency( &f );
    QueryPerformanceCounter( &a );
    SetEvent( go );
    WaitForMultipleObjects( threads, th, TRUE, INFINITE );
    QueryPerformanceCounter( &b );
    for (t = 0; t < threads; t++) CloseHandle( th[t] );
    CloseHandle( go );
    return (double)threads * ops / ((double)(b.QuadPart - a.QuadPart) / f.QuadPart) / 1e6;
}

int main( int argc, char **argv )
{
    static const char *names[] = { "small 8-512", "mixed 16-16K", "realloc 16-4K" };
    int threads = argc > 1 ? atoi( argv[1] ) : 4, kind, t;
    unsigned ops = (argc > 2 ? atoi( argv[2] ) : 2) * 1000000u;
    HANDLE priv = HeapCreate( 0, 0, 0 );

    if (threads > 64) threads = 64;
    for (kind = 0; kind < 3; kind++)
    {
        int counts[2] = { 1, threads };
        for (t = 0; t < 2; t++)
        {
            double proc = run( GetProcessHeap(), kind, counts[t], ops );
            double prv = run( priv, kind, counts[t], ops );
            double own = run( NULL, kind, counts[t], ops );
            printf( "%-14s threads=%-2d process heap %8.2f   shared private heap %8.2f   heap per thread %8.2f Mops/s\n",
                    names[kind], counts[t], proc, prv, own );
        }
    }
    HeapDestroy( priv );
    return 0;
}
