/*
 * Engine probe `wmstress` (window manager phase 4c, patch 0061): two threads
 * hammer the window state the client predicts and reads from the user mirror, at the same time:
 * each owns a top-level window with children it moves, raises, shows, hides, invalidates,
 * validates, paints (BeginPaint / GetUpdateRect / UpdateWindow: get_update_region predicted and
 * kept) and creates and destroys; each also invalidates and reads (GetWindow walks, GetUpdateRect,
 * IsWindowVisible) the other thread's windows, and one thread's windows have children owned by
 * the other (the cross-thread parent of user32's test_thread_exit_destroy). Run under
 * VMMATE_USERFAST_VERIFY=1 and =2 by scripts/engine-probes.py: no verify difference may be
 * reported that another thread's changes do not explain (patch 0061 counts those separately as
 * races), and no kept get_update_region may differ from its prediction without another thread's
 * changes in between (the server's "verify_bad=1" line).
 *
 *   wmstress.exe <out-file> [seconds] [solo|hang]     (default 20 seconds)
 *
 * "solo": only the first thread works (the second only pumps its messages and touches nothing
 * of the first's): every difference is then the client's computation, none a race.
 * "hang": control mode: thread 1 returns right after the work loop without entering barrier(4)
 * and the wait is 5 s, so the barrier deadlock check must write "deadlock: ..." without "== end"
 * and exit 3.
 *
 * The out file gets per-thread operation counts and a final check: after both threads stop, every
 * window is painted until no update region is left. If both threads have not ended within 120 s
 * (5 s in "hang" mode), the out file gets "deadlock: ..." without "== end" and the process exits 3.
 */
#include <windows.h>
#include <stdio.h>
#include <string.h>

#define NKIDS 6

struct side
{
    HWND top;
    HWND kids[NKIDS];
    HWND foreign;          /* a child of the other side's top-level window, owned by this thread */
    unsigned int seed;
    LONG paints, ops, reads;
    int left;              /* windows still invalid after quiescing */
};

static struct side sides[2];
static volatile LONG stop;
static int solo;
static int hang;
static volatile LONG ready_count;

static unsigned int rnd( struct side *s )
{
    s->seed = s->seed * 1103515245 + 12345;
    return (s->seed >> 8) & 0xffffff;
}

static LRESULT CALLBACK proc( HWND hwnd, UINT msg, WPARAM wp, LPARAM lp )
{
    struct side *s = (struct side *)GetWindowLongPtrW( hwnd, GWLP_USERDATA );
    if (msg == WM_PAINT)
    {
        PAINTSTRUCT ps;
        HDC dc = BeginPaint( hwnd, &ps );
        if (dc) PatBlt( dc, ps.rcPaint.left, ps.rcPaint.top, ps.rcPaint.right - ps.rcPaint.left,
                        ps.rcPaint.bottom - ps.rcPaint.top, WHITENESS );
        EndPaint( hwnd, &ps );
        if (s) InterlockedIncrement( &s->paints );
        return 0;
    }
    return DefWindowProcW( hwnd, msg, wp, lp );
}

static HWND make( HWND parent, struct side *s, DWORD style, int x, int y, int w, int h )
{
    HWND hwnd = CreateWindowExW( 0, L"wmstress", L"w", style, x, y, w, h, parent, 0, 0, NULL );
    if (hwnd) SetWindowLongPtrW( hwnd, GWLP_USERDATA, (LONG_PTR)s );
    return hwnd;
}

static void pump(void)
{
    MSG msg;
    while (PeekMessageW( &msg, 0, 0, 0, PM_REMOVE ))
    {
        TranslateMessage( &msg );
        DispatchMessageW( &msg );
    }
}

static void barrier( LONG target )
{
    InterlockedIncrement( &ready_count );
    while (InterlockedCompareExchange( &ready_count, 0, 0 ) < target) { pump(); Sleep( 1 ); }
}

