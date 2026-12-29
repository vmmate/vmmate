/* Smoke test for suspend/resume holds across 64 threads: suspending all 64 spinning threads,
 * reading their contexts, exercising nested holds and ThreadSuspendCount, then resuming all 64
 * for 300 rounds must never strand a thread parked.
 * Prints "lsus holds ok rounds=300 threads=64" on success.
 *
 * Explicit "--server" mode (for SERVER default and ON+OFF control): runs the same 300-round smoke
 * and additionally verifies in round 0 that all 64 worker counters stay frozen across a >=25 ms
 * observation window while held and move again after release, printing a machine-readable
 * "lsus freeze" line.
 *
 * Explicit "--routes" mode (for SERVER default; never claimed to pass under local diagnostic
 * VMMATE_NT_ON=suspfast): suspends a spinning worker through its original low handle while a
 * same-process unmirrored high-index (>= 16384) thread-handle alias and a non-inheriting
 * cross-process OpenThread child only query/resume, verifying freeze and post-release movement on
 * both holds, bracketing the child run on stderr, and printing
 * "lsus routes ok low_idx=... high_idx=... xproc_tid=..." only after both cases and clean join.
 * Build: {x86_64,i686}-w64-mingw32-gcc -O1 -Wall -Wextra -Werror lsus_holds.c */
#include <windows.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define NTHREADS 64
#define NROUNDS  300
#define THREAD_SUSPEND_COUNT 35
#define REGION_ENTRIES 16384u
#define MAX_HIGH_DUPS  20000u
#define VMM_SYNC_HBASE 0x20000000u
#define VMM_SYNC_HSPAN (1u << 22)
#define FREEZE_MIN_MS  25u
#define FREEZE_MIN_SAMPLES 5
#define FREEZE_MAX_ATTEMPTS 60

#ifndef THREAD_SUSPEND_RESUME
#define THREAD_SUSPEND_RESUME 0x0002
#endif
#ifndef THREAD_QUERY_LIMITED_INFORMATION
#define THREAD_QUERY_LIMITED_INFORMATION 0x0800
#endif

typedef LONG (WINAPI *pNtQueryInformationThread)(HANDLE, ULONG, PVOID, ULONG, PULONG);

static struct {
    ULONG count;
    char pad[60];
} workers[NTHREADS];

static ULONG stop;
static HANDLE route_dups[MAX_HIGH_DUPS];

static ULONG load_u32(ULONG *p)
{
    return __atomic_load_n(p, __ATOMIC_RELAXED);
}

static void store_u32(ULONG *p, ULONG v)
{
    __atomic_store_n(p, v, __ATOMIC_RELAXED);
}

static DWORD WINAPI spin(void *arg)
{
    int idx = (int)(INT_PTR)arg;
    while (!load_u32(&stop))
        store_u32(&workers[idx].count, load_u32(&workers[idx].count) + 1u);
    return 0;
}

static int wait_progress(const ULONG *snap, int round)
{
    DWORD start = GetTickCount();
    for (;;)
    {
        int stuck = -1, i;
        for (i = 0; i < NTHREADS; i++)
        {
            if (load_u32(&workers[i].count) == snap[i])
            {
                stuck = i;
                break;
            }
        }
        if (stuck < 0)
            return 0;
        if ((DWORD)(GetTickCount() - start) >= 5000u)
        {
            printf("stuck thread %d round %d\n", stuck, round);
            return 1;
        }
        Sleep(1);
    }
}

static int wait_worker0_move(ULONG snap, ULONG *out_after, const char *phase)
{
    DWORD start = GetTickCount();
    for (;;)
    {
        ULONG cur = load_u32(&workers[0].count);
        if (cur != snap)
        {
            if (out_after)
                *out_after = cur;
            return 0;
        }
        if ((DWORD)(GetTickCount() - start) >= 5000u)
        {
            printf("worker 0 stuck after %s (count=%lu)\n", phase, (unsigned long)snap);
            return 1;
        }
        Sleep(1);
    }
}

