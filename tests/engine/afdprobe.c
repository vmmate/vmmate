/* afdfast (docs/designs/inproc-msgqueue-afd.md §4b; crates/vmmate-nt src/net/afd.rs): what a Windows app sees of
 * Winsock receive semantics around the in-process non-blocking recv. Loopback only (no network needed).
 * Built for x86_64, i686 and aarch64 with llvm-mingw:  <arch>-w64-mingw32-clang -O2 afdprobe.c -o afdprobe.exe -lws2_32
 *
 *   afdprobe.exe all        every case, one line each: "<case> PASS|FAIL <detail>" (the detail is deterministic,
 *                           so the outputs of the switch off and on compare with diff)
 *   afdprobe.exe bench <n>  n empty recv() calls on a non-blocking UDP socket, prints ns per call
 *
 * The cases cover the states the server's fast word must turn slow (blocking again, event selection, a queued
 * overlapped read, a concurrent poll, shutdown, reset), the reconciliation of FD_READ after fast reads, and a
 * closed handle value reused by a new socket (a stale slot must never make a blocking socket answer
 * WSAEWOULDBLOCK). Exit status: the number of failed cases. */
#include <winsock2.h>
#include <ws2tcpip.h>
#include <stdio.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>

static int fails;
static void report( const char *check, int ok, const char *fmt, ... )
{
    char buf[512];
    va_list ap;
    va_start( ap, fmt );
    vsnprintf( buf, sizeof(buf), fmt, ap );
    va_end( ap );
    printf( "%-26s %s %s\n", check, ok ? "PASS" : "FAIL", buf );
    if (!ok) fails++;
    fflush( stdout );
}

static void set_nb( SOCKET s, u_long on ) { ioctlsocket( s, FIONBIO, &on ); }

/* A bound loopback UDP socket and its address. */
static SOCKET udp_bound( struct sockaddr_in *addr )
{
    int len = sizeof(*addr);
    SOCKET s = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
    memset( addr, 0, sizeof(*addr) );
    addr->sin_family = AF_INET;
    addr->sin_addr.s_addr = htonl( INADDR_LOOPBACK );
    bind( s, (struct sockaddr *)addr, sizeof(*addr) );
    getsockname( s, (struct sockaddr *)addr, &len );
    return s;
}

/* A connected loopback TCP pair. */
static int tcp_pair( SOCKET *a, SOCKET *b )
{
    struct sockaddr_in addr = {0};
    int len = sizeof(addr);
    SOCKET l = socket( AF_INET, SOCK_STREAM, IPPROTO_TCP );
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl( INADDR_LOOPBACK );
    if (bind( l, (struct sockaddr *)&addr, sizeof(addr) ) || listen( l, 1 )) { closesocket( l ); return 0; }
    getsockname( l, (struct sockaddr *)&addr, &len );
    *a = socket( AF_INET, SOCK_STREAM, IPPROTO_TCP );
    if (connect( *a, (struct sockaddr *)&addr, sizeof(addr) )) { closesocket( l ); closesocket( *a ); return 0; }
    *b = accept( l, NULL, NULL );
    closesocket( l );
    return *b != INVALID_SOCKET;
}

static int recv_err( SOCKET s, char *buf, int len, int flags, int *got )
{
    *got = recv( s, buf, len, flags );
    return *got < 0 ? WSAGetLastError() : 0;
}

