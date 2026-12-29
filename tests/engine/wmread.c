/*
 * Engine probe `wmread` (patch 0049, the user mirror; docs/designs/vmmate-server.md "User
 * mirror"): a scripted run of window manipulation, window properties, atoms and hook chains in
 * which every read is written to a file. scripts/engine-probes.py runs it with the mirror
 * (default) and with every read on the server (VMMATE_USERFAST=0): the outputs must be byte-
 * identical, 64-bit and WoW64; a third run with VMMATE_USERFAST_VERIFY=1 asks the server every
 * read the mirror answered and must report no difference.
 *
 *   wmread.exe <out-file> [run|bench]     (child mode is internal)
 *
 * Covered: properties set/replaced/removed by name (case, Latin-1/Cyrillic case folding,
 * integer-atom strings "#n", too long, empty) and by atom; EnumPropsEx order after free-slot
 * reuse; a global atom freed under a property and its number reused by another name; truncated
 * and stale handles; another thread's and another process's windows (changed from there);
 * hook chains: WH_CALLWNDPROC/RET, WH_GETMESSAGE, WH_CBT (thread and global), two hooks in one
 * chain, a hook that removes itself or the next hook while it runs, nested chains, a hook set
 * on another thread, a double unhook, CallNextHookEx outside a hook, WinEvent hooks (in and out
 * of context), a low-level keyboard hook; and after each window step (create, destroy, move,
 * resize, reparent, show, hide, focus, capture, key state, queue status) the window state as
 * the user32 API reports it. Handles are printed as names, so runs compare.
 * Patch 0050 (kept requests, only with the mirror on and verify off): invalidate/validate/redraw,
 * timers set, replaced, killed twice, never set, on another window and another thread's window,
 * a due timer, caret moves, window text set and read back, and a storm of kept requests; another
 * thread killing this thread's timer and reading its update state right after SetEvent; the
 * update region, queue status, text and KillTimer results after each must equal the server run's.
 */
#include <windows.h>
#include <stdio.h>
#include <string.h>

#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define ATOMW(a) ((LPCWSTR)(ULONG_PTR)(WORD)(a))
#define X(v) ((unsigned long long)(ULONG_PTR)(v))
#define D(v) ((long long)(v))

static FILE *out;
static HINSTANCE inst;

#define MAXW 32
static HWND wins[MAXW];
static const char *wname[MAXW];
static int nwins;
#define MAXH 32
static HHOOK hooks[MAXH];
static const char *hname[MAXH];
static int nhooks;

static void add_win( HWND w, const char *name )
{
    if (nwins < MAXW) { wins[nwins] = w; wname[nwins++] = name; }
}

static const char *wn( HWND h )
{
    static char buf[8][64];
    static int k;
    char *b = buf[k++ & 7], cls[40] = "", text[16] = "";
    int i;

    if (!h) return "0";
    for (i = nwins - 1; i >= 0; i--) if (wins[i] == h) return wname[i];
    if (h == GetDesktopWindow()) return "desktop";
    /* windows of this probe's processes by class and text; the environment's other processes
     * create and reorder their windows at their own pace: those only as "other" */
    GetClassNameA( h, cls, sizeof(cls) );
    if (strncmp( cls, "wmread", 6 )) return "other";
    GetWindowTextA( h, text, sizeof(text) );
    snprintf( b, 64, "%s/%s", cls, text );
    return b;
}

static void add_hook( HHOOK h, const char *name )
{
    if (nhooks < MAXH) { hooks[nhooks] = h; hname[nhooks++] = name; }
}

static BOOL CALLBACK enum_child_cb( HWND w, LPARAM lp );
static void find_children( HWND parent, const WCHAR *cls );

/* ------------------------------------------------------------------ properties */

static void getprop_w( const char *tag, HWND w, const WCHAR *name )
{
    HANDLE h;
    SetLastError( 0xdead );
    h = GetPropW( w, name );
    fprintf( out, "  GetPropW %s %s -> %llx err %lu\n", tag, wn( w ), X( h ), GetLastError() );
}

static BOOL CALLBACK enum_cb( HWND w, LPWSTR str, HANDLE data, ULONG_PTR param )
{
    if (IS_INTRESOURCE( str )) fprintf( out, "    prop atom %04x = %llx\n", LOWORD( str ), X( data ) );
    else fprintf( out, "    prop \"%ls\" = %llx\n", str, X( data ) );
    return TRUE;
}

static void dump_props( HWND w )
{
    int r;
    SetLastError( 0xdead );
    fprintf( out, "  EnumPropsEx %s:\n", wn( w ) );
    r = EnumPropsExW( w, enum_cb, 0 );
    fprintf( out, "    -> %d err %lu\n", r, GetLastError() );
}

static const WCHAR *names[] = {
    L"Alpha", L"ALPHA", L"alpha", L"Straße", L"STRAßE", L"strasse", L"Ж-prop", L"ж-PROP", L"CC32SubclassInfo",
    L"cc32subclassinfo", L"#12", L"#0", L"#49151", L"#49152", L"#1x", L"#", L"nosuchprop", L"", L"Beta",
};

static void prop_reads( HWND w )
{
    WCHAR longname[300];
    int i;

    for (i = 0; i < ARRAY_SIZE(names); i++)
    {
        char tag[64];
        snprintf( tag, sizeof(tag), "\"%ls\"", names[i] );
        getprop_w( tag, w, names[i] );
    }
    for (i = 0; i < 255; i++) longname[i] = 'a' + i % 26;
    longname[255] = 0;
    getprop_w( "long255", w, longname );
    longname[255] = 'z';
    longname[256] = 0;
    getprop_w( "long256", w, longname );
    getprop_w( "atom12", w, ATOMW( 12 ) );
    getprop_w( "atom7", w, ATOMW( 7 ) );
    getprop_w( "atom0", w, ATOMW( 0 ) );
    SetLastError( 0xdead );
    fprintf( out, "  GetPropA \"alpha\" %s -> %llx err %lu\n", wn( w ), X( GetPropA( w, "alpha" ) ), GetLastError() );
    dump_props( w );
}

