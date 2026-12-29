/* K3 probe (engine patch 0064, docs/designs/k3-sync.md): sync objects, waits, timers and APCs
 * through kernel32/ntdll, written to a result file one line per check. The lines must be
 * identical with vmmate-nt's in-process objects (default) and with Wine's (VMMATE_NT_SYNC=0,
 * VMMATE_NT=0); handle values are never printed. Timing checks print bucketed outcomes.
 * Benchmarks go to stdout as "time <name> <value>" (ns per operation, or us).
 *
 *   k3sync.exe <result file> [bench iterations]
 */
#include <winsock2.h>
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdarg.h>
#include <math.h>

typedef LONG NTSTATUS_;
typedef struct { ULONG EventType; LONG EventState; } EVBI;
typedef struct { LONG Current; LONG Max; } SEMBI;
typedef struct { LONG Count; BOOLEAN Owned; BOOLEAN Abandoned; } MUTBI;
typedef struct { LARGE_INTEGER Remaining; BOOLEAN State; } TIMBI;
typedef struct { ULONG_PTR CompletionKey; ULONG_PTR CompletionValue; IO_STATUS_BLOCK IoStatusBlock; } FIOCI;

static NTSTATUS_ (WINAPI *pNtQueryEvent)(HANDLE, int, void *, ULONG, ULONG *);
static NTSTATUS_ (WINAPI *pNtQuerySemaphore)(HANDLE, int, void *, ULONG, ULONG *);
static NTSTATUS_ (WINAPI *pNtQueryMutant)(HANDLE, int, void *, ULONG, ULONG *);
static NTSTATUS_ (WINAPI *pNtQueryTimer)(HANDLE, int, void *, ULONG, ULONG *);
static NTSTATUS_ (WINAPI *pNtReleaseMutant)(HANDLE, LONG *);
static NTSTATUS_ (WINAPI *pNtWaitForMultipleObjects)(ULONG, const HANDLE *, int, BOOLEAN, const LARGE_INTEGER *);
static NTSTATUS_ (WINAPI *pNtPulseEvent)(HANDLE, LONG *);
static NTSTATUS_ (WINAPI *pNtSetEvent)(HANDLE, LONG *);
static NTSTATUS_ (WINAPI *pNtCreateKeyedEvent)(HANDLE *, ACCESS_MASK, void *, ULONG);
static NTSTATUS_ (WINAPI *pNtWaitForKeyedEvent)(HANDLE, const void *, BOOLEAN, const LARGE_INTEGER *);
static NTSTATUS_ (WINAPI *pNtReleaseKeyedEvent)(HANDLE, const void *, BOOLEAN, const LARGE_INTEGER *);
static NTSTATUS_ (WINAPI *pNtQueryIoCompletion)(HANDLE, int, void *, ULONG, ULONG *);
static NTSTATUS_ (WINAPI *pNtRemoveIoCompletion)(HANDLE, ULONG_PTR *, ULONG_PTR *, IO_STATUS_BLOCK *, LARGE_INTEGER *);
static NTSTATUS_ (WINAPI *pNtRemoveIoCompletionEx)(HANDLE, FIOCI *, ULONG, ULONG *, LARGE_INTEGER *, BOOLEAN);

static FILE *out;
static int fails;
static LARGE_INTEGER freq;

/* benchmark lines: stdout, and stderr (flushed: the log shows how far a run got) */
static void bprintf(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
    va_start(ap, fmt);
    vfprintf(stderr, fmt, ap);
    va_end(ap);
    fflush(stdout);
    fflush(stderr);
}

static void line(const char *fmt, ...)
{
    va_list ap;
    if (!out) return;  /* benchmarks run after the result file is closed */
    va_start(ap, fmt);
    vfprintf(out, fmt, ap);
    va_end(ap);
    fputc('\n', out);
    fflush(out);
}

static double now_ms(void)
{
    LARGE_INTEGER c;
    QueryPerformanceCounter(&c);
    return c.QuadPart * 1000.0 / freq.QuadPart;
}

/* ---------------------------------------------------------------- events */
static void events(void)
{
    HANDLE m = CreateEventW(NULL, TRUE, FALSE, NULL), a = CreateEventW(NULL, FALSE, TRUE, NULL);
    EVBI bi = {0, 0}; ULONG len = 0; LONG prev = -7;  /* WoW64: Wine's thunk may leave it unwritten */
    line("event create %d %d", m != NULL, a != NULL);
    line("event wait0 manual %lu", WaitForSingleObject(m, 0));
    line("event set %d prev %ld", pNtSetEvent(m, &prev), prev);
    line("event set again %d prev %ld", pNtSetEvent(m, &prev), prev);
    line("event wait manual %lu %lu", WaitForSingleObject(m, 0), WaitForSingleObject(m, 0));
    line("event query %ld type %lu state %ld len %lu", pNtQueryEvent(m, 0, &bi, sizeof(bi), &len), bi.EventType, bi.EventState, len);
    line("event query badlen %lx badclass %lx", pNtQueryEvent(m, 0, &bi, 4, NULL), pNtQueryEvent(m, 5, &bi, sizeof(bi), NULL));
    line("event reset %d", ResetEvent(m));
    line("event wait auto %lu %lu", WaitForSingleObject(a, 0), WaitForSingleObject(a, 0));
    prev = -7;
    line("event pulse %ld prev %ld then %lu", pNtPulseEvent(a, &prev), prev, WaitForSingleObject(a, 0));
    pNtQueryEvent(a, 0, &bi, sizeof(bi), NULL);
    line("event auto type %lu state %ld", bi.EventType, bi.EventState);
    /* access: a SYNCHRONIZE-only duplicate cannot set; a MODIFY-only one cannot wait */
    {
        HANDLE ro, mo;
        DuplicateHandle(GetCurrentProcess(), m, GetCurrentProcess(), &ro, SYNCHRONIZE, FALSE, 0);
        DuplicateHandle(GetCurrentProcess(), m, GetCurrentProcess(), &mo, EVENT_MODIFY_STATE, FALSE, 0);
        SetLastError(0);
        line("event access set-on-sync %d err %lu", SetEvent(ro), GetLastError());
        SetLastError(0);
        line("event access wait-on-modify %lu err %lu", WaitForSingleObject(mo, 0), GetLastError());
        CloseHandle(ro);
        CloseHandle(mo);
    }
    line("event type mismatch %d err %lu", ReleaseSemaphore(m, 1, NULL), GetLastError());
    line("event close %d %d", CloseHandle(m), CloseHandle(a));
    SetLastError(0);
    line("event close again %d err %lu", CloseHandle(m), GetLastError());
    SetLastError(0);
    line("event wait closed %lu err %lu", WaitForSingleObject(m, 0), GetLastError());
}

/* ---------------------------------------------------------------- semaphores */
static void semaphores(void)
{
    HANDLE s = CreateSemaphoreW(NULL, 2, 3, NULL);
    LONG prev = -7;
    SEMBI bi = {0, 0};
    SetLastError(0);
    line("sem create bad %d err %lu", CreateSemaphoreW(NULL, 4, 3, NULL) != NULL, GetLastError());
    line("sem release over %d err %lu", ReleaseSemaphore(s, 2, &prev), GetLastError());
    line("sem release %d prev %ld", ReleaseSemaphore(s, 1, &prev), prev);
    pNtQuerySemaphore(s, 0, &bi, sizeof(bi), NULL);
    line("sem query %ld/%ld", bi.Current, bi.Max);
    line("sem waits %lu %lu %lu %lu", WaitForSingleObject(s, 0), WaitForSingleObject(s, 0),
         WaitForSingleObject(s, 0), WaitForSingleObject(s, 0));
    line("sem release0 %d prev %ld", ReleaseSemaphore(s, 0, &prev), prev);
    CloseHandle(s);
}

/* ---------------------------------------------------------------- mutexes */
static HANDLE g_mtx;
static DWORD WINAPI take_and_exit(void *arg)
{
    line("mutex thread take %lu", WaitForSingleObject(g_mtx, 0));
    if (arg) Sleep(50);
    return 0;
}
static DWORD WINAPI release_other(void *arg)
{
    SetLastError(0);
    line("mutex release other %d err %lu", ReleaseMutex(g_mtx), GetLastError());
    line("mutex wait other %lu", WaitForSingleObject(g_mtx, 0));
    return 0;
}

static void mutexes(void)
{
    MUTBI bi = {0, 0, 0}; LONG prev = -7; HANDLE t;
    g_mtx = CreateMutexW(NULL, TRUE, NULL);
    pNtQueryMutant(g_mtx, 0, &bi, sizeof(bi), NULL);
    line("mutex query owned %ld %d %d", bi.Count, bi.Owned, bi.Abandoned);
    line("mutex recursive %lu", WaitForSingleObject(g_mtx, 0));
    { NTSTATUS_ st = pNtReleaseMutant(g_mtx, &prev); line("mutex release %ld", st); printf("info mutex_release_prev %ld\n", prev); }
    t = CreateThread(NULL, 0, release_other, NULL, 0, NULL);
    WaitForSingleObject(t, INFINITE);
    CloseHandle(t);
    { NTSTATUS_ st = pNtReleaseMutant(g_mtx, &prev); line("mutex release last %ld", st); printf("info mutex_release_last_prev %ld\n", prev); }
    line("mutex release unowned %lx", pNtReleaseMutant(g_mtx, &prev));
    /* a thread that exits owning it abandons it */
    t = CreateThread(NULL, 0, take_and_exit, NULL, 0, NULL);
    WaitForSingleObject(t, INFINITE);
    CloseHandle(t);
    line("mutex after owner exit %lu", WaitForSingleObject(g_mtx, 1000));
    pNtQueryMutant(g_mtx, 0, &bi, sizeof(bi), NULL);
    line("mutex query after %ld %d %d", bi.Count, bi.Owned, bi.Abandoned);
    ReleaseMutex(g_mtx);
    /* abandoned while this thread waits on it (multi-wait index) */
    {
        HANDLE ev = CreateEventW(NULL, TRUE, FALSE, NULL), hs[2];
        t = CreateThread(NULL, 0, take_and_exit, (void *)1, 0, NULL);
        Sleep(20);
        hs[0] = ev;
        hs[1] = g_mtx;
        line("mutex abandoned in wait %lu", WaitForMultipleObjects(2, hs, FALSE, 5000));
        WaitForSingleObject(t, INFINITE);
        CloseHandle(t);
        ReleaseMutex(g_mtx);
        CloseHandle(ev);
    }
    CloseHandle(g_mtx);
}

/* ---------------------------------------------------------------- multi waits */
static DWORD WINAPI exit_after(void *arg)
{
    Sleep((DWORD)(ULONG_PTR)arg);
    return 7;
}

static void multi(void)
{
    HANDLE e1 = CreateEventW(NULL, TRUE, TRUE, NULL), e2 = CreateEventW(NULL, TRUE, TRUE, NULL);
    HANDLE s = CreateSemaphoreW(NULL, 0, 5, NULL), hs[4];
    LARGE_INTEGER zero = {0};
    hs[0] = s; hs[1] = e2; hs[2] = e1;
    line("multi any lowest %lu", WaitForMultipleObjects(3, hs, FALSE, 0));
    line("multi all %lu", WaitForMultipleObjects(3, hs, TRUE, 0));
    ReleaseSemaphore(s, 1, NULL);
    line("multi all ready %lu then sem %lu", WaitForMultipleObjects(3, hs, TRUE, 0), WaitForSingleObject(s, 0));
    hs[0] = e1; hs[1] = e1;
    line("multi any dup %lu", WaitForMultipleObjects(2, hs, FALSE, 0));
    printf("info waitall_dup %lx\n", pNtWaitForMultipleObjects(2, hs, 0, FALSE, &zero));
    line("multi count0 %lx count65 %lx", pNtWaitForMultipleObjects(0, hs, 1, FALSE, &zero),
         pNtWaitForMultipleObjects(65, hs, 1, FALSE, &zero));
    hs[0] = e1; hs[1] = GetCurrentProcess();
    line("multi pseudo %lx", pNtWaitForMultipleObjects(2, hs, 1, FALSE, &zero));
    /* mixed: a local event and a thread (a server object) */
    {
        HANDLE ev = CreateEventW(NULL, FALSE, FALSE, NULL);
        HANDLE t = CreateThread(NULL, 0, exit_after, (void *)30, 0, NULL);
        DWORD code = 0;
        hs[0] = ev; hs[1] = t;
        line("mixed thread exit %lu", WaitForMultipleObjects(2, hs, FALSE, 5000));
        GetExitCodeThread(t, &code);
        line("mixed exit code %lu", code);
        SetEvent(ev);
        line("mixed event %lu", WaitForMultipleObjects(2, hs, FALSE, 0));
        line("mixed all %lu", WaitForMultipleObjects(2, hs, TRUE, 0));
        SetEvent(ev);
        line("mixed all ready %lu", WaitForMultipleObjects(2, hs, TRUE, 0));
        CloseHandle(t);
        CloseHandle(ev);
    }
    /* timeout */
    {
        double t0 = now_ms();
        DWORD r = WaitForSingleObject(s, 30);
        double el = now_ms() - t0;
        line("timeout %lu %s", r, el >= 29.0 && el < 200.0 ? "in-range" : "OUT-OF-RANGE");
        if (!(el >= 29.0 && el < 200.0)) fprintf(stderr, "timeout took %.2f ms\n", el);
    }
    CloseHandle(e1); CloseHandle(e2); CloseHandle(s);
}

