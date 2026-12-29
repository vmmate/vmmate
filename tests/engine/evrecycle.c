/*
 * Engine probe `evrecycle` (patch 0051, recycled unnamed events). Unnamed events
 * the program closes are kept open by ntdll and handed out again by the next CreateEvent of the
 * same type; everything the program can observe must stay as on Windows. scripts/engine-probes.py
 * runs it with recycling (default) and without (VMMATE_EVENT_RECYCLE=0): the outputs must be
 * identical, 64-bit and WoW64, and the recycling run must have recycled events (stats line).
 *
 *   evrecycle.exe <out-file> [bench]
 *
 * Covered: manual and auto reset, initial state set and not set, a recycled event's state after
 * it was signaled before the close, SetEvent/ResetEvent/PulseEvent return values and the wait
 * results that follow, a second CloseHandle of the closed handle, an inheritable event, a named
 * event, an event duplicated before the close (its duplicate keeps the object: still signaled
 * after the original's handle value is reused), SetHandleInformation, WaitForMultipleObjects
 * over fresh events, an idle app's loop (create, wait 1 ms, close) and two threads doing it
 * at once. Handle values are not printed (they may differ); only results are.
 * Events the system still holds after the program's close (a pending overlapped read, a socket's
 * WSAEventSelect) must not signal the next event created: on Windows that one is a new object.
 */
#include <winsock2.h>
#include <windows.h>
#include <stdio.h>
#include <string.h>

static FILE *out;

static const char *wr( DWORD r )
{
    switch (r)
    {
    case WAIT_OBJECT_0: return "signaled";
    case WAIT_OBJECT_0 + 1: return "signaled+1";
    case WAIT_TIMEOUT: return "timeout";
    case WAIT_FAILED: return "failed";
    }
    return "other";
}

static void fresh( const char *tag, BOOL manual, BOOL initial )
{
    HANDLE h = CreateEventW( NULL, manual, initial, NULL );
    DWORD r1 = WaitForSingleObject( h, 0 );
    DWORD r2 = WaitForSingleObject( h, 0 );
    BOOL c = CloseHandle( h );
    fprintf( out, "%s manual %d initial %d: created %d wait %s then %s close %d\n", tag, manual, initial,
             h != NULL, wr( r1 ), wr( r2 ), c );
}

/* one result per line, in call order */
static void say( const char *what, long long v )
{
    fprintf( out, "  %s %lld\n", what, v );
}

static DWORD WINAPI looper( void *arg )
{
    int i, ok = 0;
    for (i = 0; i < 200; i++)
    {
        HANDLE h = CreateEventA( NULL, TRUE, FALSE, NULL );
        if (WaitForSingleObject( h, 0 ) == WAIT_TIMEOUT) ok++;
        SetEvent( h );
        if (WaitForSingleObject( h, 0 ) == WAIT_OBJECT_0) ok++;
        CloseHandle( h );
    }
    return ok;
}

/* an event closed while a pending overlapped read still holds it */
static void kept_by_read( void )
{
    char name[64], buf[16];
    HANDLE srv, cli, e1, e2;
    OVERLAPPED ov = {0};
    DWORD n, w;
    snprintf( name, sizeof(name), "\\\\.\\pipe\\evrecycle-%lu", GetCurrentProcessId() );
    srv = CreateNamedPipeA( name, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED, PIPE_TYPE_BYTE, 1, 64, 64, 0, NULL );
    cli = CreateFileA( name, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING, 0, NULL );
    e1 = CreateEventA( NULL, TRUE, FALSE, NULL );
    ov.hEvent = e1;
    w = ReadFile( srv, buf, sizeof(buf), NULL, &ov ) ? 0 : GetLastError();
    CloseHandle( e1 );
    e2 = CreateEventA( NULL, TRUE, FALSE, NULL );
    WriteFile( cli, "x", 1, &n, NULL );  /* completes the read, which signals the closed event */
    Sleep( 100 );
    fprintf( out, "kept by a read: pending %d, next event %s\n", w == ERROR_IO_PENDING, wr( WaitForSingleObject( e2, 0 ) ) );
    CloseHandle( e2 );
    CloseHandle( cli );
    CloseHandle( srv );
}