/* Empty non-blocking recvs answer WSAEWOULDBLOCK; 200 datagrams then arrive whole and in order. */
static void udp_nonblock_storm(void)
{
    struct sockaddr_in a;
    SOCKET s = udp_bound( &a ), t = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
    char buf[64];
    int i, got, err, wb = 0, ok = 0, empty_after = 0;

    set_nb( s, 1 );
    for (i = 0; i < 2000; i++) if (recv_err( s, buf, sizeof(buf), 0, &got ) == WSAEWOULDBLOCK) wb++;
    for (i = 0; i < 200; i++)
    {
        int v = i * 7 + 1;
        sendto( t, (char *)&v, sizeof(v), 0, (struct sockaddr *)&a, sizeof(a) );
    }
    Sleep( 50 );
    for (i = 0; i < 200; i++)
    {
        int tries = 0;
        while ((err = recv_err( s, buf, sizeof(buf), 0, &got )) == WSAEWOULDBLOCK && tries++ < 100) Sleep( 1 );
        if (!err && got == 4 && *(int *)buf == i * 7 + 1) ok++;
    }
    for (i = 0; i < 100; i++) if (recv_err( s, buf, sizeof(buf), 0, &got ) == WSAEWOULDBLOCK) empty_after++;
    report( "udp-nonblock-storm", wb == 2000 && ok == 200 && empty_after == 100,
            "wouldblock %d/2000, in order %d/200, empty after %d/100", wb, ok, empty_after );
    closesocket( s );
    closesocket( t );
}

/* After fast reads, WSAEventSelect(FD_READ) must signal on the next datagram, and again on the one after a recv
 * (the server re-arms FD_READ only once it knows the read happened: the reconciliation counter). */
static void udp_evsel_after_fast(void)
{
    struct sockaddr_in a;
    SOCKET s = udp_bound( &a ), t = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
    WSAEVENT ev = WSACreateEvent();
    WSANETWORKEVENTS ne;
    char buf[64];
    int i, got, err, rounds = 0, fd_read = 0;

    set_nb( s, 1 );
    for (i = 0; i < 50; i++) recv_err( s, buf, sizeof(buf), 0, &got );
    /* fast reads of real data before the selection too */
    for (i = 0; i < 3; i++) sendto( t, "x", 1, 0, (struct sockaddr *)&a, sizeof(a) );
    Sleep( 30 );
    for (i = 0; i < 10; i++) recv_err( s, buf, sizeof(buf), 0, &got );
    WSAEventSelect( s, ev, FD_READ );
    for (i = 0; i < 5; i++)
    {
        DWORD w;
        sendto( t, "y", 1, 0, (struct sockaddr *)&a, sizeof(a) );
        w = WaitForSingleObject( ev, 2000 );
        if (w == WAIT_OBJECT_0 && !WSAEnumNetworkEvents( s, ev, &ne ) && (ne.lNetworkEvents & FD_READ)) fd_read++;
        err = recv_err( s, buf, sizeof(buf), 0, &got );
        if (!err && got == 1 && buf[0] == 'y') rounds++;
    }
    err = recv_err( s, buf, sizeof(buf), 0, &got );
    report( "udp-evsel-after-fast", fd_read == 5 && rounds == 5 && err == WSAEWOULDBLOCK,
            "fd_read %d/5, read %d/5, then %d", fd_read, rounds, err );
    WSAEventSelect( s, NULL, 0 );
    set_nb( s, 1 );
    closesocket( s );
    closesocket( t );
    WSACloseEvent( ev );
}

/* Fast reads, then FIONBIO 0: a recv must block until data arrives (SO_RCVTIMEO 300 ms: WSAETIMEDOUT). */
static void blocking_again(void)
{
    struct sockaddr_in a;
    SOCKET s = udp_bound( &a );
    char buf[16];
    DWORD tmo = 300, t0;
    int i, got, err, waited;

    set_nb( s, 1 );
    for (i = 0; i < 20; i++) recv_err( s, buf, sizeof(buf), 0, &got );
    set_nb( s, 0 );
    setsockopt( s, SOL_SOCKET, SO_RCVTIMEO, (char *)&tmo, sizeof(tmo) );
    t0 = GetTickCount();
    err = recv_err( s, buf, sizeof(buf), 0, &got );
    waited = GetTickCount() - t0 >= 200;
    report( "udp-blocking-again", err == WSAETIMEDOUT && waited, "err %d, waited %s", err, waited ? "yes" : "no" );
    closesocket( s );
}

/* A closed socket's handle value reused by a new blocking socket: its recv must block, not answer WSAEWOULDBLOCK
 * through the old socket's slot. */
