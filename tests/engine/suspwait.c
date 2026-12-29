/* SuspendThread + GetThreadContext + ResumeThread against threads that keep entering and leaving
 * untimed waits (Firefox's UI thread stuck in NtGetContextThread at close).
 *
 * Each worker loops: wait (untimed) on its own semaphore, bump its counter, call a few cheap native
 * functions, wait again. The main thread releases a worker's semaphore, spins a varying while (so
 * the suspension lands anywhere in the worker's run between two waits: in emulated code, in a
 * native call, on the way into one), suspends it, reads its context and resumes it. A suspension
 * that the worker never answers leaves GetThreadContext waiting for ever: a watchdog thread sees
 * the main thread make no progress for 5 s, prints which iteration stalled, and exits 3.
 *
 * Usage: suspwait.exe [seconds (default 10)] [workers (default 4)]. Prints "suspwait ok" and
 * exits 0 when every suspension was answered and each context is in user space.
 * Build: x86_64-w64-mingw32-gcc -O1 suspwait.c (also i686 and aarch64). */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

#define MAXW 16
static HANDLE sems[MAXW], threads[MAXW];
static volatile LONG counts[MAXW];
static volatile LONG progress, stage, cur_worker;

static DWORD WINAPI worker(void *arg)
{
    int k = (int)(INT_PTR)arg;
    for (;;)
    {
        if (WaitForSingleObject(sems[k], INFINITE)) return 1;
        InterlockedIncrement(&counts[k]);
        GetCurrentThreadId();
        GetTickCount();
        SwitchToThread();
    }
}

static DWORD WINAPI watchdog(void *arg)
{
    LONG last = -1;
    for (;;)
    {
        Sleep(5000);
        if (progress == last)
        {
            static const char *names[] = { "release", "SuspendThread", "GetThreadContext", "ResumeThread" };
            printf("suspwait STALL: no progress for 5 s at iteration %ld (worker %ld, in %s)\n", progress,
                   cur_worker, names[stage & 3]);
            fflush(stdout);
            ExitProcess(3);
        }
        last = progress;
    }
}

int main(int argc, char **argv)
{
    int secs = argc > 1 ? atoi(argv[1]) : 10, nw = argc > 2 ? atoi(argv[2]) : 4, k, bad = 0;
    DWORD start;
    CONTEXT c;
    unsigned rnd = 12345;
    LONG total = 0;

    if (nw < 1 || nw > MAXW) nw = 4;
    for (k = 0; k < nw; k++)
    {
        sems[k] = CreateSemaphoreA(NULL, 0, 0x7fffffff, NULL);
        threads[k] = CreateThread(NULL, 0, worker, (void *)(INT_PTR)k, 0, NULL);
    }
    CreateThread(NULL, 0, watchdog, NULL, 0, NULL);
    Sleep(50);
    start = GetTickCount();
    while (GetTickCount() - start < (DWORD)secs * 1000)
    {
        volatile unsigned spin;
        k = (int)(progress % nw);
        cur_worker = k;
        stage = 0;
        ReleaseSemaphore(sems[k], 1, NULL);
        rnd = rnd * 1103515245 + 12345;
        for (spin = (rnd >> 16) % 4000; spin; spin--) ;
        stage = 1;
        if (SuspendThread(threads[k]) == (DWORD)-1) { printf("SuspendThread failed %lu\n", GetLastError()); return 1; }
        stage = 2;
        memset(&c, 0, sizeof(c));
        c.ContextFlags = CONTEXT_CONTROL | CONTEXT_INTEGER;
        if (!GetThreadContext(threads[k], &c)) { printf("GetThreadContext failed %lu\n", GetLastError()); return 1; }
#ifdef __x86_64__
        if (!c.Rip || c.Rip >> 47) { if (bad++ < 5) printf("bad rip %p\n", (void *)c.Rip); }
#elif defined(__i386__)
        if (!c.Eip) { if (bad++ < 5) printf("bad eip 0\n"); }
#endif
        stage = 3;
        ResumeThread(threads[k]);
        InterlockedIncrement(&progress);
    }
    for (k = 0; k < nw; k++) total += counts[k];
    printf("%ld suspensions of %d workers in %d s (%ld worker wake-ups), %d bad contexts\n", progress, nw, secs,
           total, bad);
    printf(bad ? "suspwait FAIL\n" : "suspwait ok\n");
    fflush(stdout);
    ExitProcess(bad ? 1 : 0);
}
