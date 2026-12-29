/* yieldlat: SwitchToThread and Sleep(0) when no other thread of the process is ready.
 * Windows: Sleep(0) yields to a ready thread of equal priority or returns at once, SwitchToThread yields to any
 * ready thread on the processor, and both return at once when nothing is ready (MS SwitchToThread, Sleep), so a
 * poller's call costs about a system call. Bound: the
 * median of 2000 back-to-back calls (after 200 warm-up calls) under 10 us for each, and the median of every call
 * of a 300 ms continuous run (a long poll) under 10 us. The 99th percentile and the "ready" case (one busy worker
 * thread of the process beside the poller) are printed for the A/B only. Needs an idle host (load < 4): on a busy
 * host another process's thread can be ready. Prints PASSED or FAILED; exit 0 / 1.
 * Build: {x86_64,i686}-w64-mingw32-gcc -O1 yieldlat.c -o yieldlat.exe */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

#define N 2000
#define WARM 200
#define BOUND_US 10.0

static double freq_us;
static volatile LONG stop;

static double now_us(void)
{
    LARGE_INTEGER c;
    QueryPerformanceCounter(&c);
    return (double)c.QuadPart * freq_us;
}

static int cmp(const void *a, const void *b)
{
    double x = *(const double *)a, y = *(const double *)b;
    return x < y ? -1 : x > y;
}

static double pct(double *v, int n, double p)
{
    qsort(v, n, sizeof(*v), cmp);
    return v[(int)(p * (n - 1))];
}

static void call(int sleep0)
{
    if (sleep0) Sleep(0);
    else SwitchToThread();
}

static double *v;
static int fails;

static void batch(const char *what, int sleep0, int bounded)
{
    for (int i = 0; i < WARM; i++) call(sleep0);
    for (int i = 0; i < N; i++) {
        double t0 = now_us();
        call(sleep0);
        v[i] = now_us() - t0;
    }
    double p50 = pct(v, N, 0.5), p99 = pct(v, N, 0.99);
    int bad = bounded && p50 >= BOUND_US;
    fails += bad;
    printf("%s %s %s: p50 %.2f us p99 %.2f us%s\n", bad ? "FAIL" : "ok", what, sleep0 ? "Sleep(0)" : "SwitchToThread",
           p50, p99, bounded ? (bad ? " (bound p50 < 10 us)" : "") : " (info)");
}

static void run(int sleep0)
{
    int n = 0, cap = 1 << 20;
    double *r = malloc(cap * sizeof(*r)), end = now_us() + 300000.0;
    for (double t = now_us(); t < end && n < cap; ) {
        call(sleep0);
        double t1 = now_us();
        r[n++] = t1 - t;
        t = t1;
    }
    double p50 = pct(r, n, 0.5), p99 = pct(r, n, 0.99);
    int bad = p50 >= BOUND_US;
    fails += bad;
    printf("%s run300ms %s: %d calls, p50 %.2f us p99 %.2f us%s\n", bad ? "FAIL" : "ok",
           sleep0 ? "Sleep(0)" : "SwitchToThread", n, p50, p99, bad ? " (bound p50 < 10 us)" : "");
    free(r);
}

static DWORD WINAPI spinner(void *arg)
{
    (void)arg;
    while (!stop) { }
    return 0;
}

int main(void)
{
    LARGE_INTEGER f;
    QueryPerformanceFrequency(&f);
    freq_us = 1e6 / (double)f.QuadPart;
    v = malloc(N * sizeof(*v));
    setvbuf(stdout, NULL, _IONBF, 0);
    batch("idle", 0, 1);
    batch("idle", 1, 1);
    run(0);
    run(1);
    HANDLE h = CreateThread(NULL, 0, spinner, NULL, 0, NULL);
    Sleep(20);
    batch("ready", 0, 0);
    batch("ready", 1, 0);
    InterlockedExchange(&stop, 1);
    WaitForSingleObject(h, 5000);
    CloseHandle(h);
    printf(fails ? "FAILED\n" : "PASSED\n");
    return fails != 0;
}
