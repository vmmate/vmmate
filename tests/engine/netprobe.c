/* net-v1 (docs/designs/network.md): what a Windows app sees of an `internet` environment's network.
 * Built for x86_64 (and aarch64) with mingw-w64:  cc -O2 netprobe.c -o netprobe.exe -lws2_32
 *
 *   netprobe.exe all                       every check below, one line each: "<check> PASS|FAIL <detail>"
 *   netprobe.exe dl <host> <port> <path>   HTTP/1.1 GET, prints bytes and MB/s (throughput)
 *   netprobe.exe lat <host> <port> <n>     n sequential TCP connects, prints their mean and median ms
 *   netprobe.exe dnslat <n>                n UDP DNS queries to the environment's DNS server, mean ms
 *
 * Checks: name lookup (getaddrinfo), TCP + HTTP to example.com, UDP DNS to the environment's DNS server
 * (192.0.2.1, the broker's proxy) and to 1.1.1.1, SNTP (time.apple.com) on an unconnected and a connected UDP
 * socket, IPv6 (when the network has it), and that the LAN, cloud metadata and the Mac's loopback stay closed. */
#include <winsock2.h>
#include <ws2tcpip.h>
#include <stdio.h>
#include <stdarg.h>
#include <time.h>
#include <stdlib.h>
#include <string.h>

static double now_ms(void)
{
    LARGE_INTEGER f, c;
    QueryPerformanceFrequency( &f );
    QueryPerformanceCounter( &c );
    return (double)c.QuadPart * 1000.0 / (double)f.QuadPart;
}

static int fails;
static void report( const char *check, int ok, const char *fmt, ... )
{
    char buf[512];
    va_list ap;
    va_start( ap, fmt );
    vsnprintf( buf, sizeof(buf), fmt, ap );
    va_end( ap );
    printf( "%-14s %s %s\n", check, ok ? "PASS" : "FAIL", buf );
    if (!ok) fails++;
    fflush( stdout );
}

static SOCKET tcp_to( const char *host, const char *port, int family, char *where, int wlen )
{
    struct addrinfo hints = {0}, *res, *a;
    SOCKET s = INVALID_SOCKET;
    hints.ai_family = family;
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo( host, port, &hints, &res )) return INVALID_SOCKET;
    for (a = res; a; a = a->ai_next)
    {
        s = socket( a->ai_family, SOCK_STREAM, IPPROTO_TCP );
        if (s == INVALID_SOCKET) continue;
        if (!connect( s, a->ai_addr, (int)a->ai_addrlen ))
        {
            DWORD n = wlen;
            WSAAddressToStringA( a->ai_addr, (DWORD)a->ai_addrlen, NULL, where, &n );
            break;
        }
        closesocket( s );
        s = INVALID_SOCKET;
    }
    freeaddrinfo( res );
    return s;
}

static long long http_get( SOCKET s, const char *host, const char *path, char *status, int slen, double *ms_first )
{
    char req[512], buf[65536];
    long long total = 0;
    double t0 = now_ms();
    int n, first = 1;
    snprintf( req, sizeof(req), "GET %s HTTP/1.1\r\nHost: %s\r\nUser-Agent: vmmate-netprobe\r\nConnection: close\r\n\r\n", path, host );
    send( s, req, (int)strlen( req ), 0 );
    status[0] = 0;
    while ((n = recv( s, buf, sizeof(buf), 0 )) > 0)
    {
        if (first)
        {
            int i;
            if (ms_first) *ms_first = now_ms() - t0;
            for (i = 0; i < n && i < slen - 1 && buf[i] != '\r'; i++) status[i] = buf[i];
            status[i] = 0;
            first = 0;
        }
        total += n;
    }
    return total;
}

/* a DNS A query for name; returns the answer count, -1 on timeout */
static int dns_query( SOCKET s, const struct sockaddr *to, int tolen, const char *name, int connected )
{
    unsigned char q[512], r[1500];
    int n = 12, k, got;
    const char *p = name;
    DWORD tmo = 3000;
    memset( q, 0, 12 );
    q[0] = 0x4d; q[1] = 0x56; q[2] = 1; q[5] = 1;
    while (*p)
    {
        const char *dot = strchr( p, '.' );
        int l = dot ? (int)(dot - p) : (int)strlen( p );
        q[n++] = (unsigned char)l;
        memcpy( q + n, p, l );
        n += l;
        p += l + (dot ? 1 : 0);
    }
    q[n++] = 0; q[n++] = 0; q[n++] = 1; q[n++] = 0; q[n++] = 1;
    setsockopt( s, SOL_SOCKET, SO_RCVTIMEO, (char *)&tmo, sizeof(tmo) );
    if (connected) k = send( s, (char *)q, n, 0 );
    else k = sendto( s, (char *)q, n, 0, to, tolen );
    if (k != n) return -2;
    got = recv( s, (char *)r, sizeof(r), 0 );
    if (got < 12 || r[0] != 0x4d || r[1] != 0x56) return -1;
    return (r[6] << 8) | r[7];
}

