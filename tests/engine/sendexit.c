/*
 * Engine probe `sendexit` (patch 0090). A non-blocking send that does not fit queues its
 * remainder in the background; its completion must outlive the thread that sent it, and a thread dying with
 * several such completions pending must not hang the wineserver.
 *
 *   sendexit.exe thread     the main thread fills two non-blocking sends (two pending remainders each on its
 *                           own connection), starts a worker that waits for it and then drains both peers,
 *                           cancels, shuts down and closes both and calls ExitThread: the worker must get every
 *                           byte of both ("sendexit ok", exit 0)
 *   sendexit.exe race       the same, but the worker drains at once, so completions keep coming due while the
 *                           main thread dies (two of them may be queued to it then)
 *   sendexit.exe teardown   two pending remainders, shut down and closed, then ExitProcess: the process must end (the probe
 *                           runs a second, quick instance afterwards to prove the wineserver still answers)
 *
 * Build: <mingw>-clang -O1 sendexit.c -lws2_32
 */
#include <winsock2.h>
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define SIZE (16 * 1024 * 1024)

static SOCKET peer[2];
static int sent[2];
static char *buf;
static HANDLE main_thread;
static int race;

static void pair(SOCKET *src, SOCKET *dst)
{
    SOCKET server = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    struct sockaddr_in addr;
    int len = sizeof(addr);
    u_long nb = 1;

    *src = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    bind(server, (struct sockaddr *)&addr, sizeof(addr));
    getsockname(server, (struct sockaddr *)&addr, &len);
    listen(server, 1);
    connect(*src, (struct sockaddr *)&addr, sizeof(addr));
    *dst = accept(server, NULL, NULL);
    closesocket(server);
    ioctlsocket(*src, FIONBIO, &nb);
    ioctlsocket(*dst, FIONBIO, &nb);
}

/* sends until WSAEWOULDBLOCK: the last accepted send queued its remainder */
static int fill(SOCKET s)
{
    int ret, total = 0;
    while ((ret = send(s, buf, SIZE, 0)) > 0) total += ret;
    return total;
}

static DWORD WINAPI drainer(void *arg)
{
    static char rbuf[1 << 16];
    long long got[2] = {0, 0};
    int done[2] = {0, 0}, i, ret, bad = 0;
    DWORD t0;

    /* as test_send_buffering's reader: nothing is read until the sender is gone, so the remainders'
     * completions come due while it dies or after */
    if (!race) WaitForSingleObject(main_thread, INFINITE);
    t0 = GetTickCount();
    while ((!done[0] || !done[1]) && GetTickCount() - t0 < 60000)
    {
        for (i = 0; i < 2; i++)
        {
            if (done[i]) continue;
            ret = recv(peer[i], rbuf, sizeof(rbuf), 0);
            if (ret > 0) got[i] += ret;
            else if (ret == 0 || WSAGetLastError() != WSAEWOULDBLOCK) done[i] = 1;
            else if (got[i] >= sent[i]) done[i] = 1;
        }
    }
    for (i = 0; i < 2; i++)
    {
        printf("connection %d: sent %d got %lld%s\n", i, sent[i], got[i], got[i] == sent[i] ? "" : " SHORT");
        bad |= got[i] != sent[i];
    }
    printf(bad ? "sendexit FAILED\n" : "sendexit ok\n");
    fflush(stdout);
    ExitProcess(bad);
    return 0;
}

int main(int argc, char **argv)
{
    WSADATA wsa;
    SOCKET src[2];
    int i, teardown = argc > 1 && !strcmp(argv[1], "teardown");

    race = argc > 1 && !strcmp(argv[1], "race");

    WSAStartup(MAKEWORD(2, 2), &wsa);
    buf = malloc(SIZE);
    memset(buf, 'k', SIZE);
    for (i = 0; i < 2; i++)
    {
        pair(&src[i], &peer[i]);
        sent[i] = fill(src[i]);
    }
    printf("queued %d and %d bytes\n", sent[0], sent[1]);
    fflush(stdout);
    if (teardown)
    {
        for (i = 0; i < 2; i++)
        {
            shutdown(src[i], SD_BOTH);
            closesocket(src[i]);
        }
        printf("sendexit teardown\n");
        fflush(stdout);
        ExitProcess(0);
    }
    DuplicateHandle(GetCurrentProcess(), GetCurrentThread(), GetCurrentProcess(), &main_thread, 0, FALSE,
                    DUPLICATE_SAME_ACCESS);
    CloseHandle(CreateThread(NULL, 0, drainer, NULL, 0, NULL));
    if (race) Sleep(20);  /* the worker drains: completions come due all the time, also as this thread dies */
    /* as test_send_buffering's sender */
    for (i = 0; i < 2; i++)
    {
        CancelIo((HANDLE)src[i]);
        shutdown(src[i], SD_BOTH);
        closesocket(src[i]);
    }
    ExitThread(0);
    return 0;
}
