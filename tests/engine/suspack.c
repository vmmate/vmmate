/* docs/designs/k6-threads-signals.md §12: SuspendThread must return only once the target has stopped
 * running user code, without GetThreadContext, and the wait must never hang.
 *
 * Cases (a watchdog exits 3 when the main thread makes no progress for 10 s); every SuspendThread result is checked:
 *   stop     spinning, calling (GetTickCount loop) and blocked (untimed wait) workers: 200 suspensions each; the
 *            worker's counter must not move after SuspendThread returns (watched for 2 ms); prints the average and
 *            maximum SuspendThread time per kind (the boundary cost, both arms of VMMATE_NT_SUSPEND_WAIT; the probe
 *            fails the on arm when the maximum passes half the budget)
 *   leak     the next free handle value does not grow over the 600 "stop" suspensions (each wait handle closed;
 *            GetProcessHandleCount is a stub that answers 0)
 *   self     a thread suspends itself; the main thread resumes it; it must go on
 *   nested   two suspensions return counts 0 and 1, two resumes 2 and 1, and the worker runs again
 *   mutual   two threads (created suspended, so both handles exist) suspend each other at once; both calls must
 *            succeed and return once the main thread resumes them, and both threads exit. Each stays alive until both
 *            calls returned: one may stop the other before that one made its call, which it then makes on resume
 *   third    thread X suspends a worker 2000 times while thread Y keeps resuming it: every call succeeds, no hang,
 *            and the worker runs afterwards
 *   term     a suspended spinning worker stops, is terminated, its handle signals with exit code 7
 *   killed   50 spinning targets are terminated by another thread while SuspendThread waits on them: each call
 *            returns within 2 s and each handle signals
 *   exit     50 targets return from their thread function while SuspendThread waits on them: same bounds
 *   xproc    a child process's spinning main thread, through an OpenThread handle with THREAD_SUSPEND_RESUME only:
 *            100 "stop" suspensions; GetThreadContext must fail on that handle
 *   sigsync while the main thread suspends and resumes a spinning worker 2000 times, another thread keeps
 *            calling NtSignalAndWaitForSingleObject on the handle value the server hands SuspendThread its wait handle
 *            in (the lowest free one: Wine's handle table fills the lowest free entry; found with a duplicated process
 *            handle, opened and closed: an unnamed event closed with msync on stays open in the recycling pool,
 *            VMMATE_EVENT_RECYCLE, so its value is never handed out again): the context's event must never be
 *            signalled (a refusal is STATUS_OBJECT_TYPE_MISMATCH from the server, or STATUS_ACCESS_DENIED from the
 *            in-process path with msync on: the handle has SYNCHRONIZE only), and the server must stay up (it would
 *            abort on inproc_sync_signal's assert with msync on). Prints how often the handle was live when tried; 0
 *            is NOT DISCRIMINATING. "suspack sigsync" runs this case only (the probe's WINEMSYNC=0 and =1 arms).
 * "suspack timeout" (the probe's VMMATE_NT_SUSPEND_WAIT_MS=1 arm): stop and leak, "rep": a worker inside one REP
 *   STOSB of 16 MB per round, suspended 50 times (the emulator stops inside a REP, so these waits end
 *   in time as a rule), then "frozen", which makes the waits run out on every side at any speed: the probe holds a
 *   child process (SIGSTOP) while its main thread is suspended, so the thread cannot answer. 20 suspend and resume
 *   pairs and one nested pair: each SuspendThread must last the budget, return the right count and leak no handle.
 *   Then the child runs again with one suspension left: the thread must stop late (GetThreadContext waits for that),
 *   stay stopped, and go on after ResumeThread. The probe answers the "freeze" and "thaw" lines on stdin and finds the
 *   child by its name, which holds the token the probe passed ("suspack timeout TOKEN"). In this
 *   mode a worker that moves after the budget ran out does not fail in "stop" and "rep".
 * Prints "suspack ok" and exits 0 when every case passed; "stop" fails on an engine whose SuspendThread returns
 * early (main 1717e9fcd, or VMMATE_NT_SUSPEND_WAIT unset).
 * Build: {x86_64,i686}-w64-mingw32-gcc -O1 suspack.c (also aarch64). */
#include <windows.h>
#include <stdio.h>
#include <string.h>