static int sync_context_control(HANDLE thread, const char *phase)
{
    CONTEXT ctx;
    memset(&ctx, 0, sizeof(ctx));
    ctx.ContextFlags = CONTEXT_CONTROL;
    if (!GetThreadContext(thread, &ctx))
    {
        printf("%s GetThreadContext err=%lu\n", phase, (unsigned long)GetLastError());
        return 1;
    }
    return 0;
}

struct freeze_sample {
    ULONG before[NTHREADS];
    ULONG after;
    ULONG elapsed_ms;
};

static int observe_frozen(const char *phase, int nworkers, struct freeze_sample *sample)
{
    ULONG after0;
    DWORD start;
    DWORD elapsed = 0;
    int attempt, i;

    if (nworkers < 1 || nworkers > NTHREADS)
    {
        printf("freeze failed phase=%s invalid nworkers=%d\n", phase, nworkers);
        return 1;
    }

    for (i = 0; i < nworkers; i++)
        sample->before[i] = load_u32(&workers[i].count);
    after0 = sample->before[0];
    start = GetTickCount();

    for (attempt = 0; attempt < FREEZE_MAX_ATTEMPTS; attempt++)
    {
        Sleep(5);
        elapsed = (DWORD)(GetTickCount() - start);
        for (i = 0; i < nworkers; i++)
        {
            ULONG cur = load_u32(&workers[i].count);
            if (i == 0)
                after0 = cur;
            if (cur != sample->before[i])
            {
                printf("freeze failed phase=%s worker=%d moved during hold before=%lu cur=%lu elapsed_ms=%lu attempt=%d\n",
                       phase, i, (unsigned long)sample->before[i], (unsigned long)cur,
                       (unsigned long)elapsed, attempt);
                return 1;
            }
        }
        if (elapsed >= FREEZE_MIN_MS && attempt + 1 >= FREEZE_MIN_SAMPLES)
            break;
    }
    if (elapsed < FREEZE_MIN_MS)
    {
        printf("freeze failed phase=%s short window elapsed_ms=%lu\n",
               phase, (unsigned long)elapsed);
        return 1;
    }
    sample->after = after0;
    sample->elapsed_ms = (ULONG)elapsed;
    return 0;
}

static int finish_freeze(const char *phase, const char *wait_tag,
                         const struct freeze_sample *sample)
{
    ULONG resume_base = load_u32(&workers[0].count);
    ULONG resume_after = 0;

    if (wait_worker0_move(resume_base, &resume_after, wait_tag))
        return 1;
    printf("lsus freeze phase=%s held_before=%lu held_after=%lu elapsed_ms=%lu "
           "resume_before=%lu resume_after=%lu\n",
           phase, (unsigned long)sample->before[0], (unsigned long)sample->after,
           (unsigned long)sample->elapsed_ms, (unsigned long)resume_base,
           (unsigned long)resume_after);
    return 0;
}

static int wine_handle_index(HANDLE h, ULONG *out_idx)
{
    ULONGLONG v = (ULONGLONG)(UINT_PTR)h;
    ULONG h32;
    if (!h || (INT_PTR)h < 0 || v > 0xffffffffULL)
        return 0;
    h32 = (ULONG)v;
    if (h32 < 4u)
        return 0;
    /* Exclude K3 local sync handle range [VMM_SYNC_HBASE + 4, VMM_SYNC_HBASE + 4 + VMM_SYNC_HSPAN). */
    if ((ULONG)(h32 - (VMM_SYNC_HBASE + 4u)) < VMM_SYNC_HSPAN)
        return 0;
    *out_idx = (h32 >> 2) - 1u;
    return 1;
}