/* ------------------------------------------------------------------ window state */

static void win_state( HWND w )
{
    RECT r, c;
    HRGN rgn = CreateRectRgn( 0, 0, 0, 0 );
    int i, rt;

    SetLastError( 0xdead );
    fprintf( out, "  %s: IsWindow %d vis %d en %d parent %s owner %s ancestor %s/%s/%s err %lu\n", wn( w ),
             IsWindow( w ), IsWindowVisible( w ), IsWindowEnabled( w ), wn( GetParent( w ) ), wn( GetWindow( w, GW_OWNER ) ),
             wn( GetAncestor( w, GA_PARENT ) ), wn( GetAncestor( w, GA_ROOT ) ), wn( GetAncestor( w, GA_ROOTOWNER ) ),
             GetLastError() );
    fprintf( out, "    first %s last %s next %s prev %s child %s\n", wn( GetWindow( w, GW_HWNDFIRST ) ),
             wn( GetWindow( w, GW_HWNDLAST ) ), wn( GetWindow( w, GW_HWNDNEXT ) ), wn( GetWindow( w, GW_HWNDPREV ) ),
             wn( GetWindow( w, GW_CHILD ) ) );
    fprintf( out, "    style %08lx ex %08lx id %llx user %llx", (DWORD)GetWindowLongPtrW( w, GWL_STYLE ),
             (DWORD)GetWindowLongPtrW( w, GWL_EXSTYLE ), X( GetWindowLongPtrW( w, GWLP_ID ) ),
             X( GetWindowLongPtrW( w, GWLP_USERDATA ) ) );
    for (i = 0; i < 16; i += 4)
    {
        SetLastError( 0xdead );
        fprintf( out, " x%d=%lx/%lu", i, (DWORD)GetWindowLongW( w, i ), GetLastError() );
    }
    fprintf( out, "\n" );
    SetRectEmpty( &r );
    SetRectEmpty( &c );
    GetWindowRect( w, &r );
    GetClientRect( w, &c );
    rt = GetWindowRgn( w, rgn );
    fprintf( out, "    rect %ld,%ld-%ld,%ld client %ld,%ld rgn %d textlen %d child-of-w0 %d\n", r.left, r.top, r.right,
             r.bottom, c.right, c.bottom, rt, GetWindowTextLengthW( w ), nwins ? IsChild( wins[0], w ) : -1 );
    DeleteObject( rgn );
}

static void global_state( const char *step )
{
    GUITHREADINFO gi = { sizeof(gi) };
    BYTE ks[256];
    int i, sum = 0;

    fprintf( out, "step %s: focus %s active %s capture %s fg-is-ours %d queue %08lx input %d\n", step,
             wn( GetFocus() ), wn( GetActiveWindow() ), wn( GetCapture() ),
             GetForegroundWindow() == GetActiveWindow(), GetQueueStatus( QS_ALLINPUT ) & 0xffff, GetInputState() );
    GetGUIThreadInfo( GetCurrentThreadId(), &gi );
    fprintf( out, "  gti flags %lx active %s focus %s capture %s menu %s move %s caret %s\n", gi.flags,
             wn( gi.hwndActive ), wn( gi.hwndFocus ), wn( gi.hwndCapture ), wn( gi.hwndMenuOwner ),
             wn( gi.hwndMoveSize ), wn( gi.hwndCaret ) );
    GetKeyboardState( ks );
    for (i = 0; i < 256; i++) sum += ks[i] * (i + 1);
    fprintf( out, "  keys shift %04x ctrl %04x A %04x async-A %04x kbsum %d\n", (WORD)GetKeyState( VK_SHIFT ),
             (WORD)GetKeyState( VK_CONTROL ), (WORD)GetKeyState( 'A' ), (WORD)(GetAsyncKeyState( 'A' ) & 0x8000), sum );
    for (i = 0; i < nwins; i++) if (wins[i]) win_state( wins[i] );
    fprintf( out, "  EnumChildWindows w0 -> %d\n", EnumChildWindows( wins[0], enum_child_cb, 0 ) );
    find_children( wins[0], NULL );
    find_children( wins[0], L"wmread" );
}

/* ------------------------------------------------------------------ hooks */

static HHOOK h_a, h_b, h_self, h_kill_next, h_victim, h_cbt, h_gcbt, h_getmsg, h_ret, h_ll;
static int nest;
static HWND target2;

static LRESULT CALLBACK hook_a( int code, WPARAM wp, LPARAM lp )
{
    CWPSTRUCT *c = (CWPSTRUCT *)lp;
    LRESULT r;
    if (c->message >= WM_USER)
        fprintf( out, "    hook A code %d msg %04x to %s nest %d\n", code, c->message, wn( c->hwnd ), nest );
    if (c->message == WM_USER + 7 && !nest)
    {
        nest++;
        SendMessageW( target2, WM_USER + 8, 0, 0 );  /* a nested chain */
        nest--;
    }
    SetLastError( 0xdead );
    r = CallNextHookEx( h_a, code, wp, lp );
    if (c->message >= WM_USER) fprintf( out, "    hook A next -> %lld err %lu\n", D( r ), GetLastError() );
    return r;
}

static LRESULT CALLBACK hook_b( int code, WPARAM wp, LPARAM lp )
{
    CWPSTRUCT *c = (CWPSTRUCT *)lp;
    if (c->message >= WM_USER) fprintf( out, "    hook B code %d msg %04x\n", code, c->message );
    return CallNextHookEx( h_b, code, wp, lp );
}