static volatile LONG progress, stop_all, fails;
static volatile LONG counters[3];
static HANDLE blk_event;
static LARGE_INTEGER freq;
static int strict = 1;  /* 0 in "timeout" mode: a worker that moves after a timed-out wait does not fail */

static double ms_since( LARGE_INTEGER t0 )
{
    LARGE_INTEGER t;
    QueryPerformanceCounter( &t );
    return (t.QuadPart - t0.QuadPart) * 1000.0 / freq.QuadPart;
}

static DWORD WINAPI watchdog( void *arg )
{
    LONG last = -1;
    int still = 0;
    for (;;)
    {
        Sleep( 1000 );
        if (progress != last) { last = progress; still = 0; continue; }
        if (++still >= 10) { printf( "FAIL watchdog: no progress for 10 s at step %ld\n", progress ); fflush( stdout ); TerminateProcess( GetCurrentProcess(), 3 ); return 3; }
    }
}

static DWORD WINAPI spin( void *arg ) { while (!stop_all) counters[0]++; return 0; }
static DWORD WINAPI call( void *arg ) { while (!stop_all) { GetTickCount(); counters[1]++; } return 0; }
static DWORD WINAPI blocked( void *arg )
{
    while (!stop_all) { WaitForSingleObject( blk_event, INFINITE ); counters[2]++; }
    return 0;
}

#define REP_SIZE (16u << 20)
static unsigned char *rep_buf;
static volatile LONG rep_rounds;
static DWORD WINAPI rep_worker( void *arg )
{
    while (!stop_all)
    {
#if defined(__i386__) || defined(__x86_64__)
        void *d = rep_buf;
        size_t n = REP_SIZE;
        __asm__ volatile( "rep stosb" : "+D"(d), "+c"(n) : "a"(rep_rounds) : "memory" );
#else
        memset( rep_buf, (int)rep_rounds, REP_SIZE );
#endif
        rep_rounds++;
    }
    return 0;
}

static void stop_case( HANDLE t, volatile LONG *ctr, int blk, const char *name, int n )
{
    double sum = 0, max = 0;
    int i, moved = 0, bad = 0;
    for (i = 0; i < n; i++, progress++)
    {
        LARGE_INTEGER t0, w;
        LONG c0;
        double d;
        DWORD r;
        if (blk) SetEvent( blk_event );
        QueryPerformanceCounter( &t0 );
        r = SuspendThread( t );
        d = ms_since( t0 );
        if (r == (DWORD)-1) { bad++; continue; }
        sum += d; if (d > max) max = d;
        c0 = *ctr;
        QueryPerformanceCounter( &w );
        while (ms_since( w ) < 2.0) if (*ctr != c0) { moved++; break; }
        ResumeThread( t );
        Sleep( 1 );
    }
    printf( "%s stop: %d of %d moved after SuspendThread; SuspendThread avg %.3f ms max %.3f ms\n",
            name, moved, n, n > bad ? sum / (n - bad) : 0.0, max );
    if (bad) { fails++; printf( "FAIL %s: %d SuspendThread calls failed\n", name, bad ); }
    if (moved && strict) { fails++; printf( "FAIL %s stop\n", name ); }
}

static HANDLE self_thread;
static volatile LONG self_done;
static DWORD WINAPI self_suspender( void *arg ) { SuspendThread( GetCurrentThread() ); self_done = 1; return 0; }

static HANDLE mut[2];
static volatile LONG mut_ready, mut_done, mut_bad;
static DWORD WINAPI mutual( void *arg )
{
    int me = (int)(INT_PTR)arg;
    InterlockedIncrement( &mut_ready );
    while (mut_ready < 2) ;
    if (SuspendThread( mut[!me] ) == (DWORD)-1) InterlockedIncrement( &mut_bad );
    InterlockedIncrement( &mut_done );
    /* alive until the other call returned too: a thread stopped before it made its own call makes it once resumed,
     * and a call on a thread that already exited fails (Windows too) */
    while (mut_done < 2) Sleep( 1 );
    return 0;
}

static HANDLE third_target;
static volatile LONG third_stop;
static DWORD WINAPI third_resumer( void *arg )
{
    while (!third_stop) { ResumeThread( third_target ); Sleep( 0 ); }
    return 0;
}

/* a thread that did not start may hold the loader lock: end the test here, without ExitProcess, which takes that lock */
static void not_started( const char *name )
{
    printf( "FAIL %s: a thread did not start within 5 s\n", name );
    fflush( stdout );
    TerminateProcess( GetCurrentProcess(), 1 );
}