/* an event closed while a socket's WSAEventSelect still holds it */
static void kept_by_socket( void )
{
    WSADATA wsa;
    SOCKET ls, cs;
    struct sockaddr_in sa;
    int len = sizeof(sa);
    HANDLE e1, e2;
    WSAStartup( MAKEWORD(2, 2), &wsa );
    memset( &sa, 0, sizeof(sa) );
    ls = socket( AF_INET, SOCK_STREAM, IPPROTO_TCP );
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl( INADDR_LOOPBACK );
    bind( ls, (struct sockaddr *)&sa, sizeof(sa) );
    getsockname( ls, (struct sockaddr *)&sa, &len );
    listen( ls, 1 );
    e1 = CreateEventA( NULL, FALSE, FALSE, NULL );
    WSAEventSelect( ls, e1, FD_ACCEPT );
    CloseHandle( e1 );
    e2 = CreateEventA( NULL, FALSE, FALSE, NULL );
    cs = socket( AF_INET, SOCK_STREAM, IPPROTO_TCP );
    connect( cs, (struct sockaddr *)&sa, sizeof(sa) );  /* FD_ACCEPT signals the closed event */
    Sleep( 200 );
    fprintf( out, "kept by a socket: next event %s\n", wr( WaitForSingleObject( e2, 0 ) ) );
    closesocket( cs );
    closesocket( ls );
    CloseHandle( e2 );
    WSACleanup();
}