static void handle_reuse(void)
{
    struct sockaddr_in a;
    int i, reused = 0, ok = 0, got, err;
    char buf[16];

    for (i = 0; i < 8; i++)
    {
        SOCKET s = udp_bound( &a ), n;
        DWORD tmo = 100;
        int j;
        set_nb( s, 1 );
        for (j = 0; j < 5; j++) recv_err( s, buf, sizeof(buf), 0, &got );
        closesocket( s );
        n = udp_bound( &a );
        if (n == s) reused++;
        setsockopt( n, SOL_SOCKET, SO_RCVTIMEO, (char *)&tmo, sizeof(tmo) );
        err = recv_err( n, buf, sizeof(buf), 0, &got );
        if (err == WSAETIMEDOUT) ok++;
        closesocket( n );
    }
    report( "handle-reuse-blocking", ok == 8, "timed out %d/8 (handle value reused %s)", ok, reused ? "yes" : "no" );
}

/* An overlapped WSARecv on a non-blocking socket queues on the server (never fast) and completes on data. */
static void overlapped_on_nonblocking(void)
{
    struct sockaddr_in a;
    SOCKET s = WSASocketW( AF_INET, SOCK_DGRAM, IPPROTO_UDP, NULL, 0, WSA_FLAG_OVERLAPPED ), t;
    WSAOVERLAPPED ov = {0};
    WSABUF wb;
    char buf[16], b2[16];
    DWORD n = 0, fl = 0;
    int r, err, got, len = sizeof(a), r2;

    memset( &a, 0, sizeof(a) );
    a.sin_family = AF_INET;
    a.sin_addr.s_addr = htonl( INADDR_LOOPBACK );
    bind( s, (struct sockaddr *)&a, sizeof(a) );
    getsockname( s, (struct sockaddr *)&a, &len );
    set_nb( s, 1 );
    for (r = 0; r < 10; r++) recv_err( s, buf, sizeof(buf), 0, &got );
    ov.hEvent = WSACreateEvent();
    wb.buf = buf;
    wb.len = sizeof(buf);
    r = WSARecv( s, &wb, 1, &n, &fl, &ov, NULL );
    err = r ? WSAGetLastError() : 0;
    /* while it is queued a plain recv must not steal the datagram through a fast path */
    r2 = recv_err( s, b2, sizeof(b2), 0, &got );
    t = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
    sendto( t, "ovl", 3, 0, (struct sockaddr *)&a, sizeof(a) );
    r = WSAGetOverlappedResult( s, &ov, &n, TRUE, &fl );
    report( "overlapped-on-nonblocking", err == WSA_IO_PENDING && r2 == WSAEWOULDBLOCK && r && n == 3 &&
            !memcmp( buf, "ovl", 3 ), "pending %d, recv while queued %d, result %d n %lu", err, r2, r, n );
    WSACloseEvent( ov.hEvent );
    closesocket( s );
    closesocket( t );
}

/* MSG_PEEK, a short buffer (WSAEMSGSIZE, truncated) and recvfrom's source address on the fast path. */
static void peek_trunc_from(void)
{
    struct sockaddr_in a, from, ta;
    SOCKET s = udp_bound( &a ), t = udp_bound( &ta );
    char buf[64];
    int got, err, flen = sizeof(from), ok_peek, ok_trunc, ok_from;

    set_nb( s, 1 );
    recv_err( s, buf, sizeof(buf), 0, &got );
    sendto( t, "peekdata", 8, 0, (struct sockaddr *)&a, sizeof(a) );
    sendto( t, "0123456789", 10, 0, (struct sockaddr *)&a, sizeof(a) );
    sendto( t, "from", 4, 0, (struct sockaddr *)&a, sizeof(a) );
    Sleep( 30 );
    err = recv_err( s, buf, sizeof(buf), MSG_PEEK, &got );
    ok_peek = !err && got == 8;
    err = recv_err( s, buf, sizeof(buf), 0, &got );
    ok_peek = ok_peek && !err && got == 8 && !memcmp( buf, "peekdata", 8 );
    err = recv_err( s, buf, 4, 0, &got );
    ok_trunc = err == WSAEMSGSIZE && !memcmp( buf, "0123", 4 );
    got = recvfrom( s, buf, sizeof(buf), 0, (struct sockaddr *)&from, &flen );
    ok_from = got == 4 && from.sin_port == ta.sin_port && from.sin_addr.s_addr == htonl( INADDR_LOOPBACK );
    report( "udp-peek-trunc-from", ok_peek && ok_trunc && ok_from, "peek %d, truncated %d (err %d), from %d",
            ok_peek, ok_trunc, err, ok_from );
    closesocket( s );
    closesocket( t );
}