/* ---------------------------------------------------------------- cross-thread */
static HANDLE ping, pong;
static volatile LONG rounds;
static BOOL alertable_pp;  /* the ping-pong's waits are alertable (.NET's WaitHandle waits are) */
static DWORD WINAPI ponger(void *arg)
{
    for (;;)
    {
        if (WaitForSingleObjectEx(ping, 5000, alertable_pp) != WAIT_OBJECT_0) return 1;
        if (rounds < 0) return 0;
        SetEvent(pong);
    }
}

static void crossthread(int n, int bench)
{
    HANDLE t;
    double t0;
    int i, bad = 0;
    ping = CreateEventW(NULL, FALSE, FALSE, NULL);
    pong = CreateEventW(NULL, FALSE, FALSE, NULL);
    rounds = 0;
    t = CreateThread(NULL, 0, ponger, NULL, 0, NULL);
    t0 = now_ms();
    for (i = 0; i < n; i++)
    {
        SetEvent(ping);
        if (WaitForSingleObjectEx(pong, 5000, alertable_pp) != WAIT_OBJECT_0) bad++;
    }
    if (bench && bad) bprintf("info %s_bad %d\n", alertable_pp ? "pingpong_alertable" : "pingpong", bad);
    if (bench) bprintf("time %s %.2f\n", alertable_pp ? "pingpong_alertable_us" : "pingpong_us",
                       (now_ms() - t0) * 1000.0 / n);
    rounds = -1;
    SetEvent(ping);
    WaitForSingleObject(t, INFINITE);
    line("pingpong %d rounds bad %d", n, bad);
    CloseHandle(t); CloseHandle(ping); CloseHandle(pong);
}

/* hand-off fairness: N threads on one auto event, each set wakes exactly one */
static HANDLE fair_ev;
static volatile LONG fair_woken;
static DWORD WINAPI fair_waiter(void *arg)
{
    if (WaitForSingleObject(fair_ev, 10000) == WAIT_OBJECT_0) InterlockedIncrement(&fair_woken);
    return 0;
}

static void fairness(void)
{
    HANDLE ts[4];
    int i, k, ok = 1;
    fair_ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    fair_woken = 0;
    for (i = 0; i < 4; i++) ts[i] = CreateThread(NULL, 0, fair_waiter, NULL, 0, NULL);
    Sleep(50);
    for (k = 1; k <= 4; k++)
    {
        SetEvent(fair_ev);
        Sleep(40);
        if (fair_woken != k) ok = 0;
    }
    WaitForMultipleObjects(4, ts, TRUE, 10000);
    line("auto event one per set %s woken %ld", ok ? "yes" : "no", fair_woken);
    for (i = 0; i < 4; i++) CloseHandle(ts[i]);
    CloseHandle(fair_ev);
}

/* ---------------------------------------------------------------- handles */
static void handles(void)
{
    HANDLE e = CreateEventW(NULL, TRUE, FALSE, NULL), d = NULL, d2 = NULL;
    DWORD flags = 0xdead;
    line("dup %d", DuplicateHandle(GetCurrentProcess(), e, GetCurrentProcess(), &d, 0, FALSE, DUPLICATE_SAME_ACCESS));
    SetEvent(d);
    line("dup shares state %lu", WaitForSingleObject(e, 0));
    line("dup close source %d", DuplicateHandle(GetCurrentProcess(), e, GetCurrentProcess(), &d2, 0, FALSE,
                                                DUPLICATE_SAME_ACCESS | DUPLICATE_CLOSE_SOURCE));
    SetLastError(0);
    line("source closed %d err %lu", CloseHandle(e), GetLastError());
    line("info %d flags %lu", GetHandleInformation(d, &flags), flags);
    line("protect %d", SetHandleInformation(d, HANDLE_FLAG_PROTECT_FROM_CLOSE, HANDLE_FLAG_PROTECT_FROM_CLOSE));
    GetHandleInformation(d, &flags);
    line("info protected flags %lu", flags);
    SetLastError(0);
    line("close protected %d", CloseHandle(d));
    SetHandleInformation(d, HANDLE_FLAG_PROTECT_FROM_CLOSE, 0);
    line("close unprotected %d %d", CloseHandle(d), CloseHandle(d2));
}

/* ---------------------------------------------------------------- I/O with a local event */
static void overlapped_io(void)
{
    char path[MAX_PATH];
    HANDLE f, ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    OVERLAPPED ov;
    DWORD n = 0;
    char buf[64] = "k3 overlapped write";
    GetTempPathA(sizeof(path), path);
    strcat(path, "k3sync.tmp");
    f = CreateFileA(path, GENERIC_READ | GENERIC_WRITE, 0, NULL, CREATE_ALWAYS,
                    FILE_FLAG_OVERLAPPED | FILE_FLAG_DELETE_ON_CLOSE, NULL);
    memset(&ov, 0, sizeof(ov));
    ov.hEvent = ev;
    if (!WriteFile(f, buf, 20, NULL, &ov) && GetLastError() != ERROR_IO_PENDING) line("io write failed %lu", GetLastError());
    line("io result %d n %lu event %lu", GetOverlappedResult(f, &ov, &n, TRUE), n, WaitForSingleObject(ev, 0));
    ResetEvent(ev);
    memset(&ov, 0, sizeof(ov));
    ov.hEvent = ev;
    memset(buf, 0, sizeof(buf));
    if (!ReadFile(f, buf, 20, NULL, &ov) && GetLastError() != ERROR_IO_PENDING) line("io read failed %lu", GetLastError());
    line("io read %d n %lu '%s' wait %lu", GetOverlappedResult(f, &ov, &n, TRUE), n, buf, WaitForSingleObject(ev, 1000));
    CloseHandle(f);
    line("io event still works %d %lu", SetEvent(ev), WaitForSingleObject(ev, 0));
    CloseHandle(ev);
}

/* ---------------------------------------------------------------- APCs */
static volatile LONG apcs;
static void CALLBACK apc(ULONG_PTR arg)
{
    InterlockedIncrement(&apcs);
}
static HANDLE apc_target;
static DWORD WINAPI apc_queuer(void *arg)
{
    Sleep(30);
    QueueUserAPC(apc, apc_target, 1);
    return 0;
}

static void apc_order(void);
static void apc_server_waits(void);
static void apc_waits(void)
{
    HANDLE ev = CreateEventW(NULL, FALSE, FALSE, NULL), t;
    apcs = 0;
    QueueUserAPC(apc, GetCurrentThread(), 1);
    line("apc sleepex queued %lu apcs %ld", SleepEx(INFINITE, TRUE), apcs);
    line("apc sleepex none %lu", SleepEx(10, TRUE));
    DuplicateHandle(GetCurrentProcess(), GetCurrentThread(), GetCurrentProcess(), &apc_target, 0, FALSE, DUPLICATE_SAME_ACCESS);
    t = CreateThread(NULL, 0, apc_queuer, NULL, 0, NULL);
    line("apc wait alertable %lu apcs %ld", WaitForSingleObjectEx(ev, 5000, TRUE), apcs);
    WaitForSingleObject(t, INFINITE);
    CloseHandle(t);
    t = CreateThread(NULL, 0, apc_queuer, NULL, 0, NULL);
    line("apc sleep alertable %lu apcs %ld", SleepEx(5000, TRUE), apcs);
    WaitForSingleObject(t, INFINITE);
    CloseHandle(t);
    SetEvent(ev);
    line("apc wait signaled %lu", WaitForSingleObjectEx(ev, 0, TRUE));
    QueueUserAPC(apc, GetCurrentThread(), 1);
    line("apc not alertable %lu then %lu apcs %ld", WaitForSingleObjectEx(ev, 20, FALSE), SleepEx(0, TRUE), apcs);
    CloseHandle(apc_target);
    CloseHandle(ev);
    apc_order();
    apc_server_waits();
}

/* order, cross-thread delivery, alertable waits on server objects, an exited target (patch 0072) */
static char apc_log[64];
static volatile LONG apc_log_n;
static void CALLBACK apc_rec(ULONG_PTR arg)
{
    LONG i = InterlockedIncrement(&apc_log_n) - 1;
    if (i < (LONG)sizeof(apc_log) - 1) apc_log[i] = (char)arg;
}
static HANDLE apc_go, apc_named;
static char apc_first[16];
static DWORD WINAPI apc_sleeper(void *arg)
{
    DWORD r1, r2;
    /* the batch queued while the thread was suspended runs at its start or at the first alertable wait */
    r1 = SleepEx(0, TRUE);
    memcpy(apc_first, apc_log, sizeof(apc_first) - 1);
    SetEvent(apc_go);
    r2 = WaitForSingleObjectEx(apc_named, 5000, TRUE); /* a server object, alertable: woken by 'x' */
    return 2 * (r2 == WAIT_IO_COMPLETION) + (r1 == WAIT_IO_COMPLETION || apc_first[0]);
}
static DWORD WINAPI apc_nothing(void *arg) { return 0; }

/* APCs to a thread sleeping alertably in a wait on a server object (msync's own wait, patch 0072's
 * re-check after its registration): none may be lost */
static volatile LONG srv_rounds;
static DWORD WINAPI apc_srv_waiter(void *arg)
{
    int i, lost = 0;
    SetEvent(apc_go);
    for (i = 0; i < 300; i++)
    {
        if (WaitForSingleObjectEx(apc_named, 2000, TRUE) != WAIT_IO_COMPLETION) lost++;
        SetEvent(apc_go);
    }
    return lost;
}

static void apc_server_waits(void)
{
    HANDLE t;
    DWORD lost = 0;
    int i;
    apc_go = CreateEventW(NULL, FALSE, FALSE, NULL);
    apc_named = CreateEventA(NULL, TRUE, FALSE, "vmm-k3sync-apc-srv");
    t = CreateThread(NULL, 0, apc_srv_waiter, NULL, 0, NULL);
    for (i = 0; i < 300; i++)
    {
        WaitForSingleObject(apc_go, 5000);
        QueueUserAPC(apc_rec, t, '.');
    }
    WaitForSingleObject(t, 20000);
    GetExitCodeThread(t, &lost);
    line("apc to server-object waits rounds 300 lost %lu", lost);
    CloseHandle(t);
    CloseHandle(apc_go);
    CloseHandle(apc_named);
}

static void apc_order(void)
{
    HANDLE t;
    DWORD code = 0, tid;
    int i;
    memset(apc_log, 0, sizeof(apc_log));
    apc_log_n = 0;
    for (i = 0; i < 5; i++) QueueUserAPC(apc_rec, GetCurrentThread(), 'a' + i);
    line("apc order self %lu '%s'", SleepEx(0, TRUE), apc_log);
    memset(apc_log, 0, sizeof(apc_log));
    apc_log_n = 0;
    apc_go = CreateEventW(NULL, FALSE, FALSE, NULL);
    apc_named = CreateEventA(NULL, TRUE, FALSE, "vmm-k3sync-apc-named");
    memset(apc_first, 0, sizeof(apc_first));
    t = CreateThread(NULL, 0, apc_sleeper, NULL, CREATE_SUSPENDED, &tid);
    for (i = 0; i < 3; i++) QueueUserAPC(apc_rec, t, '1' + i);
    ResumeThread(t);
    WaitForSingleObject(apc_go, 5000);
    QueueUserAPC(apc_rec, t, 'x');
    WaitForSingleObject(t, 10000);
    GetExitCodeThread(t, &code);
    line("apc order thread first '%s' all '%s' woke %lu", apc_first, apc_log, code);
    line("apc to exited thread %d", QueueUserAPC(apc_rec, t, 'z'));
    CloseHandle(t);
    t = CreateThread(NULL, 0, apc_nothing, NULL, 0, NULL);
    WaitForSingleObject(t, 5000);
    line("apc to finished thread %d", QueueUserAPC(apc_rec, t, 'z'));
    CloseHandle(t);
    CloseHandle(apc_go);
    CloseHandle(apc_named);
}

