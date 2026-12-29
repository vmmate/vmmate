/* hostleak: what a Windows program can learn about the machine's name and network (Windows apps
 * see nothing of the Mac unless granted). Prints one "kind value" line per name or address it finds through every
 * documented route; engine-probes.py compares them with the Mac's own host name, interface names and addresses and
 * DNS servers, which must never appear. Exit 0 always (the Mac side decides). */
#include <winsock2.h>
#include <ws2tcpip.h>
#include <iphlpapi.h>
#include <icmpapi.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void print_sockaddr(const char *kind, const struct sockaddr *sa)
{
    char buf[INET6_ADDRSTRLEN] = "";
    if (!sa) return;
    if (sa->sa_family == AF_INET) inet_ntop(AF_INET, &((const struct sockaddr_in *)sa)->sin_addr, buf, sizeof(buf));
    else if (sa->sa_family == AF_INET6) inet_ntop(AF_INET6, &((const struct sockaddr_in6 *)sa)->sin6_addr, buf, sizeof(buf));
    if (buf[0]) printf("%s %s\n", kind, buf);
}

/* every connection the TCP table lists, both ends (an egress environment's proxied socket is a host TCP socket) */
static void print_tcp_table(void)
{
    MIB_TCPTABLE *t;
    ULONG len = 0;
    DWORD i;

    if (GetTcpTable(NULL, &len, FALSE) != ERROR_INSUFFICIENT_BUFFER || !(t = malloc(len)) || GetTcpTable(t, &len, FALSE))
        return;
    for (i = 0; i < t->dwNumEntries; i++)
    {
        struct sockaddr_in sin = { .sin_family = AF_INET };
        sin.sin_addr.s_addr = t->table[i].dwLocalAddr;
        print_sockaddr("tcptable_local", (struct sockaddr *)&sin);
        sin.sin_addr.s_addr = t->table[i].dwRemoteAddr;
        print_sockaddr("tcptable_remote", (struct sockaddr *)&sin);
    }
    free(t);
}

