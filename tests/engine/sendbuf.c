/* sendbuf.exe (x86_64 and i686): Wine's ws2_32:sock test_send_buffering on its own, timed and
 * repeated. A non-blocking send of a 50 MB buffer until WSAEWOULDBLOCK, close, then the peer
 * polls recv() (busy, as the test does) until it has every byte; then the same with the
 * sender in a thread that cancels its I/O and exits first. One emulated-x64 run of the full
 * test spun at ~95 % CPU for ~30 minutes in this polling loop (K3 lane, 2026-10-18).
 * Prints one line per round with the phase times; "sendbuf ok" at the end. A round whose
 * polling takes longer than LIMIT_MS is reported (and the run stops, exit 2).
 *
 * Build: x86_64-w64-mingw32-gcc -O1 sendbuf.c -lws2_32; i686-w64-mingw32-gcc -O1 sendbuf.c -lws2_32
 * Run: sendbuf.exe [rounds]
 */
#include <winsock2.h>
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

#define LIMIT_MS 20000

static const char test_data[] = "abcdefg01234567";

struct data { int buffer_size; int sent_size; SOCKET server; char *buffer; };

static void tcp_socketpair(SOCKET *src, SOCKET *dst)
{
    SOCKET server;
    struct sockaddr_in addr;
    int len;

    *src = WSASocketW(AF_INET, SOCK_STREAM, IPPROTO_TCP, NULL, 0, WSA_FLAG_OVERLAPPED);
    server = WSASocketW(AF_INET, SOCK_STREAM, IPPROTO_TCP, NULL, 0, WSA_FLAG_OVERLAPPED);
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = inet_addr("127.0.0.1");
    bind(server, (struct sockaddr *)&addr, sizeof(addr));
    len = sizeof(addr);
    getsockname(server, (struct sockaddr *)&addr, &len);
    listen(server, 1);
    connect(*src, (struct sockaddr *)&addr, sizeof(addr));
    len = sizeof(addr);
    *dst = accept(server, (struct sockaddr *)&addr, &len);
    closesocket(server);
}

static void set_blocking(SOCKET s, BOOL blocking)
{
    u_long arg = !blocking;
    ioctlsocket(s, FIONBIO, &arg);
}

static int fill(struct data *d)
{
    int ret;
    d->sent_size = 0;
    while ((ret = send(d->server, d->buffer, d->buffer_size, 0)) > 0)
        d->sent_size += ret;
    return WSAGetLastError() == WSAEWOULDBLOCK && d->sent_size ? 0 : -1;
}

static DWORD WINAPI sender(void *arg)
{
    struct data *d = arg;
    fill(d);
    CancelIoEx((HANDLE)d->server, NULL);
    CancelIo((HANDLE)d->server);
    shutdown(d->server, SD_BOTH);
    closesocket(d->server);
    return 0;
}

/* the test's polling loop; returns the bytes received, or -1 on a mismatch */
static int drain(SOCKET client, struct data *d, DWORD *ms, unsigned long *polls)
{
    DWORD t0 = GetTickCount();
    int ret, recv_size = 0, i;
    *polls = 0;
    while ((ret = recv(client, d->buffer, d->buffer_size, 0)) > 0 || WSAGetLastError() == WSAEWOULDBLOCK)
    {
        if (GetTickCount() - t0 > LIMIT_MS)
        {
            *ms = GetTickCount() - t0;
            printf("STUCK: %d of %d bytes after %lu ms, %lu polls (last ret %d error %d)\n",
                   recv_size, d->sent_size, *ms, *polls, ret, WSAGetLastError());
            fflush(stdout);
            return -2;
        }
        if (ret < 0) { ++*polls; continue; }
        for (i = 0; i < ret; ++i)
            if (d->buffer[i] != test_data[(recv_size + i) % sizeof(test_data)]) return -1;
        recv_size += ret;
    }
    *ms = GetTickCount() - t0;
    if (recv_size != d->sent_size)
        printf("ended early: ret %d error %d after %d of %d bytes\n", ret, WSAGetLastError(), recv_size, d->sent_size);
    return recv_size;
}

int main(int argc, char **argv)
{
    int rounds = argc > 1 ? atoi(argv[1]) : 5, r, i, got;
    WSADATA wsa;
    struct data d;
    SOCKET client;
    HANDLE thread;
    DWORD ms;
    unsigned long polls;
    int bad = 0;

    WSAStartup(MAKEWORD(2, 2), &wsa);
    d.buffer_size = 1024 * 1024 * 50;
    d.buffer = malloc(d.buffer_size);
    for (r = 0; r < rounds; r++)
    {
        for (i = 0; i < d.buffer_size; ++i) d.buffer[i] = test_data[i % sizeof(test_data)];
        tcp_socketpair(&client, &d.server);
        set_blocking(client, FALSE);
        set_blocking(d.server, FALSE);
        if (fill(&d)) { printf("fill failed\n"); return 1; }
        closesocket(d.server);
        got = drain(client, &d, &ms, &polls);
        printf("round %d direct: sent %d got %d in %lu ms, %lu polls\n", r, d.sent_size, got, ms, polls);
        fflush(stdout);
        if (got == -2) return 2;
        if (got != d.sent_size) bad++;
        closesocket(client);

        for (i = 0; i < d.buffer_size; ++i) d.buffer[i] = test_data[i % sizeof(test_data)];
        tcp_socketpair(&client, &d.server);
        set_blocking(client, FALSE);
        set_blocking(d.server, FALSE);
        thread = CreateThread(NULL, 0, sender, &d, 0, NULL);
        WaitForSingleObject(thread, INFINITE);
        CloseHandle(thread);
        got = drain(client, &d, &ms, &polls);
        printf("round %d thread: sent %d got %d in %lu ms, %lu polls\n", r, d.sent_size, got, ms, polls);
        fflush(stdout);
        if (got == -2) return 2;
        if (got != d.sent_size) bad++;
        closesocket(client);
    }
    if (bad) { printf("%d of %d transfers lost data\n", bad, 2 * rounds); return 1; }
    printf("sendbuf ok\n");
    return 0;
}
