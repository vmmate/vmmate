/* ifchange.exe (x86_64, i686, arm64): SIO_ADDRESS_LIST_CHANGE (engine patch 0123).
 * Under vmmate's sandbox (no PF_ROUTE) and network namespace (the guest's adapters never change)
 * an overlapped request must stay pending, a closesocket must end it with ERROR_OPERATION_ABORTED,
 * and a non-blocking request without OVERLAPPED must say WSAEWOULDBLOCK, as on Windows when no
 * address changes. Before the fix it failed at once (WSAEOPNOTSUPP, or EPERM's status in the
 * sandbox). Writes its result lines to the file named by argv[1] (the sandboxed run cannot be read
 * from stdout) and to stdout; "ifchange ok" when everything matched; exit 0/1.
 *
 * Build: x86_64-w64-mingw32-gcc ifchange.c -lws2_32 (and i686, aarch64)
 * Run: ifchange.exe C:\report.txt
 */
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <stdio.h>
#include <string.h>

#ifndef SIO_ADDRESS_LIST_CHANGE
#define SIO_ADDRESS_LIST_CHANGE _WSAIO(IOC_WS2, 23)
#endif

static FILE *rep;
static int bad;

static void line(const char *fmt, int ok, long a, long b)
{
    char buf[256];
    snprintf(buf, sizeof(buf), fmt, a, b);
    if (!ok) bad++;
    fprintf(rep, "%s %s\n", ok ? "ok  " : "FAIL", buf);
    printf("%s %s\n", ok ? "ok  " : "FAIL", buf);
}

int main(int argc, char **argv)
{
    WSADATA wsa;
    WSAOVERLAPPED ov;
    DWORD bytes = 0, w;
    u_long one = 1;
    SOCKET s;
    int ret, err;

    rep = fopen(argc > 1 ? argv[1] : "ifchange.txt", "w");
    if (!rep) return 2;
    WSAStartup(MAKEWORD(2, 2), &wsa);

    /* overlapped: pending, then aborted by closesocket */
    s = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    memset(&ov, 0, sizeof(ov));
    ov.hEvent = CreateEventA(NULL, TRUE, FALSE, NULL);
    ret = WSAIoctl(s, SIO_ADDRESS_LIST_CHANGE, NULL, 0, NULL, 0, &bytes, &ov, NULL);
    err = WSAGetLastError();
    line("overlapped request: ret %ld error %ld (want -1, 997)", ret == SOCKET_ERROR && err == WSA_IO_PENDING, ret, err);
    w = WaitForSingleObject(ov.hEvent, 300);
    line("still pending after 300 ms: wait %ld (want 258)%.0ld", w == WAIT_TIMEOUT, w, 0);
    closesocket(s);
    w = WaitForSingleObject(ov.hEvent, 5000);
    line("closesocket ends it: wait %ld, status %#lx (want 0, 0xc0000120 STATUS_CANCELLED)",
         w == WAIT_OBJECT_0 && (DWORD)ov.Internal == 0xc0000120, w, (long)(DWORD)ov.Internal);
    CloseHandle(ov.hEvent);

    /* non-blocking, no OVERLAPPED: would block */
    s = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    ioctlsocket(s, FIONBIO, &one);
    ret = WSAIoctl(s, SIO_ADDRESS_LIST_CHANGE, NULL, 0, NULL, 0, &bytes, NULL, NULL);
    err = WSAGetLastError();
    line("non-blocking request: ret %ld error %ld (want -1, 10035)", ret == SOCKET_ERROR && err == WSAEWOULDBLOCK, ret, err);
    closesocket(s);

    fprintf(rep, "%s\n", bad ? "ifchange FAILED" : "ifchange ok");
    printf("%s\n", bad ? "ifchange FAILED" : "ifchange ok");
    fclose(rep);
    WSACleanup();
    return bad ? 1 : 0;
}
