/* pecores probe (docs/designs/pecores.md, engine/patches-lane 0001): what Windows code sees of a
 * hybrid Apple Silicon host.
 *
 *   pecores.exe on <fast> <slow>   VMMATE_NT_ON=pecores: <fast> cores with EfficiencyClass 1 and <slow> with 0
 *                                  (GetLogicalProcessorInformationEx and GetSystemCpuSetInformation agree), one L2
 *                                  per cluster (at least 2), SchedulingClass = EfficiencyClass, and a thread whose
 *                                  selected CPU sets are the fast cores runs on them most of the time
 *   pecores.exe off <n>            switch off: <n> cores, every EfficiencyClass 0 (Wine's tables)
 *
 *   pecores.exe legacy             VMMATE_NT_ON=pecores VMMATE_NT_OFF=peprio (Wine's Mach policies for priorities)
 *
 * Priorities (docs/designs/pecores.md "Priorities as QoS"): <ncpu> spinners of one kind against
 * <ncpu> NORMAL ones, work per thread. on: HIGHEST beats NORMAL (the order holds with QoS classes) and HIGHEST
 * with slow CPU sets loses to NORMAL (the hint works on a thread whose priority was set; Wine's policies took such
 * a thread out of QoS for good). legacy: the same slow-set HIGHEST group still wins (the hint is lost). Both
 * print the wake latency of a HIGHEST thread blocked on an event among NORMAL spinners.
 * Review F1/F2, both arms: a priority set by another thread reaches a thread created suspended
 * that never waits (CreateThread(CREATE_SUSPENDED), SetThreadPriority(HIGHEST), ResumeThread) and one that waits
 * only on a condition variable (NtWaitForAlertByThreadId); one set by another process reaches the child's threads
 * (SetPriorityClass(child, HIGH), then SetThreadPriority(HIGHEST) on its threads), each beating NORMAL threads.
 *
 *   pecores.exe xchild <name> <n>  internal: the child of the cross-process case
 *
 * MMCSS and CPU-set queries (docs/designs/pecores.md "MMCSS"): on, a Games task beats NORMAL and
 * stops after its revert; a Pro Audio thread reverted and set to HIGHEST still beats NORMAL (precedence after the
 * time constraint); avrt's argument semantics (unknown task, bad AVRT priority, foreign handle); slow CPU sets set by
 * another thread and a slow process default lower a HIGHEST group; GetThreadSelectedCpuSets / GetProcessDefaultCpuSets
 * read back. legacy/off: Wine's avrt stub, Get* answer no sets. Every mode prints "bench": SetThreadPriority (own,
 * other thread), SetPriorityClass with 33 threads and a signalled WaitForSingleObject.
 *
 * Prints the topology and, per thread kind (default, fast CPU sets, slow CPU sets, EcoQoS), the share of
 * GetCurrentProcessorNumber samples on fast cores (the host CPU numbering). Exit 0 = PASSED. */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* THREADINFOCLASS ThreadSelectedCpuSets (winternl.h; not in every mingw header) */
#define PROBE_THREAD_SELECTED_CPU_SETS 39
#ifndef ERROR_INVALID_TASK_NAME
#define ERROR_INVALID_TASK_NAME 1550
#endif
typedef LONG (WINAPI *set_info_thread_fn)(HANDLE, int, const void *, ULONG);

static int failures;
static int task_of_run;  /* pecores-mmcss: the MMCSS task of the measured group */
#define CHECK(c, ...) do { if (!(c)) { printf("FAIL "); printf(__VA_ARGS__); printf("\n"); failures++; } } while (0)

static BYTE cls[64];
static ULONG ncpu;
static ULONGLONG fast_mask;

struct spin { int kind; LONG on_fast, total; };

static DWORD WINAPI spin_thread(void *arg)
{
    struct spin *s = arg;
    ULONG ids[64], n = 0, i;
    DWORD start;

    if (s->kind == 1 || s->kind == 2)
    {
        for (i = 0; i < ncpu; i++)
            if ((s->kind == 1) == !!(fast_mask >> i & 1)) ids[n++] = 0x100 + i;
        if (!SetThreadSelectedCpuSets(GetCurrentThread(), ids, n))
            printf("FAIL SetThreadSelectedCpuSets error %lu\n", GetLastError()), failures++;
    }
    else if (s->kind == 3)
    {
        THREAD_POWER_THROTTLING_STATE st = { THREAD_POWER_THROTTLING_CURRENT_VERSION,
                                             THREAD_POWER_THROTTLING_EXECUTION_SPEED,
                                             THREAD_POWER_THROTTLING_EXECUTION_SPEED };
        if (!SetThreadInformation(GetCurrentThread(), ThreadPowerThrottling, &st, sizeof(st)))
            printf("FAIL SetThreadInformation(ThreadPowerThrottling) error %lu\n", GetLastError()), failures++;
    }
    start = GetTickCount();
    while (GetTickCount() - start < 400)
    {
        DWORD cpu = GetCurrentProcessorNumber();
        volatile int k;
        for (k = 0; k < 2000; k++) ;
        s->total++;
        if (cpu < 64 && (fast_mask >> cpu & 1)) s->on_fast++;
    }
    if (s->kind == 1 || s->kind == 2) SetThreadSelectedCpuSets(GetCurrentThread(), NULL, 0);
    return 0;
}