/* benchmarks: APC ping-pong between two alertable sleepers, and self-queue + SleepEx(0, TRUE) */
static HANDLE pp_other;
static volatile LONG pp_count;
static void CALLBACK pp_apc(ULONG_PTR arg) { InterlockedIncrement(&pp_count); }
static DWORD WINAPI apc_pong(void *arg)
{
    int n = (int)(ULONG_PTR)arg, i;
    for (i = 0; i < n; i++)
    {
        if (SleepEx(5000, TRUE) != WAIT_IO_COMPLETION) return 1;
        QueueUserAPC(pp_apc, pp_other, 0);
    }
    return 0;
}
static void apc_bench(int n)
{
    HANDLE t, self;
    double t0;
    int i, bad = 0;
    DuplicateHandle(GetCurrentProcess(), GetCurrentThread(), GetCurrentProcess(), &self, 0, FALSE, DUPLICATE_SAME_ACCESS);
    pp_other = self;
    t = CreateThread(NULL, 0, apc_pong, (void *)(ULONG_PTR)n, 0, NULL);
    Sleep(20);
    t0 = now_ms();
    for (i = 0; i < n; i++)
    {
        QueueUserAPC(pp_apc, t, 0);
        if (SleepEx(5000, TRUE) != WAIT_IO_COMPLETION) { bad++; break; }
    }
    bprintf("time apc_pingpong_us %.2f\n", (now_ms() - t0) * 1000.0 / n);
    WaitForSingleObject(t, 10000);
    CloseHandle(t);
    CloseHandle(self);
    t0 = now_ms();
    for (i = 0; i < n; i++) { QueueUserAPC(pp_apc, GetCurrentThread(), 0); SleepEx(0, TRUE); }
    bprintf("time apc_self_us %.2f\n", (now_ms() - t0) * 1000.0 / n);
    if (bad) fprintf(stderr, "apc ping-pong stalled\n");
}

/* ---------------------------------------------------------------- timers */
static volatile LONG timer_apcs;
static void CALLBACK timer_apc(void *arg, DWORD lo, DWORD hi)
{
    InterlockedIncrement(&timer_apcs);
}

static void timers(void)
{
    HANDLE t = CreateWaitableTimerW(NULL, FALSE, NULL), m = CreateWaitableTimerW(NULL, TRUE, NULL);
    LARGE_INTEGER due;
    TIMBI bi = {{{0}}, 0};
    double t0, el;
    int i;
    line("timer unarmed %lu", WaitForSingleObject(t, 0));
    due.QuadPart = -200000; /* 20 ms */
    t0 = now_ms();  /* before the due time is taken */
    line("timer set %d", SetWaitableTimer(t, &due, 0, NULL, NULL, FALSE));
    pNtQueryTimer(t, 0, &bi, sizeof(bi), NULL);
    line("timer query state %d remaining %s", bi.State, bi.Remaining.QuadPart > 100000 && bi.Remaining.QuadPart <= 200000 ? "ok" : "BAD");
    line("timer wait %lu", WaitForSingleObject(t, 5000));
    el = now_ms() - t0;
    line("timer fired %s", el >= 19.0 && el < 60.0 ? "in-range" : "OUT-OF-RANGE");
    if (!(el >= 19.0 && el < 60.0)) fprintf(stderr, "timer took %.2f ms\n", el);
    line("timer auto consumed %lu", WaitForSingleObject(t, 0));
    due.QuadPart = -50000;
    t0 = now_ms();
    SetWaitableTimer(t, &due, 5, NULL, NULL, FALSE);
    for (i = 0; i < 10; i++) if (WaitForSingleObject(t, 1000)) break;
    el = now_ms() - t0;
    line("timer periodic %d %s", i, el >= 48.0 && el < 200.0 ? "in-range" : "OUT-OF-RANGE");
    if (!(el >= 48.0 && el < 200.0)) fprintf(stderr, "periodic took %.2f ms\n", el);
    {
        /* a period that ran out between the last wait and the cancel leaves the (auto-reset) timer
         * signaled, as on Windows (cancel does not reset the state): consume it, then no more fires */
        BOOL c = CancelWaitableTimer(t);
        WaitForSingleObject(t, 0);
        line("timer cancel %d then %lu", c, WaitForSingleObject(t, 30));
    }
    due.QuadPart = -10000;
    SetWaitableTimer(m, &due, 0, NULL, NULL, FALSE);
    Sleep(5);
    line("manual timer %lu %lu", WaitForSingleObject(m, 0), WaitForSingleObject(m, 0));
    /* a timer with a completion routine (an APC to this thread) */
    timer_apcs = 0;
    due.QuadPart = -100000;
    SetWaitableTimer(t, &due, 0, timer_apc, NULL, FALSE);
    line("timer apc sleepex %lu apcs %ld", SleepEx(5000, TRUE), timer_apcs);
    line("timer after apc %lu", WaitForSingleObject(t, 0));
    CloseHandle(t);
    CloseHandle(m);
}

/* ---------------------------------------------------------------- misc */
static volatile LONG tp_calls;
static void CALLBACK tp_cb(void *ctx, BOOLEAN timeout)
{
    InterlockedIncrement(&tp_calls);
}

static void misc(void)
{
    HANDLE a = CreateEventW(NULL, FALSE, FALSE, NULL), b = CreateEventW(NULL, FALSE, TRUE, NULL), w;
    line("signal and wait %lu a %lu", SignalObjectAndWait(a, b, 0, FALSE), WaitForSingleObject(a, 0));
    line("signal and wait timeout %lu", SignalObjectAndWait(a, b, 10, FALSE));
    tp_calls = 0;
    RegisterWaitForSingleObject(&w, a, tp_cb, NULL, INFINITE, WT_EXECUTEONLYONCE);
    SetEvent(a);
    Sleep(200);
    line("threadpool wait calls %ld", tp_calls);
    UnregisterWaitEx(w, INVALID_HANDLE_VALUE);
    CloseHandle(a);
    CloseHandle(b);
}

/* absolute timeouts on 64-handle waits from several threads (the threadpool's wait threads) */
static HANDLE abs_sems[64];
static DWORD WINAPI abs_waiter(void *arg)
{
    LARGE_INTEGER now, when;
    NTSTATUS_ st;
    double t0 = now_ms(), el;
    GetSystemTimeAsFileTime((FILETIME *)&now);
    when.QuadPart = now.QuadPart + 500000; /* 50 ms, absolute */
    st = pNtWaitForMultipleObjects(64, abs_sems, 1, FALSE, &when);
    el = now_ms() - t0;
    if (!(el >= 45.0 && el < 1000.0)) fprintf(stderr, "absolute wait took %.2f ms\n", el);
    return st == 0x102 && el >= 45.0 && el < 1000.0 ? 0 : 1;
}

static void absolute(void)
{
    HANDLE ts[9];
    DWORD code, bad = 0;
    int i;
    for (i = 0; i < 64; i++) abs_sems[i] = CreateSemaphoreW(NULL, 0, 1, NULL);
    for (i = 0; i < 9; i++) ts[i] = CreateThread(NULL, 0, abs_waiter, NULL, 0, NULL);
    for (i = 0; i < 9; i++)
    {
        if (WaitForSingleObject(ts[i], 10000)) bad += 100;
        GetExitCodeThread(ts[i], &code);
        bad += code;
        CloseHandle(ts[i]);
    }
    line("absolute timeouts 9x64 bad %lu", bad);
    for (i = 0; i < 64; i++) CloseHandle(abs_sems[i]);
}

/* ---------------------------------------------------------------- completion ports (K3) */
static HANDLE gq_port, gq_go[2], gq_done[2];
static ULONG_PTR gq_key[2];
static DWORD gq_err[2];
static DWORD WINAPI gq_thread(void *arg)
{
    int i = (int)(ULONG_PTR)arg;
    DWORD n;
    OVERLAPPED *ov;
    WaitForSingleObject(gq_go[i], INFINITE);
    SetEvent(gq_done[i]);
    gq_key[i] = 0;
    gq_err[i] = GetQueuedCompletionStatus(gq_port, &n, &gq_key[i], &ov, 5000) ? 0 : GetLastError();
    SetEvent(gq_done[i]);
    return 0;
}

static void ports(void)
{
    HANDLE port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0), t[2], file;
    OVERLAPPED_ENTRY ent[8];
    ULONG got = 0, depth = 0;
    DWORD n, i;
    ULONG_PTR key;
    OVERLAPPED *ov, rov;
    char path[MAX_PATH], buf[16];
    BOOL r;

    line("port create %d", port != NULL);
    for (i = 1; i <= 3; i++) PostQueuedCompletionStatus(port, i * 10, i, (OVERLAPPED *)(ULONG_PTR)(i * 100));
    if (pNtQueryIoCompletion) line("port depth %ld %lu", pNtQueryIoCompletion(port, 0, &depth, sizeof(depth), NULL), depth);
    line("port wait signaled %lu", WaitForSingleObject(port, 0));
    r = GetQueuedCompletionStatusEx(port, ent, 8, &got, 0, FALSE);
    line("port getex %d count %lu", r, got);
    for (i = 0; i < got; i++)
        line("port entry %lu key %Iu bytes %lu ov %Iu", i, ent[i].lpCompletionKey, ent[i].dwNumberOfBytesTransferred,
             (ULONG_PTR)ent[i].lpOverlapped);
    SetLastError(0xdeadbeef);
    r = GetQueuedCompletionStatus(port, &n, &key, &ov, 0);
    line("port empty get %d err %lu", r, GetLastError());
    line("port wait empty %lu", WaitForSingleObject(port, 0));
    if (pNtRemoveIoCompletion)
    {
        IO_STATUS_BLOCK io;
        ULONG_PTR k = 0, v = 0;
        LARGE_INTEGER zero = {{0}};
        NTSTATUS_ st;
        PostQueuedCompletionStatus(port, 7, 5, (OVERLAPPED *)6);
        st = pNtRemoveIoCompletion(port, &k, &v, &io, &zero);
        line("port ntremove %lx key %Iu value %Iu status %lx info %Iu", st, k, v, io.Status, io.Information);
        line("port ntremove empty %lx", pNtRemoveIoCompletion(port, &k, &v, &io, &zero));
    }

    /* two removers: the one that began waiting last is served first; then the port is closed under one */
    gq_port = port;
    for (i = 0; i < 2; i++)
    {
        gq_go[i] = CreateEventW(NULL, FALSE, FALSE, NULL);
        gq_done[i] = CreateEventW(NULL, FALSE, FALSE, NULL);
        t[i] = CreateThread(NULL, 0, gq_thread, (void *)(ULONG_PTR)i, 0, NULL);
    }
    SetEvent(gq_go[0]); WaitForSingleObject(gq_done[0], INFINITE); Sleep(250);  /* the thread is in its removal by then, even emulated under load */
    SetEvent(gq_go[1]); WaitForSingleObject(gq_done[1], INFINITE); Sleep(250);  /* the thread is in its removal by then, even emulated under load */
    PostQueuedCompletionStatus(port, 0, 41, NULL);
    WaitForSingleObject(gq_done[1], 5000);
    PostQueuedCompletionStatus(port, 0, 42, NULL);
    WaitForSingleObject(gq_done[0], 5000);
    line("port lifo first %Iu err %lu second %Iu err %lu", gq_key[1], gq_err[1], gq_key[0], gq_err[0]);
    WaitForMultipleObjects(2, t, TRUE, 5000);
    for (i = 0; i < 2; i++) { CloseHandle(t[i]); t[i] = CreateThread(NULL, 0, gq_thread, (void *)(ULONG_PTR)i, 0, NULL); }
    SetEvent(gq_go[0]); WaitForSingleObject(gq_done[0], INFINITE); Sleep(250);  /* the thread is in its removal by then, even emulated under load */
    CloseHandle(port);
    WaitForSingleObject(gq_done[0], 5000);
    line("port closed under remover err %lu", gq_err[0]);
    SetEvent(gq_go[1]);
    WaitForMultipleObjects(2, t, TRUE, 10000);
    for (i = 0; i < 2; i++) { CloseHandle(t[i]); CloseHandle(gq_go[i]); CloseHandle(gq_done[i]); }

    /* packets queued, then a file is bound to the port (the server must see it now): the packets stay in
     * order, and the file's completion follows them */
    port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0);
    PostQueuedCompletionStatus(port, 1, 61, NULL);
    PostQueuedCompletionStatus(port, 2, 62, NULL);
    GetTempPathA(sizeof(path), path);
    strcat(path, "k3sync-port.bin");
    file = CreateFileA(path, GENERIC_READ | GENERIC_WRITE, 0, NULL, CREATE_ALWAYS,
                       FILE_FLAG_OVERLAPPED | FILE_FLAG_DELETE_ON_CLOSE, NULL);
    memset(&rov, 0, sizeof(rov));
    WriteFile(file, "port-data", 9, NULL, &rov);
    GetOverlappedResult(file, &rov, &n, TRUE);
    line("port bind file %d", CreateIoCompletionPort(file, port, 63, 0) == port);
    memset(&rov, 0, sizeof(rov));
    r = ReadFile(file, buf, 9, NULL, &rov);
    line("port read %d err %lu", r, r ? 0 : GetLastError());
    for (i = 0; i < 3; i++)
    {
        r = GetQueuedCompletionStatus(port, &n, &key, &ov, 5000);
        line("port after bind %lu: %d key %Iu bytes %lu file %d", i, r, key, n, ov == &rov);
    }
    CloseHandle(file);
    CloseHandle(port);
}

/* k3-sync.md 5.1, Chromium's IPC shape: both ends of a message pipe are bound to one port (key 1 the
 * server end, 2 the client end), and another thread posts packets to it (key 3). Three removers take every
 * completion and re-issue the pipe read; a writer sends FS_MSGS messages. Meanwhile the main thread suspends,
 * reads the context of and resumes the removers (waits racing suspension). Every message, write and post
 * must arrive exactly once. With K3 the port is local and the pipes complete to its feed. */
