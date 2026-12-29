/* WakeAllConditionVariable must wake every thread in a timed SleepConditionVariableSRW
 * (Firefox's thread pools at shutdown). Workers wait for a generation change with a 30 s
 * timeout; the main thread bumps the generation under the lock and wakes all, then waits up to 5 s
 * for every worker to see it. A worker that sleeps through the wake (its 30 s timeout ends it)
 * fails the round: "cvwakeall STALL" and exit 3. Prints "cvwakeall ok" otherwise.
 * Usage: cvwakeall.exe [seconds (10)] [workers (8)]. */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

static SRWLOCK lock = SRWLOCK_INIT;
static CONDITION_VARIABLE cv = CONDITION_VARIABLE_INIT;
static volatile LONG gen, seen[64], timeouts;

static DWORD WINAPI worker(void *arg)
{
    int k = (int)(INT_PTR)arg;
    LONG mine = 0;
    AcquireSRWLockExclusive(&lock);
    for (;;)
    {
        while (gen == mine)
        {
            if (!SleepConditionVariableSRW(&cv, &lock, 30000, 0) && GetLastError() == ERROR_TIMEOUT)
                InterlockedIncrement(&timeouts);
        }
        mine = gen;
        InterlockedExchange(&seen[k], mine);
    }
}

int main(int argc, char **argv)
{
    int secs = argc > 1 ? atoi(argv[1]) : 10, nw = argc > 2 ? atoi(argv[2]) : 8, k, rounds = 0;
    DWORD start;

    if (nw < 1 || nw > 64) nw = 8;
    for (k = 0; k < nw; k++) CloseHandle(CreateThread(NULL, 0, worker, (void *)(INT_PTR)k, 0, NULL));
    Sleep(100);
    start = GetTickCount();
    while (GetTickCount() - start < (DWORD)secs * 1000)
    {
        LONG g;
        DWORD t0;
        AcquireSRWLockExclusive(&lock);
        g = ++gen;
        ReleaseSRWLockExclusive(&lock);
        WakeAllConditionVariable(&cv);
        t0 = GetTickCount();
        for (k = 0; k < nw; k++)
        {
            while (seen[k] != g)
            {
                if (GetTickCount() - t0 > 5000)
                {
                    printf("cvwakeall STALL: round %d, worker %d did not wake within 5 s (%ld timeouts)\n", rounds, k,
                           timeouts);
                    fflush(stdout);
                    ExitProcess(3);
                }
                if ((rounds & 7) == 0) SwitchToThread();
            }
        }
        rounds++;
        /* let the workers settle into their waits sometimes, wake them mid-way other times */
        if (rounds & 1) Sleep(rounds % 3);
    }
    printf("%d rounds of %d workers in %d s, %ld timeouts\n", rounds, nw, secs, timeouts);
    printf(timeouts ? "cvwakeall FAIL\n" : "cvwakeall ok\n");
    fflush(stdout);
    ExitProcess(timeouts ? 1 : 0);
}
