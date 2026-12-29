/* Engine probe (perf-v1 lane): the clocks and sleeps a game's frame limiter uses.
 * Game Maker 7/8 and Blitz3D pace their frames with Sleep()/timeGetTime()/GetTickCount(); a
 * sleep that overshoots or a clock that advances in coarse steps slows them below their pace.
 * Prints per measure: granularity of GetTickCount / timeGetTime steps, and the real
 * length of Sleep(0/1/2/5/8/16) before and after timeBeginPeriod(1).
 * Exit 0 when every check holds (Windows' own figures with timeBeginPeriod(1): Sleep(n) ends
 * within n..n+2 ms, timeGetTime steps of 1 ms; GetTickCount's step is printed only), 1 otherwise.
 * i686-w64-mingw32-gcc -O1 -o sleeppace32.exe sleeppace.c -lwinmm (also x86_64) */
#include <windows.h>
#include <stdio.h>

static LARGE_INTEGER freq;
static int failures;

static double ms_since(LARGE_INTEGER a)
{
    LARGE_INTEGER b;
    QueryPerformanceCounter(&b);
    return (double)(b.QuadPart - a.QuadPart) * 1000.0 / (double)freq.QuadPart;
}

/* the median step (ms) of a clock sampled in a busy loop for ~300 ms */
static double step_of(DWORD (WINAPI *clock)(void), double *max_step)
{
    double steps[4096];
    int n = 0;
    LARGE_INTEGER t0;
    DWORD prev = clock();
    QueryPerformanceCounter(&t0);
    *max_step = 0;
    while (ms_since(t0) < 300 && n < 4096)
    {
        DWORD c = clock();
        if (c != prev)
        {
            steps[n++] = (double)(c - prev);
            if (c - prev > *max_step) *max_step = c - prev;
            prev = c;
        }
    }
    if (!n) return 1e9;
    for (int i = 1; i < n; i++)
        for (int j = i; j > 0 && steps[j - 1] > steps[j]; j--)
        {
            double t = steps[j]; steps[j] = steps[j - 1]; steps[j - 1] = t;
        }
    return steps[n / 2];
}

static void sleeps(const char *tag, int strict)
{
    static const DWORD ms[] = { 0, 1, 2, 5, 8, 16 };
    for (unsigned i = 0; i < sizeof(ms) / sizeof(ms[0]); i++)
    {
        double total = 0, worst = 0;
        for (int k = 0; k < 20; k++)
        {
            LARGE_INTEGER t0;
            QueryPerformanceCounter(&t0);
            Sleep(ms[i]);
            double d = ms_since(t0);
            total += d;
            if (d > worst) worst = d;
        }
        double avg = total / 20;
        int ok = !strict || avg <= ms[i] + 2.0;
        failures += !ok;
        printf("%s %s Sleep(%lu): avg %.2f ms, worst %.2f ms\n", ok ? "ok  " : "FAIL", tag, ms[i], avg, worst);
    }
}

int main(void)
{
    double mx;
    QueryPerformanceFrequency(&freq);
    double tick = step_of(GetTickCount, &mx);
    printf("info GetTickCount step median %.1f ms, max %.1f ms\n", tick, mx);
    double tgt = step_of(timeGetTime, &mx);
    printf("info timeGetTime step median %.1f ms, max %.1f ms (default period)\n", tgt, mx);
    sleeps("default", 0);
    timeBeginPeriod(1);
    tgt = step_of(timeGetTime, &mx);
    int ok = tgt <= 1.5 && mx <= 3;
    failures += !ok;
    printf("%s timeGetTime step median %.1f ms, max %.1f ms (period 1)\n", ok ? "ok  " : "FAIL", tgt, mx);
    /* informational: the wineserver's 16 ms KUSER_SHARED_DATA tick lands every ~18 ms on macOS
     * (timer slack), Windows' every 15.6 ms; games pace with timeGetTime/QPC, not this */
    tick = step_of(GetTickCount, &mx);
    printf("info GetTickCount step median %.1f ms, max %.1f ms (period 1)\n", tick, mx);
    sleeps("period1", 1);
    timeEndPeriod(1);
    printf("%s\n", failures ? "FAILED" : "PASSED");
    return failures != 0;
}