#define FS_MSGS 1500
static HANDLE fs_port, fs_srv, fs_cli;
static volatile LONG fs_reads, fs_writes, fs_posts, fs_bytes, fs_stop, fs_errs, fs_bad;
static OVERLAPPED fs_rov;
static char fs_rbuf[64];

static void fs_read(void)
{
    memset(&fs_rov, 0, sizeof(fs_rov));
    if (!ReadFile(fs_srv, fs_rbuf, sizeof(fs_rbuf), NULL, &fs_rov) && GetLastError() != ERROR_IO_PENDING)
        InterlockedIncrement(&fs_errs);
}

static DWORD WINAPI fs_remover(void *arg)
{
    DWORD n;
    ULONG_PTR key;
    OVERLAPPED *ov;
    while (!fs_stop)
    {
        if (!GetQueuedCompletionStatus(fs_port, &n, &key, &ov, 50))
        {
            if (ov) InterlockedIncrement(&fs_errs);  /* a failed I/O, not a timeout */
            continue;
        }
        if (key == 3) InterlockedIncrement(&fs_posts);
        else if (key == 2) { InterlockedIncrement(&fs_writes); free(ov); }
        else if (key == 1 && ov == &fs_rov)
        {
            if (n != 16 || memcmp(fs_rbuf, "k3-feed-message", 16)) InterlockedIncrement(&fs_bad);
            InterlockedIncrement(&fs_reads);
            InterlockedExchangeAdd(&fs_bytes, n);
            if (fs_reads < FS_MSGS) fs_read();
        }
        else InterlockedIncrement(&fs_bad);
    }
    return 0;
}

static DWORD WINAPI fs_writer(void *arg)
{
    int i;
    for (i = 0; i < FS_MSGS; i++)
    {
        OVERLAPPED *ov = calloc(1, sizeof(*ov));
        if (!WriteFile(fs_cli, "k3-feed-message", 16, NULL, ov) && GetLastError() != ERROR_IO_PENDING)
            InterlockedIncrement(&fs_errs);
    }
    return 0;
}

static DWORD WINAPI fs_poster(void *arg)
{
    int i;
    for (i = 0; i < FS_MSGS; i++)
    {
        PostQueuedCompletionStatus(fs_port, 0, 3, NULL);
        if (i % 50 == 0) Sleep(0);
    }
    return 0;
}

/* ---------------------------------------------------------------- k9i: a read the feed ring holds
 * (docs/designs/k9-server-trips.md 9e): a pipe read bound to a port completes into the
 * port's feed ring (VMMATE_NT_ON=cringdata). Nobody removes from the port, and the app tears the read
 * down the Windows way: (0) CancelIoEx then GetOverlappedResult(wait), (1) GetOverlappedResult(wait)
 * alone, (2) CancelIoEx then polling HasOverlappedIoCompleted. The result must be the read's (all
 * bytes, the data in the buffer), and once the app freed (here: scribbled) the buffer and the OVERLAPPED,
 * draining the port later must never write into them. k9h's engine (the file signaled before the
 * process copied the data) fails (0) and (1): 0 bytes, success, then a late copy into the freed buffer. */
static void ring_teardown(void)
{
    int mode, round, bad = 0, ok_rounds = 0;
    DWORD wmax[3] = {0};  /* k9j: the longest teardown wait per mode (ms) */

    for (mode = 0; mode < 3; mode++)
        for (round = 0; round < 12; round++)
        {
            char name[80], msg[40], *buf = malloc(256);
            OVERLAPPED *ov = calloc(1, sizeof(*ov)), wov;
            HANDLE port, srv, cli;
            DWORD n = 0, len, i, t0;
            ULONG_PTR key;
            OVERLAPPED *got;
            BOOL ok;
            int late = 0;

            sprintf(name, "\\\\.\\pipe\\k3sync-td-%lu-%d-%d", GetCurrentProcessId(), mode, round);
            len = sprintf(msg, "teardown %d %d payload", mode, round);
            port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0);
            srv = CreateNamedPipeA(name, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                                   PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT, 1, 4096, 4096, 0, NULL);
            cli = CreateFileA(name, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, NULL);
            CreateIoCompletionPort(srv, port, 1, 0);
            /* a first removal makes the port a K3 port with a feed (and its ring) before the read */
            GetQueuedCompletionStatus(port, &n, &key, &got, 0);
            memset(buf, 0, 256);
            ok = ReadFile(srv, buf, 256, NULL, ov);
            if (ok || GetLastError() != ERROR_IO_PENDING)
            {
                line("ring teardown %d %d: read did not pend (%d %lu)", mode, round, ok, GetLastError());
                goto done;
            }
            memset(&wov, 0, sizeof(wov));
            wov.hEvent = CreateEventW(NULL, TRUE, FALSE, NULL);
            if (!WriteFile(cli, msg, len, NULL, &wov) && GetLastError() == ERROR_IO_PENDING)
                WaitForSingleObject(wov.hEvent, 5000);
            CloseHandle(wov.hEvent);
            Sleep(20);  /* the server finished the read (into the ring) */
            n = 0;
            t0 = GetTickCount();
            if (mode == 0 || mode == 2) CancelIoEx(srv, ov);
            if (mode < 2) ok = GetOverlappedResult(srv, ov, &n, TRUE);
            else
            {
                for (t0 = GetTickCount(); !HasOverlappedIoCompleted(ov) && GetTickCount() - t0 < 5000;) Sleep(1);
                ok = HasOverlappedIoCompleted(ov) && GetOverlappedResult(srv, ov, &n, FALSE);
            }
            if (GetTickCount() - t0 > wmax[mode]) wmax[mode] = GetTickCount() - t0;
            if (!ok || n != len || memcmp(buf, msg, len))
            {
                line("FAIL ring teardown %d %d: ok %d n %lu (want %lu) status %#lx data '%.30s'", mode, round, ok,
                     n, len, (unsigned long)ov->Internal, buf);
                fails++;
                bad++;
            }
            /* the app frees the read: a late write into it is the corruption */
            memset(buf, 0xaa, 256);
            memset(ov, 0xaa, sizeof(*ov));
            while (GetQueuedCompletionStatus(port, &n, &key, &got, 100)) {}
            Sleep(10);
            while (GetQueuedCompletionStatus(port, &n, &key, &got, 0)) {}
            for (i = 0; i < 256; i++) if ((unsigned char)buf[i] != 0xaa) late = 1;
            for (i = 0; i < sizeof(*ov); i++) if (((unsigned char *)ov)[i] != 0xaa) late = 1;
            if (late)
            {
                line("FAIL ring teardown %d %d: written after the read finished", mode, round);
                fails++;
                bad++;
            }
            else if (ok) ok_rounds++;
        done:
            CloseHandle(cli);
            CloseHandle(srv);
            CloseHandle(port);
            free(buf);
            free(ov);
        }
    line("ring teardown: %d failures, %d good rounds of 36", bad, ok_rounds);
    /* wall-clock maxima: stdout (bench), never the compared result file (1 ms jitter failed the k3/wine compare) */
    printf("info ring_teardown_wait0_ms %lu\ninfo ring_teardown_wait1_ms %lu\ninfo ring_teardown_wait2_ms %lu\n",
           wmax[0], wmax[1], wmax[2]);
}

/* ---------------------------------------------------------------- k9j: the ring taken back while the
 * process completes its records (docs/designs/k9-server-trips.md 9f): RR_READS pipe reads
 * complete into the port's feed ring (VMMATE_NT_ON=cringdata); a remover drains them slowly (a short spin
 * per packet) while the main thread waits on the pipe handle (each wait asks the server for the ring's
 * reads back). k9i's server swept (read dhead), then claimed the ring and sent every read still listed
 * to Wine's path: a record the remover completed in between was completed twice (a second packet for the
 * same OVERLAPPED, the buffer and IOSB written again). Every read must complete exactly once, with its
 * message. */
#define RR_READS 200
static HANDLE rr_port;
static OVERLAPPED rr_ov[RR_READS];
static char rr_buf[RR_READS][32];
static volatile LONG rr_count[RR_READS], rr_got, rr_bad, rr_stop;

static DWORD WINAPI rr_remover(void *arg)
{
    LARGE_INTEGER a, b;
    DWORD n, idle = 0;
    ULONG_PTR key;
    OVERLAPPED *ov;

    while (!rr_stop && idle < 20)
    {
        if (!GetQueuedCompletionStatus(rr_port, &n, &key, &ov, 50))
        {
            if (ov) InterlockedIncrement(&rr_bad);
            else idle++;
            continue;
        }
        idle = 0;
        if (ov < rr_ov || ov >= rr_ov + RR_READS)
        {
            InterlockedIncrement(&rr_bad);
            continue;
        }
        InterlockedIncrement(&rr_count[ov - rr_ov]);
        InterlockedIncrement(&rr_got);
        if (n != 16) InterlockedIncrement(&rr_bad);
        QueryPerformanceCounter(&a);
        do QueryPerformanceCounter(&b);
        while ((b.QuadPart - a.QuadPart) * 1000000 / freq.QuadPart < 20);
    }
    return 0;
}

static void ring_reclaim_race(void)
{
    int round, twice = 0, lost = 0, bad = 0, rounds = 0;

    for (round = 0; round < 40; round++)
    {
        char name[80], msg[20];
        HANDLE srv, cli, t;
        OVERLAPPED wov;
        ULONG_PTR key;
        OVERLAPPED *got;
        DWORD n, i, t0;
        int d = 0, l = 0, b = 0;

        sprintf(name, "\\\\.\\pipe\\k3sync-rr-%lu-%d", GetCurrentProcessId(), round);
        rr_port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0);
        srv = CreateNamedPipeA(name, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                               PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT, 1, 65536, 65536, 0, NULL);
        cli = CreateFileA(name, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, NULL);
        CreateIoCompletionPort(srv, rr_port, 1, 0);
        GetQueuedCompletionStatus(rr_port, &n, &key, &got, 0);  /* a K3 port with a feed and its ring */
        memset(rr_ov, 0, sizeof(rr_ov));
        memset(rr_buf, 0, sizeof(rr_buf));
        for (i = 0; i < RR_READS; i++)
        {
            rr_count[i] = 0;
            if (ReadFile(srv, rr_buf[i], sizeof(rr_buf[i]), NULL, &rr_ov[i]) || GetLastError() != ERROR_IO_PENDING)
                b++;
        }
        memset(&wov, 0, sizeof(wov));
        wov.hEvent = CreateEventW(NULL, TRUE, FALSE, NULL);
        for (i = 0; i < RR_READS; i++)
        {
            sprintf(msg, "rr %03lu message.", i);  /* 16 bytes */
            if (!WriteFile(cli, msg, 16, NULL, &wov) && GetLastError() == ERROR_IO_PENDING)
                WaitForSingleObject(wov.hEvent, 5000);
        }
        CloseHandle(wov.hEvent);
        Sleep(20);  /* every read finished into the ring */
        rr_got = rr_bad = rr_stop = 0;
        t = CreateThread(NULL, 0, rr_remover, NULL, 0, NULL);
        for (t0 = GetTickCount(); !rr_got && GetTickCount() - t0 < 2000;) Sleep(0);
        /* the remover is draining: waits on the file ask for its reads back meanwhile */
        for (t0 = GetTickCount(); rr_got < RR_READS && GetTickCount() - t0 < 30;) WaitForSingleObject(srv, 0);
        WaitForSingleObject(t, 10000);
        CloseHandle(t);
        SleepEx(50, TRUE);
        /* late completions (a second one comes from the read's Wine path) */
        while (GetQueuedCompletionStatus(rr_port, &n, &key, &got, 100))
            if (got >= rr_ov && got < rr_ov + RR_READS) InterlockedIncrement(&rr_count[got - rr_ov]);
        for (i = 0; i < RR_READS; i++)
        {
            char want[20];
            sprintf(want, "rr %03lu message.", i);
            if (rr_count[i] > 1) d++;
            else if (rr_count[i] == 0) l++;
            else if (memcmp(rr_buf[i], want, 16) || rr_ov[i].InternalHigh != 16) b++;
        }
        b += rr_bad;
        if (d || l || b)
            line("FAIL ring reclaim race %d: %d completed twice, %d lost, %d bad", round, d, l, b);
        else rounds++;
        if (d || l || b) fails++;
        twice += d;
        lost += l;
        bad += b;
        CloseHandle(cli);
        CloseHandle(srv);
        CloseHandle(rr_port);
    }
    line("ring reclaim race: %d twice, %d lost, %d bad, %d good rounds of 40", twice, lost, bad, rounds);
}

/* ---------------------------------------------------------------- k9k: a holder stalled inside its
 * commit (docs/designs/k9-server-trips.md 9g). Needs VMMATE_NT_TEST_STALL=1 and a
 * lane engine built with vmmate-nt's test-stall feature: a record whose completion key is 0x5A11xxxx
 * stalls xxxx ms after its commit, before its IOSB (k9l: before its data copy too; a thread
 * preempted or held there; suspensions are held back inside the step). The remover stalls 2500 ms
 * while the main thread waits on the pipe handle (asks for the read back): the server forces the ring
 * after 1 s and sees the commit. k9j's server kept the read only 1 s more and then completed it a second
 * time on Wine's path (a second packet, an APC on an async_irp the remover frees). The read must
 * complete once, with its data; the wait must end; a later read on the pipe still completes. */