/* until *n moves on from old: the thread that changes it runs its own code, so it has left the loader. A thread
 * suspended or terminated before that can hold the loader lock, which every new thread needs to start. */
static int wait_moved( volatile LONG *n, LONG old )
{
    LARGE_INTEGER t0;
    QueryPerformanceCounter( &t0 );
    while (*n == old)
    {
        if (ms_since( t0 ) > 5000) return 0;
        Sleep( 1 );
    }
    return 1;
}

static HANDLE kill_target, kill_go;
static volatile LONG targets_up, killers_up, exiters_up;
static DWORD WINAPI kill_spin( void *arg )
{
    InterlockedIncrement( &targets_up );
    while (!stop_all)
        ;
    return 0;
}
static DWORD WINAPI killer( void *arg )
{
    InterlockedIncrement( &killers_up );
    WaitForSingleObject( kill_go, INFINITE );
    TerminateThread( kill_target, 9 );
    return 0;
}

static volatile LONG exit_go;
static DWORD WINAPI exiter( void *arg )
{
    volatile int j;
    InterlockedIncrement( &exiters_up );
    while (!exit_go) ;
    for (j = 0; j < (int)(INT_PTR)arg; j++) ;
    return 0;
}

/* killed / exit: the target dies (terminated by another thread, or returning) while SuspendThread waits on it */
static void death_case( int kill, const char *name )
{
    double max = 0;
    int i, bad = 0, gone = 0;
    for (i = 0; i < 50; i++, progress++)
    {
        LARGE_INTEGER t0;
        HANDLE t, k = NULL;
        double d;
        DWORD r;
        LONG up = kill ? targets_up : exiters_up, kup = killers_up;
        exit_go = 0;
        t = CreateThread( NULL, 0, kill ? kill_spin : exiter, (void *)(INT_PTR)(i * 200), 0, NULL );
        if (kill) { kill_target = t; k = CreateThread( NULL, 0, killer, NULL, 0, NULL ); }
        if (!wait_moved( kill ? &targets_up : &exiters_up, up ) || (kill && !wait_moved( &killers_up, kup ))) not_started( name );
        QueryPerformanceCounter( &t0 );
        if (kill) SetEvent( kill_go );
        else exit_go = 1;
        r = SuspendThread( t );  /* -1 (access denied) when it was already gone: allowed */
        d = ms_since( t0 );
        if (d > max) max = d;
        if (r == (DWORD)-1) gone++;
        else if (!kill) ResumeThread( t );
        if (WaitForSingleObject( t, 5000 )) bad++;
        if (k) { WaitForSingleObject( k, 5000 ); CloseHandle( k ); }
        CloseHandle( t );
    }
    printf( "%s: 50 targets died around SuspendThread; SuspendThread max %.3f ms\n", name, max );
    printf( "%s: %d of 50 targets were gone before SuspendThread\n", name, gone );
    if (bad || max > 2000) { fails++; printf( "FAIL %s: %d handles did not signal, max %.3f ms\n", name, bad, max ); }
    else printf( "%s ok\n", name );
}

/* the value the next handle gets: Wine's handle table fills the lowest free entry */
static ULONG_PTR next_handle( void )
{
    HANDLE h = NULL;
    DuplicateHandle( GetCurrentProcess(), GetCurrentProcess(), GetCurrentProcess(), &h, 0, FALSE, DUPLICATE_SAME_ACCESS );
    CloseHandle( h );
    return (ULONG_PTR)h;
}

static int child( const char *name )
{
    HANDLE m = OpenFileMappingA( FILE_MAP_WRITE, FALSE, name );
    volatile LONG *n;
    if (!m || !(n = MapViewOfFile( m, FILE_MAP_WRITE, 0, 0, sizeof(LONG) ))) return 2;
    for (;;) (*n)++;
}

