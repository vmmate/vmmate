/* platprobe.c: OPT-PLAT-SYS probes (MISMATCH-OS M7).
 * x86_64-w64-mingw32-gcc -O1 -o platprobe.exe platprobe.c -lwinmm -lsynchronization
 *   platprobe waits   timed user-mode waits that never get signalled (SRW and CS condition variables,
 *                     WaitOnAddress) against Sleep, at the default and at 1 ms timer resolution: lateness
 *                     p50/p99/max in ms past the timeout (row 16: over +0.1 ms p50 means XNU leeway)
 *   platprobe ww      write watch: 64 MiB MEM_WRITE_WATCH, each cycle writes every 4 KiB page then
 *                     GetWriteWatch(WRITE_WATCH_FLAG_RESET): us per written page and per cycle (row 15;
 *                     read the engine's vm.ww_faults counter beside it)
 *   platprobe affinity  CPU-bound work per 200 ms with SetThreadAffinityMask(1) and
 *                     SetProcessAffinityMask(1) against no mask (row 1: >= 0.95 of the unpinned rate) */
#include <windows.h>
#include <mmsystem.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define N 300
static LARGE_INTEGER qf;
static double lat[N];
static volatile unsigned long long sink;

static double now(void) { LARGE_INTEGER t; QueryPerformanceCounter(&t); return t.QuadPart * 1000.0 / qf.QuadPart; }
static int cmp(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return (x > y) - (x < y); }
static void rep(const char *name, int res, double want, int k)
{
    qsort(lat, k, sizeof(double), cmp);
    printf("wait %-26s res %2d want %4.1f  p50 %+7.3f  p99 %+7.3f  max %+7.3f ms\n", name, res, want,
           lat[k / 2] - want, lat[k * 99 / 100] - want, lat[k - 1] - want);
    fflush(stdout);
}

#define LOOP(label, call) do { int i_; for (i_ = 0; i_ < N; i_++) { double t0 = now(); call; lat[i_] = now() - t0; } \
    rep(label, res, 1.0, N); } while (0)

static void waits(void)
{
    SRWLOCK srw = SRWLOCK_INIT;
    CRITICAL_SECTION cs;
    CONDITION_VARIABLE cv = CONDITION_VARIABLE_INIT;
    volatile LONG word = 0;
    LONG cmpv = 0;
    int res;

    InitializeCriticalSection(&cs);
    for (res = 16; res >= 1; res -= 15)
    {
        if (res == 1) timeBeginPeriod(1);
        LOOP("Sleep(1)", Sleep(1));
        AcquireSRWLockExclusive(&srw);
        LOOP("SleepConditionVariableSRW(1)", SleepConditionVariableSRW(&cv, &srw, 1, 0));
        ReleaseSRWLockExclusive(&srw);
        EnterCriticalSection(&cs);
        LOOP("SleepConditionVariableCS(1)", SleepConditionVariableCS(&cv, &cs, 1));
        LeaveCriticalSection(&cs);
        LOOP("WaitOnAddress(1)", WaitOnAddress(&word, &cmpv, sizeof(LONG), 1));
        if (res == 1) timeEndPeriod(1);
    }
}

static void ww(void)
{
    const SIZE_T size = 64u << 20, pages = size >> 12;
    char *p = VirtualAlloc(NULL, size, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE);
    void **addr = malloc(pages * sizeof(void *));
    double tw = 0, tg = 0;
    ULONG_PTR n;
    DWORD gran;
    SIZE_T i;
    int c, cycles = 20;

    if (!p || !addr) { printf("ww: VirtualAlloc failed %lu\n", GetLastError()); return; }
    for (i = 0; i < size; i += 4096) p[i] = 1; /* first touch outside the timed cycles */
    n = pages; GetWriteWatch(WRITE_WATCH_FLAG_RESET, p, size, addr, &n, &gran);
    for (c = 0; c < cycles; c++)
    {
        double t0 = now();
        for (i = 0; i < size; i += 4096) p[i] = (char)c;
        tw += now() - t0;
        n = pages;
        t0 = now();
        GetWriteWatch(WRITE_WATCH_FLAG_RESET, p, size, addr, &n, &gran);
        tg += now() - t0;
        if (n != pages) printf("ww: cycle %d reported %lu of %lu pages\n", c, (unsigned long)n, (unsigned long)pages);
    }
    printf("ww pages %lu cycles %d  write %.3f us/page  get+reset %.3f us/page  cycle %.2f ms\n",
           (unsigned long)pages, cycles, tw * 1000.0 / (pages * cycles), tg * 1000.0 / (pages * cycles),
           (tw + tg) / cycles);
    fflush(stdout);
}

static double work(double ms)
{
    double t0 = now(), n = 0;
    while (now() - t0 < ms) { unsigned long long x = sink; int i; for (i = 0; i < 100000; i++) x = x * 6364136223846793005ull + 1; sink = x; n++; }
    return n;
}

static void affinity(void)
{
    DWORD_PTR pm, sm;
    double base, t1, p1;
    GetProcessAffinityMask(GetCurrentProcess(), &pm, &sm);
    Sleep(1); work(200);
    base = work(200);
    SetThreadAffinityMask(GetCurrentThread(), 1); Sleep(1);
    t1 = work(200);
    SetThreadAffinityMask(GetCurrentThread(), pm);
    SetProcessAffinityMask(GetCurrentProcess(), 1); Sleep(1);
    p1 = work(200);
    SetProcessAffinityMask(GetCurrentProcess(), pm); Sleep(1);
    printf("affinity none %.0f  thread mask 1 %.0f (%.2f)  process mask 1 %.0f (%.2f)\n", base, t1, t1 / base, p1, p1 / base);
    fflush(stdout);
}

int main(int argc, char **argv)
{
    QueryPerformanceFrequency(&qf);
    if (argc < 2) { printf("usage: platprobe waits|ww|affinity\n"); return 2; }
    if (!strcmp(argv[1], "waits")) waits();
    else if (!strcmp(argv[1], "ww")) ww();
    else if (!strcmp(argv[1], "affinity")) affinity();
    else return 2;
    return 0;
}
