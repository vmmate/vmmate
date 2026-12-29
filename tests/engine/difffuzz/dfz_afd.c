/* AFD receive differential fuzz target (lane afdfast, docs/designs/inproc-msgqueue-afd.md §4b; protocol: dfz.h).
 * The arms differ only in the client: the oracle runs with VMMATE_NT_OFF=afdfast (every recv goes to the
 * wineserver), ours with the in-process non-blocking recv; both under one wineserver started with
 * VMMATE_NT_ON=afdfast (the server's fast words exist, only ours reads them). A case is an op stream over four
 * loopback UDP socket slots: create (blocking or not), FIONBIO on/off, recv (peek, short buffer, recvfrom,
 * WSARecv), send to a slot (then waits until it is readable, so the arms see the same queue), WSAEventSelect on
 * and off and WSAEnumNetworkEvents, shutdown, a duplicated handle, close and reuse. Records hold return values
 * and errors only (no handles, ports or times). Blocking recvs get SO_RCVTIMEO 50 ms (WSAETIMEDOUT, never a
 * hang). Each case closes what it opened.
 *
 * Driver entry (scripts/diff-fuzz.py TARGETS, added at merge with the diff-fuzz lane):
 *   "afd": {"probe": "dfz_afd.c", "libs": ["ws2_32"], "sets": [], "stats": [],
 *           "server": {"VMMATE_NT_ON": "afdfast"}, "oracle": {"VMMATE_NT_OFF": "afdfast"},
 *           "ours": {"VMMATE_NT_AFD_STATS": "1"}, "faces": ["aarch64", "i386", "x86_64"], "known": []} */
#define DFZ_CASE_LEN 96
#include <winsock2.h>
#include <ws2tcpip.h>
#include "dfz.h"

#define NS 4
static SOCKET socks[NS];
static HANDLE dups[NS];
static WSAEVENT evs[NS];
static struct sockaddr_in addrs[NS];

static void dfz_init(void)
{
    WSADATA wsa;
    WSAStartup(MAKEWORD(2, 2), &wsa);
}

static void sock_close(int i)
{
    if (dups[i]) { CloseHandle(dups[i]); dups[i] = NULL; }
    if (socks[i] != INVALID_SOCKET && socks[i]) closesocket(socks[i]);
    socks[i] = 0;
    if (evs[i]) { WSACloseEvent(evs[i]); evs[i] = NULL; }
}

static int readable(SOCKET s, int ms)
{
    fd_set rd;
    struct timeval tv = { 0, ms * 1000 };
    FD_ZERO(&rd);
    FD_SET(s, &rd);
    return select(0, &rd, NULL, NULL, &tv);
}