static int run_spin(int kind, const char *name)
{
    struct spin s = { kind, 0, 0 };
    HANDLE h = CreateThread(NULL, 0, spin_thread, &s, 0, NULL);
    int pct;
    WaitForSingleObject(h, INFINITE);
    CloseHandle(h);
    pct = s.total ? (int)(100LL * s.on_fast / s.total) : 0;
    printf("thread %-18s %3d%% of %ld samples on fast cores\n", name, pct, s.total);
    return pct;
}

/* ---- priorities */
struct grp { int prio; int slow; volatile LONG *go; volatile LONG *stop; LONGLONG work; int task; };

/* ---- avrt (loaded at run time: not every mingw has its import library) */
typedef HANDLE (WINAPI *av_set_fn)(const char *, DWORD *);
typedef BOOL (WINAPI *av_revert_fn)(HANDLE);
typedef BOOL (WINAPI *av_prio_fn)(HANDLE, int);
typedef BOOL (WINAPI *av_resp_fn)(HANDLE, ULONG *);
typedef BOOL (WINAPI *get_sets_fn)(HANDLE, ULONG *, ULONG, ULONG *);
typedef BOOL (WINAPI *set_proc_sets_fn)(HANDLE, const ULONG *, ULONG);
static av_set_fn av_set;
static av_revert_fn av_revert;
static av_prio_fn av_prio;
static av_resp_fn av_resp;
static get_sets_fn get_thread_sets, get_proc_sets;
static set_proc_sets_fn set_proc_sets;

/* grp task: 1 Games, 2 Games then revert, 3 Pro Audio, 4 Pro Audio then revert (then the own HIGHEST priority) */
static void grp_task(struct grp *g)
{
    DWORD idx = 0;
    HANDLE h;

    if (!g->task) return;
    h = av_set(g->task <= 2 ? "Games" : "Pro Audio", &idx);
    if (!h) printf("FAIL AvSetMmThreadCharacteristics error %lu\n", GetLastError()), failures++;
    if (h && (g->task == 2 || g->task == 4)) av_revert(h);
    if (g->task == 4) SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
}

static DWORD WINAPI grp_thread(void *arg)
{
    struct grp *g = arg;
    if (g->prio) SetThreadPriority(GetCurrentThread(), g->prio);
    grp_task(g);
    if (g->slow)
    {
        ULONG ids[64], n = 0, i;
        for (i = 0; i < ncpu; i++)
            if (g->slow == 2 || !(fast_mask >> i & 1)) ids[n++] = 0x100 + i;  /* 2: every CPU */
        SetThreadSelectedCpuSets(GetCurrentThread(), ids, n);
    }
    while (!*g->go) Sleep(1);
    while (!*g->stop)
    {
        volatile int k;
        for (k = 0; k < 2000; k++) ;
        g->work++;
    }
    return 0;
}

/* review F1: the priority is set by the creating thread; the thread never waits (suspended start) or waits only
 * on a condition variable until it is set */
static SRWLOCK cv_lock = SRWLOCK_INIT;
static CONDITION_VARIABLE cv = CONDITION_VARIABLE_INIT;
static volatile LONG cv_go;

static DWORD WINAPI spin_only_thread(void *arg)
{
    struct grp *g = arg;
    while (!*g->stop)
    {
        volatile int k;
        for (k = 0; k < 2000; k++) ;
        g->work++;
    }
    return 0;
}

static DWORD WINAPI cv_thread(void *arg)
{
    AcquireSRWLockExclusive(&cv_lock);
    while (!cv_go) SleepConditionVariableSRW(&cv, &cv_lock, INFINITE, 0);
    ReleaseSRWLockExclusive(&cv_lock);
    return spin_only_thread(arg);
}

/* <ncpu> threads of (prio, slow) against <ncpu> NORMAL threads; returns 100 * work(a) / work(b).
 * how 0: each thread sets its own priority; 1: created suspended, the creator sets it, then resumes (the threads
 * never wait); 2: the threads wait on a condition variable, the creator sets it, then wakes them */