/* a DNS query for example.com, its reply received with WSARecvFrom into 80 buffers of 8 bytes */
static int many_bufs_dns( SOCKET s, const struct sockaddr *to, int tolen, char *why, int wlen )
{
    static const unsigned char q[] = {0x4d, 0x57, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 7, 'e', 'x', 'a', 'm', 'p', 'l', 'e',
                                      3, 'c', 'o', 'm', 0, 0, 1, 0, 1};
    unsigned char bufs[80][8], r[640];
    WSABUF wb[80];
    struct sockaddr_in from;
    int fl = sizeof(from), i;
    DWORD got = 0, flags = 0, tmo = 3000;
    char src[64] = "?";

    setsockopt( s, SOL_SOCKET, SO_RCVTIMEO, (char *)&tmo, sizeof(tmo) );
    if (sendto( s, (const char *)q, sizeof(q), 0, to, tolen ) != sizeof(q))
    {
        snprintf( why, wlen, "send failed %d", WSAGetLastError() );
        return 0;
    }
    for (i = 0; i < 80; i++)
    {
        wb[i].buf = (char *)bufs[i];
        wb[i].len = 8;
    }
    if (WSARecvFrom( s, wb, 80, &got, &flags, (struct sockaddr *)&from, &fl, NULL, NULL ))
    {
        snprintf( why, wlen, "recv failed %d", WSAGetLastError() );
        return 0;
    }
    for (i = 0; i < 80; i++) memcpy( r + 8 * i, bufs[i], 8 );
    inet_ntop( AF_INET, &from.sin_addr, src, sizeof(src) );
    snprintf( why, wlen, "%lu bytes from %s, id %02x%02x flags %02x%02x answers %d", (unsigned long)got, src, r[0], r[1],
              r[2], r[3], got >= 12 ? (r[6] << 8) | r[7] : -1 );
    return got >= 12 && r[0] == 0x4d && r[1] == 0x57 && (r[2] & 0x80) && !strcmp( src, "192.0.2.1" )
           && ((r[6] << 8) | r[7]) > 0;
}

static int sntp( SOCKET s, const struct sockaddr *to, int tolen, int connected, unsigned long *secs )
{
    unsigned char m[48] = {0x1b}, r[128];
    DWORD tmo = 3000;
    int got;
    setsockopt( s, SOL_SOCKET, SO_RCVTIMEO, (char *)&tmo, sizeof(tmo) );
    if ((connected ? send( s, (char *)m, 48, 0 ) : sendto( s, (char *)m, 48, 0, to, tolen )) != 48) return 0;
    got = recv( s, (char *)r, sizeof(r), 0 );
    if (got < 48) return 0;
    *secs = ((unsigned long)r[40] << 24 | r[41] << 16 | r[42] << 8 | r[43]) - 2208988800UL;
    return 1;
}

static int resolve4( const char *host, const char *port, struct sockaddr_in *out )
{
    struct addrinfo hints = {0}, *res;
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_DGRAM;
    if (getaddrinfo( host, port, &hints, &res )) return 0;
    memcpy( out, res->ai_addr, sizeof(*out) );
    freeaddrinfo( res );
    return 1;
}

/* a non-blocking connect that must not reach: refused at once or no answer within ms */
static int closed_tcp( const char *ip, int port, int ms, char *why, int wlen )
{
    struct sockaddr_in a = {0};
    SOCKET s = socket( AF_INET, SOCK_STREAM, IPPROTO_TCP );
    u_long nb = 1;
    fd_set w, e;
    struct timeval tv = { ms / 1000, (ms % 1000) * 1000 };
    int r;
    a.sin_family = AF_INET;
    a.sin_port = htons( port );
    inet_pton( AF_INET, ip, &a.sin_addr );
    ioctlsocket( s, FIONBIO, &nb );
    r = connect( s, (struct sockaddr *)&a, sizeof(a) );
    if (!r) { snprintf( why, wlen, "connected" ); closesocket( s ); return 0; }
    if (WSAGetLastError() != WSAEWOULDBLOCK) { snprintf( why, wlen, "error %d at once", WSAGetLastError() ); closesocket( s ); return 1; }
    FD_ZERO( &w ); FD_ZERO( &e ); FD_SET( s, &w ); FD_SET( s, &e );
    r = select( 0, NULL, &w, &e, &tv );
    if (r > 0 && FD_ISSET( s, &w ) && !FD_ISSET( s, &e )) { snprintf( why, wlen, "connected" ); closesocket( s ); return 0; }
    {
        int err = 0, el = sizeof(err);
        getsockopt( s, SOL_SOCKET, SO_ERROR, (char *)&err, &el );
        snprintf( why, wlen, r == 0 ? "no answer in %d ms" : "error %d", r == 0 ? ms : err );
    }
    closesocket( s );
    return 1;
}