static void dfz_case(dfz_in *in)
{
    static char buf[256];
    int ops = 0, i;
    memset(socks, 0, sizeof(socks));
    while (dfz_more(in) && ops++ < 32)
    {
        int k = dfz_pick(in, NS), r, err, got;
        SOCKET s = socks[k];
        uint32_t op = dfz_pick(in, 12);
        if (!s && op != 0) op = 0;
        switch (op)
        {
        case 0: { /* create */
            int len = sizeof(addrs[k]);
            u_long nb = dfz_u8(in) & 1;
            DWORD tmo = 50;
            sock_close(k);
            s = socks[k] = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
            memset(&addrs[k], 0, sizeof(addrs[k]));
            addrs[k].sin_family = AF_INET;
            addrs[k].sin_addr.s_addr = htonl(INADDR_LOOPBACK);
            r = bind(s, (struct sockaddr *)&addrs[k], sizeof(addrs[k]));
            getsockname(s, (struct sockaddr *)&addrs[k], &len);
            setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, (char *)&tmo, sizeof(tmo));
            ioctlsocket(s, FIONBIO, &nb);
            dfz_rec("s%d new nb%lu bind=%d", k, nb, r);
            break; }
        case 1: { /* FIONBIO */
            u_long nb = dfz_u8(in) & 1;
            r = ioctlsocket(s, FIONBIO, &nb);
            dfz_rec("s%d fionbio %lu = %d le=%d", k, nb, r, r ? WSAGetLastError() : 0);
            break; }
        case 2: case 3: case 4: { /* recv: flags, length, recv / recvfrom / WSARecv / the duplicate */
            uint32_t how = dfz_pick(in, 4);
            int flags = (dfz_u8(in) & 3) == 0 ? MSG_PEEK : 0;
            int len = dfz_u8(in) & 1 ? (int)dfz_pick(in, 16) : (int)sizeof(buf);
            SOCKET rs = how == 3 && dups[k] ? (SOCKET)dups[k] : s;
            dfz_fill(buf, sizeof(buf));
            WSASetLastError(0);
            if (how == 1)
            {
                struct sockaddr_in from;
                int fl = sizeof(from);
                got = recvfrom(rs, buf, len, flags, (struct sockaddr *)&from, &fl);
                err = got < 0 ? WSAGetLastError() : 0;
                dfz_rec("s%d recvfrom %x %d = %d le=%d fromlo=%d", k, flags, len, got, err,
                        got >= 0 && from.sin_addr.s_addr == htonl(INADDR_LOOPBACK));
            }
            else if (how == 2)
            {
                WSABUF wb = { (ULONG)len, buf };
                DWORD n = 0, fl = flags;
                r = WSARecv(rs, &wb, 1, &n, &fl, NULL, NULL);
                err = r ? WSAGetLastError() : 0;
                got = r ? -1 : (int)n;
                dfz_rec("s%d wsarecv %x %d = %d n=%d le=%d fl=%lx", k, flags, len, r, got, err, fl);
            }
            else
            {
                got = recv(rs, buf, len, flags);
                err = got < 0 ? WSAGetLastError() : 0;
                dfz_rec("s%d recv%s %x %d = %d le=%d", k, rs == s ? "" : "-dup", flags, len, got, err);
            }
            dfz_buf("data", buf, got > 0 ? got : 0);
            break; }
        case 5: case 6: { /* send a datagram to slot k from slot j (or a fresh socket), then wait for it */
            int j = dfz_pick(in, NS), n = 1 + dfz_pick(in, 40), w;
            SOCKET from = socks[j] ? socks[j] : socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
            memset(buf, 'a' + (n % 26), n);
            r = sendto(from, buf, n, 0, (struct sockaddr *)&addrs[k], sizeof(addrs[k]));
            if (!socks[j]) closesocket(from);
            w = readable(s, 500);
            dfz_rec("s%d sent %d = %d readable=%d", k, n, r, w > 0);
            break; }
        case 7: { /* event selection on / off */
            int on = dfz_u8(in) & 1;
            if (!evs[k]) evs[k] = WSACreateEvent();
            r = WSAEventSelect(s, on ? evs[k] : NULL, on ? FD_READ | FD_CLOSE : 0);
            dfz_rec("s%d evsel %d = %d", k, on, r);
            break; }
        case 8: { /* network events */
            WSANETWORKEVENTS ne;
            DWORD wr = evs[k] ? WaitForSingleObject(evs[k], 0) : 99;
            memset(&ne, 0, sizeof(ne));
            r = evs[k] ? WSAEnumNetworkEvents(s, evs[k], &ne) : -2;
            dfz_rec("s%d events wait=%lu = %d ev=%lx", k, wr, r, ne.lNetworkEvents);
            break; }
        case 9: { /* shutdown */
            int how = dfz_pick(in, 3);
            r = shutdown(s, how);
            dfz_rec("s%d shutdown %d = %d le=%d", k, how, r, r ? WSAGetLastError() : 0);
            break; }
        case 10: /* a duplicated handle (recv how 3 reads through it) */
            if (!dups[k])
                r = DuplicateHandle(GetCurrentProcess(), (HANDLE)s, GetCurrentProcess(), &dups[k], 0, FALSE,
                                    DUPLICATE_SAME_ACCESS);
            else r = -1;
            dfz_rec("s%d dup = %d", k, r);
            break;
        default: /* close */
            sock_close(k);
            dfz_rec("s%d close", k);
            break;
        }
    }
    for (i = 0; i < NS; i++) sock_close(i);
}