static int run_groups_how(int prio, int slow, int how, const char *name)
{
    static struct grp g[128];
    HANDLE h[128];
    volatile LONG go = 0, stop = 0;
    LONGLONG wa = 0, wb = 0;
    ULONG n = ncpu > 64 ? 64 : ncpu, i;
    int ratio;

    cv_go = 0;
    for (i = 0; i < 2 * n; i++)
    {
        /* how 4 (process default sets): the NORMAL group selects every CPU itself, so the default misses it */
        g[i] = (struct grp){ i < n && (!how || how == 4) ? prio : 0,
                             i < n ? (how != 3 ? slow : 0) : (how == 4 ? 2 : 0), &go, &stop, 0,
                             i < n ? task_of_run : 0 };
        if (how == 1)
        {
            h[i] = CreateThread(NULL, 0, spin_only_thread, &g[i], CREATE_SUSPENDED, NULL);
            if (i < n) CHECK(SetThreadPriority(h[i], prio), "%s: SetThreadPriority error %lu", name, GetLastError());
        }
        else if (how == 2 || how == 3) h[i] = CreateThread(NULL, 0, cv_thread, &g[i], 0, NULL);
        else h[i] = CreateThread(NULL, 0, grp_thread, &g[i], 0, NULL);
    }
    if (how == 1)
        for (i = 0; i < 2 * n; i++) ResumeThread(h[i]);
    Sleep(100);
    if (how == 2 || how == 3)
    {
        for (i = 0; i < n; i++)
            CHECK(SetThreadPriority(h[i], prio), "%s: SetThreadPriority error %lu", name, GetLastError());
        if (how == 3)  /* pecores-mmcss: CPU sets set by another thread, read back */
        {
            ULONG ids[64], k = 0, j, got[64], need = 0;
            for (j = 0; j < ncpu; j++)
                if (!(fast_mask >> j & 1)) ids[k++] = 0x100 + j;
            for (i = 0; i < n; i++)
                CHECK(SetThreadSelectedCpuSets(h[i], ids, k), "%s: SetThreadSelectedCpuSets error %lu", name,
                      GetLastError());
            CHECK(get_thread_sets && get_thread_sets(h[0], got, 64, &need) && need == k && !memcmp(got, ids, k * 4),
                  "%s: GetThreadSelectedCpuSets from another thread: %lu ids, want %lu", name, need, k);
        }
        AcquireSRWLockExclusive(&cv_lock);
        cv_go = 1;
        ReleaseSRWLockExclusive(&cv_lock);
        WakeAllConditionVariable(&cv);
    }
    InterlockedExchange((LONG *)&go, 1);
    Sleep(600);
    InterlockedExchange((LONG *)&stop, 1);
    for (i = 0; i < 2 * n; i++)
    {
        WaitForSingleObject(h[i], INFINITE);
        CloseHandle(h[i]);
        if (i < n) wa += g[i].work; else wb += g[i].work;
    }
    ratio = wb ? (int)(100 * wa / wb) : 0;
    printf("prio %-28s work per thread %lld vs NORMAL %lld (%d%%)\n", name, wa / n, wb / n, ratio);
    return ratio;
}

static int run_groups(int prio, int slow, const char *name)
{
    return run_groups_how(prio, slow, 0, name);
}

static int run_task(int task, int prio, const char *name)
{
    int r;
    task_of_run = task;
    r = run_groups_how(prio, 0, 0, name);
    task_of_run = 0;
    return r;
}

/* ---- review F2: another process changes the priorities (shared section + named events, both sides) */
struct xshm { volatile LONG ready, stop[2]; LONGLONG work[2][64]; DWORD tid[64]; };
static struct xshm *xs;
static HANDLE xgo[2];
struct xarg { int side; ULONG i; int phase; };

static DWORD WINAPI xchild_thread(void *arg)
{
    ULONG i = (ULONG)(ULONG_PTR)arg;
    int p;
    xs->tid[i] = GetCurrentThreadId();
    for (p = 0; p < 2; p++)
    {
        WaitForSingleObject(xgo[p], INFINITE);  /* the wait after which the target maps its new priority */
        while (!xs->stop[p])
        {
            volatile int k;
            for (k = 0; k < 2000; k++) ;
            xs->work[p][i]++;
        }
    }
    return 0;
}

static void x_names(char *map, char *go0, char *go1, const char *name)
{
    sprintf(map, "Local\\%s-map", name);
    sprintf(go0, "Local\\%s-go0", name);
    sprintf(go1, "Local\\%s-go1", name);
}

static int xchild(const char *name, ULONG n)
{
    char m[96], g0[96], g1[96];
    HANDLE map, h[64];
    ULONG i;
    if (strlen(name) > 64 || !n || n > 64) return 2;
    x_names(m, g0, g1, name);
    if (!(map = OpenFileMappingA(FILE_MAP_ALL_ACCESS, FALSE, m))) return 3;
    if (!(xs = MapViewOfFile(map, FILE_MAP_ALL_ACCESS, 0, 0, sizeof(*xs)))) return 4;
    xgo[0] = OpenEventA(SYNCHRONIZE, FALSE, g0);
    xgo[1] = OpenEventA(SYNCHRONIZE, FALSE, g1);
    if (!xgo[0] || !xgo[1]) return 5;
    for (i = 0; i < n; i++) h[i] = CreateThread(NULL, 0, xchild_thread, (void *)(ULONG_PTR)i, 0, NULL);
    InterlockedExchange((LONG *)&xs->ready, 1);
    WaitForMultipleObjects(n, h, TRUE, 60000);
    return 0;
}

