/*
 * Engine probe `prioself` (docs/designs/pecores.md "T2"). A thread's own SetThreadPriority and a new
 * thread's start priority, which T2 answers in the process (vmmate-nt cpus.rs vmm_pe_prio_self_set /
 * vmm_pe_prio_start) instead of a query, against Windows' table (MSDN "Scheduling Priorities"):
 *
 *   self      for each priority class, a non-first thread sets every relative level on itself; GetThreadPriority
 *             returns it, and THREAD_PRIORITY_ERROR_RETURN never appears; out-of-range values fail as on Windows
 *   start     a thread created running and one created suspended (then resumed) start at THREAD_PRIORITY_NORMAL
 *   other     another thread's set on a running target is what the target reads next (PRIOSELF_SETTLE=1: the first
 *             set waits until the target runs; without it the first set races the target's start, which
 *             VMMATE_NT_ON=prio_verify counts as up to one prio.local_mismatch per process: the start's local
 *             answer was taken before the set, whose record and epoch bump make the next wait read again)
 *   classflip the class changes between two self sets; the second set's result follows the new class
 *
 * Output: "FAIL <line>: ..." per failed check, then "PRIOSELF PASS" (exit 0) or "PRIOSELF FAIL (n failures)" (exit 1).
 * Build: <mingw>-clang -O1 prioself.c   (aarch64 native, x86_64 emulated, i686 WoW64)
 */
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

static LONG failures;
#define CHECK(c, ...) do { if (!(c)) { InterlockedIncrement(&failures); printf("FAIL %d: ", __LINE__); printf(__VA_ARGS__); printf("\n"); } } while (0)

static const DWORD classes[] = { IDLE_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
                                 ABOVE_NORMAL_PRIORITY_CLASS, HIGH_PRIORITY_CLASS };
static const int levels[] = { THREAD_PRIORITY_IDLE, THREAD_PRIORITY_LOWEST, THREAD_PRIORITY_BELOW_NORMAL,
                              THREAD_PRIORITY_NORMAL, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_HIGHEST,
                              THREAD_PRIORITY_TIME_CRITICAL };

static DWORD WINAPI self_main(void *arg)
{
    int rounds = (int)(INT_PTR)arg, r, c, l;
    for (r = 0; r < rounds; r++)
        for (c = 0; c < (int)(sizeof(classes) / sizeof(classes[0])); c++) {
            CHECK(SetPriorityClass(GetCurrentProcess(), classes[c]), "SetPriorityClass %lx error %lu", classes[c], GetLastError());
            for (l = 0; l < (int)(sizeof(levels) / sizeof(levels[0])); l++) {
                CHECK(SetThreadPriority(GetCurrentThread(), levels[l]), "class %lx set %d error %lu", classes[c], levels[l], GetLastError());
                CHECK(GetThreadPriority(GetCurrentThread()) == levels[l], "class %lx set %d got %d", classes[c], levels[l],
                      GetThreadPriority(GetCurrentThread()));
            }
            SetLastError(0xdeadbeef);
            CHECK(!SetThreadPriority(GetCurrentThread(), 3), "class %lx set 3 succeeded", classes[c]);
            CHECK(!SetThreadPriority(GetCurrentThread(), -3), "class %lx set -3 succeeded", classes[c]);
            CHECK(GetThreadPriority(GetCurrentThread()) == THREAD_PRIORITY_TIME_CRITICAL, "class %lx after bad sets got %d",
                  classes[c], GetThreadPriority(GetCurrentThread()));
        }
    SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS);
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
    return 0;
}

static volatile LONG stop, seen;
static DWORD WINAPI start_main(void *arg)
{
    *(int *)arg = GetThreadPriority(GetCurrentThread());
    return 0;
}

static DWORD WINAPI spin_main(void *arg)
{
    (void)arg;
    while (!stop) { InterlockedExchange(&seen, GetThreadPriority(GetCurrentThread())); Sleep(1); }
    return 0;
}

static void run(LPTHREAD_START_ROUTINE fn, void *arg, DWORD flags, int resume)
{
    HANDLE t = CreateThread(NULL, 0, fn, arg, flags, NULL);
    CHECK(t != NULL, "CreateThread error %lu", GetLastError());
    if (!t) return;
    if (resume) ResumeThread(t);
    CHECK(WaitForSingleObject(t, 60000) == WAIT_OBJECT_0, "thread did not finish");
    CloseHandle(t);
}

int main(void)
{
    int i, p;
    HANDLE t;

    run(self_main, (void *)(INT_PTR)3, 0, 0);

    for (i = 0; i < 50; i++) {
        p = 99; run(start_main, &p, 0, 0);
        CHECK(p == THREAD_PRIORITY_NORMAL, "running start %d got %d", i, p);
        p = 99; run(start_main, &p, CREATE_SUSPENDED, 1);
        CHECK(p == THREAD_PRIORITY_NORMAL, "suspended start %d got %d", i, p);
    }
    SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
    p = 99; run(start_main, &p, 0, 0);
    CHECK(p == THREAD_PRIORITY_NORMAL, "start in HIGH class got %d", p);
    SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS);

    stop = 0; seen = 99;
    t = CreateThread(NULL, 0, spin_main, NULL, 0, NULL);
    if (getenv("PRIOSELF_SETTLE")) while (seen != THREAD_PRIORITY_NORMAL) Sleep(1);
    for (i = 0; i < (int)(sizeof(levels) / sizeof(levels[0])); i++) {
        DWORD end = GetTickCount() + 5000;
        CHECK(SetThreadPriority(t, levels[i]), "other set %d error %lu", levels[i], GetLastError());
        while (seen != levels[i] && GetTickCount() < end) Sleep(1);
        CHECK(seen == levels[i], "other set %d: target reads %ld", levels[i], seen);
    }
    stop = 1; WaitForSingleObject(t, 10000); CloseHandle(t);

    for (i = 0; i < 20; i++) {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        SetPriorityClass(GetCurrentProcess(), i & 1 ? IDLE_PRIORITY_CLASS : HIGH_PRIORITY_CLASS);
        CHECK(SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST), "classflip %d set error %lu", i, GetLastError());
        CHECK(GetThreadPriority(GetCurrentThread()) == THREAD_PRIORITY_LOWEST, "classflip %d got %d", i,
              GetThreadPriority(GetCurrentThread()));
    }
    SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS);

    if (failures) { printf("PRIOSELF FAIL (%ld failures)\n", failures); return 1; }
    printf("PRIOSELF PASS\n");
    return 0;
}