static LRESULT CALLBACK hook_self( int code, WPARAM wp, LPARAM lp )
{
    CWPSTRUCT *c = (CWPSTRUCT *)lp;
    LRESULT r;
    BOOL u;
    if (c->message != WM_USER + 4) return CallNextHookEx( h_self, code, wp, lp );
    SetLastError( 0xdead );
    u = UnhookWindowsHookEx( h_self );
    fprintf( out, "    hook self msg %04x unhook itself -> %d err %lu\n", c->message, u, GetLastError() );
    SetLastError( 0xdead );
    u = UnhookWindowsHookEx( h_self );
    fprintf( out, "    hook self second unhook -> %d err %lu\n", u, GetLastError() );
    SetLastError( 0xdead );
    r = CallNextHookEx( h_self, code, wp, lp );
    fprintf( out, "    hook self next -> %lld err %lu\n", D( r ), GetLastError() );
    return r;
}

static LRESULT CALLBACK hook_kill_next( int code, WPARAM wp, LPARAM lp )
{
    CWPSTRUCT *c = (CWPSTRUCT *)lp;
    BOOL u;
    if (c->message != WM_USER + 6 && c->message != WM_USER + 9 && c->message != WM_USER + 10)
        return CallNextHookEx( h_kill_next, code, wp, lp );
    SetLastError( 0xdead );
    u = h_victim ? UnhookWindowsHookEx( h_victim ) : -1;
    fprintf( out, "    hook kill-next msg %04x unhook victim -> %d err %lu\n", c->message, u, GetLastError() );
    h_victim = 0;
    return CallNextHookEx( h_kill_next, code, wp, lp );
}

static LRESULT CALLBACK hook_victim( int code, WPARAM wp, LPARAM lp )
{
    CWPSTRUCT *c = (CWPSTRUCT *)lp;
    if (c->message >= WM_USER) fprintf( out, "    hook victim msg %04x (must not run once removed)\n", c->message );
    return CallNextHookEx( 0, code, wp, lp );
}

static LRESULT CALLBACK hook_ret( int code, WPARAM wp, LPARAM lp )
{
    CWPRETSTRUCT *c = (CWPRETSTRUCT *)lp;
    if (c->message >= WM_USER) fprintf( out, "    hook ret msg %04x result %lld\n", c->message, D( c->lResult ) );
    return CallNextHookEx( h_ret, code, wp, lp );
}

static LRESULT CALLBACK hook_cbt( int code, WPARAM wp, LPARAM lp )
{
    if (code == HCBT_CREATEWND || code == HCBT_DESTROYWND || code == HCBT_ACTIVATE || code == HCBT_SETFOCUS)
        fprintf( out, "    cbt code %d\n", code );
    return CallNextHookEx( h_cbt, code, wp, lp );
}

static LRESULT CALLBACK hook_gcbt( int code, WPARAM wp, LPARAM lp )
{
    static DWORD me;
    if (!me) me = GetCurrentProcessId();
    if (GetCurrentProcessId() == me && (code == HCBT_CREATEWND || code == HCBT_DESTROYWND))
        fprintf( out, "    global cbt code %d\n", code );
    return CallNextHookEx( h_gcbt, code, wp, lp );
}

static LRESULT CALLBACK hook_getmsg( int code, WPARAM wp, LPARAM lp )
{
    MSG *m = (MSG *)lp;
    if (m->message >= WM_USER) fprintf( out, "    getmsg code %d remove %lld msg %04x\n", code, D( wp ), m->message );
    return CallNextHookEx( h_getmsg, code, wp, lp );
}

static LRESULT CALLBACK hook_ll( int code, WPARAM wp, LPARAM lp )
{
    KBDLLHOOKSTRUCT *k = (KBDLLHOOKSTRUCT *)lp;
    if (k->vkCode == VK_F13) fprintf( out, "    ll code %d msg %04llx vk %lx\n", code, X( wp ), k->vkCode );
    return CallNextHookEx( h_ll, code, wp, lp );
}

static void CALLBACK winevent( HWINEVENTHOOK h, DWORD ev, HWND w, LONG obj, LONG child, DWORD tid, DWORD t )
{
    if (ev == 0x8000 + 0x7f || (ev == EVENT_OBJECT_CREATE && obj == OBJID_WINDOW && w && GetWindowTextLengthW( w ) == 6))
        fprintf( out, "    winevent %lx %s obj %ld\n", ev, wn( w ), obj );
}

static LRESULT CALLBACK wndproc( HWND w, UINT msg, WPARAM wp, LPARAM lp )
{
    if (msg >= WM_USER && msg < WM_USER + 100) return msg - WM_USER + 1000;
    return DefWindowProcW( w, msg, wp, lp );
}

static void pump(void)
{
    MSG m;
    while (PeekMessageW( &m, 0, 0, 0, PM_REMOVE )) DispatchMessageW( &m );
}

static void sendm( HWND w, UINT msg )
{
    LRESULT r = SendMessageW( w, msg, 0, 0 );
    fprintf( out, "  SendMessage %s %04x -> %lld\n", wn( w ), msg, D( r ) );
}

/* ------------------------------------------------------------------ other thread / process */

static HANDLE t2_ready, t2_go, t2_done;
static HWND t2_win;
static volatile int t2_quit;
static volatile int t2_mode;  /* 1: kill w0's timer 77 and read w0's update state (patch 0052) */
static volatile int t2_kill, t2_update;

static DWORD WINAPI thread2( void *arg )
{
    MSG m;
    t2_win = CreateWindowExW( 0, L"wmread", L"t2win", WS_OVERLAPPED, 0, 0, 50, 50, 0, 0, inst, 0 );
    SetPropW( t2_win, L"T2Prop", (HANDLE)0x2222 );
    SetEvent( t2_ready );
    while (!t2_quit)
    {
        DWORD r = MsgWaitForMultipleObjects( 1, &t2_go, FALSE, INFINITE, QS_ALLINPUT );
        if (r == WAIT_OBJECT_0 && t2_mode == 1)
        {
            t2_kill = KillTimer( wins[0], 77 );
            t2_update = GetUpdateRect( wins[0], NULL, FALSE );
            SetEvent( t2_done );
        }
        else if (r == WAIT_OBJECT_0)
        {
            SetPropW( t2_win, L"T2Prop", (HANDLE)0x3333 );
            SetPropW( t2_win, L"T2Second", (HANDLE)0x4444 );
            RemovePropW( t2_win, L"T2Prop" );
            SendMessageW( t2_win, WM_USER + 20, 0, 0 );  /* runs a hook set on this thread */
            SetEvent( t2_done );
        }
        while (PeekMessageW( &m, 0, 0, 0, PM_REMOVE )) DispatchMessageW( &m );
    }
    DestroyWindow( t2_win );
    return 0;
}