static void step( struct side *s, struct side *o )
{
    unsigned int r = rnd( s ), k = r % NKIDS;
    HWND w = s->kids[k], ow = o->kids[(r >> 4) % NKIDS];
    RECT rc;

    unsigned int op = (r >> 8) % 14;

    if (solo && (op == 7 || op == 8 || op == 9)) op = 13;  /* nothing of the other thread's */
    switch (op)
    {
    case 0:
        SetWindowPos( w, 0, (int)(rnd( s ) % 200), (int)(rnd( s ) % 150), 30 + rnd( s ) % 80, 20 + rnd( s ) % 60,
                      SWP_NOZORDER | SWP_NOACTIVATE );
        break;
    case 1:
        SetWindowPos( w, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE );
        break;
    case 2:
        ShowWindow( w, IsWindowVisible( w ) ? SW_HIDE : SW_SHOWNA );
        break;
    case 3:
        SetRect( &rc, rnd( s ) % 50, rnd( s ) % 50, 50 + rnd( s ) % 50, 50 + rnd( s ) % 50 );
        InvalidateRect( w, &rc, (r >> 20) & 1 );
        break;
    case 4:
        RedrawWindow( s->top, NULL, NULL, RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN );
        break;
    case 5:
        ValidateRect( w, NULL );
        break;
    case 6:
        UpdateWindow( s->top );
        break;
    case 7:
        GetUpdateRect( w, &rc, FALSE );
        GetUpdateRect( ow, &rc, FALSE );
        InterlockedIncrement( &s->reads );
        break;
    case 8:  /* the other thread's windows: invalidated and walked from here */
        InvalidateRect( ow, NULL, TRUE );
        break;
    case 9:
    {
        HWND c;
        int n = 0;
        for (c = GetWindow( o->top, GW_CHILD ); c && n < 64; c = GetWindow( c, GW_HWNDNEXT )) n++;
        for (c = GetWindow( s->top, GW_CHILD ); c && n < 128; c = GetWindow( c, GW_HWNDNEXT )) n++;
        InterlockedIncrement( &s->reads );
        break;
    }
    case 10:  /* a child of this thread's: destroyed and created again */
        DestroyWindow( w );
        s->kids[k] = make( s->top, s, WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS, (int)(rnd( s ) % 200),
                           (int)(rnd( s ) % 150), 60, 40 );
        break;
    case 11:  /* this thread's child of the other thread's window */
        if (s->foreign)
        {
            SetWindowPos( s->foreign, HWND_TOP, (int)(rnd( s ) % 200), (int)(rnd( s ) % 150), 50, 30, SWP_NOACTIVATE );
            InvalidateRect( s->foreign, NULL, TRUE );
        }
        break;
    case 12:
        SetWindowLongW( w, GWL_STYLE, GetWindowLongW( w, GWL_STYLE ) ^ WS_CLIPCHILDREN );
        break;
    default:
        pump();
        break;
    }
    InterlockedIncrement( &s->ops );
}

static int left_invalid( struct side *s )
{
    RECT rc;
    int j, n = 0;
    if (GetUpdateRect( s->top, &rc, FALSE )) n++;
    for (j = 0; j < NKIDS; j++)
        if (IsWindowVisible( s->kids[j] ) && GetUpdateRect( s->kids[j], &rc, FALSE )) n++;
    return n;
}

static DWORD WINAPI run( void *arg )
{
    int i = (int)(ULONG_PTR)arg, j;
    struct side *s = &sides[i], *o = &sides[!i];

    s->seed = 0x1234 + 77 * i;
    s->top = make( 0, s, WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_CLIPCHILDREN, 60 + 340 * i, 60, 320, 260 );
    for (j = 0; j < NKIDS; j++)
        s->kids[j] = make( s->top, s, WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | (j & 1 ? WS_CLIPCHILDREN : 0),
                           20 * j, 15 * j, 80, 50 );
    pump();
    barrier( 2 );
    if (!solo) s->foreign = make( o->top, s, WS_CHILD | WS_VISIBLE, 10, 10, 50, 30 );
    while (!stop)
    {
        if (solo && i)
        {
            pump();
            Sleep( 1 );
        }
        else step( s, o );
    }
    if (hang && i == 1) return 0;
    /* quiesce: both stop, then every window is painted until none has an update region */
    barrier( 4 );
    for (j = 0; j < 50; j++)
    {
        UpdateWindow( s->top );
        pump();
        Sleep( 2 );
    }
    barrier( 6 );
    UpdateWindow( s->top );
    pump();
    s->left = left_invalid( s );
    /* wait before returning so neither thread destroys its windows (incl. foreign) during left_invalid */
    barrier( 8 );
    return 0;
}

int main( int argc, char **argv )
{
    WNDCLASSW wc = { 0 };
    HANDLE t[2];
    FILE *out;
    DWORD wr;
    int secs = argc > 2 ? atoi( argv[2] ) : 20, i, bad;

    solo = argc > 3 && !strcmp( argv[3], "solo" );
    hang = argc > 3 && !strcmp( argv[3], "hang" );

    if (argc < 2 || !(out = fopen( argv[1], "w" ))) return 2;
    wc.lpfnWndProc = proc;
    wc.lpszClassName = L"wmstress";
    wc.hbrBackground = (HBRUSH)(COLOR_WINDOW + 1);
    RegisterClassW( &wc );
    for (i = 0; i < 2; i++)
    {
        t[i] = CreateThread( NULL, 0, run, (void *)(ULONG_PTR)i, 0, NULL );
        if (!t[i])
        {
            fprintf( out, "CreateThread %d failed: %lu\n", i, GetLastError() );
            fclose( out );
            return 3;
        }
    }
    Sleep( secs * 1000 );
    stop = 1;
    /* the threads quiesce once both stopped (ready_count 2 -> 4) */
    wr = WaitForMultipleObjects( 2, t, TRUE, hang ? 5000 : 120000 );
    if (wr != WAIT_OBJECT_0)
    {
        LONG count = InterlockedCompareExchange( &ready_count, 0, 0 );
        fprintf( out, "deadlock: thread(s) still running, barrier count %ld\n", count );
        fclose( out );
        printf( "deadlock: thread(s) still running, barrier count %ld\n", count );
        fflush( stdout );
        TerminateProcess( GetCurrentProcess(), 3 );
    }
    bad = sides[0].left + sides[1].left;
    for (i = 0; i < 2; i++)
        fprintf( out, "thread %d: ops %ld reads %ld paints %ld\n", i, sides[i].ops, sides[i].reads, sides[i].paints );
    fprintf( out, "left invalid after quiescing: %d\n== end\n", bad );
    fclose( out );
    return bad ? 1 : 0;
}