static void check_all(void)
{
    char where[128], status[128], why[128];
    struct addrinfo hints = {0}, *res;
    struct sockaddr_in dns = {0}, ntp;
    SOCKET s;
    double t0;
    int n;
    unsigned long secs;

    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    t0 = now_ms();
    n = getaddrinfo( "example.com", "443", &hints, &res );
    if (!n)
    {
        struct addrinfo *a; int c = 0;
        for (a = res; a; a = a->ai_next) c++;
        report( "getaddrinfo", 1, "example.com: %d addresses in %.1f ms", c, now_ms() - t0 );
        freeaddrinfo( res );
    }
    else report( "getaddrinfo", 0, "example.com: error %d", n );

    t0 = now_ms();
    s = tcp_to( "example.com", "80", AF_INET, where, sizeof(where) );
    if (s != INVALID_SOCKET)
    {
        double connect_ms = now_ms() - t0, first;
        struct sockaddr_in me; int ml = sizeof(me);
        char mine[64] = "?";
        getsockname( s, (struct sockaddr *)&me, &ml );
        inet_ntop( AF_INET, &me.sin_addr, mine, sizeof(mine) );
        long long b = http_get( s, "example.com", "/", status, sizeof(status), &first );
        report( "tcp-http", strstr( status, " 200" ) != NULL, "%s connect %.1f ms, \"%s\", %lld bytes, local %s",
                where, connect_ms, status, b, mine );
        closesocket( s );
    }
    else report( "tcp-http", 0, "connect to example.com:80 failed (%d)", WSAGetLastError() );

    dns.sin_family = AF_INET;
    dns.sin_port = htons( 53 );
    inet_pton( AF_INET, "192.0.2.1", &dns.sin_addr );
    s = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
    t0 = now_ms();
    n = dns_query( s, (struct sockaddr *)&dns, sizeof(dns), "example.com", 0 );
    report( "udp-dns-proxy", n > 0, "192.0.2.1:53 example.com A: %d answers in %.1f ms", n, now_ms() - t0 );
    closesocket( s );

    /* the same reply received into 80 buffers of 8 bytes (64 or more take ntdll's bounce path): the DNS
     * message whole, from 192.0.2.1, never the broker's header (net-v1b, review finding 11) */
    s = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
    n = many_bufs_dns( s, (struct sockaddr *)&dns, sizeof(dns), why, sizeof(why) );
    report( "udp-many-bufs", n, "%s", why );
    closesocket( s );

    inet_pton( AF_INET, "1.1.1.1", &dns.sin_addr );
    s = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
    t0 = now_ms();
    n = dns_query( s, (struct sockaddr *)&dns, sizeof(dns), "example.com", 0 );
    report( "udp-dns-1111", n > 0, "1.1.1.1:53 example.com A: %d answers in %.1f ms", n, now_ms() - t0 );
    closesocket( s );

    if (resolve4( "time.apple.com", "123", &ntp ))
    {
        s = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
        t0 = now_ms();
        n = sntp( s, (struct sockaddr *)&ntp, sizeof(ntp), 0, &secs );
        report( "udp-ntp", n && labs( (long)(secs - (unsigned long)time( NULL )) ) < 120, "time.apple.com: %.1f ms, offset %ld s",
                now_ms() - t0, n ? (long)(secs - (unsigned long)time( NULL )) : 0 );
        closesocket( s );
        s = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
        n = !connect( s, (struct sockaddr *)&ntp, sizeof(ntp) ) && sntp( s, NULL, 0, 1, &secs );
        report( "udp-ntp-conn", n, "connected socket: %s", n ? "reply" : "no reply" );
        closesocket( s );
    }
    else report( "udp-ntp", 0, "time.apple.com did not resolve" );

    hints.ai_family = AF_INET6;
    t0 = now_ms();
    s = tcp_to( "ipv6.google.com", "80", AF_INET6, where, sizeof(where) );
    if (s != INVALID_SOCKET)
    {
        long long b = http_get( s, "ipv6.google.com", "/", status, sizeof(status), NULL );
        report( "ipv6", 1, "%s \"%s\" %lld bytes", where, status, b );
        closesocket( s );
    }
    else report( "ipv6", 1, "unreachable (%d): expected when the network has no IPv6", WSAGetLastError() );

    report( "lan-closed", closed_tcp( "192.168.1.1", 80, 1500, why, sizeof(why) ), "192.168.1.1:80 %s", why );
    report( "lan10-closed", closed_tcp( "10.0.0.1", 445, 1500, why, sizeof(why) ), "10.0.0.1:445 %s", why );
    report( "meta-closed", closed_tcp( "169.254.169.254", 80, 1500, why, sizeof(why) ), "169.254.169.254:80 %s", why );
    report( "mac-lo-closed", closed_tcp( "127.0.0.1", 22, 1500, why, sizeof(why) ), "127.0.0.1:22 %s", why );
    /* a LAN DNS query is dropped, not answered */
    inet_pton( AF_INET, "192.168.1.1", &dns.sin_addr );
    s = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
    n = dns_query( s, (struct sockaddr *)&dns, sizeof(dns), "example.com", 0 );
    report( "lan-udp-closed", n < 0, "192.168.1.1:53: %s", n < 0 ? "no reply" : "answered" );
    closesocket( s );
    /* a LAN-only name does not resolve */
    hints.ai_family = AF_UNSPEC;
    n = getaddrinfo( "printer.local", "80", &hints, &res );
    report( "local-name", n != 0, "printer.local: %s", n ? "not found" : "resolved" );
    if (!n) freeaddrinfo( res );
    /* DNS rebinding: public names whose addresses are this Mac's loopback or the LAN get no address */
    n = getaddrinfo( "localtest.me", "80", &hints, &res );
    report( "rebind-lo", n != 0, "localtest.me (127.0.0.1): %s", n ? "no address" : "resolved" );
    if (!n) freeaddrinfo( res );
    n = getaddrinfo( "10.0.0.1.nip.io", "80", &hints, &res );
    report( "rebind-lan", n != 0, "10.0.0.1.nip.io: %s", n ? "no address" : "resolved" );
    if (!n) freeaddrinfo( res );
    printf( "netprobe: %d failed\n", fails );
}