/* Non-blocking TCP: WSAEWOULDBLOCK, data, then the peer's shutdown (0) and further recvs (0). */
static void tcp_nonblock(void)
{
    SOCKET a, b;
    char buf[64];
    int got, err, e1, e2, n = 0, z1, z2;

    if (!tcp_pair( &a, &b )) { report( "tcp-nonblock", 0, "no loopback pair" ); return; }
    set_nb( a, 1 );
    e1 = recv_err( a, buf, sizeof(buf), 0, &got );
    send( b, "hello", 5, 0 );
    while ((err = recv_err( a, buf, sizeof(buf), 0, &got )) == WSAEWOULDBLOCK && n++ < 200) Sleep( 1 );
    e2 = err == 0 && got == 5 && !memcmp( buf, "hello", 5 );
    shutdown( b, SD_SEND );
    n = 0;
    while ((err = recv_err( a, buf, sizeof(buf), 0, &got )) == WSAEWOULDBLOCK && n++ < 200) Sleep( 1 );
    z1 = !err && got == 0;
    err = recv_err( a, buf, sizeof(buf), 0, &got );
    z2 = !err && got == 0;
    report( "tcp-nonblock", e1 == WSAEWOULDBLOCK && e2 && z1 && z2, "empty %d, data %d, eof %d, eof again %d",
            e1, e2, z1, z2 );
    closesocket( a );
    closesocket( b );
}

/* Non-blocking TCP after the peer resets the connection: WSAECONNRESET. */
static void tcp_reset(void)
{
    SOCKET a, b;
    struct linger lg = { 1, 0 };
    char buf[16];
    int got, err, n = 0;

    if (!tcp_pair( &a, &b )) { report( "tcp-reset", 0, "no loopback pair" ); return; }
    set_nb( a, 1 );
    recv_err( a, buf, sizeof(buf), 0, &got );
    setsockopt( b, SOL_SOCKET, SO_LINGER, (char *)&lg, sizeof(lg) );
    closesocket( b );
    while ((err = recv_err( a, buf, sizeof(buf), 0, &got )) == WSAEWOULDBLOCK && n++ < 200) Sleep( 1 );
    report( "tcp-reset", err == WSAECONNRESET, "err %d", err );
    closesocket( a );
}

/* recv after our own shutdown(SD_RECEIVE): an error, never data or WSAEWOULDBLOCK. */
static void udp_shutdown_recv(void)
{
    struct sockaddr_in a;
    SOCKET s = udp_bound( &a ), t = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
    char buf[16];
    int got, err, conn;

    conn = !connect( t, (struct sockaddr *)&a, sizeof(a) );
    set_nb( s, 1 );
    recv_err( s, buf, sizeof(buf), 0, &got );
    connect( s, (struct sockaddr *)&a, sizeof(a) );
    shutdown( s, SD_RECEIVE );
    err = recv_err( s, buf, sizeof(buf), 0, &got );
    report( "udp-shutdown-recv", conn && err == WSAESHUTDOWN, "err %d", err );
    closesocket( s );
    closesocket( t );
}