static int child_main(void)
{
    HANDLE go = OpenEventW( EVENT_ALL_ACCESS, FALSE, L"wmread_go" );
    HANDLE done = OpenEventW( EVENT_ALL_ACCESS, FALSE, L"wmread_done" );
    HANDLE quit = OpenEventW( EVENT_ALL_ACCESS, FALSE, L"wmread_quit" );
    HWND w, c1, c2, c3;
    WNDCLASSW wc = { 0 };
    MSG m;

    wc.lpfnWndProc = DefWindowProcW;
    wc.hInstance = inst;
    wc.lpszClassName = L"wmread_child";
    wc.cbWndExtra = 16;
    RegisterClassW( &wc );
    w = CreateWindowExW( 0, L"wmread_child", L"child", WS_OVERLAPPED, 0, 0, 60, 60, 0, 0, inst, 0 );
    SetPropW( w, L"ChildProp", (HANDLE)0x77 );
    SetPropW( w, ATOMW( 9 ), (HANDLE)0x99 );
    SetWindowLongW( w, 0, 0x1111 );
    SetWindowLongPtrW( w, GWLP_USERDATA, 0x2222 );
    c1 = CreateWindowExW( 0, L"wmread_child", L"cc1", WS_CHILD | WS_VISIBLE, 1, 1, 10, 10, w, (HMENU)41, inst, 0 );
    c2 = CreateWindowExW( 0, L"wmread_child", L"cc2", WS_CHILD | WS_VISIBLE, 5, 5, 10, 10, w, (HMENU)42, inst, 0 );
    c3 = CreateWindowExW( 0, L"wmread_child", L"cc3", WS_POPUP, 5, 5, 10, 10, w, 0, inst, 0 );  /* owned */
    SetEvent( done );
    for (;;)
    {
        HANDLE hs[2] = { go, quit };
        DWORD r = MsgWaitForMultipleObjects( 2, hs, FALSE, 30000, QS_ALLINPUT );
        if (r == WAIT_OBJECT_0)
        {
            SetPropW( w, L"ChildProp", (HANDLE)0x78 );
            RemovePropW( w, ATOMW( 9 ) );
            SetPropW( w, L"ChildNew", (HANDLE)0x79 );
            SetWindowLongW( w, 4, 0x3333 );
            SetWindowLongPtrW( w, GWL_STYLE, GetWindowLongPtrW( w, GWL_STYLE ) | WS_BORDER );
            SetWindowPos( c2, HWND_BOTTOM, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE );
            SetWindowRgn( w, CreateRectRgn( 0, 0, 30, 30 ), FALSE );
            DestroyWindow( c1 );
            c1 = CreateWindowExW( 0, L"wmread_child", L"cc4", WS_CHILD, 2, 2, 10, 10, w, (HMENU)43, inst, 0 );
            SetEvent( done );
        }
        else if (r != WAIT_OBJECT_0 + 2) break;
        while (PeekMessageW( &m, 0, 0, 0, PM_REMOVE )) DispatchMessageW( &m );
    }
    DestroyWindow( c3 );
    DestroyWindow( w );
    return 0;
}

/* ------------------------------------------------------------------ the script */

static void run_props(void)
{
    HWND w0 = wins[0], w1 = wins[1];
    ATOM a1, a2, a3;
    HWND stale;

    fprintf( out, "== properties\n" );
    prop_reads( w0 );
    SetPropW( w0, L"Alpha", (HANDLE)0x11 );
    SetPropW( w0, L"Straße", (HANDLE)0x22 );
    SetPropW( w0, L"Ж-prop", (HANDLE)0x33 );
    SetPropW( w0, L"CC32SubclassInfo", (HANDLE)0x44 );
    SetPropW( w0, L"#12", (HANDLE)0x55 );
    SetPropW( w0, ATOMW( 7 ), (HANDLE)0x66 );
    prop_reads( w0 );
    SetPropW( w0, L"ALPHA", (HANDLE)0x12 );      /* replaces Alpha */
    RemovePropW( w0, L"straße" );                /* frees a slot ... */
    SetPropW( w0, L"Beta", (HANDLE)0x77 );       /* ... reused here */
    prop_reads( w0 );
    /* a global atom freed under a property, its number given to another name */
    a1 = GlobalAddAtomW( L"wmread-atom-one" );
    SetPropW( w1, ATOMW( a1 ), (HANDLE)0x101 );
    getprop_w( "atom-one-name", w1, L"wmread-atom-one" );
    fprintf( out, "  GlobalDeleteAtom one x2 -> %u %u\n", GlobalDeleteAtom( a1 ), GlobalDeleteAtom( a1 ) );
    getprop_w( "atom-one-name-after", w1, L"wmread-atom-one" );
    a2 = GlobalAddAtomW( L"wmread-atom-two" );
    fprintf( out, "  new atom reuses the number: %d\n", a2 == a1 );
    getprop_w( "atom-two-name", w1, L"wmread-atom-two" );
    getprop_w( "atom-one-by-atom", w1, ATOMW( a1 ) );
    a3 = GlobalAddAtomW( L"WMREAD-ATOM-TWO" );
    fprintf( out, "  same name other case is the same atom: %d\n", a3 == a2 );
    dump_props( w1 );
    /* truncated and stale handles */
    getprop_w( "truncated", (HWND)(ULONG_PTR)LOWORD( w0 ), L"alpha" );
    getprop_w( "gen-ffff", (HWND)(ULONG_PTR)(LOWORD( w0 ) | 0xffff0000), L"alpha" );
    stale = CreateWindowExW( 0, L"wmread", L"stale", WS_OVERLAPPED, 0, 0, 10, 10, 0, 0, inst, 0 );
    SetPropW( stale, L"Alpha", (HANDLE)0x5 );
    getprop_w( "stale-live", stale, L"Alpha" );
    DestroyWindow( stale );
    getprop_w( "stale-dead", stale, L"Alpha" );
    dump_props( stale );
    {
        HWND reuse = CreateWindowExW( 0, L"wmread", L"reuse", WS_OVERLAPPED, 0, 0, 10, 10, 0, 0, inst, 0 );
        fprintf( out, "  reused index %d\n", LOWORD( reuse ) == LOWORD( stale ) );
        getprop_w( "stale-after-reuse", stale, L"Alpha" );
        DestroyWindow( reuse );
    }
    /* another thread's window, changed there */
    getprop_w( "t2", t2_win, L"T2Prop" );
    dump_props( t2_win );
    SetEvent( t2_go );
    WaitForSingleObject( t2_done, 10000 );
    getprop_w( "t2-after", t2_win, L"T2Prop" );
    getprop_w( "t2-second", t2_win, L"t2second" );
    dump_props( t2_win );
}