/* k9l (k9k verify LOW-2): the stall cases need VMMATE_NT_TEST_STALL=1 and an engine built with
 * vmmate-nt's test-stall feature; without the variable they print SKIP, and each reports how many
 * rounds actually stalled (0 on a side without cringdata, or on an engine without the feature: then a
 * pass says nothing about the stall) */
static int stall_knob(const char *name)
{
    char v[8];
    DWORD n = GetEnvironmentVariableA("VMMATE_NT_TEST_STALL", v, sizeof(v));

    if (n == 1 && v[0] == '1') return 1;
    line("SKIP %s: VMMATE_NT_TEST_STALL=1 not set", name);
    return 0;
}

static HANDLE sh_port;
static OVERLAPPED *sh_ov;
static volatile LONG sh_hits, sh_other, sh_n;

static DWORD WINAPI sh_remover(void *arg)
{
    DWORD n, idle = 0;
    ULONG_PTR key;
    OVERLAPPED *ov;

    while (idle < (DWORD)(ULONG_PTR)arg)
    {
        if (!GetQueuedCompletionStatus(sh_port, &n, &key, &ov, 50))
        {
            if (ov) InterlockedIncrement(&sh_other);
            else idle++;
            continue;
        }
        idle = 0;
        if (ov == sh_ov)
        {
            InterlockedIncrement(&sh_hits);
            sh_n = n;
        }
        else InterlockedIncrement(&sh_other);
    }
    return 0;
}

static int sh_pipe(const char *tag, int round, ULONG_PTR key, HANDLE *srv, HANDLE *cli)
{
    char name[80];
    DWORD n;
    ULONG_PTR k;
    OVERLAPPED *got;

    sprintf(name, "\\\\.\\pipe\\k3sync-%s-%lu-%d", tag, GetCurrentProcessId(), round);
    sh_port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0);
    *srv = CreateNamedPipeA(name, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT, 1, 65536, 65536, 0, NULL);
    *cli = CreateFileA(name, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, NULL);
    if (*srv == INVALID_HANDLE_VALUE || *cli == INVALID_HANDLE_VALUE) return 0;
    CreateIoCompletionPort(*srv, sh_port, key, 0);
    GetQueuedCompletionStatus(sh_port, &n, &k, &got, 0);  /* a K3 port with a feed and its ring */
    return 1;
}

static void sh_write(HANDLE cli, const char *msg, DWORD len)
{
    OVERLAPPED wov;

    memset(&wov, 0, sizeof(wov));
    wov.hEvent = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!WriteFile(cli, msg, len, NULL, &wov) && GetLastError() == ERROR_IO_PENDING)
        WaitForSingleObject(wov.hEvent, 5000);
    CloseHandle(wov.hEvent);
}

static void ring_stalled_holder(void)
{
    int round, good = 0, stalled = 0;

    if (!stall_knob("ring stalled holder")) return;

    for (round = 0; round < 2; round++)
    {
        char buf[64], buf2[64];
        const char *msg = "stalled holder msg", *msg2 = "after the force..";
        OVERLAPPED ov, ov2;
        HANDLE srv, cli, t;
        DWORD w, t0, waited, n2 = 0;
        int ok;

        if (!sh_pipe("sh", round, 0x5A1109C4, &srv, &cli))
        {
            line("FAIL ring stalled holder %d: no pipe", round);
            fails++;
            continue;
        }
        memset(&ov, 0, sizeof(ov));
        memset(buf, 0, sizeof(buf));
        sh_ov = &ov;
        sh_hits = sh_other = sh_n = 0;
        ReadFile(srv, buf, sizeof(buf), NULL, &ov);
        sh_write(cli, msg, 18);
        Sleep(20);  /* the read finished into the ring */
        t = CreateThread(NULL, 0, sh_remover, (void *)(ULONG_PTR)80, 0, NULL);  /* until 4 s idle */
        Sleep(100);  /* the remover committed and stalls (2.5 s) */
        t0 = GetTickCount();
        w = WaitForSingleObject(srv, 8000);  /* asks for the read back: forced after 1 s */
        waited = GetTickCount() - t0;
        if (waited >= 900) stalled++;
        /* a later read: the ring is the server's now (Wine's path) */
        memset(&ov2, 0, sizeof(ov2));
        memset(buf2, 0, sizeof(buf2));
        ReadFile(srv, buf2, sizeof(buf2), NULL, &ov2);
        sh_write(cli, msg2, 17);
        ok = GetOverlappedResult(srv, &ov2, &n2, TRUE);
        WaitForSingleObject(t, 15000);
        CloseHandle(t);
        if (w != WAIT_OBJECT_0 || sh_hits != 1 || sh_n != 18 || memcmp(buf, msg, 18) || ov.InternalHigh != 18 ||
            !ok || n2 != 17 || memcmp(buf2, msg2, 17) || sh_other != 1)
        {
            line("FAIL ring stalled holder %d: wait %lu (%lu ms) packets %ld (n %ld) other %ld data '%.18s' later %d %lu",
                 round, w, waited, sh_hits, sh_n, sh_other, buf, ok, n2);
            fails++;
        }
        else good++;
        CloseHandle(cli);
        CloseHandle(srv);
        CloseHandle(sh_port);
    }
    line("ring stalled holder: %d good rounds of 2 (%d stalled)", good, stalled);
}

/* ---------------------------------------------------------------- k9l: a force during the copy (k9k
 * docs/designs/k9-server-trips.md 9h). The remover stalls 2500 ms in the copy window
 * (after its commit, before it writes the read's buffer: VMMATE_NT_TEST_STALL=1, key 0x5A1109C4) while
 * the main thread waits on the pipe (asks for the read back; forced after 1 s). k9k copied before the
 * commit, so that force sent the read to Wine's path: the wait ended at ~1 s with the read complete, the
 * app freed or reused the buffer, then the stalled copy wrote into it. Now the force sees the commit and
 * leaves the read to the remover: the wait ends only once the remover completed it (data and IOSB
 * written, one packet), and a canary written into the buffer after the wait stays intact (no late
 * write) through the stall's end. */
static void ring_stall_in_copy(void)
{
    int round, good = 0, stalled = 0;

    if (!stall_knob("ring stall in copy")) return;

    for (round = 0; round < 2; round++)
    {
        char buf[64];
        const char *msg = "copy window msg...";
        OVERLAPPED ov;
        HANDLE srv, cli, t;
        DWORD w, t0, waited, i;
        ULONG_PTR st_at_wait, n_at_wait;
        int data_ok, canary_ok = 1;

        if (!sh_pipe("sc", round, 0x5A1109C4, &srv, &cli))
        {
            line("FAIL ring stall in copy %d: no pipe", round);
            fails++;
            continue;
        }
        memset(&ov, 0, sizeof(ov));
        memset(buf, 0, sizeof(buf));
        sh_ov = &ov;
        sh_hits = sh_other = sh_n = 0;
        ReadFile(srv, buf, sizeof(buf), NULL, &ov);
        sh_write(cli, msg, 18);
        Sleep(20);  /* the read finished into the ring */
        t = CreateThread(NULL, 0, sh_remover, (void *)(ULONG_PTR)80, 0, NULL);  /* until 4 s idle */
        Sleep(100);  /* the remover committed and stalls before its copy (2.5 s) */
        t0 = GetTickCount();
        w = WaitForSingleObject(srv, 8000);  /* asks for the read back: the force finds the commit */
        waited = GetTickCount() - t0;
        if (waited >= 900) stalled++;
        st_at_wait = ov.Internal;
        n_at_wait = ov.InternalHigh;
        data_ok = !memcmp(buf, msg, 18);
        /* the app "frees" the read: its buffer gets other data, which nobody may overwrite now */
        memset(buf, 0xA5, sizeof(buf));
        Sleep(3000);  /* past the stall's end */
        for (i = 0; i < sizeof(buf); i++) if ((unsigned char)buf[i] != 0xA5) canary_ok = 0;
        WaitForSingleObject(t, 15000);
        CloseHandle(t);
        if (w != WAIT_OBJECT_0 || st_at_wait != 0 || n_at_wait != 18 || !data_ok || !canary_ok ||
            sh_hits != 1 || sh_n != 18 || sh_other != 0)
        {
            line("FAIL ring stall in copy %d: wait %lu (%lu ms) iosb %#lx/%lu data %d canary %d packets %ld (n %ld) other %ld",
                 round, w, waited, (unsigned long)st_at_wait, (unsigned long)n_at_wait, data_ok, canary_ok,
                 sh_hits, sh_n, sh_other);
            fails++;
        }
        else good++;
        line("ring stall in copy %d: waited %lu ms", round, waited);
        CloseHandle(cli);
        CloseHandle(srv);
        CloseHandle(sh_port);
    }
    line("ring stall in copy: %d good rounds of 2 (%d stalled)", good, stalled);
}

/* ---------------------------------------------------------------- k9k: a busy but healthy holder:
 * BH_READS reads in the ring, each record's completion stalled 8 ms after its commit (key
 * 0x5A110008, VMMATE_NT_TEST_STALL=1), so the remover holds the ring nearly all the time for ~1.6 s
 * while the main thread waits on the pipe (wants the reads back). The consumer moves dhead every 8 ms:
 * k9j's server forced the ring back after 1 s anyway (port stats ring_claimed 1); now the force clock
 * restarts on progress (ring_claimed 0 in a run of this test alone: k3sync ... busy). Every read must
 * complete once, in order. */
#define BH_READS 200
static OVERLAPPED bh_ov[BH_READS];
static char bh_buf[BH_READS][32];
static volatile LONG bh_count[BH_READS], bh_order_bad, bh_last;

static DWORD WINAPI bh_remover(void *arg)
{
    DWORD n, idle = 0;
    ULONG_PTR key;
    OVERLAPPED *ov;

    while (idle < 40)
    {
        if (!GetQueuedCompletionStatus(sh_port, &n, &key, &ov, 50))
        {
            idle++;
            continue;
        }
        idle = 0;
        if (ov < bh_ov || ov >= bh_ov + BH_READS) continue;
        if (ov - bh_ov < bh_last) InterlockedIncrement(&bh_order_bad);
        bh_last = ov - bh_ov;
        InterlockedIncrement(&bh_count[ov - bh_ov]);
    }
    return 0;
}

static void ring_busy_holder(void)
{
    HANDLE srv, cli, t;
    DWORD i, t0, waits = 0;
    int d = 0, l = 0, b = 0;

    if (!stall_knob("ring busy holder")) return;
    if (!sh_pipe("bh", 0, 0x5A110008, &srv, &cli))
    {
        line("FAIL ring busy holder: no pipe");
        fails++;
        return;
    }
    memset(bh_ov, 0, sizeof(bh_ov));
    memset(bh_buf, 0, sizeof(bh_buf));
    bh_order_bad = bh_last = 0;
    for (i = 0; i < BH_READS; i++)
    {
        bh_count[i] = 0;
        ReadFile(srv, bh_buf[i], sizeof(bh_buf[i]), NULL, &bh_ov[i]);
    }
    for (i = 0; i < BH_READS; i++)
    {
        char msg[20];
        sprintf(msg, "bh %03lu message.", i);  /* 16 bytes */
        sh_write(cli, msg, 16);
    }
    Sleep(20);
    t = CreateThread(NULL, 0, bh_remover, NULL, 0, NULL);
    Sleep(30);
    /* waits on the file meanwhile (each asks for the listed reads back) */
    for (t0 = GetTickCount(); GetTickCount() - t0 < 1500; waits++) WaitForSingleObject(srv, 20);
    WaitForSingleObject(t, 20000);
    CloseHandle(t);
    for (i = 0; i < BH_READS; i++)
    {
        char want[20];
        sprintf(want, "bh %03lu message.", i);
        if (bh_count[i] > 1) d++;
        else if (!bh_count[i]) l++;
        else if (memcmp(bh_buf[i], want, 16) || bh_ov[i].InternalHigh != 16) b++;
    }
    if (d || l || b || bh_order_bad)
    {
        line("FAIL ring busy holder: %d twice, %d lost, %d bad, %ld out of order", d, l, b, bh_order_bad);
        fails++;
    }
    line("ring busy holder: %d twice, %d lost, %d bad, %ld out of order (%lu waits)", d, l, b, bh_order_bad, waits);
    CloseHandle(cli);
    CloseHandle(srv);
    CloseHandle(sh_port);
}

/* ---------------------------------------------------------------- k9k: a take keeps a file's order:
 * three reads of one pipe in the ring; CancelIoEx of the second takes it back (Wine's path:
 * its packet comes later, through the list). k9j took only that read, so the third (still in the ring)
 * came before it: A1, A3, A2. Now every later read of that file is taken with it: A1, A2, A3. */