struct xpar { int phase; LONGLONG work; };
static DWORD WINAPI xparent_thread(void *arg)
{
    struct xpar *x = arg;
    WaitForSingleObject(xgo[x->phase], INFINITE);
    while (!xs->stop[x->phase])
    {
        volatile int k;
        for (k = 0; k < 2000; k++) ;
        x->work++;
    }
    return 0;
}

/* prints the child's work per thread against the parent's NORMAL threads for each phase */
static void run_cross_process(void)
{
    char name[64], m[96], g0[96], g1[96], cmd[MAX_PATH + 128], exe[MAX_PATH];
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    HANDLE map;
    ULONG n = ncpu > 64 ? 64 : ncpu, i;
    int p;
    DWORD start;

    sprintf(name, "pecores-x-%lu", GetCurrentProcessId());
    x_names(m, g0, g1, name);
    map = CreateFileMappingA(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, sizeof(*xs), m);
    xs = map ? MapViewOfFile(map, FILE_MAP_ALL_ACCESS, 0, 0, sizeof(*xs)) : NULL;
    xgo[0] = CreateEventA(NULL, TRUE, FALSE, g0);
    xgo[1] = CreateEventA(NULL, TRUE, FALSE, g1);
    if (!xs || !xgo[0] || !xgo[1]) { CHECK(0, "cross-process: setup error %lu", GetLastError()); return; }
    GetModuleFileNameA(NULL, exe, sizeof(exe));
    sprintf(cmd, "\"%s\" xchild %s %lu", exe, name, n);
    if (!CreateProcessA(exe, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
    {
        CHECK(0, "cross-process: CreateProcess error %lu", GetLastError());
        return;
    }
    for (start = GetTickCount(); !xs->ready && GetTickCount() - start < 20000; ) Sleep(5);
    CHECK(xs->ready, "cross-process: the child did not start");
    Sleep(100);  /* its threads block on go0 */
    for (p = 0; p < 2 && xs->ready; p++)
    {
        static struct xpar xp[64];
        HANDLE h[64];
        LONGLONG wc = 0, wp = 0;
        int ratio;
        if (p == 0)
            CHECK(SetPriorityClass(pi.hProcess, HIGH_PRIORITY_CLASS), "SetPriorityClass(child) error %lu",
                  GetLastError());
        else
        {
            CHECK(SetPriorityClass(pi.hProcess, NORMAL_PRIORITY_CLASS), "SetPriorityClass(child) error %lu",
                  GetLastError());
            for (i = 0; i < n; i++)
            {
                HANDLE t = OpenThread(THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION, FALSE, xs->tid[i]);
                CHECK(t && SetThreadPriority(t, THREAD_PRIORITY_HIGHEST), "SetThreadPriority(child thread %lu) error %lu",
                      i, GetLastError());
                if (t) CloseHandle(t);
            }
        }
        for (i = 0; i < n; i++)
        {
            xp[i] = (struct xpar){ p, 0 };
            h[i] = CreateThread(NULL, 0, xparent_thread, &xp[i], 0, NULL);
        }
        Sleep(100);
        SetEvent(xgo[p]);
        Sleep(600);
        InterlockedExchange((LONG *)&xs->stop[p], 1);
        for (i = 0; i < n; i++)
        {
            WaitForSingleObject(h[i], INFINITE);
            CloseHandle(h[i]);
            wp += xp[i].work;
            wc += xs->work[p][i];
        }
        ratio = wp ? (int)(100 * wc / wp) : 0;
        printf("prio %-28s work per thread %lld vs NORMAL %lld (%d%%)\n",
               p ? "child HIGHEST (other process)" : "child HIGH class (other proc)", wc / n, wp / n, ratio);
        CHECK(ratio > 150, "cross-process %s got %d%% of NORMAL's work, want the change seen",
              p ? "SetThreadPriority" : "SetPriorityClass", ratio);
    }
    if (WaitForSingleObject(pi.hProcess, 30000)) { TerminateProcess(pi.hProcess, 1); CHECK(0, "child hung"); }
    else
    {
        DWORD code = 0;
        GetExitCodeProcess(pi.hProcess, &code);
        CHECK(code == 0, "cross-process child exit %lu", code);
    }
    CloseHandle(pi.hProcess);
    CloseHandle(pi.hThread);
    UnmapViewOfFile(xs);
    CloseHandle(map);
    CloseHandle(xgo[0]);
    CloseHandle(xgo[1]);
}

struct waker { HANDLE ev, done; volatile LONGLONG posted; double lat[400]; int n; int task; };

static DWORD WINAPI wake_thread(void *arg)
{
    struct waker *w = arg;
    LARGE_INTEGER f, t;
    QueryPerformanceFrequency(&f);
    if (w->task)  /* pecores-mmcss: a Pro Audio thread (the time constraint) at NORMAL priority */
    {
        DWORD idx = 0;
        if (!av_set("Pro Audio", &idx)) printf("FAIL AvSetMmThreadCharacteristics(Pro Audio) error %lu\n", GetLastError()), failures++;
    }
    else SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    SetEvent(w->done);
    while (w->n < 400)
    {
        WaitForSingleObject(w->ev, INFINITE);
        QueryPerformanceCounter(&t);
        w->lat[w->n++] = (double)(t.QuadPart - w->posted) * 1e6 / f.QuadPart;
    }
    return 0;
}

static int cmpd(const void *a, const void *b)
{
    double x = *(const double *)a, y = *(const double *)b;
    return x < y ? -1 : x > y;
}

static void run_wake_task(int task);
static void run_wake(void)
{
    run_wake_task(0);
}

static void run_wake_task(int task)
{
    static struct grp g[64];
    static struct waker w;
    HANDLE h[64], th;
    volatile LONG go = 1, stop = 0;
    ULONG n = ncpu > 64 ? 64 : ncpu, i;
    LARGE_INTEGER t;

    for (i = 0; i < n; i++)
    {
        g[i] = (struct grp){ 0, 0, &go, &stop, 0 };
        h[i] = CreateThread(NULL, 0, grp_thread, &g[i], 0, NULL);
    }
    w.ev = CreateEventA(NULL, FALSE, FALSE, NULL);
    w.done = CreateEventA(NULL, FALSE, FALSE, NULL);
    w.n = 0;
    w.task = task;
    th = CreateThread(NULL, 0, wake_thread, &w, 0, NULL);
    WaitForSingleObject(w.done, INFINITE);
    for (i = 0; i < 400 && w.n < 400; i++)
    {
        Sleep(2);
        QueryPerformanceCounter(&t);
        w.posted = t.QuadPart;
        SetEvent(w.ev);
    }
    while (w.n < 400) { Sleep(2); QueryPerformanceCounter(&t); w.posted = t.QuadPart; SetEvent(w.ev); }
    WaitForSingleObject(th, INFINITE);
    InterlockedExchange((LONG *)&stop, 1);
    for (i = 0; i < n; i++) { WaitForSingleObject(h[i], INFINITE); CloseHandle(h[i]); }
    qsort(w.lat, 400, sizeof(double), cmpd);
    printf("wake %s among %lu NORMAL spinners: us p50 %.1f p99 %.1f max %.1f\n", task ? "Pro Audio" : "HIGHEST", n,
           w.lat[200], w.lat[396], w.lat[399]);
    CloseHandle(th);
    CloseHandle(w.ev);
    CloseHandle(w.done);
}


/* ---- per-change and per-wait costs (all modes) */
static DWORD WINAPI idle_thread(void *arg)
{
    WaitForSingleObject((HANDLE)arg, INFINITE);
    return 0;
}

static double us_since(LARGE_INTEGER t0)
{
    LARGE_INTEGER f, t;
    QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&t);
    return (double)(t.QuadPart - t0.QuadPart) * 1e6 / f.QuadPart;
}

static void run_bench(void)
{
    HANDLE quit = CreateEventA(NULL, TRUE, FALSE, NULL), ev = CreateEventA(NULL, TRUE, TRUE, NULL), h[32];
    LARGE_INTEGER t0;
    double own, other, cls, wait;
    int i;

    for (i = 0; i < 32; i++) h[i] = CreateThread(NULL, 0, idle_thread, quit, 0, NULL);
    Sleep(50);
    QueryPerformanceCounter(&t0);
    for (i = 0; i < 2000; i++)
        SetThreadPriority(GetCurrentThread(), i & 1 ? THREAD_PRIORITY_NORMAL : THREAD_PRIORITY_ABOVE_NORMAL);
    own = us_since(t0) / 2000;
    QueryPerformanceCounter(&t0);
    for (i = 0; i < 2000; i++)
        SetThreadPriority(h[0], i & 1 ? THREAD_PRIORITY_NORMAL : THREAD_PRIORITY_ABOVE_NORMAL);
    other = us_since(t0) / 2000;
    QueryPerformanceCounter(&t0);
    for (i = 0; i < 500; i++)
        SetPriorityClass(GetCurrentProcess(), i & 1 ? NORMAL_PRIORITY_CLASS : ABOVE_NORMAL_PRIORITY_CLASS);
    cls = us_since(t0) / 500;
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
    QueryPerformanceCounter(&t0);
    for (i = 0; i < 100000; i++) WaitForSingleObject(ev, 0);
    wait = us_since(t0) * 1000 / 100000;
    printf("bench SetThreadPriority own %.2f us, other thread %.2f us; SetPriorityClass (33 threads) %.2f us; "
           "WaitForSingleObject(signalled) %.0f ns\n", own, other, cls, wait);
    SetEvent(quit);
    for (i = 0; i < 32; i++) { WaitForSingleObject(h[i], INFINITE); CloseHandle(h[i]); }
    CloseHandle(quit);
    CloseHandle(ev);
}

/* AvSet/Revert/SetMmThreadPriority/QuerySystemResponsiveness semantics; on = our MMCSS, else Wine's stub */
static void run_mmcss_api(BOOL mm)
{
    DWORD idx = 0, idx2 = 0;
    ULONG v = 0;
    HANDLE h;

    if (!av_set) { printf("FAIL avrt.dll not loaded\n"); failures++; return; }
    h = av_set("Games", &idx);
    CHECK(h != NULL, "AvSetMmThreadCharacteristics(Games) error %lu", GetLastError());
    if (mm)
    {
        CHECK(idx != 0, "mmcss: task index 0");
        CHECK(av_prio(h, -1 /* AVRT_PRIORITY_LOW */), "mmcss: AvSetMmThreadPriority(LOW) error %lu", GetLastError());
        SetLastError(0);
        CHECK(!av_prio(h, 5) && GetLastError() == ERROR_INVALID_PARAMETER, "mmcss: AvSetMmThreadPriority(5) error %lu",
              GetLastError());
        CHECK(av_resp(h, &v) && v == 20, "mmcss: AvQuerySystemResponsiveness %lu", v);
        SetLastError(0);
        CHECK(!av_set("No Such Task", &idx2) && GetLastError() == ERROR_INVALID_TASK_NAME,
              "mmcss: unknown task error %lu", GetLastError());
        SetLastError(0);
        CHECK(!av_revert((HANDLE)0x12345678) && GetLastError() == ERROR_INVALID_HANDLE,
              "mmcss: revert of a foreign handle error %lu", GetLastError());
        CHECK(av_set("pro audio", &idx2) != NULL, "mmcss: task names ignore case");
    }
    else CHECK(av_set("No Such Task", &idx2) != NULL, "stub: unknown task refused (error %lu)", GetLastError());
    CHECK(av_revert(h), "AvRevertMmThreadCharacteristics error %lu", GetLastError());
    printf("mmcss api %s: index %lu handle %p\n", mm ? "ours" : "stub", idx, h);
}

int main(int argc, char **argv)
{
    BYTE buf[16384];
    DWORD len = sizeof(buf), off;
    ULONG ret = 0, i, cores = 0, nclass[4] = {0}, l2 = 0, ncs;
    BOOL legacy = argc > 1 && !strcmp(argv[1], "legacy");
    BOOL on = argc > 1 && (!strcmp(argv[1], "on") || legacy);
    SYSTEM_CPU_SET_INFORMATION *cs;

    if (argc > 3 && !strcmp(argv[1], "xchild")) return xchild(argv[2], strtoul(argv[3], NULL, 0));
    {
        HMODULE av = LoadLibraryA("avrt.dll"), k32 = GetModuleHandleA("kernel32.dll");
        av_set = (av_set_fn)(void *)GetProcAddress(av, "AvSetMmThreadCharacteristicsA");
        av_revert = (av_revert_fn)(void *)GetProcAddress(av, "AvRevertMmThreadCharacteristics");
        av_prio = (av_prio_fn)(void *)GetProcAddress(av, "AvSetMmThreadPriority");
        av_resp = (av_resp_fn)(void *)GetProcAddress(av, "AvQuerySystemResponsiveness");
        get_thread_sets = (get_sets_fn)(void *)GetProcAddress(k32, "GetThreadSelectedCpuSets");
        get_proc_sets = (get_sets_fn)(void *)GetProcAddress(k32, "GetProcessDefaultCpuSets");
        set_proc_sets = (set_proc_sets_fn)(void *)GetProcAddress(k32, "SetProcessDefaultCpuSets");
    }
    if (!GetLogicalProcessorInformationEx(RelationAll, (void *)buf, &len))
    {
        printf("FAIL GetLogicalProcessorInformationEx error %lu\nFAILED\n", GetLastError());
        return 1;
    }
    for (off = 0; off < len; )
    {
        SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX *e = (void *)(buf + off);
        if (e->Relationship == RelationProcessorCore)
        {
            ULONGLONG m = e->Processor.GroupMask[0].Mask;
            cores++;
            if (e->Processor.EfficiencyClass < 4) nclass[e->Processor.EfficiencyClass]++;
            for (i = 0; i < 64; i++)
                if (m >> i & 1)
                {
                    cls[i] = e->Processor.EfficiencyClass;
                    if (i + 1 > ncpu) ncpu = i + 1;
                    if (e->Processor.EfficiencyClass) fast_mask |= 1ULL << i;
                }
        }
        else if (e->Relationship == RelationCache)
        {
            printf("cache L%u %s %lu KB line %u mask %#llx\n", e->Cache.Level,
                   e->Cache.Type == CacheUnified ? "unified" : e->Cache.Type == CacheData ? "data" : "instr",
                   e->Cache.CacheSize / 1024, e->Cache.LineSize, (ULONGLONG)e->Cache.GroupMask.Mask);
            if (e->Cache.Level == 2) l2++;
        }
        off += e->Size;
    }
    printf("cores %lu: class0 %lu class1 %lu; L2 caches %lu; fast mask %#llx\n", cores, nclass[0], nclass[1], l2,
           fast_mask);

    len = sizeof(buf);
    if (!GetSystemCpuSetInformation((void *)buf, len, &ret, GetCurrentProcess(), 0))
        printf("FAIL GetSystemCpuSetInformation error %lu\n", GetLastError()), failures++;
    ncs = 0;
    for (off = 0; off < ret; off += cs->Size)
    {
        cs = (void *)(buf + off);
        if (cs->Type != CpuSetInformation) continue;
        ncs++;
        printf("cpuset %#lx lp %u core %u llc %u class %u sched %u\n", cs->CpuSet.Id,
               cs->CpuSet.LogicalProcessorIndex, cs->CpuSet.CoreIndex, cs->CpuSet.LastLevelCacheIndex,
               cs->CpuSet.EfficiencyClass, cs->CpuSet.SchedulingClass);
        i = cs->CpuSet.LogicalProcessorIndex;
        CHECK(i < 64 && cs->CpuSet.EfficiencyClass == cls[i], "cpu set %lu class %u, core class %u", i,
              cs->CpuSet.EfficiencyClass, cls[i < 64 ? i : 0]);
        if (on) CHECK(cs->CpuSet.SchedulingClass == cs->CpuSet.EfficiencyClass, "cpu set %lu scheduling class", i);
    }
    CHECK(ncs == cores, "%lu cpu sets, %lu cores", ncs, cores);

    if (on)
    {
        ULONG want_fast = argc > 2 ? strtoul(argv[2], NULL, 0) : 0, want_slow = argc > 3 ? strtoul(argv[3], NULL, 0) : 0;
        int fast_pct;
        if (!legacy)
            CHECK(nclass[1] == want_fast && nclass[0] == want_slow, "classes %lu/%lu, want %lu fast %lu slow",
                  nclass[1], nclass[0], want_fast, want_slow);
        CHECK(l2 >= 2, "%lu L2 caches, want one per cluster", l2);
        {
            /* arguments, ntdll's checks behind kernelbase */
            ULONG id = 0x1ff, ok = 0x100;
            CHECK(!SetThreadSelectedCpuSets(GetCurrentThread(), &id, 1) && GetLastError() == ERROR_INVALID_PARAMETER,
                  "on: unknown cpu set id accepted (error %lu)", GetLastError());
            CHECK(!SetThreadSelectedCpuSets(GetCurrentThread(), &ok, 0x40000001) && GetLastError() == ERROR_BAD_LENGTH,
                  "on: count overflowing a ULONG byte size accepted (error %lu)", GetLastError());
            CHECK(SetThreadSelectedCpuSets(GetCurrentThread(), NULL, 0), "on: clearing the cpu sets failed");
        }
        if (!legacy)  /* pecores-mmcss: the selection reads back (own thread) */
        {
            ULONG ids[2] = { 0x100, 0x100 + ncpu - 1 }, got[8], need = 99;
            CHECK(get_thread_sets != NULL, "GetThreadSelectedCpuSets not exported");
            if (get_thread_sets)
            {
                CHECK(SetThreadSelectedCpuSets(GetCurrentThread(), ids, 2), "on: SetThreadSelectedCpuSets failed");
                CHECK(!get_thread_sets(GetCurrentThread(), got, 1, &need) && GetLastError() == ERROR_INSUFFICIENT_BUFFER &&
                      need == 2, "cpusets: short buffer: need %lu error %lu", need, GetLastError());
                CHECK(get_thread_sets(GetCurrentThread(), got, 8, &need) && need == 2 && got[0] == ids[0] &&
                      got[1] == ids[1], "cpusets: read back need %lu", need);
                SetThreadSelectedCpuSets(GetCurrentThread(), NULL, 0);
                CHECK(get_thread_sets(GetCurrentThread(), got, 8, &need) && need == 0, "cpusets: cleared, need %lu", need);
                printf("cpusets own read back ok\n");
            }
        }
        run_spin(0, "default");
        fast_pct = run_spin(1, "fast cpu sets");
        run_spin(2, "slow cpu sets");
        run_spin(3, "EcoQoS");
        /* the scheduler may borrow a slow core under load; most samples are on fast cores. legacy: the server's
         * Mach policies took every thread out of QoS at init_thread, so the hint is lost there (printed only) */
        if (!legacy) CHECK(fast_pct > 50, "fast cpu-set thread on fast cores %d%%", fast_pct);
        {
            int high = run_groups(THREAD_PRIORITY_HIGHEST, 0, "HIGHEST");
            int high_slow = run_groups(THREAD_PRIORITY_HIGHEST, 1, "HIGHEST + slow cpu sets");
            int high_susp = run_groups_how(THREAD_PRIORITY_HIGHEST, 0, 1, "HIGHEST set while suspended");
            int high_cv = run_groups_how(THREAD_PRIORITY_HIGHEST, 0, 2, "HIGHEST set during a CV wait");
            run_groups(THREAD_PRIORITY_LOWEST, 0, "LOWEST");
            run_wake();
            run_cross_process();
            run_mmcss_api(!legacy);
            if (!legacy)
            {
                /* pecores-mmcss: MMCSS tasks (NORMAL threads) against NORMAL threads */
                int games = run_task(1, 0, "Games task");
                int games_rev = run_task(2, 0, "Games task reverted");
                int pro = run_task(3, 0, "Pro Audio task");
                int pro_rev = run_task(4, 0, "Pro Audio reverted + HIGHEST");
                int x_slow = run_groups_how(THREAD_PRIORITY_HIGHEST, 0, 3, "HIGHEST + slow sets by creator");
                int d_slow;
                ULONG ids[64], k = 0, j, got[64], need = 0;
                run_wake_task(1);
                for (j = 0; j < ncpu; j++)
                    if (!(fast_mask >> j & 1)) ids[k++] = 0x100 + j;
                CHECK(set_proc_sets && set_proc_sets(GetCurrentProcess(), ids, k), "SetProcessDefaultCpuSets error %lu",
                      GetLastError());
                CHECK(get_proc_sets && get_proc_sets(GetCurrentProcess(), got, 64, &need) && need == k,
                      "GetProcessDefaultCpuSets need %lu want %lu", need, k);
                d_slow = run_groups_how(THREAD_PRIORITY_HIGHEST, 0, 4, "HIGHEST + slow process default");
                set_proc_sets(GetCurrentProcess(), NULL, 0);
                CHECK(games > 150, "Games task got %d%% of NORMAL's work, want a boost", games);
                CHECK(games_rev < 150, "reverted Games task got %d%% of NORMAL's work, want none", games_rev);
                CHECK(pro_rev > 150, "Pro Audio reverted + HIGHEST got %d%% (precedence after the time constraint)",
                      pro_rev);
                CHECK(x_slow < 70, "HIGHEST + slow sets set by another thread got %d%%, want the hint", x_slow);
                CHECK(d_slow < 70, "HIGHEST + slow process default got %d%%, want the hint", d_slow);
                printf("mmcss Pro Audio CPU-bound share %d%% (time constraint; XNU fail-safe may demote)\n", pro);
            }
            CHECK(high > 150, "HIGHEST got %d%% of NORMAL's work, want the priority order kept", high);
            CHECK(high_susp > 150, "HIGHEST set while suspended got %d%% of NORMAL's work (review F1)", high_susp);
            CHECK(high_cv > 150, "HIGHEST set during a CV wait got %d%% of NORMAL's work (review F1)", high_cv);
            if (legacy)
                CHECK(high_slow > 150, "legacy: HIGHEST + slow sets got %d%% of NORMAL's work (Wine's policy wins)",
                      high_slow);
            else
                CHECK(high_slow < 70, "HIGHEST + slow sets got %d%% of NORMAL's work, want the hint to lower it",
                      high_slow);
        }
    }
    else
    {
        ULONG want = argc > 2 ? strtoul(argv[2], NULL, 0) : cores;
        CHECK(cores == want && nclass[0] == cores, "off: %lu cores, class0 %lu, want %lu all class 0", cores,
              nclass[0], want);
        /* the stub path: accepted without effect, last error untouched, whatever the arguments (as Wine's stub) */
        {
            ULONG id = 0x100;
            set_info_thread_fn set_info = (set_info_thread_fn)(void *)GetProcAddress(GetModuleHandleA("ntdll.dll"),
                                                                                    "NtSetInformationThread");
            LONG want = sizeof(void *) == 4 ? (LONG)0xc0000003 /* wow64: STATUS_INVALID_INFO_CLASS */
                                            : (LONG)0xc0000002 /* STATUS_NOT_IMPLEMENTED */, got;
            SetLastError(0xdead);
            CHECK(SetThreadSelectedCpuSets(GetCurrentThread(), &id, 1), "off: SetThreadSelectedCpuSets failed");
            CHECK(SetThreadSelectedCpuSets(GetCurrentThread(), NULL, 3), "off: SetThreadSelectedCpuSets(NULL, 3) failed");
            CHECK(SetThreadSelectedCpuSets((HANDLE)0xdead0, &id, 1), "off: SetThreadSelectedCpuSets(bad handle) failed");
            CHECK(GetLastError() == 0xdead, "off: last error changed to %lu", GetLastError());
            {
                ULONG got[4], need = 99;
                CHECK(get_thread_sets && get_thread_sets(GetCurrentThread(), got, 4, &need) && need == 0,
                      "off: GetThreadSelectedCpuSets need %lu", need);
                CHECK(set_proc_sets && set_proc_sets(GetCurrentProcess(), &id, 1), "off: SetProcessDefaultCpuSets failed");
                CHECK(get_proc_sets && get_proc_sets(GetCurrentProcess(), got, 4, &need) && need == 0,
                      "off: GetProcessDefaultCpuSets need %lu", need);
            }
            got = set_info ? set_info(GetCurrentThread(), PROBE_THREAD_SELECTED_CPU_SETS, &id, sizeof(id)) : 0;
            CHECK(got == want, "off: NtSetInformationThread(ThreadSelectedCpuSets) %#lx, want %#lx", got, want);
        }
    }
    if (!on) run_mmcss_api(FALSE);
    run_bench();
    printf(failures ? "FAILED\n" : "PASSED\n");
    return failures ? 1 : 0;
}