static BOOL CALLBACK enum_child_cb( HWND w, LPARAM lp )
{
    char cls[40] = "", text[16] = "";
    GetClassNameA( w, cls, sizeof(cls) );
    GetWindowTextA( w, text, sizeof(text) );
    fprintf( out, "    child %s \"%s\" id %llx\n", cls, text, X( GetWindowLongPtrW( w, GWLP_ID ) ) );
    return TRUE;
}

/* FindWindowEx walks a parent's children (get_window_list of siblings from the first child) */
static void find_children( HWND parent, const WCHAR *cls )
{
    HWND c = 0;
    int n = 0;

    fprintf( out, "  FindWindowEx %s:", wn( parent ) );
    while ((c = FindWindowExW( parent, c, cls, NULL )) && n++ < 16)
    {
        char text[16] = "";
        GetWindowTextA( c, text, sizeof(text) );
        fprintf( out, " \"%s\"", text );
    }
    fprintf( out, " (%d)\n", n );
}

static void other_state( HWND w )
{
    HWND c;
    int n = 0;

    find_children( w, L"wmread_child" );
    find_children( w, NULL );

    win_state( w );
    fprintf( out, "  EnumChildWindows %s -> %d\n", wn( w ), EnumChildWindows( w, enum_child_cb, 0 ) );
    for (c = GetWindow( w, GW_CHILD ); c && n < 8; c = GetWindow( c, GW_HWNDNEXT ), n++)
    {
        char text[16] = "";
        GetWindowTextA( c, text, sizeof(text) );
        fprintf( out, "    zorder %d \"%s\" style %08lx\n", n, text, (DWORD)GetWindowLongPtrW( c, GWL_STYLE ) );
    }
}