static void ring_take_order(void)
{
    int round, good = 0;

    for (round = 0; round < 10; round++)
    {
        OVERLAPPED ov[3], *got, *seen[4];
        char buf[3][32];
        HANDLE srv, cli;
        DWORD i, n, ns = 0;
        ULONG_PTR key;

        if (!sh_pipe("to", round, 1, &srv, &cli))
        {
            line("FAIL ring take order %d: no pipe", round);
            fails++;
            continue;
        }
        memset(ov, 0, sizeof(ov));
        memset(buf, 0, sizeof(buf));
        for (i = 0; i < 3; i++) ReadFile(srv, buf[i], sizeof(buf[i]), NULL, &ov[i]);
        for (i = 0; i < 3; i++)
        {
            char msg[20];
            sprintf(msg, "take order %lu..", i);  /* 16 bytes */
            sh_write(cli, msg, 16);
        }
        Sleep(20);  /* all three in the ring */
        CancelIoEx(srv, &ov[1]);
        Sleep(30);  /* the take (grace, timer) and its APC */
        SleepEx(10, TRUE);
        while (ns < 4 && GetQueuedCompletionStatus(sh_port, &n, &key, &got, 200)) seen[ns++] = got;
        if (ns != 3 || seen[0] != &ov[0] || seen[1] != &ov[1] || seen[2] != &ov[2] ||
            ov[1].InternalHigh != 16 || memcmp(buf[1], "take order 1..", 14))
        {
            line("FAIL ring take order %d: %lu packets, order %d %d %d, second n %lu", round, ns,
                 ns > 0 ? (int)(seen[0] - ov) : -1, ns > 1 ? (int)(seen[1] - ov) : -1,
                 ns > 2 ? (int)(seen[2] - ov) : -1, (unsigned long)ov[1].InternalHigh);
            fails++;
        }
        else good++;
        CloseHandle(cli);
        CloseHandle(srv);
        CloseHandle(sh_port);
    }
    line("ring take order: %d good rounds of 10", good);
}

static void port_feed_storm(void)
{
    char name[64];
    HANDLE rm[3], wr, po;
    CONTEXT ctx;
    DWORD i, t0 = GetTickCount(), susp = 0;

    sprintf(name, "\\\\.\\pipe\\k3sync-feed-%lu", GetCurrentProcessId());
    fs_port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0);
    fs_srv = CreateNamedPipeA(name, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                              PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT, 1, 4096, 4096, 0, NULL);
    fs_cli = CreateFileA(name, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, NULL);
    line("port feed pipe %d %d", fs_srv != INVALID_HANDLE_VALUE, fs_cli != INVALID_HANDLE_VALUE);
    line("port feed bind %d %d", CreateIoCompletionPort(fs_srv, fs_port, 1, 0) == fs_port,
         CreateIoCompletionPort(fs_cli, fs_port, 2, 0) == fs_port);
    fs_read();
    for (i = 0; i < 3; i++) rm[i] = CreateThread(NULL, 0, fs_remover, NULL, 0, NULL);
    wr = CreateThread(NULL, 0, fs_writer, NULL, 0, NULL);
    po = CreateThread(NULL, 0, fs_poster, NULL, 0, NULL);
    while ((fs_reads < FS_MSGS || fs_writes < FS_MSGS || fs_posts < FS_MSGS) && GetTickCount() - t0 < 120000)
    {
        for (i = 0; i < 3; i++)
        {
            if (SuspendThread(rm[i]) == (DWORD)-1) continue;
            ctx.ContextFlags = CONTEXT_CONTROL;
            GetThreadContext(rm[i], &ctx);
            ResumeThread(rm[i]);
            susp++;
        }
        Sleep(1);
    }
    fs_stop = 1;
    WaitForMultipleObjects(3, rm, TRUE, 10000);
    WaitForSingleObject(wr, 10000);
    WaitForSingleObject(po, 10000);
    line("port feed storm reads %ld writes %ld posts %ld bytes %ld errors %ld bad %ld", fs_reads, fs_writes, fs_posts,
         fs_bytes, fs_errs, fs_bad);
    fprintf(stderr, "port feed storm: %lu suspensions, %lu ms\n", susp, GetTickCount() - t0);
    for (i = 0; i < 3; i++) CloseHandle(rm[i]);
    CloseHandle(wr);
    CloseHandle(po);
    CloseHandle(fs_cli);
    CloseHandle(fs_srv);
    CloseHandle(fs_port);
}

/* An alertable NtRemoveIoCompletionEx with a user APC queued to the thread (ntdll:file
 * test_set_io_completion): the APC goes first, without associating the thread with the port,
 * unless the thread is already associated and a packet is there. `server`: the port is a server
 * object (a file is bound to it), so the APC ring of patch 0072 meets the server's queue. */
static volatile LONG rm_apcs;
static void CALLBACK rm_apc(ULONG_PTR arg) { InterlockedIncrement(&rm_apcs); }
static void alertable_removal(int server)
{
    HANDLE port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0), other, file = NULL;
    FIOCI info[2];
    LARGE_INTEGER zero = {{0}};
    ULONG count;
    NTSTATUS_ st;
    char path[MAX_PATH];
    const char *m = server ? "server" : "local";

    if (!pNtRemoveIoCompletionEx) return;
    if (server)
    {
        GetTempPathA(sizeof(path), path);
        strcat(path, "k3sync-rm.bin");
        file = CreateFileA(path, GENERIC_READ | GENERIC_WRITE, 0, NULL, CREATE_ALWAYS,
                           FILE_FLAG_OVERLAPPED | FILE_FLAG_DELETE_ON_CLOSE, NULL);
        CreateIoCompletionPort(file, port, 1, 0);
    }
    /* associated with another port first */
    other = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0);
    PostQueuedCompletionStatus(other, 0, 9, NULL);
    st = pNtRemoveIoCompletionEx(other, info, 2, &count, &zero, TRUE);
    line("rm %s other %lx count %lu", m, st, count);

    rm_apcs = 0;
    QueueUserAPC(rm_apc, GetCurrentThread(), 0);
    PostQueuedCompletionStatus(port, 0, 11, NULL);
    st = pNtRemoveIoCompletionEx(port, info, 2, &count, &zero, TRUE);
    line("rm %s apc first %lx apcs %ld", m, st, rm_apcs);
    CloseHandle(other);

    rm_apcs = 0;
    QueueUserAPC(rm_apc, GetCurrentThread(), 0);
    st = pNtRemoveIoCompletionEx(port, info, 2, &count, &zero, TRUE);
    line("rm %s apc again %lx apcs %ld", m, st, rm_apcs);

    st = pNtRemoveIoCompletionEx(port, info, 2, &count, &zero, TRUE);
    line("rm %s packet %lx count %lu key %Iu", m, st, count, info[0].CompletionKey);

    rm_apcs = 0;
    QueueUserAPC(rm_apc, GetCurrentThread(), 0);
    PostQueuedCompletionStatus(port, 0, 12, NULL);
    st = pNtRemoveIoCompletionEx(port, info, 2, &count, &zero, TRUE);
    line("rm %s associated %lx count %lu key %Iu apcs %ld", m, st, count, info[0].CompletionKey, rm_apcs);
    SleepEx(0, TRUE);
    line("rm %s later apcs %ld", m, rm_apcs);
    if (file) CloseHandle(file);
    CloseHandle(port);
}

/* ---------------------------------------------------------------- keyed events (K3) */
static HANDLE kev;
static volatile LONG kev_woken;
static DWORD WINAPI kev_waiter(void *arg)
{
    LARGE_INTEGER to;
    to.QuadPart = -50000000;
    if (!pNtWaitForKeyedEvent(kev, arg, FALSE, &to)) InterlockedIncrement(&kev_woken);
    return 0;
}

static INIT_ONCE once = INIT_ONCE_STATIC_INIT;
static volatile LONG once_calls;
static BOOL CALLBACK once_cb(INIT_ONCE *o, void *p, void **ctx)
{
    InterlockedIncrement(&once_calls);
    Sleep(50);
    return TRUE;
}
static DWORD WINAPI once_thread(void *arg)
{
    return InitOnceExecuteOnce(&once, once_cb, NULL, NULL) ? 0 : 1;
}

static void keyed(void)
{
    LARGE_INTEGER to;
    HANDLE t[3];
    int i;
    if (!pNtCreateKeyedEvent) return;
    line("keyed create %lx", pNtCreateKeyedEvent(&kev, 0x000f0003, NULL, 0));
    to.QuadPart = -100000;
    line("keyed release alone %lx", pNtReleaseKeyedEvent(kev, (void *)0x1000, FALSE, &to));
    line("keyed wait alone %lx", pNtWaitForKeyedEvent(kev, (void *)0x1000, FALSE, &to));
    line("keyed odd key %lx", pNtWaitForKeyedEvent(kev, (void *)0x1001, FALSE, &to));
    kev_woken = 0;
    t[0] = CreateThread(NULL, 0, kev_waiter, (void *)0x2000, 0, NULL);
    t[1] = CreateThread(NULL, 0, kev_waiter, (void *)0x2000, 0, NULL);
    t[2] = CreateThread(NULL, 0, kev_waiter, (void *)0x3000, 0, NULL);
    Sleep(50);
    line("keyed release 1 %lx", pNtReleaseKeyedEvent(kev, (void *)0x2000, FALSE, NULL));
    line("keyed release 2 %lx", pNtReleaseKeyedEvent(kev, (void *)0x2000, FALSE, NULL));
    line("keyed release 3 %lx", pNtReleaseKeyedEvent(kev, (void *)0x3000, FALSE, NULL));
    WaitForMultipleObjects(3, t, TRUE, 10000);
    line("keyed woken %ld", kev_woken);
    for (i = 0; i < 3; i++) CloseHandle(t[i]);
    CloseHandle(kev);
    /* RtlRunOnce contention waits on the process's own keyed event (handle 0) */
    for (i = 0; i < 3; i++) t[i] = CreateThread(NULL, 0, once_thread, NULL, 0, NULL);
    line("runonce wait %lu", WaitForMultipleObjects(3, t, TRUE, 10000));
    line("runonce calls %ld", once_calls);
    for (i = 0; i < 3; i++) CloseHandle(t[i]);
}

/* ---------------------------------------------------------------- port, pool and keyed benchmarks */
static HANDLE bp_a, bp_b;
static DWORD WINAPI port_pong(void *arg)
{
    DWORD n;
    ULONG_PTR key;
    OVERLAPPED *ov;
    for (;;)
    {
        if (!GetQueuedCompletionStatus(bp_a, &n, &key, &ov, 5000)) return 1;
        if (!key) return 0;
        PostQueuedCompletionStatus(bp_b, 0, key, NULL);
    }
}

static volatile LONG wq_done;
static HANDLE wq_port;
static DWORD WINAPI wq_worker(void *arg)
{
    DWORD n;
    ULONG_PTR key;
    OVERLAPPED *ov;
    while (GetQueuedCompletionStatus(wq_port, &n, &key, &ov, 5000) && key) InterlockedIncrement(&wq_done);
    return 0;
}

static volatile LONG tp_done;
static HANDLE tp_all;
static int tp_n;
static void CALLBACK tp_work(PTP_CALLBACK_INSTANCE inst, void *ctx)
{
    if (InterlockedIncrement(&tp_done) == tp_n) SetEvent(tp_all);
}

static DWORD WINAPI kev_pong(void *arg)
{
    int n = (int)(ULONG_PTR)arg, i;
    for (i = 0; i < n; i++)
    {
        pNtWaitForKeyedEvent(kev, (void *)0x10, FALSE, NULL);
        pNtReleaseKeyedEvent(kev, (void *)0x20, FALSE, NULL);
    }
    return 0;
}