static int run_smoke(pNtQueryInformationThread qit, int server_mode)
{
    HANDLE threads[NTHREADS];
    ULONG snap[NTHREADS];
    struct freeze_sample held = {{0}, 0, 0};
    int i, r;

    store_u32(&stop, 0);
    for (i = 0; i < NTHREADS; i++)
    {
        store_u32(&workers[i].count, 0);
        snap[i] = 0;
        threads[i] = CreateThread(NULL, 0, spin, (void *)(INT_PTR)i, 0, NULL);
        if (!threads[i])
        {
            printf("CreateThread %d failed err=%lu\n", i, (unsigned long)GetLastError());
            return 1;
        }
    }

    if (wait_progress(snap, -1))
        return 1;

    for (r = 0; r < NROUNDS; r++)
    {
        for (i = 0; i < NTHREADS; i++)
        {
            DWORD prev = SuspendThread(threads[i]);
            if (prev != 0)
            {
                printf("SuspendThread thread %d round %d prev=%lu err=%lu\n",
                       i, r, (unsigned long)prev, (unsigned long)GetLastError());
                return 1;
            }
        }
        for (i = 0; i < NTHREADS; i++)
        {
            CONTEXT ctx;
            memset(&ctx, 0, sizeof(ctx));
            ctx.ContextFlags = CONTEXT_CONTROL;
            if (!GetThreadContext(threads[i], &ctx))
            {
                printf("GetThreadContext thread %d round %d err=%lu\n",
                       i, r, (unsigned long)GetLastError());
                return 1;
            }
        }
        if (server_mode && r == 0)
        {
            if (observe_frozen("smoke", NTHREADS, &held))
                return 1;
        }
        for (i = 0; i < NTHREADS; i += 4)
        {
            DWORD prev = SuspendThread(threads[i]);
            if (prev != 1)
            {
                printf("nested SuspendThread thread %d round %d prev=%lu err=%lu\n",
                       i, r, (unsigned long)prev, (unsigned long)GetLastError());
                return 1;
            }
            prev = ResumeThread(threads[i]);
            if (prev != 2)
            {
                printf("nested ResumeThread thread %d round %d prev=%lu err=%lu\n",
                       i, r, (unsigned long)prev, (unsigned long)GetLastError());
                return 1;
            }
        }
        {
            ULONG sc = 0;
            LONG st = qit(threads[0], THREAD_SUSPEND_COUNT, &sc, sizeof(sc), NULL);
            if (st != 0 || sc != 1)
            {
                printf("ThreadSuspendCount round %d st=0x%08lx sc=%lu\n",
                       r, (unsigned long)st, (unsigned long)sc);
                return 1;
            }
        }
        for (i = 0; i < NTHREADS; i++)
            snap[i] = load_u32(&workers[i].count);
        if (server_mode && r == 0)
        {
            for (i = 0; i < NTHREADS; i++)
            {
                if (snap[i] != held.before[i])
                {
                    printf("freeze failed phase=smoke worker=%d moved before release held=%lu snap=%lu\n",
                           i, (unsigned long)held.before[i], (unsigned long)snap[i]);
                    return 1;
                }
            }
        }
        for (i = 0; i < NTHREADS; i++)
        {
            DWORD prev = ResumeThread(threads[i]);
            if (prev != 1)
            {
                printf("ResumeThread thread %d round %d prev=%lu err=%lu\n",
                       i, r, (unsigned long)prev, (unsigned long)GetLastError());
                return 1;
            }
        }
        if (server_mode && r == 0)
        {
            ULONG sc = 0xffffffffu;
            LONG st = qit(threads[0], THREAD_SUSPEND_COUNT, &sc, sizeof(sc), NULL);
            if (st != 0 || sc != 0)
            {
                printf("ThreadSuspendCount after resume round %d st=0x%08lx sc=%lu\n",
                       r, (unsigned long)st, (unsigned long)sc);
                return 1;
            }
            if (finish_freeze("smoke", "smoke-resume", &held))
                return 1;
        }
        if (wait_progress(snap, r))
            return 1;
    }

    store_u32(&stop, 1);
    for (i = 0; i < NTHREADS; i++)
    {
        DWORD wr = WaitForSingleObject(threads[i], 5000);
        if (wr != WAIT_OBJECT_0)
        {
            printf("join thread %d failed wr=0x%08lx err=%lu\n",
                   i, (unsigned long)wr, (unsigned long)GetLastError());
            return 1;
        }
        CloseHandle(threads[i]);
    }
    printf("lsus holds ok rounds=%d threads=%d\n", NROUNDS, NTHREADS);
    return 0;
}

