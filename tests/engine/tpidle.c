/* Thread-pool idle workers (TP-RUST; Wine 11.21's 60 s THREADPOOL_WORKER_TIMEOUT): workers a
 * burst spawned are still alive after an idle gap longer than Wine 11.0's 5 s, as on Windows (about 67 s).
 * Burst 1 runs <n> concurrent work callbacks on the default pool; each new worker (told apart by a TLS marker, so
 * a reused thread id cannot hide a new thread) duplicates a handle to itself. After <gap> seconds idle, every one
 * of those handles must still be unsignaled (the thread alive). Burst 2 then runs as a liveness check; the number
 * of workers it adds is printed only (Wine may add one when a single PTP_WORK queues while another runs).
 * Prints "tpidle ok", or "tpidle FAIL" and exit 1 when a burst-1 worker exited during the gap or burst 1 ran on
 * one worker (not discriminating); exit 2 when a burst did not finish in 30 s, exit 3 on an API failure.
 * Usage: tpidle.exe [gap seconds (7, 1-50)] [callbacks per burst (4, 2-16)]. */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

#define MAXW 64
static DWORD slot;
static volatile LONG running, peak, fresh, done, nw;
static HANDLE workers[MAXW];

static void CALLBACK work(PTP_CALLBACK_INSTANCE inst, void *ctx, PTP_WORK w)
{
    LONG now = InterlockedIncrement(&running), p;
    (void)inst; (void)ctx; (void)w;
    while ((p = peak) < now && InterlockedCompareExchange(&peak, now, p) != p) {}
    if (!TlsGetValue(slot))
    {
        LONG k = InterlockedIncrement(&nw) - 1;
        TlsSetValue(slot, (void *)1);
        InterlockedIncrement(&fresh);
        if (k < MAXW)
            DuplicateHandle(GetCurrentProcess(), GetCurrentThread(), GetCurrentProcess(), &workers[k],
                            SYNCHRONIZE, FALSE, 0);
    }
    /* long enough that the burst's callbacks overlap and the pool adds workers */
    Sleep(300);
    InterlockedDecrement(&running);
    InterlockedIncrement(&done);
}

static int burst(PTP_WORK w, int n)
{
    DWORD t0 = GetTickCount();
    int k;
    fresh = 0;
    peak = 0;
    done = 0;
    for (k = 0; k < n; k++) SubmitThreadpoolWork(w);
    while (done < n)
    {
        if (GetTickCount() - t0 > 30000) return 0;
        Sleep(10);
    }
    WaitForThreadpoolWorkCallbacks(w, FALSE);
    return 1;
}

static void __attribute__((noreturn)) stop(int code, const char *why)
{
    printf("tpidle FAIL: %s\n", why);
    fflush(stdout);
    ExitProcess(code);
}

int main(int argc, char **argv)
{
    int gap = argc > 1 ? atoi(argv[1]) : 7, n = argc > 2 ? atoi(argv[2]) : 4, k, n1, gone = 0;
    LONG peak1;
    PTP_WORK w = NULL;

    if (gap < 1 || gap > 50) gap = 7;
    if (n < 2 || n > 16) n = 4;
    if ((slot = TlsAlloc()) == TLS_OUT_OF_INDEXES || !(w = CreateThreadpoolWork(work, NULL, NULL)))
        stop(3, "TlsAlloc or CreateThreadpoolWork failed");
    if (!burst(w, n)) stop(2, "the first burst did not finish in 30 s");
    peak1 = peak;
    n1 = nw < MAXW ? nw : MAXW;
    for (k = 0; k < n1; k++)
        if (!workers[k]) stop(3, "DuplicateHandle failed");
    Sleep(gap * 1000);
    for (k = 0; k < n1; k++)
        if (WaitForSingleObject(workers[k], 0) != WAIT_TIMEOUT) gone++;
    if (!burst(w, n)) stop(2, "the second burst did not finish in 30 s");
    printf("burst 1: %d workers, %ld callbacks at once; after %d s idle: %d of them exited; burst 2 added %ld\n", n1,
           peak1, gap, gone, fresh);
    CloseThreadpoolWork(w);
    if (peak1 < 2 || n1 < 2) stop(1, "not discriminating (the first burst ran on one worker)");
    printf(gone ? "tpidle FAIL\n" : "tpidle ok\n");
    fflush(stdout);
    ExitProcess(gone ? 1 : 0);
}