int main(int argc, char **argv)
{
    static const COMPUTER_NAME_FORMAT kinds[] = { ComputerNameNetBIOS, ComputerNameDnsHostname, ComputerNameDnsDomain,
        ComputerNameDnsFullyQualified, ComputerNamePhysicalNetBIOS, ComputerNamePhysicalDnsHostname,
        ComputerNamePhysicalDnsDomain, ComputerNamePhysicalDnsFullyQualified };
    char name[512];
    DWORD size, i;
    WSADATA wsa;
    ULONG len = 0;
    IP_ADAPTER_ADDRESSES *aa, *a;
    FIXED_INFO *fi;
    SOCKET s, conn = INVALID_SOCKET;
    INTERFACE_INFO ifs[32];
    struct addrinfo *res, *r, hints = {0};

    WSAStartup(MAKEWORD(2, 2), &wsa);
    /* hostleak.exe <host> <port>: a TCP connection made first and kept open while everything else is read (in an
     * egress environment, to an allowed host: the proxy's connected host socket replaces the namespace one, so its
     * local name and the TCP table must not show the Mac's address either; board-fix5, 2026-10-21) */
    if (argc > 2)
    {
        struct addrinfo th = {0}, *tr;
        th.ai_family = AF_INET;
        th.ai_socktype = SOCK_STREAM;
        int gai = getaddrinfo(argv[1], argv[2], &th, &tr);
        if (!gai)
        {
            conn = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
            if (conn != INVALID_SOCKET && !connect(conn, tr->ai_addr, (int)tr->ai_addrlen))
            {
                struct sockaddr_storage ss;
                int sl = sizeof(ss);
                printf("tcp_connected %s\n", argv[1]);
                if (!getsockname(conn, (struct sockaddr *)&ss, &sl)) print_sockaddr("tcp_local", (struct sockaddr *)&ss);
                sl = sizeof(ss);
                if (!getpeername(conn, (struct sockaddr *)&ss, &sl)) print_sockaddr("tcp_peer", (struct sockaddr *)&ss);
            }
            else printf("tcp_connect_failed %d\n", WSAGetLastError());
            freeaddrinfo(tr);
        }
        else printf("tcp_resolve_failed %d\n", gai);
    }
    print_tcp_table();
    if (!gethostname(name, sizeof(name))) printf("gethostname %s\n", name);
    for (i = 0; i < ARRAYSIZE(kinds); i++)
    {
        size = sizeof(name);
        if (GetComputerNameExA(kinds[i], name, &size) && name[0]) printf("computername %s\n", name);
    }
    size = sizeof(name);
    if (GetEnvironmentVariableA("USERDOMAIN", name, sizeof(name)) && name[0]) printf("userdomain %s\n", name);
    if (GetEnvironmentVariableA("COMPUTERNAME", name, sizeof(name)) && name[0]) printf("envcomputername %s\n", name);

    GetAdaptersAddresses(AF_UNSPEC, GAA_FLAG_INCLUDE_GATEWAYS, NULL, NULL, &len);
    if ((aa = malloc(len)) && !GetAdaptersAddresses(AF_UNSPEC, GAA_FLAG_INCLUDE_GATEWAYS, NULL, aa, &len))
    {
        for (a = aa; a; a = a->Next)
        {
            IP_ADAPTER_UNICAST_ADDRESS *u;
            IP_ADAPTER_DNS_SERVER_ADDRESS *d;
            IP_ADAPTER_GATEWAY_ADDRESS *g;
            printf("adapter %s\n", a->AdapterName);
            printf("friendlyname %ls\n", a->FriendlyName);
            printf("description %ls\n", a->Description);
            if (a->DnsSuffix && a->DnsSuffix[0]) printf("dnssuffix %ls\n", a->DnsSuffix);
            if (a->PhysicalAddressLength)
            {
                printf("mac ");
                for (i = 0; i < a->PhysicalAddressLength; i++) printf("%s%02x", i ? ":" : "", a->PhysicalAddress[i]);
                printf("\n");
            }
            for (u = a->FirstUnicastAddress; u; u = u->Next) print_sockaddr("address", u->Address.lpSockaddr);
            for (d = a->FirstDnsServerAddress; d; d = d->Next) print_sockaddr("dnsserver", d->Address.lpSockaddr);
            for (g = a->FirstGatewayAddress; g; g = g->Next) print_sockaddr("gateway", g->Address.lpSockaddr);
        }
    }
    len = 0;
    GetNetworkParams(NULL, &len);
    if ((fi = malloc(len)) && !GetNetworkParams(fi, &len))
    {
        IP_ADDR_STRING *p;
        printf("netparams_host %s\n", fi->HostName);
        if (fi->DomainName[0]) printf("netparams_domain %s\n", fi->DomainName);
        for (p = &fi->DnsServerList; p; p = p->Next)
            if (p->IpAddress.String[0]) printf("dnsserver %s\n", p->IpAddress.String);
    }
    s = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    if (s != INVALID_SOCKET)
    {
        DWORD got = 0;
        if (!WSAIoctl(s, SIO_GET_INTERFACE_LIST, NULL, 0, ifs, sizeof(ifs), &got, NULL, NULL))
            for (i = 0; i < got / sizeof(ifs[0]); i++)
                print_sockaddr("interface", (struct sockaddr *)&ifs[i].iiAddress.AddressIn);
        closesocket(s);
    }
    /* board-fix5 (2026-10-21): gethostbyname("") listed the Mac's LAN address (ws2_32 get_local_ips: the
     * adapters and routes), so every route to the machine's own addresses is printed */
    {
        static const char *const names[] = { "", NULL };
        struct hostent *h;
        int n;
        for (n = 0; n < 2; n++)
        {
            const char *q = names[n];
            if (!q && gethostname(name, sizeof(name))) continue;
            if ((h = gethostbyname(q ? q : name)))
            {
                char **p;
                if (h->h_name) printf("hostent_name %s\n", h->h_name);
                for (p = h->h_aliases; p && *p; p++) printf("hostent_alias %s\n", *p);
                if (h->h_addrtype == AF_INET)
                    for (p = h->h_addr_list; p && *p; p++)
                    {
                        struct sockaddr_in sin = { .sin_family = AF_INET };
                        memcpy(&sin.sin_addr, *p, 4);
                        print_sockaddr("hostent_address", (struct sockaddr *)&sin);
                    }
            }
        }
    }
    {
        IP_ADAPTER_INFO *ai, *k;
        MIB_IPADDRTABLE *at;
        MIB_IPFORWARDTABLE *ft;
        len = 0;
        if (GetAdaptersInfo(NULL, &len) == ERROR_BUFFER_OVERFLOW && (ai = malloc(len)) && !GetAdaptersInfo(ai, &len))
            for (k = ai; k; k = k->Next)
            {
                IP_ADDR_STRING *p;
                printf("adapterinfo %s\n", k->AdapterName);
                printf("adapterinfo_description %s\n", k->Description);
                if (k->AddressLength)
                {
                    printf("mac ");
                    for (i = 0; i < k->AddressLength; i++) printf("%s%02x", i ? ":" : "", k->Address[i]);
                    printf("\n");
                }
                for (p = &k->IpAddressList; p; p = p->Next)
                    if (p->IpAddress.String[0]) printf("adapterinfo_address %s\n", p->IpAddress.String);
                for (p = &k->GatewayList; p; p = p->Next)
                    if (p->IpAddress.String[0]) printf("adapterinfo_gateway %s\n", p->IpAddress.String);
            }
        len = 0;
        if (GetIpAddrTable(NULL, &len, FALSE) == ERROR_INSUFFICIENT_BUFFER && (at = malloc(len)) && !GetIpAddrTable(at, &len, FALSE))
            for (i = 0; i < at->dwNumEntries; i++)
            {
                struct sockaddr_in sin = { .sin_family = AF_INET };
                sin.sin_addr.s_addr = at->table[i].dwAddr;
                print_sockaddr("ipaddrtable", (struct sockaddr *)&sin);
            }
        len = 0;
        if (GetIpForwardTable(NULL, &len, FALSE) == ERROR_INSUFFICIENT_BUFFER && (ft = malloc(len)) && !GetIpForwardTable(ft, &len, FALSE))
            for (i = 0; i < ft->dwNumEntries; i++)
            {
                struct sockaddr_in sin = { .sin_family = AF_INET };
                sin.sin_addr.s_addr = ft->table[i].dwForwardDest;
                print_sockaddr("route_dest", (struct sockaddr *)&sin);
                sin.sin_addr.s_addr = ft->table[i].dwForwardNextHop;
                print_sockaddr("route_nexthop", (struct sockaddr *)&sin);
            }
    }
    s = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    if (s != INVALID_SOCKET)
    {
        char buf[4096];
        SOCKET_ADDRESS_LIST *list = (SOCKET_ADDRESS_LIST *)buf;
        DWORD got = 0;
        if (!WSAIoctl(s, SIO_ADDRESS_LIST_QUERY, NULL, 0, buf, sizeof(buf), &got, NULL, NULL))
            for (i = 0; i < (DWORD)list->iAddressCount; i++)
                print_sockaddr("addresslist", list->Address[i].lpSockaddr);
        closesocket(s);
    }
    {
        WCHAR wname[256];
        if (!GetHostNameW(wname, ARRAYSIZE(wname))) printf("gethostnamew %ls\n", wname);
    }
    {
        /* a TTL-limited echo to an off-machine address: a real ping's "TTL expired" reply comes from the LAN
         * gateway (review 2026-10-21); the environment's answer is a time-out or its own simulated reply */
        HANDLE icmp = IcmpCreateFile();
        char reply[sizeof(ICMP_ECHO_REPLY) + 64];
        IP_OPTION_INFORMATION opt = { .Ttl = 1 };
        if (icmp != INVALID_HANDLE_VALUE)
        {
            /* and a multicast echo: LAN hosts answer 224.0.0.1 (review 2026-10-21) */
            static const char *const targets[] = { "8.8.8.8", "224.0.0.1" };
            int t;
            for (t = 0; t < 2; t++)
                if (IcmpSendEcho(icmp, inet_addr(targets[t]), (void *)"hostleak", 8, t ? NULL : &opt, reply,
                                 sizeof(reply), 1000))
                {
                    struct sockaddr_in sin = { .sin_family = AF_INET };
                    sin.sin_addr.s_addr = ((ICMP_ECHO_REPLY *)reply)->Address;
                    print_sockaddr("icmp_reply", (struct sockaddr *)&sin);
                }
            IcmpCloseHandle(icmp);
        }
    }
    if (!gethostname(name, sizeof(name)))
    {
        hints.ai_family = AF_UNSPEC;
        hints.ai_flags = AI_CANONNAME;
        if (!getaddrinfo(name, NULL, &hints, &res))
        {
            if (res->ai_canonname) printf("canonname %s\n", res->ai_canonname);
            for (r = res; r; r = r->ai_next) print_sockaddr("ownaddress", r->ai_addr);
            freeaddrinfo(res);
        }
    }
    printf("hostleak done\n");
    return 0;
}