static void xproc_case( void )
{
    char exe[MAX_PATH], cmd[MAX_PATH + 80], name[64];
    STARTUPINFOA si;
    PROCESS_INFORMATION pi;
    HANDLE m, rt;
    volatile LONG *n = NULL;
    CONTEXT ctx;
    int i;

    memset( &si, 0, sizeof(si) );
    si.cb = sizeof(si);
    snprintf( name, sizeof(name), "suspack-%lu", GetCurrentProcessId() );
    if ((m = CreateFileMappingA( INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, sizeof(LONG), name )))
        n = MapViewOfFile( m, FILE_MAP_WRITE, 0, 0, sizeof(LONG) );
    GetModuleFileNameA( NULL, exe, sizeof(exe) );
    snprintf( cmd, sizeof(cmd), "\"%s\" child %s", exe, name );
    if (!n || !CreateProcessA( exe, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
    {
        fails++;
        printf( "FAIL xproc: no child (%lu)\n", GetLastError() );
        return;
    }
    for (i = 0; i < 1000 && !*n; i++, progress++) Sleep( 10 );
    rt = OpenThread( THREAD_SUSPEND_RESUME, FALSE, pi.dwThreadId );
    if (!rt || !*n)
    {
        fails++;
        printf( "FAIL xproc: child not running (%ld) or no THREAD_SUSPEND_RESUME handle (%lu)\n", *n, GetLastError() );
    }
    else
    {
        memset( &ctx, 0, sizeof(ctx) );
        ctx.ContextFlags = CONTEXT_CONTROL;
        if (GetThreadContext( rt, &ctx )) { fails++; printf( "FAIL xproc: GetThreadContext worked on a THREAD_SUSPEND_RESUME handle\n" ); }
        stop_case( rt, n, 0, "xproc", 100 );
        CloseHandle( rt );
    }
    TerminateProcess( pi.hProcess, 0 );
    WaitForSingleObject( pi.hProcess, 5000 );
    CloseHandle( pi.hThread );
    CloseHandle( pi.hProcess );
    UnmapViewOfFile( (void *)n );
    CloseHandle( m );
    progress++;
}

/* asks the probe to stop or continue the child; 0: no probe on stdin, or it could not */
static int ask_probe( const char *what, const char *name )
{
    char line[32];
    printf( "%s %s\n", what, name );
    fflush( stdout );
    progress++;
    return fgets( line, sizeof(line), stdin ) && !strncmp( line, "done", 4 );
}

static void frozen_case( const char *token )
{
    char exe[MAX_PATH], cmd[MAX_PATH + 80], name[64];
    STARTUPINFOA si;
    PROCESS_INFORMATION pi;
    HANDLE m;
    volatile LONG *n = NULL;
    CONTEXT ctx;
    ULONG_PTR h0, h1;
    LONG c = 0, before = fails;
    int i, ran = 0, bad = 0;

    memset( &si, 0, sizeof(si) );
    si.cb = sizeof(si);
    snprintf( name, sizeof(name), "suspack-frozen-%.32s-%lu", token, GetCurrentProcessId() );
    if ((m = CreateFileMappingA( INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, sizeof(LONG), name )))
        n = MapViewOfFile( m, FILE_MAP_WRITE, 0, 0, sizeof(LONG) );
    GetModuleFileNameA( NULL, exe, sizeof(exe) );
    snprintf( cmd, sizeof(cmd), "\"%s\" child %s", exe, name );
    if (!n || !CreateProcessA( exe, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
    {
        fails++;
        printf( "FAIL frozen: no child (%lu)\n", GetLastError() );
        return;
    }
    for (i = 0; i < 1000 && !*n; i++, progress++) Sleep( 10 );
    if (!*n) { fails++; printf( "FAIL frozen: the child does not run\n" ); goto done; }
    if (!ask_probe( "freeze", name )) { fails++; printf( "FAIL frozen: the probe did not stop the child\n" ); goto done; }
    c = *n;
    Sleep( 20 );
    if (*n != c) { fails++; printf( "FAIL frozen: the child still runs\n" ); goto done; }

    h0 = next_handle();
    for (i = 0; i < 22; i++, progress++)
    {
        LARGE_INTEGER t0;
        DWORD r, want = i == 21;  /* the last two calls nest */
        QueryPerformanceCounter( &t0 );
        r = SuspendThread( pi.hThread );
        if (ms_since( t0 ) >= 0.9) ran++;
        if (r != want) { bad++; printf( "FAIL frozen: suspension %d returned %ld\n", i, (LONG)r ); }
        if (i < 20 && (r = ResumeThread( pi.hThread )) != 1) { bad++; printf( "FAIL frozen: resume %d returned %ld\n", i, (LONG)r ); }
    }
    if (ResumeThread( pi.hThread ) != 2) { bad++; printf( "FAIL frozen: the nested resume count\n" ); }
    h1 = next_handle();
    if (h1 > h0) { bad++; printf( "FAIL frozen: next handle %#lx -> %#lx, a wait handle leaked\n", (ULONG)h0, (ULONG)h1 ); }
    if (ran != 22) { bad++; printf( "FAIL frozen: only %d of 22 waits lasted the budget\n", ran ); }

    if (!ask_probe( "thaw", name )) { bad++; printf( "FAIL frozen: the probe did not continue the child\n" ); }
    else
    {
        memset( &ctx, 0, sizeof(ctx) );
        ctx.ContextFlags = CONTEXT_CONTROL;
        if (!GetThreadContext( pi.hThread, &ctx )) { bad++; printf( "FAIL frozen: GetThreadContext failed (%lu)\n", GetLastError() ); }
        c = *n;
        Sleep( 100 );
        if (*n != c) { bad++; printf( "FAIL frozen: the thread runs although it is suspended\n" ); }
        if (ResumeThread( pi.hThread ) != 1) { bad++; printf( "FAIL frozen: the last resume count\n" ); }
        if (!wait_moved( n, c )) { bad++; printf( "FAIL frozen: the thread does not run after its resume\n" ); }
    }
    fails += bad;
    if (fails == before) printf( "frozen ok: %d of 22 waits ran out, then the thread stopped late and ran on\n", ran );
done:
    TerminateProcess( pi.hProcess, 0 );
    WaitForSingleObject( pi.hProcess, 5000 );
    CloseHandle( pi.hThread );
    CloseHandle( pi.hProcess );
    UnmapViewOfFile( (void *)n );
    CloseHandle( m );
    progress++;
}

typedef LONG (WINAPI *signal_and_wait_fn)( HANDLE, HANDLE, BOOLEAN, LARGE_INTEGER * );
static volatile LONG sig_stop, sig_refused, sig_closed, sig_signalled, sig_other, sig_last_other;
static HANDLE volatile sig_handle;
static HANDLE sig_dummy;
static WCHAR sig_type[64];  /* the object type of the first handle that was signalled (a foreign object at that value?) */

typedef LONG (WINAPI *query_object_fn)( HANDLE, int, void *, ULONG, ULONG * );

static void note_signalled( HANDLE handle )
{
    query_object_fn q = (query_object_fn)GetProcAddress( GetModuleHandleA( "ntdll.dll" ), "NtQueryObject" );
    union { struct { USHORT Length, MaximumLength; WCHAR *Buffer; } name; char buf[256]; } info;
    ULONG n;

    if (sig_type[0] || !q) return;
    if (q( handle, 2 /* ObjectTypeInformation */, &info, sizeof(info), &n ) || !info.name.Buffer)
        lstrcpyW( sig_type, L"(gone)" );
    else lstrcpynW( sig_type, info.name.Buffer, min( info.name.Length / 2 + 1, 64 ) );
}

static DWORD WINAPI sig_hammer( void *arg )
{
    signal_and_wait_fn f = (signal_and_wait_fn)arg;
    LARGE_INTEGER zero;
    LONG s;

    zero.QuadPart = 0;
    while (!sig_stop)
    {
        s = f( sig_handle, sig_dummy, FALSE, &zero );
        if (s == (LONG)0xc0000024 || s == (LONG)0xc0000022) sig_refused++;  /* the live wait handle: type, access */
        else if (s == (LONG)0xc0000008) sig_closed++;  /* STATUS_INVALID_HANDLE: no wait handle at that moment */
        else if (s == STATUS_TIMEOUT || s == 0) { sig_signalled++; note_signalled( sig_handle ); }  /* then waited */
        else { sig_other++; sig_last_other = s; }
    }
    return 0;
}

static void sigsync_case( void )
{
    signal_and_wait_fn f = (signal_and_wait_fn)GetProcAddress( GetModuleHandleA( "ntdll.dll" ),
                                                               "NtSignalAndWaitForSingleObject" );
    HANDLE t, h, probe, e;
    int i, bad = 0;

    if (!f) { fails++; printf( "FAIL sigsync: no NtSignalAndWaitForSingleObject\n" ); return; }
    stop_all = 0;
    /* the main thread: never signalled while the case runs (a server object, not a recycled event) */
    DuplicateHandle( GetCurrentProcess(), GetCurrentThread(), GetCurrentProcess(), &sig_dummy, 0, FALSE,
                     DUPLICATE_SAME_ACCESS );
    t = CreateThread( NULL, 0, spin, NULL, 0, NULL );
    h = CreateThread( NULL, 0, sig_hammer, (void *)f, 0, NULL );
    /* both threads have started (handles their start-up takes are taken before the value is found) */
    Sleep( 5 );
    /* the next handle this process gets: the one the server hands out for each SuspendThread below (nothing else
     * here allocates one meanwhile) */
    DuplicateHandle( GetCurrentProcess(), GetCurrentProcess(), GetCurrentProcess(), &probe, 0, FALSE,
                     DUPLICATE_SAME_ACCESS );
    sig_handle = probe;
    CloseHandle( probe );
    for (i = 0; i < 2000; i++, progress++)
    {
        if (SuspendThread( t ) == (DWORD)-1) bad++;
        else ResumeThread( t );
    }
    sig_stop = 1;
    if (WaitForSingleObject( h, 5000 )) bad++;
    stop_all = 1;
    WaitForSingleObject( t, 5000 );
    CloseHandle( h );
    CloseHandle( t );
    /* the server is still there: a new object signals and is waited for */
    e = CreateEventA( NULL, TRUE, FALSE, NULL );
    if (!e || !SetEvent( e ) || WaitForSingleObject( e, 1000 )) bad++;
    if (e) CloseHandle( e );
    CloseHandle( sig_dummy );
    printf( "sigsync: the wait handle refused %ld times while live, %ld calls found none, %ld signalled, %ld other (last %#lx); "
            "%d failures\n", sig_refused, sig_closed, sig_signalled, sig_other, sig_last_other, bad );
    if (sig_signalled) printf( "sigsync: the first handle signalled was a %ls\n", sig_type );
    if (sig_signalled || bad) { fails++; printf( "FAIL sigsync\n" ); }
    else if (!sig_refused) printf( "sigsync NOT DISCRIMINATING: the handle was never live when tried\n" );
    else printf( "sigsync ok\n" );
    progress++;
}

int main( int argc, char **argv )
{
    HANDLE w[3], t, y;
    DWORD c1, c2, r, code = 0;
    ULONG_PTR h0, h1;
    LONG c;
    int i, bad;

    if (argc >= 3 && !strcmp( argv[1], "child" )) return child( argv[2] );
    if (argc >= 2 && !strcmp( argv[1], "timeout" )) strict = 0;

    QueryPerformanceFrequency( &freq );
    blk_event = CreateEventA( NULL, FALSE, FALSE, NULL );
    kill_go = CreateEventA( NULL, FALSE, FALSE, NULL );
    CloseHandle( CreateThread( NULL, 0, watchdog, NULL, 0, NULL ) );
    if (argc >= 2 && !strcmp( argv[1], "sigsync" ))
    {
        sigsync_case();
        goto done;
    }
    w[0] = CreateThread( NULL, 0, spin, NULL, 0, NULL );
    w[1] = CreateThread( NULL, 0, call, NULL, 0, NULL );
    w[2] = CreateThread( NULL, 0, blocked, NULL, 0, NULL );
    Sleep( 50 );
    h0 = next_handle();
    stop_case( w[0], &counters[0], 0, "spin", 200 );
    stop_case( w[1], &counters[1], 0, "call", 200 );
    stop_case( w[2], &counters[2], 1, "blocked", 200 );
    /* leak: each of the 600 suspensions above was given (and must have closed) a wait handle */
    h1 = next_handle();
    if (h1 > h0 + 16 * 4) { fails++; printf( "FAIL leak: next handle %#lx -> %#lx over 600 suspensions\n", (ULONG)h0, (ULONG)h1 ); }
    else printf( "leak ok (next handle %#lx -> %#lx)\n", (ULONG)h0, (ULONG)h1 );
    progress++;
    if (!strict)
    {
        rep_buf = VirtualAlloc( NULL, REP_SIZE, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE );
        if (!rep_buf) { fails++; printf( "FAIL rep: no buffer\n" ); goto done; }
        t = CreateThread( NULL, 0, rep_worker, NULL, 0, NULL );
        Sleep( 50 );
        stop_case( t, &rep_rounds, 0, "rep", 50 );
        stop_all = 1;
        if (WaitForSingleObject( t, 5000 )) { fails++; printf( "FAIL rep: the worker did not exit\n" ); }
        CloseHandle( t );
        frozen_case( argc >= 3 ? argv[2] : "none" );
        goto done;
    }

    /* self */
    self_thread = CreateThread( NULL, 0, self_suspender, NULL, 0, NULL );
    for (i = 0; i < 5000; i++, progress++)
    {
        DWORD n = SuspendThread( self_thread );
        ResumeThread( self_thread );
        if (n != (DWORD)-1 && n >= 1) break;  /* it suspended itself */
        Sleep( 1 );
    }
    ResumeThread( self_thread );
    if (WaitForSingleObject( self_thread, 5000 ) || !self_done) { fails++; printf( "FAIL self\n" ); }
    else printf( "self ok\n" );
    progress++;

    /* nested */
    c1 = SuspendThread( w[0] );
    c2 = SuspendThread( w[0] );
    if (c1 != 0 || c2 != 1) { fails++; printf( "FAIL nested suspend counts %lu %lu\n", c1, c2 ); }
    c1 = ResumeThread( w[0] );
    c2 = ResumeThread( w[0] );
    c = counters[0];
    if (c1 != 2 || c2 != 1 || !wait_moved( &counters[0], c )) { fails++; printf( "FAIL nested resume counts %lu %lu or not running\n", c1, c2 ); }
    else printf( "nested ok\n" );
    progress++;

    /* mutual: both end up suspended; the main thread resumes them until both calls returned and both exited */
    mut[0] = CreateThread( NULL, 0, mutual, (void *)0, CREATE_SUSPENDED, NULL );
    mut[1] = CreateThread( NULL, 0, mutual, (void *)1, CREATE_SUSPENDED, NULL );
    ResumeThread( mut[0] );
    ResumeThread( mut[1] );
    for (i = 0; i < 5000 && mut_done < 2; i++, progress++)
    {
        Sleep( 1 );
        ResumeThread( mut[0] );
        ResumeThread( mut[1] );
    }
    for (i = 0; i < 500 && WaitForMultipleObjects( 2, mut, TRUE, 10 ); i++, progress++)
    {
        ResumeThread( mut[0] );
        ResumeThread( mut[1] );
    }
    if (mut_done < 2 || mut_bad || i == 500)
    {
        fails++;
        printf( "FAIL mutual: %ld of 2 returned, %ld failed, exited %d\n", mut_done, mut_bad, i < 500 );
    }
    else printf( "mutual ok\n" );
    progress++;

    /* third: suspensions while another thread keeps resuming (kept under the suspend count limit) */
    third_target = w[0];
    y = CreateThread( NULL, 0, third_resumer, NULL, 0, NULL );
    for (i = 0, bad = 0; i < 2000; i++, progress++)
    {
        r = SuspendThread( w[0] );
        if (r == (DWORD)-1) bad++;
        else if (r >= 64) ResumeThread( w[0] );
    }
    third_stop = 1;
    if (WaitForSingleObject( y, 5000 )) bad++;
    while ((r = ResumeThread( w[0] )) != (DWORD)-1 && r > 1) ;
    c = counters[0];
    i = wait_moved( &counters[0], c );
    if (bad || !i) { fails++; printf( "FAIL third: %d failed calls, worker running %d\n", bad, i ); }
    else printf( "third ok\n" );
    stop_all = 1;
    SetEvent( blk_event );
    for (i = 0; i < 3; i++) WaitForSingleObject( w[i], 5000 );
    progress++;

    /* term: a suspended spinning thread is stopped, then terminated */
    stop_all = 0;
    c = counters[0];
    t = CreateThread( NULL, 0, spin, NULL, 0, NULL );
    if (!wait_moved( &counters[0], c )) not_started( "term" );
    r = SuspendThread( t );
    c = counters[0];
    Sleep( 2 );
    bad = counters[0] != c;
    TerminateThread( t, 7 );
    if (r == (DWORD)-1 || bad || WaitForSingleObject( t, 5000 ) || !GetExitCodeThread( t, &code ) || code != 7)
    {
        fails++;
        printf( "FAIL term: suspend %ld, moved %d, exit code %lu\n", (LONG)r, bad, code );
    }
    else printf( "term ok\n" );
    CloseHandle( t );
    progress++;

    death_case( 1, "killed" );
    death_case( 0, "exit" );
    stop_all = 1;
    xproc_case();
    sigsync_case();

done:
    stop_all = 1;
    SetEvent( blk_event );
    printf( fails ? "suspack FAIL (%ld)\n" : "suspack ok\n", fails );
    fflush( stdout );
    ExitProcess( fails ? 1 : 0 );
}
