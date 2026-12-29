/* K9d (docs/designs/k9-server-trips.md §7): WinEvent notifications against in-context and
 * out-of-context hooks. Usage: winevbench <check|bench> [iterations]
 *  check: in-context hook called once per NotifyWinEvent in range, never out of range; an
 *         out-of-context hook gets each event once through the message loop; SKIPOWNTHREAD
 *         skips the caller; removing the hook inside its own call ends the calls
 *  bench: ns per NotifyWinEvent with one in-context hook (the case served in process) and with
 *         an out-of-context hook added (always the server's walk)
 * Build: llvm-mingw clang -municode (aarch64, x86_64, i686). */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

static volatile LONG in_calls, out_calls, skip_calls, self_calls;
static HWINEVENTHOOK self_hook;
static HWND win;
static DWORD last_event;

static void CALLBACK in_proc( HWINEVENTHOOK h, DWORD ev, HWND w, LONG obj, LONG child, DWORD tid, DWORD t )
{
    InterlockedIncrement( &in_calls );
    last_event = ev;
}

static void CALLBACK out_proc( HWINEVENTHOOK h, DWORD ev, HWND w, LONG obj, LONG child, DWORD tid, DWORD t )
{
    InterlockedIncrement( &out_calls );
}

static void CALLBACK skip_proc( HWINEVENTHOOK h, DWORD ev, HWND w, LONG obj, LONG child, DWORD tid, DWORD t )
{
    InterlockedIncrement( &skip_calls );
}

static void CALLBACK self_proc( HWINEVENTHOOK h, DWORD ev, HWND w, LONG obj, LONG child, DWORD tid, DWORD t )
{
    InterlockedIncrement( &self_calls );
    UnhookWinEvent( self_hook );  /* removed while its chain runs */
}

static void pump(void)
{
    MSG msg;
    while (PeekMessageW( &msg, 0, 0, 0, PM_REMOVE )) DispatchMessageW( &msg );
}

static double now_ns(void)
{
    LARGE_INTEGER c, f;
    QueryPerformanceCounter( &c );
    QueryPerformanceFrequency( &f );
    return (double)c.QuadPart * 1e9 / (double)f.QuadPart;
}

static int failures;
#define CHECK(c, ...) do { if (!(c)) { failures++; printf( "check failed: " __VA_ARGS__ ); printf( "\n" ); } } while (0)

static HWINEVENTHOOK hook_in( DWORD min, DWORD max, DWORD flags )
{
    return SetWinEventHook( min, max, GetModuleHandleW( NULL ), in_proc, GetCurrentProcessId(), 0,
                            WINEVENT_INCONTEXT | flags );
}

static void notify( int n, DWORD ev )
{
    int i;
    for (i = 0; i < n; i++) NotifyWinEvent( ev, win, OBJID_WINDOW, CHILDID_SELF );
}

static void check(void)
{
    HWINEVENTHOOK a, b, c;

    a = hook_in( EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE, 0 );
    CHECK( a != 0, "in-context hook: error %lu", GetLastError() );
    in_calls = 0;
    notify( 50, EVENT_OBJECT_NAMECHANGE );
    CHECK( in_calls == 50, "in range: %ld calls, want 50", in_calls );
    CHECK( last_event == EVENT_OBJECT_NAMECHANGE, "event %lx", last_event );
    in_calls = 0;
    notify( 50, EVENT_OBJECT_VALUECHANGE );
    CHECK( in_calls == 0, "out of range: %ld calls", in_calls );

    /* an out-of-context hook of this thread: posted, delivered by the message loop */
    b = SetWinEventHook( EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_VALUECHANGE, NULL, out_proc, 0, 0,
                         WINEVENT_OUTOFCONTEXT );
    CHECK( b != 0, "out-of-context hook: error %lu", GetLastError() );
    in_calls = out_calls = 0;
    notify( 20, EVENT_OBJECT_NAMECHANGE );
    notify( 20, EVENT_OBJECT_VALUECHANGE );
    pump();
    CHECK( in_calls == 20, "with out-of-context: in-context %ld calls, want 20", in_calls );
    CHECK( out_calls == 40, "out-of-context %ld calls, want 40", out_calls );
    UnhookWinEvent( b );
    in_calls = out_calls = 0;
    notify( 20, EVENT_OBJECT_NAMECHANGE );
    pump();
    CHECK( in_calls == 20 && out_calls == 0, "after unhook: %ld/%ld", in_calls, out_calls );

    /* SKIPOWNTHREAD (pid filter, no thread filter) and SKIPOWNPROCESS: Wine skips own-process only
     * with a process filter; both run_hook_in_thread rules */
    c = SetWinEventHook( EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE, GetModuleHandleW( NULL ), skip_proc,
                         GetCurrentProcessId(), 0, WINEVENT_INCONTEXT | WINEVENT_SKIPOWNPROCESS );
    skip_calls = in_calls = 0;
    notify( 10, EVENT_OBJECT_NAMECHANGE );
    CHECK( skip_calls == 0 && in_calls == 10, "SKIPOWNPROCESS: %ld/%ld", skip_calls, in_calls );
    UnhookWinEvent( c );

    /* a hook that removes itself inside its call */
    self_hook = SetWinEventHook( EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE, GetModuleHandleW( NULL ),
                                 self_proc, GetCurrentProcessId(), 0, WINEVENT_INCONTEXT );
    self_calls = in_calls = 0;
    notify( 5, EVENT_OBJECT_NAMECHANGE );
    CHECK( self_calls == 1, "self-removing hook: %ld calls, want 1", self_calls );
    CHECK( in_calls == 5, "beside it: %ld calls, want 5", in_calls );
    UnhookWinEvent( a );
    in_calls = 0;
    notify( 5, EVENT_OBJECT_NAMECHANGE );
    CHECK( in_calls == 0, "all removed: %ld calls", in_calls );
    printf( "winevbench check %s (%d failures)\n", failures ? "FAIL" : "PASS", failures );
}

static void bench( int n )
{
    HWINEVENTHOOK a = hook_in( EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE, 0 ), b;
    double t0, t1, t2;

    n = (n + 499) / 500 * 500;

    notify( 100, EVENT_OBJECT_NAMECHANGE );
    t0 = now_ns();
    notify( n, EVENT_OBJECT_NAMECHANGE );
    t1 = now_ns();
    b = SetWinEventHook( EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE, NULL, out_proc, 0, 0,
                         WINEVENT_OUTOFCONTEXT );
    t2 = 0;
    for (int i = 0; i < n; i += 500)  /* the posted events drained between chunks (queue limit) */
    {
        double t = now_ns();
        notify( 500, EVENT_OBJECT_NAMECHANGE );
        t2 += now_ns() - t;
        pump();
    }
    printf( "winevbench in-context %.0f ns/notify, with out-of-context %.0f ns/notify (%d)\n",
            (t1 - t0) / n, t2 / n, n );
    UnhookWinEvent( b );
    UnhookWinEvent( a );
}

int wmain( int argc, WCHAR **argv )
{
    int n = argc > 2 ? _wtoi( argv[2] ) : 20000;

    win = CreateWindowExW( 0, L"static", L"winev", WS_OVERLAPPEDWINDOW, 0, 0, 100, 100, 0, 0, 0, 0 );
    if (argc > 1 && !wcscmp( argv[1], L"bench" )) bench( n );
    else check();
    DestroyWindow( win );
    return failures ? 1 : 0;
}
