/* x64_threads.exe: a small multithreaded x86-64 program for VMMate's emulator on native arm64
 * Wine. Four threads (CreateThread: native kernel32 starts each thread in x64
 * code) do LOCK-prefixed increments on a shared counter, take a critical section around a plain
 * counter, and pass messages through a flag/data pair that only works under x86's TSO ordering
 * (the emulator's memory-ordering mode decides; reported, not asserted, with VMMATE_X86_TSO=none).
 *
 * Build: x86_64-w64-mingw32-clang -O2 x64_threads.c
 */
#include <windows.h>
#include <stdio.h>

#define THREADS 4
#define ITERS 200000
#define MSGS 200000

static volatile LONG locked_count;
static LONG cs_count;
static CRITICAL_SECTION cs;

static volatile LONG data, flag;
static LONG violations;

static DWORD WINAPI worker(void *arg)
{
    int i;
    for (i = 0; i < ITERS; i++)
    {
        InterlockedIncrement(&locked_count);
        if ((i & 63) == 0)
        {
            EnterCriticalSection(&cs);
            cs_count++;
            LeaveCriticalSection(&cs);
        }
    }
    return (DWORD)(ULONG_PTR)arg;
}

/* message passing: the writer stores data then flag; on x86 a reader that sees flag == n also
 * sees data == n (stores are not reordered with stores, loads not with loads). */
static DWORD WINAPI writer(void *arg)
{
    LONG n;
    for (n = 1; n <= MSGS; n++)
    {
        data = n;
        flag = n;
    }
    return 0;
}

static DWORD WINAPI reader(void *arg)
{
    LONG seen = 0, bad = 0;
    while (seen < MSGS)
    {
        LONG f = flag;
        LONG d = data;
        if (d < f) bad++;
        seen = f;
    }
    violations = bad;
    return 0;
}

int main(void)
{
    HANDLE h[THREADS], rw[2];
    DWORD code, sum = 0;
    int i;

    InitializeCriticalSection(&cs);
    for (i = 0; i < THREADS; i++) h[i] = CreateThread(NULL, 0, worker, (void *)(ULONG_PTR)(i + 1), 0, NULL);
    WaitForMultipleObjects(THREADS, h, TRUE, INFINITE);
    for (i = 0; i < THREADS; i++)
    {
        GetExitCodeThread(h[i], &code);
        sum += code;
        CloseHandle(h[i]);
    }
    printf("threads: %d, exit codes sum %lu (expect %d)\n", THREADS, sum, THREADS * (THREADS + 1) / 2);
    printf("interlocked: %ld (expect %d)\n", locked_count, THREADS * ITERS);
    printf("critical section: %ld (expect %d)\n", cs_count, THREADS * ((ITERS + 63) / 64));

    rw[0] = CreateThread(NULL, 0, reader, NULL, 0, NULL);
    rw[1] = CreateThread(NULL, 0, writer, NULL, 0, NULL);
    WaitForMultipleObjects(2, rw, TRUE, INFINITE);
    printf("message passing: %ld ordering violations in %d messages\n", violations, MSGS);
    DeleteCriticalSection(&cs);
    printf("%s\n", locked_count == THREADS * ITERS && sum == THREADS * (THREADS + 1) / 2 ? "threads ok" : "threads FAILED");
    return 0;
}