static void port_bench(int n)
{
    HANDLE port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0), t, w[4];
    DWORD bytes;
    ULONG_PTR key;
    OVERLAPPED *ov;
    double t0;
    int i, bad = 0;

    t0 = now_ms();
    for (i = 0; i < n; i++)
    {
        PostQueuedCompletionStatus(port, 0, 1, NULL);
        if (!GetQueuedCompletionStatus(port, &bytes, &key, &ov, 0)) bad++;
    }
    bprintf("time iocp_post_get_ns %.1f\n", (now_ms() - t0) * 1e6 / n);
    CloseHandle(port);

    bp_a = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0);
    bp_b = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0);
    t = CreateThread(NULL, 0, port_pong, NULL, 0, NULL);
    t0 = now_ms();
    for (i = 0; i < n / 10; i++)
    {
        PostQueuedCompletionStatus(bp_a, 0, i + 1, NULL);
        if (!GetQueuedCompletionStatus(bp_b, &bytes, &key, &ov, 5000) || key != (ULONG_PTR)i + 1) bad++;
    }
    bprintf("time iocp_pingpong_us %.2f\n", (now_ms() - t0) * 1000.0 / (n / 10));
    PostQueuedCompletionStatus(bp_a, 0, 0, NULL);
    WaitForSingleObject(t, 5000);
    CloseHandle(t); CloseHandle(bp_a); CloseHandle(bp_b);

    /* a work queue: one poster, four workers */
    wq_port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0);
    wq_done = 0;
    for (i = 0; i < 4; i++) w[i] = CreateThread(NULL, 0, wq_worker, NULL, 0, NULL);
    Sleep(20);
    t0 = now_ms();
    for (i = 0; i < n; i++) PostQueuedCompletionStatus(wq_port, 0, 1, NULL);
    while (wq_done < n && now_ms() - t0 < 30000) Sleep(0);
    bprintf("time iocp_workqueue4_ns %.1f\n", (now_ms() - t0) * 1e6 / n);
    if (wq_done != n) bad++;
    for (i = 0; i < 4; i++) PostQueuedCompletionStatus(wq_port, 0, 0, NULL);
    WaitForMultipleObjects(4, w, TRUE, 5000);
    for (i = 0; i < 4; i++) CloseHandle(w[i]);
    CloseHandle(wq_port);

    /* the Win32 thread pool: submit n/10 work items, wait for all */
    tp_all = CreateEventW(NULL, TRUE, FALSE, NULL);
    tp_done = 0;
    tp_n = n / 10;
    t0 = now_ms();
    for (i = 0; i < tp_n; i++) TrySubmitThreadpoolCallback(tp_work, NULL, NULL);
    if (WaitForSingleObject(tp_all, 30000)) bad++;
    bprintf("time threadpool_submit_ns %.1f\n", (now_ms() - t0) * 1e6 / tp_n);
    CloseHandle(tp_all);

    if (pNtCreateKeyedEvent && !pNtCreateKeyedEvent(&kev, 0x000f0003, NULL, 0))
    {
        t = CreateThread(NULL, 0, kev_pong, (void *)(ULONG_PTR)(n / 10), 0, NULL);
        t0 = now_ms();
        for (i = 0; i < n / 10; i++)
        {
            pNtReleaseKeyedEvent(kev, (void *)0x10, FALSE, NULL);
            pNtWaitForKeyedEvent(kev, (void *)0x20, FALSE, NULL);
        }
        bprintf("time keyed_pingpong_us %.2f\n", (now_ms() - t0) * 1000.0 / (n / 10));
        WaitForSingleObject(t, 5000);
        CloseHandle(t);
        CloseHandle(kev);
    }
    if (bad) bprintf("info port_bench_bad %d\n", bad);
}

/* ---------------------------------------------------------------- benchmarks */
/* k3-sync.md 5.1: Chromium's IPC without suspensions. A message pipe's server end is bound to a port; one
 * thread removes each read completion and re-issues the read, another writes n messages (their completions to
 * the same port, key 2). Per message: wall time and this process's CPU (user + kernel; the wineserver's is not
 * in it). */
static HANDLE pb_port, pb_srv, pb_cli, pb_done;
static OVERLAPPED pb_rov;
static char pb_buf[64];
static volatile LONG pb_left, pb_writes;

static DWORD WINAPI pb_reader(void *arg)
{
    DWORD n;
    ULONG_PTR key;
    OVERLAPPED *ov;
    for (;;)
    {
        if (!GetQueuedCompletionStatus(pb_port, &n, &key, &ov, 10000)) break;
        if (key == 2) { InterlockedIncrement(&pb_writes); free(ov); continue; }
        if (InterlockedDecrement(&pb_left) <= 0) break;
        memset(&pb_rov, 0, sizeof(pb_rov));
        if (!ReadFile(pb_srv, pb_buf, sizeof(pb_buf), NULL, &pb_rov) && GetLastError() != ERROR_IO_PENDING) break;
    }
    SetEvent(pb_done);
    return 0;
}

static ULONGLONG proc_cpu_100ns(void)
{
    FILETIME c, e, k, u;
    GetProcessTimes(GetCurrentProcess(), &c, &e, &k, &u);
    return ((ULONGLONG)k.dwHighDateTime << 32 | k.dwLowDateTime) + ((ULONGLONG)u.dwHighDateTime << 32 | u.dwLowDateTime);
}

static void pipe_port_bench(int n)
{
    char name[64];
    HANDLE t;
    double t0;
    ULONGLONG c0;
    int i;

    sprintf(name, "\\\\.\\pipe\\k3sync-bench-%lu", GetCurrentProcessId());
    pb_port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0);
    pb_srv = CreateNamedPipeA(name, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                              PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT, 1, 65536, 65536, 0, NULL);
    pb_cli = CreateFileA(name, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, NULL);
    CreateIoCompletionPort(pb_srv, pb_port, 1, 0);
    CreateIoCompletionPort(pb_cli, pb_port, 2, 0);
    pb_done = CreateEventW(NULL, TRUE, FALSE, NULL);
    pb_left = n;
    memset(&pb_rov, 0, sizeof(pb_rov));
    ReadFile(pb_srv, pb_buf, sizeof(pb_buf), NULL, &pb_rov);
    t = CreateThread(NULL, 0, pb_reader, NULL, 0, NULL);
    t0 = now_ms();
    c0 = proc_cpu_100ns();
    for (i = 0; i < n; i++)
    {
        OVERLAPPED *ov = calloc(1, sizeof(*ov));
        WriteFile(pb_cli, "k3-bench-message", 16, NULL, ov);
        if (i % 16 == 15) Sleep(0);
    }
    WaitForSingleObject(pb_done, 60000);
    bprintf("time pipe_port_us %.2f\n", (now_ms() - t0) * 1000.0 / n);
    bprintf("time pipe_port_cpu_us %.2f\n", (proc_cpu_100ns() - c0) / 10.0 / n);
    WaitForSingleObject(t, 10000);
    CloseHandle(t);
    CloseHandle(pb_done);
    CloseHandle(pb_cli);
    CloseHandle(pb_srv);
    CloseHandle(pb_port);
}

static void bench(int n)
{
    HANDLE e = CreateEventW(NULL, FALSE, FALSE, NULL);
    double t0;
    int i;
    t0 = now_ms();
    for (i = 0; i < n; i++) { SetEvent(e); WaitForSingleObject(e, 0); }
    bprintf("time set_wait_ns %.1f\n", (now_ms() - t0) * 1e6 / n);
    t0 = now_ms();
    for (i = 0; i < n / 10; i++) { HANDLE h = CreateEventW(NULL, TRUE, FALSE, NULL); WaitForSingleObject(h, 0); CloseHandle(h); }
    bprintf("time create_wait_close_ns %.1f\n", (now_ms() - t0) * 1e6 / (n / 10));
    t0 = now_ms();
    for (i = 0; i < 200; i++) Sleep(1);
    bprintf("time sleep1_us %.1f\n", (now_ms() - t0) * 1000.0 / 200);
    {
        HANDLE t = CreateWaitableTimerW(NULL, FALSE, NULL);
        LARGE_INTEGER due;
        double last, worst = 0, sum = 0;
        due.QuadPart = -166666;
        SetWaitableTimer(t, &due, 16, NULL, NULL, FALSE);
        WaitForSingleObject(t, INFINITE);
        last = now_ms();
        for (i = 0; i < 60; i++)
        {
            double d;
            WaitForSingleObject(t, INFINITE);
            d = now_ms() - last;
            last += d;
            sum += d;
            if (fabs(d - 16.0) > worst) worst = fabs(d - 16.0);
        }
        bprintf("time timer16_avg_ms %.3f\ntime timer16_worst_dev_ms %.3f\n", sum / 60, worst);
        CloseHandle(t);
    }
    {
        /* frame pacing the way SDL games do it (Woof!: a one-shot waitable timer re-armed per frame,
         * 23,794 set_timer round trips per run): 120 frames of 16.6 ms */
        HANDLE t = CreateWaitableTimerExW(NULL, NULL, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS);
        LARGE_INTEGER due;
        double last, worst = 0, sum = 0;
        if (!t) t = CreateWaitableTimerW(NULL, FALSE, NULL);
        last = now_ms();
        for (i = 0; i < 120; i++)
        {
            double d;
            due.QuadPart = -166666;
            SetWaitableTimer(t, &due, 0, NULL, NULL, FALSE);
            WaitForSingleObject(t, INFINITE);
            d = now_ms() - last;
            last += d;
            sum += d;
            if (fabs(d - 16.6666) > worst) worst = fabs(d - 16.6666);
        }
        bprintf("time frame_timer_avg_ms %.3f\ntime frame_timer_worst_dev_ms %.3f\n", sum / 120, worst);
        CloseHandle(t);
    }
    crossthread(n / 10, 1);
    alertable_pp = TRUE;
    crossthread(n / 10, 1);
    alertable_pp = FALSE;
    t0 = now_ms();
    for (i = 0; i < 200; i++) SleepEx(1, TRUE);
    bprintf("time sleepex1_alertable_us %.1f\n", (now_ms() - t0) * 1000.0 / 200);
    apc_bench(n / 10);
    port_bench(n);
    pipe_port_bench(n / 10);
    CloseHandle(e);
}

/* ---------------------------------------------------------------- handles the server must see
 * Unnamed events are process-local with K3; every path that hands one to the wineserver must promote it,
 * also when the handle travels inside a buffer (patch 0073: WSAEventSelect's IOCTL_AFD_EVENT_SELECT). */
static void server_paths(const char *self)
{
    HANDLE ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    WSADATA wsa;
    SOCKET ls, cs;
    struct sockaddr_in sa;
    int len = sizeof(sa);
    WSANETWORKEVENTS ne;
    HKEY key;
    char path[MAX_PATH], file[MAX_PATH], cmd[2 * MAX_PATH];
    HANDLE dir, h;
    OVERLAPPED ov;
    BYTE buf[1024];
    STARTUPINFOA si;
    PROCESS_INFORMATION pi;
    DWORD code = 0;

    /* WSAEventSelect: the event is inside the AFD ioctl's input buffer */
    WSAStartup(MAKEWORD(2, 2), &wsa);
    ls = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    bind(ls, (struct sockaddr *)&sa, sizeof(sa));
    getsockname(ls, (struct sockaddr *)&sa, &len);
    listen(ls, 1);
    line("server path wsaeventselect %d", WSAEventSelect(ls, ev, FD_ACCEPT));
    cs = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    connect(cs, (struct sockaddr *)&sa, sizeof(sa));
    line("server path wsaeventselect wait %lu", WaitForSingleObject(ev, 5000));
    {
        /* A wake-up may come before FD_ACCEPT is recorded (an unnamed event that patch 0051 recycled
         * can carry a signal its previous owner's async left on it, on the Wine-object modes only):
         * wait again until FD_ACCEPT shows or 5 s pass. A lost FD_ACCEPT still prints 0. */
        long seen = 0;
        int st = 0, tries = 0;
        do
        {
            st |= WSAEnumNetworkEvents(ls, ev, &ne);
            seen |= ne.lNetworkEvents;
        } while (!(seen & FD_ACCEPT) && ++tries < 50 && WaitForSingleObject(ev, 100) != WAIT_FAILED);
        if (tries) fprintf(stderr, "wsaenumnetworkevents: FD_ACCEPT after %d extra waits\n", tries);
        line("server path wsaenumnetworkevents %d accept %d", st, !!(seen & FD_ACCEPT));
    }
    closesocket(cs);
    closesocket(ls);

    {
        /* Reconnect after a refused nonblocking connect (patch 0079 renews a BSD socket whose connect
         * failed; a descriptor a client already cached must still work): connect to a port nobody listens
         * on, ask SO_ERROR (a getsockopt in between: the client fetches the descriptor), connect again to a
         * listener, then send and receive. */
        SOCKET ls2 = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP), cs2 = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP), as;
        struct sockaddr_in dead;
        u_long nb = 1;
        int err = 0, elen = sizeof(err), r, refused = 0, connected = 0, echo = 0, i;
        char b[8] = {0};
        fd_set wf, ef;
        struct timeval tv = {5, 0};

        memset(&sa, 0, sizeof(sa));
        sa.sin_family = AF_INET;
        sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        bind(ls2, (struct sockaddr *)&sa, sizeof(sa));
        len = sizeof(sa);
        getsockname(ls2, (struct sockaddr *)&sa, &len);
        dead = sa;
        {
            /* a port that was just free: bind a socket, read its port, close it */
            SOCKET t = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
            struct sockaddr_in ta = sa;
            int tl = sizeof(ta);
            ta.sin_port = 0;
            bind(t, (struct sockaddr *)&ta, sizeof(ta));
            getsockname(t, (struct sockaddr *)&ta, &tl);
            dead.sin_port = ta.sin_port;
            closesocket(t);
        }
        listen(ls2, 1);
        ioctlsocket(cs2, FIONBIO, &nb);
        r = connect(cs2, (struct sockaddr *)&dead, sizeof(dead));
        if (r == SOCKET_ERROR && WSAGetLastError() == WSAEWOULDBLOCK)
        {
            FD_ZERO(&wf); FD_SET(cs2, &wf);
            FD_ZERO(&ef); FD_SET(cs2, &ef);
            select(0, NULL, &wf, &ef, &tv);
        }
        getsockopt(cs2, SOL_SOCKET, SO_ERROR, (char *)&err, &elen);
        refused = r == SOCKET_ERROR && (err == WSAECONNREFUSED || WSAGetLastError() == WSAECONNREFUSED);
        nb = 0;
        ioctlsocket(cs2, FIONBIO, &nb);
        connected = !connect(cs2, (struct sockaddr *)&sa, sizeof(sa));
        if (!connected) fprintf(stderr, "reconnect: connect error %d\n", WSAGetLastError());
        as = connected ? accept(ls2, NULL, NULL) : INVALID_SOCKET;  /* nothing to accept: never wait */
        if (connected && as != INVALID_SOCKET && send(cs2, "ping", 4, 0) == 4)
        {
            for (i = 0, r = 0; i < 4 && r < 4; i++)
            {
                int n = recv(as, b + r, 4 - r, 0);
                if (n <= 0) break;
                r += n;
            }
            echo = r == 4 && !memcmp(b, "ping", 4) && send(as, "pong", 4, 0) == 4 && recv(cs2, b, 4, 0) == 4 &&
                   !memcmp(b, "pong", 4);
        }
        line("server path reconnect after refusal: refused %d connected %d send/recv %d", refused, connected, echo);
        if (as != INVALID_SOCKET) closesocket(as);
        closesocket(cs2);
        closesocket(ls2);
    }
    WSACleanup();

    /* RegNotifyChangeKeyValue: the event is an argument of the notify request */
    if (!RegCreateKeyExA(HKEY_CURRENT_USER, "Software\\vmmate-k3sync", 0, NULL, 0, KEY_ALL_ACCESS, NULL, &key, NULL))
    {
        DWORD v = 1;
        line("server path regnotify %ld", RegNotifyChangeKeyValue(key, TRUE, REG_NOTIFY_CHANGE_LAST_SET, ev, TRUE));
        RegSetValueExA(key, "v", 0, REG_DWORD, (BYTE *)&v, sizeof(v));
        line("server path regnotify wait %lu", WaitForSingleObject(ev, 5000));
        RegCloseKey(key);
        RegDeleteKeyA(HKEY_CURRENT_USER, "Software\\vmmate-k3sync");
    }

    /* ReadDirectoryChangesW: the overlapped's event */
    GetTempPathA(sizeof(path), path);
    strcat(path, "k3sync-dir");
    CreateDirectoryA(path, NULL);
    dir = CreateFileA(path, FILE_LIST_DIRECTORY, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                      OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED, NULL);
    memset(&ov, 0, sizeof(ov));
    ov.hEvent = ev;
    line("server path readdirchanges %d", ReadDirectoryChangesW(dir, buf, sizeof(buf), FALSE,
                                                                 FILE_NOTIFY_CHANGE_FILE_NAME, NULL, &ov, NULL));
    snprintf(file, sizeof(file), "%s\\f.txt", path);
    h = CreateFileA(file, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_FLAG_DELETE_ON_CLOSE, NULL);
    line("server path readdirchanges wait %lu", WaitForSingleObject(ev, 5000));
    CloseHandle(h);
    CloseHandle(dir);
    RemoveDirectoryA(path);

    /* made inheritable after creation, then inherited by a child that signals it */
    line("server path inherit set %d", SetHandleInformation(ev, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT));
    memset(&si, 0, sizeof(si));
    si.cb = sizeof(si);
    snprintf(cmd, sizeof(cmd), "\"%s\" child-set %llu", self, (unsigned long long)(ULONG_PTR)ev);
    if (CreateProcessA(NULL, cmd, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi))
    {
        line("server path inherited signal %lu", WaitForSingleObject(ev, 10000));
        WaitForSingleObject(pi.hProcess, 10000);
        GetExitCodeProcess(pi.hProcess, &code);
        line("server path inherited child exit %lu", code);
        CloseHandle(pi.hProcess);
        CloseHandle(pi.hThread);
    }
    else line("server path inherit createprocess failed %lu", GetLastError());
    CloseHandle(ev);
}