/* select() + non-blocking recv in one thread while another sends 500 datagrams: every one arrives. */
struct sender { struct sockaddr_in to; int n; };
static DWORD WINAPI send_thread( void *arg )
{
    struct sender *sd = arg;
    SOCKET t = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
    int i;
    for (i = 0; i < sd->n; i++)
    {
        sendto( t, (char *)&i, sizeof(i), 0, (struct sockaddr *)&sd->to, sizeof(sd->to) );
        if (!(i % 50)) Sleep( 1 );
    }
    closesocket( t );
    return 0;
}

static void select_recv_two_threads(void)
{
    struct sender sd;
    SOCKET s = udp_bound( &sd.to );
    int rcvbuf = 1 << 20, got, err, count = 0, sum = 0, idle = 0, i, want_sum = 0;
    char buf[16];
    HANDLE th;

    setsockopt( s, SOL_SOCKET, SO_RCVBUF, (char *)&rcvbuf, sizeof(rcvbuf) );
    set_nb( s, 1 );
    sd.n = 500;
    for (i = 0; i < sd.n; i++) want_sum += i;
    th = CreateThread( NULL, 0, send_thread, &sd, 0, NULL );
    while (count < sd.n && idle < 40)
    {
        fd_set rd;
        struct timeval tv = { 0, 50000 };
        FD_ZERO( &rd );
        FD_SET( s, &rd );
        if (select( 0, &rd, NULL, NULL, &tv ) <= 0) { idle++; continue; }
        while (!(err = recv_err( s, buf, sizeof(buf), 0, &got )) && got == 4) { count++; sum += *(int *)buf; }
    }
    WaitForSingleObject( th, 5000 );
    CloseHandle( th );
    report( "udp-select-recv-2threads", count == sd.n && sum == want_sum, "received %d/%d", count, sd.n );
    closesocket( s );
}

/* A WSAPoll on the socket from another thread while this one does non-blocking recvs: the poll still wakes on a
 * datagram and the datagram is read exactly once. */
struct poller { SOCKET s; int revents, ret; };
static DWORD WINAPI poll_thread( void *arg )
{
    struct poller *p = arg;
    WSAPOLLFD fd = { p->s, POLLRDNORM, 0 };
    p->ret = WSAPoll( &fd, 1, 3000 );
    p->revents = fd.revents;
    return 0;
}

static void poll_concurrent(void)
{
    struct sockaddr_in a;
    struct poller p;
    SOCKET s = udp_bound( &a ), t = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
    char buf[16];
    HANDLE th;
    int i, got, err, e0 = 0, n = 0;

    set_nb( s, 1 );
    p.s = s;
    th = CreateThread( NULL, 0, poll_thread, &p, 0, NULL );
    Sleep( 50 );
    for (i = 0; i < 20; i++) if (recv_err( s, buf, sizeof(buf), 0, &got ) == WSAEWOULDBLOCK) e0++;
    sendto( t, "p", 1, 0, (struct sockaddr *)&a, sizeof(a) );
    WaitForSingleObject( th, 5000 );
    CloseHandle( th );
    while ((err = recv_err( s, buf, sizeof(buf), 0, &got )) == WSAEWOULDBLOCK && n++ < 100) Sleep( 1 );
    report( "poll-concurrent", e0 == 20 && p.ret == 1 && (p.revents & POLLRDNORM) && !err && got == 1,
            "wouldblock %d/20, poll %d revents %s, read %d", e0, p.ret, (p.revents & POLLRDNORM) ? "rd" : "-", err );
    closesocket( s );
    closesocket( t );
}

/* A duplicated socket handle (DuplicateHandle) reads the same socket: both non-blocking, both see the data. */
static void dup_handle(void)
{
    struct sockaddr_in a;
    SOCKET s = udp_bound( &a ), t = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
    HANDLE d = NULL;
    char buf[16];
    int got, err1, err2, n = 0;

    set_nb( s, 1 );
    recv_err( s, buf, sizeof(buf), 0, &got );
    DuplicateHandle( GetCurrentProcess(), (HANDLE)s, GetCurrentProcess(), &d, 0, FALSE, DUPLICATE_SAME_ACCESS );
    err1 = recv_err( (SOCKET)d, buf, sizeof(buf), 0, &got );
    sendto( t, "d", 1, 0, (struct sockaddr *)&a, sizeof(a) );
    while ((err2 = recv_err( (SOCKET)d, buf, sizeof(buf), 0, &got )) == WSAEWOULDBLOCK && n++ < 100) Sleep( 1 );
    report( "dup-handle", d && err1 == WSAEWOULDBLOCK && !err2 && got == 1, "empty %d, data %d", err1, err2 );
    CloseHandle( d );
    closesocket( s );
    closesocket( t );
}

