/*
 * Engine probe `mcast6` (engine patch 0160): IPv6 multicast membership on macOS. Wine handled
 * IPV6_ADD_MEMBERSHIP / IPV6_DROP_MEMBERSHIP only under their Linux names, so on macOS both failed with
 * WSAEOPNOTSUPP (10045): Steam's LAN discovery fell back to IPv4 and Chromium's mDNS listener (steamwebhelper)
 * failed at every Steam start ("Unknown error 10045 mapped to net::ERR_FAILED").
 *
 *   mcast6.exe <report>   a dual-stack UDP socket bound to [::]:0 joins and leaves ff02::fb (Chromium's and
 *                         Steam's sequence: IPV6_V6ONLY 0, bind, IPV6_ADD_MEMBERSHIP, later IPV6_DROP_MEMBERSHIP),
 *                         then an IPv4 socket joins 224.0.0.251 (IP_ADD_MEMBERSHIP, which worked before); every
 *                         call must succeed. Writes "mcast6 ok" (exit 0) or FAIL lines (exit 1) to <report>.
 *
 * Run only in the environment's loopback namespace (VMMATE_NETNS=1 or the controller's sandbox): a host socket
 * would send a real MLD/IGMP report on the Mac's network.
 *
 * Build: <mingw>-clang -O1 mcast6.c -lws2_32
 */
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <stdio.h>
#include <string.h>

static FILE *rep;
static int failed;

static void check(int ok, const char *what)
{
    if (!ok)
    {
        fprintf(rep, "FAIL %s: error %d\n", what, WSAGetLastError());
        failed = 1;
    }
    else
        fprintf(rep, "ok %s\n", what);
}

/* Fail closed before any socket exists: only a process the loopback namespace is on for (VMMATE_NETNS=1, set by
 * the controller for every environment and by the probe for its unsandboxed leg) may join, so no MLD/IGMP report can
 * reach the Mac's network from a host socket. (A namespace socket bound to the wildcard reads back as the wildcard,
 * so its name cannot tell.) This checks this process's environment, not the wineserver's mode: engine-probes.py
 * stops any server (wineserver -k) before each leg, so the server it starts has the same setting. */
static int namespace_on(void)
{
    char v[8] = "";
    DWORD n = GetEnvironmentVariableA("VMMATE_NETNS", v, sizeof(v));

    return n == 1 && v[0] == '1';
}

int main(int argc, char **argv)
{
    WSADATA wsa;
    SOCKET s6, s4;
    struct sockaddr_in6 a6;
    struct sockaddr_in a4;
    struct ipv6_mreq m6;
    struct ip_mreq m4;
    int off = 0;

    if (argc < 2 || !(rep = fopen(argv[1], "w"))) return 2;
    if (WSAStartup(MAKEWORD(2, 2), &wsa)) return 2;
    if (!namespace_on())
    {
        fprintf(rep, "FAIL VMMATE_NETNS is not 1 (host sockets): nothing joined\n");
        fclose(rep);
        return 1;
    }

    s6 = socket(AF_INET6, SOCK_DGRAM, IPPROTO_UDP);
    check(s6 != INVALID_SOCKET, "socket(AF_INET6, SOCK_DGRAM)");
    check(!setsockopt(s6, IPPROTO_IPV6, IPV6_V6ONLY, (char *)&off, sizeof(off)), "IPV6_V6ONLY 0");
    memset(&a6, 0, sizeof(a6));
    a6.sin6_family = AF_INET6;
    a6.sin6_addr = in6addr_any;
    check(!bind(s6, (struct sockaddr *)&a6, sizeof(a6)), "bind [::]:0");
    memset(&m6, 0, sizeof(m6));
    inet_pton(AF_INET6, "ff02::fb", &m6.ipv6mr_multiaddr);
    m6.ipv6mr_interface = 0;
    check(!setsockopt(s6, IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP, (char *)&m6, sizeof(m6)), "IPV6_ADD_MEMBERSHIP ff02::fb");
    check(!setsockopt(s6, IPPROTO_IPV6, IPV6_DROP_MEMBERSHIP, (char *)&m6, sizeof(m6)), "IPV6_DROP_MEMBERSHIP ff02::fb");
    closesocket(s6);

    s4 = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    check(s4 != INVALID_SOCKET, "socket(AF_INET, SOCK_DGRAM)");
    memset(&a4, 0, sizeof(a4));
    a4.sin_family = AF_INET;
    check(!bind(s4, (struct sockaddr *)&a4, sizeof(a4)), "bind 0.0.0.0:0");
    memset(&m4, 0, sizeof(m4));
    inet_pton(AF_INET, "224.0.0.251", &m4.imr_multiaddr);
    check(!setsockopt(s4, IPPROTO_IP, IP_ADD_MEMBERSHIP, (char *)&m4, sizeof(m4)), "IP_ADD_MEMBERSHIP 224.0.0.251");
    closesocket(s4);

    fprintf(rep, failed ? "mcast6 FAIL\n" : "mcast6 ok\n");
    fclose(rep);
    WSACleanup();
    return failed;
}
