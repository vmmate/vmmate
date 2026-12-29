/* Thread-pool post-to-callback microbench (TP-RUST; latency and throughput gate for a Rust pool).
 * On the default pool through kernel32's public API, so the same exe runs
 * on Wine's pool and a Rust pool.
 *   latency <gap>: one work item at a time, posted <gap> after the previous callback returned (0 = at once, so a
 *   worker is still spinning; 50 us = past the hub's ~4 us spin, so it is parked; 2000 us = deep idle); prints the
 *   QueryPerformanceCounter time from SubmitThreadpoolWork to the callback's first instruction, p50 and p99.
 *   throughput: <posters> threads each post <n> empty callbacks; items per second until the last one ran.
 * Output: "time tppost_<case> <value>" lines (ns or items/s), then "tppost ok". Exit 2 when a wait ran out.
 * Usage: tppost.exe [iterations per latency case (2000)] [posters (8)]. */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

static LARGE_INTEGER freq;
static volatile LONGLONG posted_at, ran_at;
static volatile LONG ran, total;
static HANDLE done_event;
static LONG target;

static LONGLONG now(void)
{
    LARGE_INTEGER t;
    QueryPerformanceCounter(&t);
    return t.QuadPart;
}

static LONGLONG to_ns(LONGLONG ticks)
{
    return ticks * 1000000000LL / freq.QuadPart;
}

static void CALLBACK lat_cb(PTP_CALLBACK_INSTANCE inst, void *ctx, PTP_WORK w)
{
    (void)inst; (void)ctx; (void)w;
    ran_at = now();
    InterlockedExchange(&ran, 1);
}

static void CALLBACK thr_cb(PTP_CALLBACK_INSTANCE inst, void *ctx, PTP_WORK w)
{
    (void)inst; (void)ctx; (void)w;
    if (InterlockedIncrement(&total) == target) SetEvent(done_event);
}

static void spin_us(LONGLONG us)
{
    LONGLONG end = now() + us * freq.QuadPart / 1000000;
    while (now() < end) YieldProcessor();
}

static int cmp(const void *a, const void *b)
{
    LONGLONG x = *(const LONGLONG *)a, y = *(const LONGLONG *)b;
    return x < y ? -1 : x > y;
}

static void fail(const char *why)
{
    printf("tppost FAIL: %s\n", why);
    fflush(stdout);
    ExitProcess(2);
}

static void latency(PTP_WORK w, int iters, int gap_us, LONGLONG *s)
{
    int k;
    for (k = 0; k < iters; k++)
    {
        LONGLONG t0 = now();
        ran = 0;
        posted_at = now();
        SubmitThreadpoolWork(w);
        while (!ran)
        {
            if (to_ns(now() - t0) > 5000000000LL) fail("a callback did not run within 5 s");
            YieldProcessor();
        }
        WaitForThreadpoolWorkCallbacks(w, FALSE);
        s[k] = to_ns(ran_at - posted_at);
        if (gap_us >= 1000) Sleep(gap_us / 1000);
        else if (gap_us) spin_us(gap_us);
    }
    qsort(s, iters, sizeof(*s), cmp);
    printf("time tppost_lat_gap%dus_p50 %lld\ntime tppost_lat_gap%dus_p99 %lld\n", gap_us, s[iters / 2], gap_us,
           s[iters * 99 / 100]);
}

struct poster { PTP_WORK w; int n; HANDLE go; };

static DWORD WINAPI poster_proc(void *arg)
{
    struct poster *p = arg;
    int k;
    WaitForSingleObject(p->go, INFINITE);
    for (k = 0; k < p->n; k++) SubmitThreadpoolWork(p->w);
    return 0;
}

int main(int argc, char **argv)
{
    int iters = argc > 1 ? atoi(argv[1]) : 2000, np = argc > 2 ? atoi(argv[2]) : 8, k, n = 20000;
    static const int gaps[] = { 0, 50, 2000 };
    struct poster p;
    HANDLE th[64];
    LONGLONG *s, t0, t1;
    PTP_WORK lw, tw;

    if (iters < 100 || iters > 100000) iters = 2000;
    if (np < 1 || np > 64) np = 8;
    QueryPerformanceFrequency(&freq);
    if (!(s = malloc(iters * sizeof(*s))) || !(lw = CreateThreadpoolWork(lat_cb, NULL, NULL))
        || !(tw = CreateThreadpoolWork(thr_cb, NULL, NULL)) || !(done_event = CreateEventW(NULL, TRUE, FALSE, NULL)))
        fail("setup");
    for (k = 0; k < 3; k++) latency(lw, k == 2 ? iters / 10 : iters, gaps[k], s);

    target = np * n;
    p.w = tw;
    p.n = n;
    p.go = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!p.go) fail("CreateEvent");
    for (k = 0; k < np; k++)
        if (!(th[k] = CreateThread(NULL, 0, poster_proc, &p, 0, NULL))) fail("CreateThread");
    Sleep(50);
    t0 = now();
    SetEvent(p.go);
    if (WaitForSingleObject(done_event, 60000)) fail("the throughput run did not finish within 60 s");
    t1 = now();
    WaitForMultipleObjects(np, th, TRUE, INFINITE);
    WaitForThreadpoolWorkCallbacks(tw, FALSE);
    printf("time tppost_thr_%dposters_items_per_s %lld\n", np, (LONGLONG)target * 1000000000LL / to_ns(t1 - t0));
    CloseThreadpoolWork(lw);
    CloseThreadpoolWork(tw);
    printf("tppost ok\n");
    fflush(stdout);
    ExitProcess(0);
}
