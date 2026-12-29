/*
 * Engine probe `ntdisp` (patch 0059, the vmmate-nt dispatcher, own runtime K1).
 * vmmate-nt serves NtQueryPerformanceCounter, NtQuerySystemTime and NtYieldExecution in Rust
 * from ntdll's system-call table, with Wine's functions as the fallback. Everything a program
 * can observe must be what Wine's functions give. scripts/engine-probes.py runs it under every
 * routing mode (Rust, VMMATE_NT=0, forced fallback, verify, counting every call, tracing):
 * the result lines must be identical, 64-bit and WoW64; it also reads the counters.
 *
 *   ntdisp.exe <out-file> [iterations]
 *
 * <out-file> gets the result lines (statuses, frequency, monotonicity, agreement with the C
 * runtime's clock, faults on bad pointers returned as statuses, threads). stdout gets one
 * "time <call> <ns per call>" line per call (best of 5 runs of <iterations>, default 200000):
 * the three served calls and an unserved baseline (NtGetCurrentProcessorNumber), so the
 * runner can report Rust vs Wine vs fall-through cost.
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

typedef LONG NTSTATUS;
__declspec(dllimport) NTSTATUS WINAPI NtQueryPerformanceCounter( LARGE_INTEGER *counter, LARGE_INTEGER *frequency );
__declspec(dllimport) NTSTATUS WINAPI NtQuerySystemTime( LARGE_INTEGER *time );
__declspec(dllimport) NTSTATUS WINAPI NtYieldExecution( void );
__declspec(dllimport) ULONG WINAPI NtGetCurrentProcessorNumber( void );

#define STATUS_NO_YIELD_PERFORMED 0x40000024

static FILE *out;
static long iters = 200000;

static LONGLONG qpc( void )
{
    LARGE_INTEGER c;
    NtQueryPerformanceCounter( &c, NULL );
    return c.QuadPart;
}

/* 100 ns ticks since 1601 from the C runtime's time() (whole seconds) */
static LONGLONG crt_now( void )
{
    return ((LONGLONG)time( NULL ) + 11644473600LL) * 10000000LL;
}

static const char *yield_class( NTSTATUS s )
{
    return s == 0 || s == STATUS_NO_YIELD_PERFORMED ? "ok" : "unexpected";
}

static DWORD WINAPI thread_main( void *arg )
{
    LONG *bad = arg;
    LONGLONG prev = qpc(), t;
    LARGE_INTEGER st;
    int i;

    for (i = 0; i < 20000; i++)
    {
        t = qpc();
        if (t < prev) InterlockedIncrement( bad );
        prev = t;
        if (!(i & 255))
        {
            if (NtQuerySystemTime( &st )) InterlockedIncrement( bad );
            NtYieldExecution();
        }
    }
    return 0;
}

static void results( void )
{
    LARGE_INTEGER c1, c2, f, st, st2;
    NTSTATUS s, s2;
    LONGLONG q0, q1, t0, t1, prev;
    long i, back = 0;
    HANDLE th[8];
    LONG bad = 0;

    s = NtQueryPerformanceCounter( &c1, &f );
    fprintf( out, "qpc status %08lx frequency %lld\n", (unsigned long)s, (long long)f.QuadPart );
    s = NtQueryPerformanceCounter( &c2, NULL );
    fprintf( out, "qpc without frequency status %08lx later %d\n", (unsigned long)s, c2.QuadPart >= c1.QuadPart );
    prev = qpc();
    for (i = 0; i < 100000; i++)
    {
        LONGLONG t = qpc();
        if (t < prev) back++;
        prev = t;
    }
    fprintf( out, "qpc 100000 calls backwards %ld\n", back );
    s = NtQueryPerformanceCounter( NULL, &f );
    fprintf( out, "qpc null counter status %08lx\n", (unsigned long)s );
    s = NtQueryPerformanceCounter( (LARGE_INTEGER *)1, NULL );
    fprintf( out, "qpc bad counter status %08lx\n", (unsigned long)s );
    s = NtQueryPerformanceCounter( &c1, (LARGE_INTEGER *)8 );
    fprintf( out, "qpc bad frequency status %08lx\n", (unsigned long)s );

    s = NtQuerySystemTime( &st );
    t0 = crt_now();
    fprintf( out, "systime status %08lx within 2 s of time() %d\n", (unsigned long)s,
             llabs( st.QuadPart - t0 ) < 20000000LL );
    s = NtQuerySystemTime( NULL );
    fprintf( out, "systime null status %08lx\n", (unsigned long)s );
    s = NtQuerySystemTime( (LARGE_INTEGER *)16 );
    fprintf( out, "systime bad pointer status %08lx\n", (unsigned long)s );

    /* the two clocks run at the same rate (within 2 % over 300 ms) */
    NtQuerySystemTime( &st );
    q0 = qpc();
    Sleep( 300 );
    NtQuerySystemTime( &st2 );
    q1 = qpc();
    t1 = st2.QuadPart - st.QuadPart;
    fprintf( out, "systime and qpc rates agree %d\n", t1 > 0 && llabs( (q1 - q0) - t1 ) * 50 < t1 );

    s = NtYieldExecution();
    s2 = NtYieldExecution();
    fprintf( out, "yield %s %s\n", yield_class( s ), yield_class( s2 ) );

    for (i = 0; i < 8; i++) th[i] = CreateThread( NULL, 0, thread_main, &bad, 0, NULL );
    WaitForMultipleObjects( 8, th, TRUE, INFINITE );
    for (i = 0; i < 8; i++) CloseHandle( th[i] );
    fprintf( out, "8 threads x 20000 calls: errors %ld\n", (long)bad );
}

typedef void (*bench_fn)( long n );

static void b_qpc( long n )
{
    LARGE_INTEGER c, f;
    while (n--) NtQueryPerformanceCounter( &c, &f );
}

static void b_systime( long n )
{
    LARGE_INTEGER t;
    while (n--) NtQuerySystemTime( &t );
}

static void b_yield( long n )
{
    while (n--) NtYieldExecution();
}

static volatile ULONG sink;
static void b_cpu( long n )
{
    while (n--) sink += NtGetCurrentProcessorNumber();
}

static void bench( const char *name, bench_fn fn, long n )
{
    double best = 1e30;
    int r;

    fn( n / 10 );  /* warm up */
    for (r = 0; r < 5; r++)
    {
        LONGLONG a = qpc(), b;
        fn( n );
        b = qpc();
        if ((b - a) * 100.0 / n < best) best = (b - a) * 100.0 / n;
    }
    printf( "time %s %.1f\n", name, best );
}

int main( int argc, char **argv )
{
    if (argc < 2) return 2;
    if (argc > 2) iters = atol( argv[2] );
    if (!(out = fopen( argv[1], "w" ))) return 3;
    fprintf( out, "== ntdisp %d-bit\n", (int)(sizeof(void *) * 8) );
    results();
    fprintf( out, "== end\n" );
    fclose( out );
    if (iters > 0)
    {
        bench( "NtQueryPerformanceCounter", b_qpc, iters );
        bench( "NtQuerySystemTime", b_systime, iters );
        bench( "NtYieldExecution", b_yield, iters / 4 );
        bench( "NtGetCurrentProcessorNumber", b_cpu, iters );
        fflush( stdout );
    }
    return 0;
}
