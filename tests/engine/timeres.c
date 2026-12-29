/* Engine probe for patches 0047/0048: the process's timer resolution follows
 * Windows' rules (NtQuery/NtSetTimerResolution; timeBeginPeriod/timeEndPeriod count requests per
 * period) and a select()/WSAPoll timeout ends on its next tick: ~15.6 ms for a 1 ms timeout by
 * default, ~1 ms once the process asked for 1 ms.
 *   timeres.exe [tick|exact]   tick (default): AFD poll timeouts on ticks; exact: an engine or
 *                              process with VMMATE_TIMER_COALESCE=0 (Wine's exact timeouts)
 * Prints one line per check; exit 0 when all pass, 1 otherwise.
 * x86_64-w64-mingw32-gcc -O1 -o timeres.exe timeres.c -lws2_32 -lwinmm -lntdll (also i686) */
#include <winsock2.h>
#include <windows.h>
#include <stdio.h>
#include <string.h>

NTSTATUS NTAPI NtQueryTimerResolution(ULONG *, ULONG *, ULONG *);
NTSTATUS NTAPI NtSetTimerResolution(ULONG, BOOLEAN, ULONG *);
#define STATUS_TIMER_RESOLUTION_NOT_SET ((NTSTATUS)0xC0000245)

static int failures;
static LARGE_INTEGER freq;

static void check(int ok, const char *what, double got)
{
    printf("%s %s (%g)\n", ok ? "ok  " : "FAIL", what, got);
    failures += !ok;
}

static ULONG current(void)
{
    ULONG mn, mx, cur;
    NtQueryTimerResolution(&mn, &mx, &cur);
    return cur;
}

static double now_ms(void)
{
    LARGE_INTEGER t;
    QueryPerformanceCounter(&t);
    return (double)t.QuadPart * 1000.0 / (double)freq.QuadPart;
}

/* mean duration of n polls with a 1 ms timeout (or 0) on an idle socket */
static double poll_ms(SOCKET s, int use_wsapoll, int timeout_ms, int n)
{
    double t0 = now_ms();
    int i;
    for (i = 0; i < n; i++)
    {
        if (use_wsapoll)
        {
            WSAPOLLFD p = { s, POLLRDNORM, 0 };
            WSAPoll(&p, 1, timeout_ms);
        }
        else
        {
            fd_set r;
            struct timeval tv = { 0, timeout_ms * 1000 };
            FD_ZERO(&r);
            FD_SET(s, &r);
            select(0, &r, NULL, NULL, &tv);
        }
    }
    return (now_ms() - t0) / n;
}

int main(int argc, char **argv)
{
    int exact = argc > 1 && !strcmp(argv[1], "exact");
    ULONG mn = 0, mx = 0, cur = 0;
    NTSTATUS st;
    WSADATA wsa;
    SOCKET s;
    struct sockaddr_in a;
    double ms;

    QueryPerformanceFrequency(&freq);
    st = NtQueryTimerResolution(&mn, &mx, &cur);
    check(!st && mn == 156250 && mx == 5000 && cur == 156250, "query: 15.625 ms coarsest/current, 0.5 ms finest", cur);
    cur = 1;
    st = NtSetTimerResolution(0, FALSE, &cur);
    check(st == STATUS_TIMER_RESOLUTION_NOT_SET && cur == 156250, "set FALSE without a request: NOT_SET", (double)(ULONG)st);
    st = NtSetTimerResolution(4999, TRUE, &cur);
    check(!st && cur == 5000 && current() == 5000, "set 4999: clamped to 0.5 ms", cur);
    st = NtSetTimerResolution(20000000, TRUE, &cur);
    check(!st && cur == 156250, "set 2 s: clamped to 15.625 ms (replaces the request)", cur);
    st = NtSetTimerResolution(0, FALSE, &cur);
    check(!st && cur == 156250, "set FALSE: request dropped", cur);

    check(timeBeginPeriod(5) == TIMERR_NOERROR && current() == 50000, "timeBeginPeriod(5): 5 ms", current());
    check(timeBeginPeriod(1) == TIMERR_NOERROR && current() == 10000, "timeBeginPeriod(1): 1 ms", current());
    check(timeBeginPeriod(1) == TIMERR_NOERROR && current() == 10000, "timeBeginPeriod(1) again", current());
    check(timeEndPeriod(1) == TIMERR_NOERROR && current() == 10000, "one timeEndPeriod(1) of two: still 1 ms", current());
    check(timeEndPeriod(1) == TIMERR_NOERROR && current() == 50000, "last timeEndPeriod(1): back to 5 ms", current());
    check(timeEndPeriod(3) == TIMERR_NOCANDO && current() == 50000, "unmatched timeEndPeriod(3): TIMERR_NOCANDO", current());
    check(timeEndPeriod(5) == TIMERR_NOERROR && current() == 156250, "timeEndPeriod(5): default", current());
    check(timeBeginPeriod(0) == TIMERR_NOCANDO && current() == 156250, "timeBeginPeriod(0): TIMERR_NOCANDO", current());

    WSAStartup(MAKEWORD(2, 2), &wsa);
    s = socket(AF_INET, SOCK_DGRAM, 0);
    memset(&a, 0, sizeof(a));
    a.sin_family = AF_INET;
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    bind(s, (struct sockaddr *)&a, sizeof(a));
    poll_ms(s, 0, 1, 2);  /* warm up */
    ms = poll_ms(s, 0, 0, 50);
    check(ms < 3, "select timeout 0 returns at once", ms);
    ms = poll_ms(s, 0, 1, 30);
    if (exact) check(ms < 8, "select 1 ms, exact: ~1 ms", ms);
    else check(ms > 10 && ms < 25, "select 1 ms: ends on the 15.625 ms tick", ms);
    ms = poll_ms(s, 1, 1, 30);
    if (exact) check(ms < 8, "WSAPoll 1 ms, exact: ~1 ms", ms);
    else check(ms > 10 && ms < 25, "WSAPoll 1 ms: ends on the 15.625 ms tick", ms);
    timeBeginPeriod(1);
    ms = poll_ms(s, 0, 1, 50);
    check(ms < 8, "select 1 ms after timeBeginPeriod(1): ~1 ms", ms);
    timeEndPeriod(1);
    ms = poll_ms(s, 0, 1, 20);
    if (!exact) check(ms > 10 && ms < 25, "select 1 ms after timeEndPeriod(1): on ticks again", ms);
    closesocket(s);
    printf("%s\n", failures ? "FAILED" : "PASSED");
    return failures ? 1 : 0;
}