/* A local mutex that another thread holds, duplicated into a child from this thread (Chromium's
 * sandbox broker; k3-sync.md 5): the server object keeps the holder as owner, so the child finds
 * it owned, gets it once the holder releases it, and the holder's own query and release work.
 * Every step waits for the one before it (events), and the holder's later results are printed by
 * this thread after joining it, so the lines always come out in one order. */
static HANDLE g_held_go, g_held_dupd;
static MUTBI g_held_bi;
static BOOL g_held_rel1, g_held_rel2;
static DWORD WINAPI hold_mutex(void *arg)
{
    line("server path held mutex take %lu", WaitForSingleObject(g_mtx, 0));
    line("server path held mutex recursive %lu", WaitForSingleObject(g_mtx, 0));
    SetEvent((HANDLE)arg);
    WaitForSingleObject(g_held_dupd, 10000);
    pNtQueryMutant(g_mtx, 0, &g_held_bi, sizeof(g_held_bi), NULL);
    WaitForSingleObject(g_held_go, 10000);
    g_held_rel1 = ReleaseMutex(g_mtx);
    g_held_rel2 = ReleaseMutex(g_mtx);
    return 0;
}

static void mutex_dup_held(const char *self)
{
    HANDLE held = CreateEventW(NULL, TRUE, FALSE, NULL), checked = CreateEventW(NULL, TRUE, FALSE, NULL);
    HANDLE t, hc = NULL, ec = NULL;
    char file[MAX_PATH], cmd[2 * MAX_PATH];
    STARTUPINFOA si;
    PROCESS_INFORMATION pi;
    DWORD code = 0, w;
    FILE *f;
    MUTBI bi = {0, 0, 0};

    g_held_go = CreateEventW(NULL, TRUE, FALSE, NULL);
    g_held_dupd = CreateEventW(NULL, TRUE, FALSE, NULL);
    g_mtx = CreateMutexW(NULL, FALSE, NULL);
    t = CreateThread(NULL, 0, hold_mutex, held, 0, NULL);
    WaitForSingleObject(held, 10000);
    GetTempPathA(sizeof(file) - 40, file);
    snprintf(file + strlen(file), 40, "k3sync-held-mutex-%lu.txt", GetCurrentProcessId());
    memset(&si, 0, sizeof(si));
    si.cb = sizeof(si);
    snprintf(cmd, sizeof(cmd), "\"%s\" child-mutex \"%s\"", self, file);
    DeleteFileA(file);
    if (!CreateProcessA(NULL, cmd, NULL, NULL, FALSE, CREATE_SUSPENDED, NULL, NULL, &si, &pi))
    {
        line("server path held mutex createprocess failed %lu", GetLastError());
        SetEvent(g_held_dupd);
        SetEvent(g_held_go);
    }
    else
    {
        line("server path held mutex dup %d",
             DuplicateHandle(GetCurrentProcess(), g_mtx, pi.hProcess, &hc, 0, FALSE, DUPLICATE_SAME_ACCESS) &&
             DuplicateHandle(GetCurrentProcess(), checked, pi.hProcess, &ec, 0, FALSE, DUPLICATE_SAME_ACCESS));
        pNtQueryMutant(g_mtx, 0, &bi, sizeof(bi), NULL);
        line("server path held mutex query by other %ld %d %d", bi.Count, bi.Owned, bi.Abandoned);
        line("server path held mutex wait by other %lu", WaitForSingleObject(g_mtx, 0));
        SetEvent(g_held_dupd);
        if ((f = fopen(file, "w")))
        {
            fprintf(f, "%llu %llu\n", (unsigned long long)(ULONG_PTR)hc, (unsigned long long)(ULONG_PTR)ec);
            fclose(f);
        }
        ResumeThread(pi.hThread);
        /* the child's zero-timeout wait runs while the holder still owns it */
        line("server path held mutex child checked %lu", WaitForSingleObject(checked, 15000));
        SetEvent(g_held_go);
        w = WaitForSingleObject(pi.hProcess, 15000);
        GetExitCodeProcess(pi.hProcess, &code);
        line("server path held mutex child %lu exit %lu", w, code);
        CloseHandle(pi.hProcess);
        CloseHandle(pi.hThread);
    }
    WaitForSingleObject(t, 10000);
    CloseHandle(t);
    line("server path held mutex query by holder %ld %d %d", g_held_bi.Count, g_held_bi.Owned, g_held_bi.Abandoned);
    line("server path held mutex release %d %d", g_held_rel1, g_held_rel2);
    line("server path held mutex free %lu", WaitForSingleObject(g_mtx, 0));
    ReleaseMutex(g_mtx);
    DeleteFileA(file);
    CloseHandle(g_mtx);
    CloseHandle(held);
    CloseHandle(checked);
    CloseHandle(g_held_go);
    CloseHandle(g_held_dupd);
}

/* the child of mutex_dup_held: bit 0 = owned by the parent's holder at first (a zero wait times
 * out), bit 1 = acquired after the holder released it, bit 2 = released by the child */
static int child_mutex(const char *file)
{
    unsigned long long v = 0, e = 0;
    HANDLE h;
    int r = 0, i;
    FILE *f = NULL;
    for (i = 0; i < 250 && !(f = fopen(file, "r")); i++) Sleep(20);
    if (!f || fscanf(f, "%llu %llu", &v, &e) != 2) return 100;
    fclose(f);
    h = (HANDLE)(ULONG_PTR)v;
    if (WaitForSingleObject(h, 0) == WAIT_TIMEOUT) r |= 1;
    SetEvent((HANDLE)(ULONG_PTR)e);
    if (WaitForSingleObject(h, 10000) == WAIT_OBJECT_0) r |= 2;
    if (ReleaseMutex(h)) r |= 4;
    return r;
}

int main(int argc, char **argv)
{
    HMODULE nt = GetModuleHandleA("ntdll.dll");
    int n;
    char self[MAX_PATH];
    if (argc > 2 && !strcmp(argv[1], "child-set"))
        return SetEvent((HANDLE)(ULONG_PTR)_strtoui64(argv[2], NULL, 10)) ? 0 : 1;
    if (argc > 2 && !strcmp(argv[1], "child-mutex"))
        return child_mutex(argv[2]);
    n = argc > 2 ? atoi(argv[2]) : 0;
    GetModuleFileNameA(NULL, self, sizeof(self));
    out = fopen(argc > 1 ? argv[1] : "k3sync.txt", "w");
    if (!out) return 2;
    QueryPerformanceFrequency(&freq);
    pNtQueryEvent = (void *)GetProcAddress(nt, "NtQueryEvent");
    pNtQuerySemaphore = (void *)GetProcAddress(nt, "NtQuerySemaphore");
    pNtQueryMutant = (void *)GetProcAddress(nt, "NtQueryMutant");
    pNtQueryTimer = (void *)GetProcAddress(nt, "NtQueryTimer");
    pNtReleaseMutant = (void *)GetProcAddress(nt, "NtReleaseMutant");
    pNtWaitForMultipleObjects = (void *)GetProcAddress(nt, "NtWaitForMultipleObjects");
    pNtPulseEvent = (void *)GetProcAddress(nt, "NtPulseEvent");
    pNtSetEvent = (void *)GetProcAddress(nt, "NtSetEvent");
    pNtCreateKeyedEvent = (void *)GetProcAddress(nt, "NtCreateKeyedEvent");
    pNtWaitForKeyedEvent = (void *)GetProcAddress(nt, "NtWaitForKeyedEvent");
    pNtReleaseKeyedEvent = (void *)GetProcAddress(nt, "NtReleaseKeyedEvent");
    pNtQueryIoCompletion = (void *)GetProcAddress(nt, "NtQueryIoCompletion");
    pNtRemoveIoCompletion = (void *)GetProcAddress(nt, "NtRemoveIoCompletion");
    pNtRemoveIoCompletionEx = (void *)GetProcAddress(nt, "NtRemoveIoCompletionEx");
    if (argc > 3 && !strcmp(argv[3], "ring"))
    {
        /* k9j: only the feed ring's data tests (ab-k9j.sh RING=1) */
        ring_teardown();
        ring_reclaim_race();
        ring_take_order();
        ring_stalled_holder();  /* k9k: these need VMMATE_NT_TEST_STALL=1 (and a test-stall build) */
        ring_stall_in_copy();  /* k9l */
        ring_busy_holder();
        line("== end");
        fclose(out);
        return fails;
    }
    if (argc > 3 && !strcmp(argv[3], "busy"))
    {
        /* k9k: the busy holder alone (its port stats: ring_claimed 0) */
        ring_busy_holder();
        line("== end");
        fclose(out);
        return fails;
    }
    if (argc > 3 && !strcmp(argv[3], "copy"))
    {
        /* k9l: the force during the copy alone */
        ring_stall_in_copy();
        line("== end");
        fclose(out);
        return fails;
    }
    events();
    semaphores();
    mutexes();
    multi();
    crossthread(2000, 0);
    fairness();
    handles();
    overlapped_io();
    apc_waits();
    timers();
    misc();
    absolute();
    ports();
    port_feed_storm();
    ring_teardown();
    ring_reclaim_race();
    ring_take_order();
    ring_stalled_holder();
    ring_stall_in_copy();
    ring_busy_holder();
    alertable_removal(0);
    alertable_removal(1);
    keyed();
    server_paths(self);
    mutex_dup_held(self);
    line("== end");
    fclose(out);
    out = NULL;
    if (n) bench(n);
    return fails;
}