static int run_routes_child(pNtQueryInformationThread qit, const char *tid_str)
{
    char *end = NULL;
    unsigned long raw_tid;
    HANDLE h;
    ULONG sc = 0xffffffffu;
    LONG st;
    DWORD prev;

    if (!tid_str || tid_str[0] < '0' || tid_str[0] > '9')
    {
        printf("routes-child invalid tid\n");
        return 1;
    }
    errno = 0;
    raw_tid = strtoul(tid_str, &end, 10);
    if (errno != 0 || !end || *end != '\0' || raw_tid == 0)
    {
        printf("routes-child invalid tid %s\n", tid_str);
        return 1;
    }

    h = OpenThread(THREAD_QUERY_LIMITED_INFORMATION | THREAD_SUSPEND_RESUME, FALSE, (DWORD)raw_tid);
    if (!h)
    {
        printf("routes-child OpenThread tid=%lu failed err=%lu\n",
               raw_tid, (unsigned long)GetLastError());
        return 1;
    }
    st = qit(h, THREAD_SUSPEND_COUNT, &sc, sizeof(sc), NULL);
    if (st != 0 || sc != 1)
    {
        printf("routes-child query before resume st=0x%08lx sc=%lu\n",
               (unsigned long)st, (unsigned long)sc);
        CloseHandle(h);
        return 1;
    }
    prev = ResumeThread(h);
    if (prev != 1)
    {
        printf("routes-child ResumeThread prev=%lu err=%lu\n",
               (unsigned long)prev, (unsigned long)GetLastError());
        CloseHandle(h);
        return 1;
    }
    sc = 0xffffffffu;
    st = qit(h, THREAD_SUSPEND_COUNT, &sc, sizeof(sc), NULL);
    if (st != 0 || sc != 0)
    {
        printf("routes-child query after resume st=0x%08lx sc=%lu\n",
               (unsigned long)st, (unsigned long)sc);
        CloseHandle(h);
        return 1;
    }
    CloseHandle(h);
    return 0;
}