static void run_child_props(void)
{
    HANDLE go = CreateEventW( NULL, FALSE, FALSE, L"wmread_go" );
    HANDLE done = CreateEventW( NULL, FALSE, FALSE, L"wmread_done" );
    HANDLE quit = CreateEventW( NULL, TRUE, FALSE, L"wmread_quit" );
    WCHAR cmd[MAX_PATH + 32], exe[MAX_PATH];
    STARTUPINFOW si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    HWND cw;

    fprintf( out, "== another process's window\n" );
    GetModuleFileNameW( NULL, exe, MAX_PATH );
    swprintf( cmd, ARRAY_SIZE(cmd), L"\"%ls\" child", exe );
    if (!CreateProcessW( exe, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
    {
        fprintf( out, "  CreateProcess failed %lu\n", GetLastError() );
        return;
    }
    WaitForSingleObject( done, 20000 );
    cw = FindWindowW( L"wmread_child", NULL );
    add_win( cw, "childwin" );
    getprop_w( "child", cw, L"ChildProp" );
    getprop_w( "child-atom9", cw, ATOMW( 9 ) );
    dump_props( cw );
    other_state( cw );
    other_state( cw );
    SetPropW( cw, L"FromParent", (HANDLE)0x88 );  /* set from this process */
    getprop_w( "child-fromparent", cw, L"FromParent" );
    SetEvent( go );
    WaitForSingleObject( done, 20000 );
    getprop_w( "child-after", cw, L"ChildProp" );
    getprop_w( "child-atom9-after", cw, ATOMW( 9 ) );
    getprop_w( "child-new", cw, L"childnew" );
    dump_props( cw );
    other_state( cw );
    other_state( cw );
    SetEvent( quit );
    WaitForSingleObject( pi.hProcess, 20000 );
    getprop_w( "child-gone", cw, L"ChildProp" );
    CloseHandle( pi.hProcess );
    CloseHandle( pi.hThread );
}

static void run_hooks(void)
{
    HWND w0 = wins[0];
    HWINEVENTHOOK we1, we2;
    LRESULT r;
    BOOL u;
    MSG m;

    fprintf( out, "== hooks\n" );
    target2 = wins[1];
    h_a = SetWindowsHookExW( WH_CALLWNDPROC, hook_a, 0, GetCurrentThreadId() );
    add_hook( h_a, "A" );
    sendm( w0, WM_USER + 1 );
    h_b = SetWindowsHookExW( WH_CALLWNDPROC, hook_b, 0, GetCurrentThreadId() );  /* runs first */
    add_hook( h_b, "B" );
    sendm( w0, WM_USER + 2 );
    sendm( w0, WM_USER + 7 );  /* nested chain from hook A */
    h_ret = SetWindowsHookExW( WH_CALLWNDPROCRET, hook_ret, 0, GetCurrentThreadId() );
    add_hook( h_ret, "ret" );
    sendm( w0, WM_USER + 3 );
    /* a hook that removes itself while it runs, then calls the next one (A, B stay) */
    h_self = SetWindowsHookExW( WH_CALLWNDPROC, hook_self, 0, GetCurrentThreadId() );
    add_hook( h_self, "self" );
    sendm( w0, WM_USER + 12 );  /* a chain without the change first: the record is published */
    sendm( w0, WM_USER + 4 );
    sendm( w0, WM_USER + 5 );
    /* a hook that removes the next one while it runs */
    h_victim = SetWindowsHookExW( WH_CALLWNDPROC, hook_victim, 0, GetCurrentThreadId() );
    add_hook( h_victim, "victim" );
    h_kill_next = SetWindowsHookExW( WH_CALLWNDPROC, hook_kill_next, 0, GetCurrentThreadId() );
    add_hook( h_kill_next, "killnext" );
    sendm( w0, WM_USER + 12 );
    sendm( w0, WM_USER + 6 );
    sendm( w0, WM_USER + 9 );
    SetLastError( 0xdead );
    r = CallNextHookEx( h_a, HC_ACTION, 0, 0 );
    fprintf( out, "  CallNextHookEx outside a hook -> %lld err %lu\n", D( r ), GetLastError() );
    /* get-message and CBT hooks */
    h_getmsg = SetWindowsHookExW( WH_GETMESSAGE, hook_getmsg, 0, GetCurrentThreadId() );
    add_hook( h_getmsg, "getmsg" );
    PostMessageW( w0, WM_USER + 30, 0, 0 );
    PostMessageW( w0, WM_USER + 31, 0, 0 );
    PeekMessageW( &m, 0, WM_USER + 30, WM_USER + 30, PM_NOREMOVE );
    pump();
    h_cbt = SetWindowsHookExW( WH_CBT, hook_cbt, 0, GetCurrentThreadId() );
    add_hook( h_cbt, "cbt" );
    {
        HWND tmp = CreateWindowExW( 0, L"wmread", L"cbtwin", WS_OVERLAPPED, 0, 0, 10, 10, 0, 0, inst, 0 );
        DestroyWindow( tmp );
    }
    /* a global CBT hook (this module) */
    h_gcbt = SetWindowsHookExW( WH_CBT, hook_gcbt, inst, 0 );
    add_hook( h_gcbt, "globalcbt" );
    fprintf( out, "  global hook set %d\n", h_gcbt != 0 );
    {
        HWND tmp = CreateWindowExW( 0, L"wmread", L"cbtwin", WS_OVERLAPPED, 0, 0, 10, 10, 0, 0, inst, 0 );
        DestroyWindow( tmp );
    }
    u = UnhookWindowsHookEx( h_gcbt );
    fprintf( out, "  global unhook %d\n", u );
    /* a hook set on the other thread */
    {
        HHOOK h_t2 = SetWindowsHookExW( WH_CALLWNDPROC, hook_b, 0, GetThreadId( OpenThread( THREAD_QUERY_INFORMATION, FALSE,
                                        GetWindowThreadProcessId( t2_win, NULL ) ) ) );
        add_hook( h_t2, "t2hook" );
        h_b = h_t2;
        SetEvent( t2_go );
        WaitForSingleObject( t2_done, 10000 );
        fprintf( out, "  t2 hook unhook %d\n", UnhookWindowsHookEx( h_t2 ) );
    }
    /* WinEvent hooks (always the server's) */
    we1 = SetWinEventHook( 0x8000 + 0x7f, 0x8000 + 0x7f, NULL, winevent, 0, 0, WINEVENT_OUTOFCONTEXT );
    we2 = SetWinEventHook( EVENT_OBJECT_CREATE, EVENT_OBJECT_CREATE, inst, winevent, GetCurrentProcessId(), 0, WINEVENT_INCONTEXT );
    NotifyWinEvent( 0x8000 + 0x7f, w0, 1, 2 );
    {
        HWND tmp = CreateWindowExW( 0, L"wmread", L"evtwin", WS_OVERLAPPED, 0, 0, 10, 10, 0, 0, inst, 0 );
        DestroyWindow( tmp );
    }
    pump();
    fprintf( out, "  unhook winevents %d %d\n", UnhookWinEvent( we1 ), UnhookWinEvent( we2 ) );
    /* a low-level keyboard hook */
    h_ll = SetWindowsHookExW( WH_KEYBOARD_LL, hook_ll, inst, 0 );
    add_hook( h_ll, "ll" );
    {
        INPUT in[2] = { { INPUT_KEYBOARD }, { INPUT_KEYBOARD } };
        in[0].ki.wVk = VK_F13;
        in[1].ki.wVk = VK_F13;
        in[1].ki.dwFlags = KEYEVENTF_KEYUP;
        fprintf( out, "  SendInput %u\n", SendInput( 2, in, sizeof(INPUT) ) );
        pump();
    }
    fprintf( out, "  unhook ll %d\n", UnhookWindowsHookEx( h_ll ) );
    /* remove the rest; double unhooks */
    SetLastError( 0xdead );
    fprintf( out, "  unhook A %d", UnhookWindowsHookEx( h_a ) );
    fprintf( out, " again %d err %lu\n", UnhookWindowsHookEx( h_a ), GetLastError() );
    sendm( w0, WM_USER + 10 );
    fprintf( out, "  unhook ret %d getmsg %d cbt %d killnext %d\n", UnhookWindowsHookEx( h_ret ),
             UnhookWindowsHookEx( h_getmsg ), UnhookWindowsHookEx( h_cbt ), UnhookWindowsHookEx( h_kill_next ) );
    sendm( w0, WM_USER + 11 );
}

static void run_windows(void)
{
    HWND w0 = wins[0], w1 = wins[1], w2 = wins[2], w3 = wins[3];
    HRGN rgn;

    fprintf( out, "== windows\n" );
    global_state( "created" );
    ShowWindow( w0, SW_SHOW );
    global_state( "show" );
    SetWindowPos( w0, 0, 10, 20, 300, 200, SWP_NOZORDER );
    global_state( "move-resize" );
    SetParent( w2, w1 );
    global_state( "reparent" );
    SetWindowLongPtrW( w1, GWLP_USERDATA, 0x1234 );
    SetWindowLongW( w1, 4, 0x55aa );
    SetWindowLongPtrW( w1, GWL_STYLE, GetWindowLongPtrW( w1, GWL_STYLE ) | WS_BORDER );
    global_state( "set-info" );
    rgn = CreateRectRgn( 0, 0, 20, 20 );
    SetWindowRgn( w0, rgn, FALSE );
    global_state( "region" );
    SetFocus( w3 );
    global_state( "focus" );
    SetCapture( w0 );
    global_state( "capture" );
    ReleaseCapture();
    {
        INPUT in = { INPUT_KEYBOARD };
        in.ki.wVk = VK_SHIFT;
        SendInput( 1, &in, sizeof(in) );
        pump();
        global_state( "shift-down" );
        in.ki.dwFlags = KEYEVENTF_KEYUP;
        SendInput( 1, &in, sizeof(in) );
        pump();
    }
    PostMessageW( w0, WM_USER + 50, 0, 0 );
    global_state( "posted" );
    pump();
    ShowWindow( w0, SW_HIDE );
    global_state( "hide" );
    SetParent( w2, 0 );
    DestroyWindow( w3 );
    global_state( "destroyed" );
    wins[3] = 0;
}

/* ------------------------------------------------------------------ kept requests (patch 0050) */

static int queue_msgs( HWND w, UINT msg )
{
    MSG m;
    int n = 0;

    while (n < 100 && PeekMessageW( &m, w, msg, msg, PM_REMOVE ))
    {
        n++;
        if (msg == WM_PAINT) ValidateRect( w, NULL );
    }
    return n;
}

static void batch_state( const char *step, HWND w )
{
    RECT r = { 0 };
    BOOL upd = GetUpdateRect( w, &r, FALSE );
    WCHAR text[64];

    GetWindowTextW( w, text, ARRAY_SIZE(text) );
    fprintf( out, "batch %s: queue %08lx update %d %ld,%ld-%ld,%ld text '%ls' len %d\n", step,
             GetQueueStatus( QS_ALLINPUT ), upd, r.left, r.top, r.right, r.bottom, text,
             GetWindowTextLengthW( w ) );
}

/* Requests whose replies win32u does not need are kept by ntdll and sent ahead of the thread's
 * next request (redraw_window, set_win_timer, kill_win_timer of a timer the thread set,
 * init_window_info, set_window_text): every read after them must see them. */
static void run_batch(void)
{
    HWND w0 = wins[0], w1 = wins[1];
    RECT r = { 1, 2, 30, 40 };
    POINT pt;
    MSG m;
    int i;

    fprintf( out, "== batch\n" );
    ShowWindow( w0, SW_SHOW );
    UpdateWindow( w0 );
    pump();
    batch_state( "shown", w0 );
    InvalidateRect( w0, NULL, TRUE );
    batch_state( "invalidated", w0 );
    fprintf( out, "  paint msgs %d\n", queue_msgs( w0, WM_PAINT ) );
    batch_state( "painted", w0 );
    InvalidateRect( w0, &r, FALSE );
    ValidateRect( w0, NULL );
    batch_state( "invalidate-validate", w0 );
    RedrawWindow( w0, &r, 0, RDW_INVALIDATE | RDW_UPDATENOW );
    batch_state( "redraw-updatenow", w0 );
    fprintf( out, "  SetTimer 5 -> %llu\n", X( SetTimer( w0, 5, 10, NULL ) ) );
    fprintf( out, "  SetTimer 5 again -> %llu\n", X( SetTimer( w0, 5, 20, NULL ) ) );
    fprintf( out, "  KillTimer 5 -> %d\n", KillTimer( w0, 5 ) );
    fprintf( out, "  KillTimer 5 again -> %d\n", KillTimer( w0, 5 ) );
    fprintf( out, "  KillTimer 6 never set -> %d\n", KillTimer( w0, 6 ) );
    fprintf( out, "  KillTimer other window -> %d\n", KillTimer( w1, 5 ) );
    fprintf( out, "  SetTimer 7 -> %llu\n", X( SetTimer( w0, 7, 1, NULL ) ) );
    Sleep( 30 );
    batch_state( "timer-due", w0 );
    for (i = 0; i < 3 && !PeekMessageW( &m, w0, WM_TIMER, WM_TIMER, PM_REMOVE ); i++) Sleep( 20 );
    fprintf( out, "  WM_TIMER %d wparam %llu\n", i < 3, X( i < 3 ? m.wParam : 0 ) );
    fprintf( out, "  KillTimer 7 -> %d\n", KillTimer( w0, 7 ) );
    fprintf( out, "  WM_TIMER after kill %d\n", queue_msgs( w0, WM_TIMER ) );
    fprintf( out, "  SetTimer t2win -> %llu KillTimer -> %d\n", X( SetTimer( t2_win, 3, 10, NULL ) ),
             KillTimer( t2_win, 3 ) );
    /* another thread kills this thread's timer and reads its window right after SetEvent: the
     * kept SetTimer/InvalidateRect must be on the server first, and the owner's KillTimer then
     * fails (patch 0052) */
    ValidateRect( w0, NULL );
    fprintf( out, "  SetTimer 77 -> %llu\n", X( SetTimer( w0, 77, 5000, NULL ) ) );
    InvalidateRect( w0, NULL, FALSE );
    t2_mode = 1;
    SetEvent( t2_go );
    WaitForSingleObject( t2_done, 10000 );
    t2_mode = 0;
    fprintf( out, "  t2: KillTimer 77 -> %d GetUpdateRect -> %d\n", t2_kill, t2_update );
    fprintf( out, "  KillTimer 77 after t2 -> %d\n", KillTimer( w0, 77 ) );
    ValidateRect( w0, NULL );
    CreateCaret( w0, 0, 2, 12 );
    SetCaretPos( 7, 8 );
    ShowCaret( w0 );
    GetCaretPos( &pt );
    fprintf( out, "  caret %ld,%ld\n", pt.x, pt.y );
    SetCaretPos( 9, 10 );
    HideCaret( w0 );
    DestroyCaret();
    batch_state( "caret", w0 );
    SetWindowTextW( w0, L"renamed" );
    batch_state( "text", w0 );
    SetWindowTextW( w0, L"" );
    batch_state( "text-empty", w0 );
    for (i = 0; i < 40; i++)
    {
        InvalidateRect( w0, NULL, FALSE );
        SetTimer( w0, 100 + i % 4, 5000, NULL );
        if (i % 3 == 0) KillTimer( w0, 100 + (i + 1) % 4 );
        if (i % 5 == 0) SetWindowTextW( w0, i % 2 ? L"odd" : L"even" );
    }
    batch_state( "storm", w0 );
    for (i = 0; i < 4; i++) fprintf( out, "  KillTimer %d -> %d\n", 100 + i, KillTimer( w0, 100 + i ) );
    pump();
    batch_state( "end", w0 );
    ShowWindow( w0, SW_HIDE );
    pump();
}

static void bench(void)
{
    LARGE_INTEGER f, t0, t1;
    HWND w = wins[0];
    int i, n = 20000;

    QueryPerformanceFrequency( &f );
    SetPropW( w, L"BenchProp", (HANDLE)1 );
    QueryPerformanceCounter( &t0 );
    for (i = 0; i < n; i++) GetPropW( w, L"BenchProp" );
    QueryPerformanceCounter( &t1 );
    fprintf( out, "GetPropW-name %.3f us\n", (t1.QuadPart - t0.QuadPart) * 1e6 / f.QuadPart / n );
    SetPropW( w, ATOMW( 5 ), (HANDLE)1 );
    QueryPerformanceCounter( &t0 );
    for (i = 0; i < n; i++) GetPropW( w, ATOMW( 5 ) );
    QueryPerformanceCounter( &t1 );
    fprintf( out, "GetPropW-atom %.3f us\n", (t1.QuadPart - t0.QuadPart) * 1e6 / f.QuadPart / n );
    QueryPerformanceCounter( &t0 );
    for (i = 0; i < n; i++) SendMessageW( w, WM_USER + 1, 0, 0 );
    QueryPerformanceCounter( &t1 );
    fprintf( out, "SendMessage-nohook %.3f us\n", (t1.QuadPart - t0.QuadPart) * 1e6 / f.QuadPart / n );
    h_b = SetWindowsHookExW( WH_CALLWNDPROC, hook_b, 0, GetCurrentThreadId() );
    QueryPerformanceCounter( &t0 );
    for (i = 0; i < n; i++) SendMessageW( w, WM_USER + 1, 0, 0 );
    QueryPerformanceCounter( &t1 );
    fprintf( out, "SendMessage-hooked %.3f us\n", (t1.QuadPart - t0.QuadPart) * 1e6 / f.QuadPart / n );
    UnhookWindowsHookEx( h_b );
}

int main( int argc, char **argv )
{
    WNDCLASSW wc = { 0 };
    HANDLE th;
    int is_bench;

    inst = GetModuleHandleW( NULL );
    if (argc > 1 && !strcmp( argv[1], "child" )) return child_main();
    if (argc < 2) return 2;
    if (!(out = fopen( argv[1], "w" ))) return 3;
    is_bench = argc > 2 && !strcmp( argv[2], "bench" );
    wc.lpfnWndProc = wndproc;
    wc.hInstance = inst;
    wc.lpszClassName = L"wmread";
    wc.cbWndExtra = 16;
    RegisterClassW( &wc );
    add_win( CreateWindowExW( 0, L"wmread", L"w0", WS_OVERLAPPEDWINDOW, 0, 0, 200, 100, 0, 0, inst, 0 ), "w0" );
    add_win( CreateWindowExW( 0, L"wmread", L"w1", WS_OVERLAPPEDWINDOW, 0, 0, 200, 100, 0, 0, inst, 0 ), "w1" );
    add_win( CreateWindowExW( 0, L"wmread", L"w2", WS_POPUP, 0, 0, 50, 50, wins[0], 0, inst, 0 ), "w2" );
    add_win( CreateWindowExW( 0, L"wmread", L"w3", WS_CHILD | WS_VISIBLE, 5, 5, 40, 40, wins[0], (HMENU)7, inst, 0 ), "w3" );
    add_win( CreateWindowExW( 0, L"wmread", L"w4", 0, 0, 0, 10, 10, HWND_MESSAGE, 0, inst, 0 ), "msgwin" );
    if (is_bench)
    {
        bench();
        fclose( out );
        return 0;
    }
    t2_ready = CreateEventW( NULL, FALSE, FALSE, NULL );
    t2_go = CreateEventW( NULL, FALSE, FALSE, NULL );
    t2_done = CreateEventW( NULL, FALSE, FALSE, NULL );
    th = CreateThread( NULL, 0, thread2, NULL, 0, NULL );
    WaitForSingleObject( t2_ready, 10000 );
    add_win( t2_win, "t2win" );
    run_props();
    run_child_props();
    run_hooks();
    run_windows();
    run_batch();
    t2_quit = 1;
    PostThreadMessageW( GetThreadId( th ), WM_NULL, 0, 0 );
    SetEvent( t2_go );
    WaitForSingleObject( th, 10000 );
    fprintf( out, "== end\n" );
    fclose( out );
    return 0;
}