/* ws2_32:sock test_write_events: the event-selected writer fills the stream, the non-blocking reader drains it with
 * recv until WSAEWOULDBLOCK; the writer must then get FD_WRITE within 200 ms. 10 rounds. */
static void tcp_fdwrite_after_drain(void)
{
    static char big[1 << 20];
    int round, ok = 0, got, err;

    for (round = 0; round < 10; round++)
    {
        SOCKET c, s;
        WSAEVENT ev = WSACreateEvent();
        WSANETWORKEVENTS ne;
        int n;

        if (!tcp_pair( &c, &s )) { report( "tcp-fdwrite-after-drain", 0, "no loopback pair" ); return; }
        set_nb( c, 1 );
        WSAEventSelect( s, ev, FD_READ | FD_WRITE | FD_CLOSE );
        WaitForSingleObject( ev, 200 );
        WSAEnumNetworkEvents( s, ev, &ne );
        while ((n = send( s, big, sizeof(big), 0 )) > 0) ;
        while ((err = recv_err( c, big, sizeof(big), 0, &got )) == 0 && got > 0) ;
        if (WaitForSingleObject( ev, 200 ) == WAIT_OBJECT_0 && !WSAEnumNetworkEvents( s, ev, &ne ) &&
            (ne.lNetworkEvents & FD_WRITE)) ok++;
        WSAEventSelect( s, NULL, 0 );
        closesocket( c );
        closesocket( s );
        WSACloseEvent( ev );
    }
    report( "tcp-fdwrite-after-drain", ok == 10, "FD_WRITE %d/10", ok );
}

static void check_all(void)
{
    udp_nonblock_storm();
    udp_evsel_after_fast();
    blocking_again();
    handle_reuse();
    overlapped_on_nonblocking();
    peek_trunc_from();
    tcp_nonblock();
    tcp_reset();
    udp_shutdown_recv();
    select_recv_two_threads();
    poll_concurrent();
    dup_handle();
    tcp_fdwrite_after_drain();
}

int main( int argc, char **argv )
{
    WSADATA wsa;
    SetErrorMode( SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX );
    WSAStartup( MAKEWORD(2, 2), &wsa );
    if (argc >= 3 && !strcmp( argv[1], "one" ) && !strcmp( argv[2], "fdwrite" ))
    {
        tcp_fdwrite_after_drain();
        return fails;
    }
    if (argc >= 3 && !strcmp( argv[1], "bench" ))
    {
        struct sockaddr_in a;
        SOCKET s = udp_bound( &a );
        LARGE_INTEGER f, c0, c1;
        int n = atoi( argv[2] ), i, got, wb = 0;
        char buf[64];
        set_nb( s, 1 );
        for (i = 0; i < 100; i++) recv_err( s, buf, sizeof(buf), 0, &got );
        QueryPerformanceFrequency( &f );
        QueryPerformanceCounter( &c0 );
        for (i = 0; i < n; i++) if (recv_err( s, buf, sizeof(buf), 0, &got ) == WSAEWOULDBLOCK) wb++;
        QueryPerformanceCounter( &c1 );
        printf( "bench empty-recv %d calls (%d wouldblock): %.0f ns per call\n", n, wb,
                (double)(c1.QuadPart - c0.QuadPart) * 1e9 / (double)f.QuadPart / (n ? n : 1) );
        closesocket( s );
        return 0;
    }
    check_all();
    printf( "afdprobe done, %d failed\n", fails );
    return fails;
}