static int run_routes(pNtQueryInformationThread qit)
{
    HANDLE self = GetCurrentProcess();
    HANDLE worker = NULL;
    HANDLE high = NULL;
    DWORD tid = 0, prev, wr, child_rc = 1, path_len;
    ULONG low_idx = 0, high_idx = 0, ndups = 0, k, snap, sc;
    struct freeze_sample held = {{0}, 0, 0};
    LONG st;
    char exe_path[MAX_PATH * 4];
    char cmd[MAX_PATH * 4 + 64];
    STARTUPINFOA si;
    PROCESS_INFORMATION pi;
    int cmd_len;

    store_u32(&stop, 0);
    store_u32(&workers[0].count, 0);
    worker = CreateThread(NULL, 0, spin, (void *)0, 0, &tid);
    if (!worker || tid == 0)
    {
        printf("routes CreateThread failed err=%lu\n", (unsigned long)GetLastError());
        if (worker)
            CloseHandle(worker);
        return 1;
    }
    if (!wine_handle_index(worker, &low_idx) || low_idx >= REGION_ENTRIES)
    {
        printf("routes original handle not low Wine index handle=%p idx=%lu\n",
               (void *)worker, (unsigned long)low_idx);
        store_u32(&stop, 1);
        WaitForSingleObject(worker, 5000);
        CloseHandle(worker);
        return 1;
    }
    if (wait_worker0_move(0, NULL, "start"))
        goto fail;

    /* Case 1: duplicate the thread handle until a real unmirrored high index (>= 16384) appears. */
    for (ndups = 0; ndups < MAX_HIGH_DUPS; ndups++)
    {
        HANDLE dup = NULL;
        ULONG idx = 0;
        if (!DuplicateHandle(self, worker, self, &dup, 0, FALSE, DUPLICATE_SAME_ACCESS))
        {
            printf("routes DuplicateHandle %lu failed err=%lu\n",
                   (unsigned long)ndups, (unsigned long)GetLastError());
            goto fail;
        }
        route_dups[ndups] = dup;
        if (wine_handle_index(dup, &idx) && idx >= REGION_ENTRIES)
        {
            high = dup;
            high_idx = idx;
            ndups++;
            break;
        }
    }
    if (!high)
    {
        printf("routes no high thread alias >= %u within %u duplicates\n",
               REGION_ENTRIES, MAX_HIGH_DUPS);
        goto fail;
    }

    snap = load_u32(&workers[0].count);
    if (wait_worker0_move(snap, NULL, "before-high"))
        goto fail;

    prev = SuspendThread(worker);
    if (prev != 0)
    {
        printf("routes high-alias SuspendThread prev=%lu err=%lu\n",
               (unsigned long)prev, (unsigned long)GetLastError());
        goto fail;
    }
    if (sync_context_control(worker, "routes high-alias"))
        goto fail;
    sc = 0xffffffffu;
    st = qit(high, THREAD_SUSPEND_COUNT, &sc, sizeof(sc), NULL);
    if (st != 0 || sc != 1)
    {
        printf("routes high-alias query st=0x%08lx sc=%lu high_idx=%lu\n",
               (unsigned long)st, (unsigned long)sc, (unsigned long)high_idx);
        goto fail;
    }
    if (observe_frozen("high", 1, &held))
        goto fail;
    prev = ResumeThread(high);
    if (prev != 1)
    {
        printf("routes high-alias ResumeThread prev=%lu err=%lu high_idx=%lu\n",
               (unsigned long)prev, (unsigned long)GetLastError(), (unsigned long)high_idx);
        goto fail;
    }
    sc = 0xffffffffu;
    st = qit(worker, THREAD_SUSPEND_COUNT, &sc, sizeof(sc), NULL);
    if (st != 0 || sc != 0)
    {
        printf("routes low query after high resume st=0x%08lx sc=%lu\n",
               (unsigned long)st, (unsigned long)sc);
        goto fail;
    }
    if (finish_freeze("high", "high-alias", &held))
        goto fail;

    for (k = 0; k < ndups; k++)
    {
        CloseHandle(route_dups[k]);
        route_dups[k] = NULL;
    }
    ndups = 0;

    /* Case 2: cross-process query and resume from a non-inheriting child of the same exe. */
    path_len = GetModuleFileNameA(NULL, exe_path, (DWORD)sizeof(exe_path));
    if (path_len == 0 || path_len >= (DWORD)sizeof(exe_path) - 1u)
    {
        printf("routes GetModuleFileNameA failed or truncated len=%lu err=%lu\n",
               (unsigned long)path_len, (unsigned long)GetLastError());
        goto fail;
    }
    cmd_len = snprintf(cmd, sizeof(cmd), "\"%s\" --routes-child %lu",
                       exe_path, (unsigned long)tid);
    if (cmd_len <= 0 || (size_t)cmd_len >= sizeof(cmd))
    {
        printf("routes child command line truncated\n");
        goto fail;
    }

    snap = load_u32(&workers[0].count);
    if (wait_worker0_move(snap, NULL, "before-xproc"))
        goto fail;

    prev = SuspendThread(worker);
    if (prev != 0)
    {
        printf("routes xproc SuspendThread prev=%lu err=%lu\n",
               (unsigned long)prev, (unsigned long)GetLastError());
        goto fail;
    }
    if (sync_context_control(worker, "routes xproc"))
        goto fail;
    if (observe_frozen("xproc", 1, &held))
        goto fail;
    memset(&si, 0, sizeof(si));
    memset(&pi, 0, sizeof(pi));
    si.cb = sizeof(si);
    fflush(stdout);
    if (fprintf(stderr, "lsus routes child-window begin\n") < 0 || fflush(stderr) != 0)
    {
        printf("routes child-window begin write failed\n");
        goto fail;
    }
    if (!CreateProcessA(exe_path, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
    {
        printf("routes CreateProcessA failed err=%lu\n", (unsigned long)GetLastError());
        goto fail;
    }
    CloseHandle(pi.hThread);
    wr = WaitForSingleObject(pi.hProcess, 15000);
    if (wr != WAIT_OBJECT_0)
    {
        printf("routes child wait failed wr=0x%08lx err=%lu\n",
               (unsigned long)wr, (unsigned long)GetLastError());
        if (wr == WAIT_TIMEOUT)
        {
            TerminateProcess(pi.hProcess, 1);
            WaitForSingleObject(pi.hProcess, 2000);
        }
        CloseHandle(pi.hProcess);
        goto fail;
    }
    if (!GetExitCodeProcess(pi.hProcess, &child_rc) || child_rc != 0)
    {
        printf("routes child exited rc=%lu err=%lu\n",
               (unsigned long)child_rc, (unsigned long)GetLastError());
        CloseHandle(pi.hProcess);
        goto fail;
    }
    CloseHandle(pi.hProcess);
    if (fprintf(stderr, "lsus routes child-window end\n") < 0 || fflush(stderr) != 0)
    {
        printf("routes child-window end write failed\n");
        goto fail;
    }

    sc = 0xffffffffu;
    st = qit(worker, THREAD_SUSPEND_COUNT, &sc, sizeof(sc), NULL);
    if (st != 0 || sc != 0)
    {
        printf("routes low query after xproc resume st=0x%08lx sc=%lu\n",
               (unsigned long)st, (unsigned long)sc);
        goto fail;
    }
    if (finish_freeze("xproc", "xproc", &held))
        goto fail;

    store_u32(&stop, 1);
    wr = WaitForSingleObject(worker, 5000);
    if (wr != WAIT_OBJECT_0)
    {
        printf("routes join worker failed wr=0x%08lx err=%lu\n",
               (unsigned long)wr, (unsigned long)GetLastError());
        CloseHandle(worker);
        return 1;
    }
    CloseHandle(worker);
    printf("lsus routes ok low_idx=%lu high_idx=%lu xproc_tid=%lu\n",
           (unsigned long)low_idx, (unsigned long)high_idx, (unsigned long)tid);
    return 0;

fail:
    for (k = 0; k < ndups; k++)
    {
        CloseHandle(route_dups[k]);
        route_dups[k] = NULL;
    }
    CloseHandle(worker);
    return 1;
}

int main(int argc, char **argv)
{
    HMODULE ntdll = GetModuleHandleA("ntdll.dll");
    pNtQueryInformationThread qit = ntdll
        ? (pNtQueryInformationThread)(void *)GetProcAddress(ntdll, "NtQueryInformationThread")
        : NULL;

    if (!qit)
    {
        printf("NtQueryInformationThread missing\n");
        return 1;
    }
    if (argc == 1)
        return run_smoke(qit, 0);
    if (argc == 2 && strcmp(argv[1], "--server") == 0)
        return run_smoke(qit, 1);
    if (argc == 2 && strcmp(argv[1], "--routes") == 0)
        return run_routes(qit);
    if (argc == 3 && strcmp(argv[1], "--routes-child") == 0)
        return run_routes_child(qit, argv[2]);
    printf("invalid arguments (argc=%d)\n", argc);
    return 1;
}