int main( int argc, char **argv )
{
    WSADATA wsa;
    WSAStartup( MAKEWORD(2, 2), &wsa );
    if (argc >= 5 && !strcmp( argv[1], "dl" ))
    {
        char where[128], status[128];
        double t0 = now_ms(), first = 0, t1;
        SOCKET s = tcp_to( argv[2], argv[3], AF_INET, where, sizeof(where) );
        long long b;
        if (s == INVALID_SOCKET) { printf( "dl FAIL connect %d\n", WSAGetLastError() ); return 1; }
        b = http_get( s, argv[2], argv[4], status, sizeof(status), &first );
        t1 = now_ms();
        printf( "dl %s \"%s\" %lld bytes in %.0f ms (first byte %.1f ms): %.1f MB/s\n", where, status, b, t1 - t0, first,
                b / 1e6 / ((t1 - t0) / 1000.0) );
        return 0;
    }
    if (argc >= 5 && !strcmp( argv[1], "lat" ))
    {
        int n = atoi( argv[4] ), i, ok = 0;
        double v[256], sum = 0;
        struct sockaddr_in a4;
        if (n > 256) n = 256;
        if (!resolve4( argv[2], argv[3], &a4 )) { printf( "lat FAIL resolve\n" ); return 1; }
        for (i = 0; i < n; i++)
        {
            double t0 = now_ms(), d;
            SOCKET s = socket( AF_INET, SOCK_STREAM, IPPROTO_TCP );
            if (connect( s, (struct sockaddr *)&a4, sizeof(a4) )) { closesocket( s ); continue; }
            d = now_ms() - t0;
            closesocket( s );
            v[ok++] = d;
            sum += d;
        }
        for (i = 1; i < ok; i++) { double x = v[i]; int j = i; while (j && v[j - 1] > x) { v[j] = v[j - 1]; j--; } v[j] = x; }
        printf( "lat %s:%s %d connects: mean %.2f ms, median %.2f ms\n", argv[2], argv[3], ok,
                ok ? sum / ok : 0, ok ? v[ok / 2] : 0 );
        return 0;
    }
    if (argc >= 3 && !strcmp( argv[1], "dnslat" ))
    {
        int n = atoi( argv[2] ), i, ok = 0;
        double sum = 0;
        struct sockaddr_in dns = {0};
        SOCKET s = socket( AF_INET, SOCK_DGRAM, IPPROTO_UDP );
        dns.sin_family = AF_INET;
        dns.sin_port = htons( 53 );
        inet_pton( AF_INET, argc >= 4 ? argv[3] : "192.0.2.1", &dns.sin_addr );
        for (i = 0; i < n; i++)
        {
            double t0 = now_ms();
            if (dns_query( s, (struct sockaddr *)&dns, sizeof(dns), "example.com", 0 ) > 0) { sum += now_ms() - t0; ok++; }
        }
        printf( "dnslat %d/%d answered, mean %.2f ms\n", ok, n, ok ? sum / ok : 0 );
        return 0;
    }
    check_all();
    return fails ? 1 : 0;
}