int main( int argc, char **argv )
{
    SECURITY_ATTRIBUTES sa = { sizeof(sa), NULL, TRUE };
    HANDLE h, h2, dup, th[2], many[4];
    DWORD flags, code;
    int i, round;

    if (argc < 2 || !(out = fopen( argv[1], "w" ))) return 2;
    if (argc > 2 && !strcmp( argv[2], "bench" ))
    {
        LARGE_INTEGER f, t0, t1;
        QueryPerformanceFrequency( &f );
        QueryPerformanceCounter( &t0 );
        for (i = 0; i < 2000; i++)
        {
            h = CreateEventA( NULL, TRUE, FALSE, NULL );
            WaitForSingleObject( h, 0 );
            CloseHandle( h );
        }
        QueryPerformanceCounter( &t1 );
        fprintf( out, "create-wait-close %.2f us\n", (t1.QuadPart - t0.QuadPart) * 1e6 / f.QuadPart / 2000 );
        fclose( out );
        return 0;
    }

    for (round = 0; round < 3; round++)  /* later rounds get recycled events */
    {
        char tag[16];
        sprintf( tag, "round %d", round );
        fresh( tag, TRUE, FALSE );
        fresh( tag, TRUE, TRUE );
        fresh( tag, FALSE, FALSE );
        fresh( tag, FALSE, TRUE );
    }

    /* signaled when closed: the next one must start as asked */
    h = CreateEventW( NULL, TRUE, FALSE, NULL );
    SetEvent( h );
    CloseHandle( h );
    h = CreateEventW( NULL, TRUE, FALSE, NULL );
    fprintf( out, "after a signaled close:\n" );
    say( "wait (0 = signaled, 258 = timeout)", WaitForSingleObject( h, 0 ) );
    say( "SetEvent", SetEvent( h ) );
    say( "wait", WaitForSingleObject( h, 0 ) );
    say( "ResetEvent", ResetEvent( h ) );
    say( "wait", WaitForSingleObject( h, 0 ) );
    say( "PulseEvent", PulseEvent( h ) );
    say( "wait", WaitForSingleObject( h, 0 ) );
    say( "close", CloseHandle( h ) );
    SetLastError( 0xdead );
    say( "second close", CloseHandle( h ) );
    say( "error", GetLastError() );

    fprintf( out, "auto reset, initially set:\n" );
    h = CreateEventW( NULL, FALSE, TRUE, NULL );
    say( "wait", WaitForSingleObject( h, 0 ) );
    say( "wait", WaitForSingleObject( h, 0 ) );
    CloseHandle( h );

    fprintf( out, "inheritable and named events (never recycled):\n" );
    h = CreateEventW( &sa, TRUE, TRUE, NULL );
    GetHandleInformation( h, &flags );
    say( "inheritable flags", flags );
    say( "wait", WaitForSingleObject( h, 0 ) );
    say( "close", CloseHandle( h ) );
    h = CreateEventW( NULL, TRUE, FALSE, L"evrecycle-named" );
    h2 = OpenEventW( EVENT_ALL_ACCESS, FALSE, L"evrecycle-named" );
    SetEvent( h2 );
    say( "named open", h2 != NULL );
    say( "wait", WaitForSingleObject( h, 0 ) );
    CloseHandle( h );
    CloseHandle( h2 );
    h = OpenEventW( EVENT_ALL_ACCESS, FALSE, L"evrecycle-named" );
    say( "reopen after close", h != NULL );
    if (h) CloseHandle( h );

    /* a duplicate keeps the object: a new event must be a different object */
    h = CreateEventW( NULL, TRUE, FALSE, NULL );
    DuplicateHandle( GetCurrentProcess(), h, GetCurrentProcess(), &dup, 0, FALSE, DUPLICATE_SAME_ACCESS );
    CloseHandle( h );
    h = CreateEventW( NULL, TRUE, FALSE, NULL );
    SetEvent( dup );
    fprintf( out, "duplicated before the close:\n" );
    say( "new event wait", WaitForSingleObject( h, 0 ) );
    say( "duplicate wait", WaitForSingleObject( dup, 0 ) );
    CloseHandle( h );
    CloseHandle( dup );

    /* handle flags changed: not recycled, the flag sticks */
    h = CreateEventW( NULL, TRUE, FALSE, NULL );
    SetHandleInformation( h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT );
    GetHandleInformation( h, &flags );
    say( "flags set", flags );
    say( "close", CloseHandle( h ) );
    h = CreateEventW( NULL, TRUE, FALSE, NULL );
    GetHandleInformation( h, &flags );
    say( "next event flags", flags );
    CloseHandle( h );

    /* several at once */
    for (i = 0; i < 4; i++) many[i] = CreateEventW( NULL, i & 1, FALSE, NULL );
    SetEvent( many[2] );
    say( "wait any", WaitForMultipleObjects( 4, many, FALSE, 0 ) );
    say( "wait all", WaitForMultipleObjects( 4, many, TRUE, 0 ) );
    for (i = 0; i < 4; i++) CloseHandle( many[i] );

    /* an idle app's loop */
    for (i = 0, code = 0; i < 50; i++)
    {
        h = CreateEventA( NULL, TRUE, FALSE, NULL );
        if (WaitForSingleObject( h, 1 ) == WAIT_TIMEOUT) code++;
        CloseHandle( h );
    }
    fprintf( out, "loop: %lu of 50 timed out\n", code );

    th[0] = CreateThread( NULL, 0, looper, NULL, 0, NULL );
    th[1] = CreateThread( NULL, 0, looper, NULL, 0, NULL );
    WaitForMultipleObjects( 2, th, TRUE, 30000 );
    for (i = 0; i < 2; i++)
    {
        GetExitCodeThread( th[i], &code );
        fprintf( out, "thread %d: %lu of 400\n", i, code );
        CloseHandle( th[i] );
    }
    kept_by_read();
    kept_by_socket();
    fprintf( out, "== end\n" );
    fclose( out );
    return 0;
}
