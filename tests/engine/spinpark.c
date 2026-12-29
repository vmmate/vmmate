/* spinpark.exe: yield, sleep, park and spin-join microbenchmark.
 * The same source builds for i386 and x86-64. Each row runs once untimed, then REPS timed repetitions;
 * a row's kernel times its own loop and returns the ops it ran (a row stops early after ROW_CAP_NS, so a
 * slow primitive cannot stall the run). Output lines match tgap.exe's, so tgap.py's parser reads them:
 *   "TGAP <arch> <class> <row> iters=N ops=1 unit=U ns_op_min=X ns_op_med=Y ns_op_first=Z", then "TGAP-DONE <rows>".
 *
 *   spinpark.exe [filter-substring|class|all] [divisor]
 *
 * Classes: yield (single thread: SwitchToThread, Sleep(0), NtYieldExecution), sleep (Sleep(1),
 * NtDelayExecution), lockfree (uncontended user-mode fast paths), pp (two-thread ping-pong round trip:
 * the wake latency of each wait primitive), join (one thread hands a round to 4 workers and waits for all).
 * Build: {i686,x86_64}-w64-mingw32-clang -O2 -o spinpark{32,64}.exe spinpark.c
 */
#include <windows.h>
#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#define REPS 5
#define ROW_CAP_NS 1500000000.0
#define WORKERS 4

#ifdef __x86_64__
#define ARCH "x64"
#else
#define ARCH "i386"
#endif

typedef LONG NTSTATUS_;
typedef NTSTATUS_(NTAPI *NtYieldExecution_t)(void);
typedef NTSTATUS_(NTAPI *NtDelayExecution_t)(BOOLEAN, const LARGE_INTEGER *);
typedef NTSTATUS_(NTAPI *NtCreateKeyedEvent_t)(HANDLE *, ACCESS_MASK, void *, ULONG);
typedef NTSTATUS_(NTAPI *NtKeyed_t)(HANDLE, const void *, BOOLEAN, const LARGE_INTEGER *);
typedef BOOL(WINAPI *WaitOnAddress_t)(volatile void *, void *, SIZE_T, DWORD);
typedef void(WINAPI *WakeByAddressSingle_t)(void *);

static NtYieldExecution_t pNtYieldExecution;
static NtDelayExecution_t pNtDelayExecution;
static NtCreateKeyedEvent_t pNtCreateKeyedEvent;
static NtKeyed_t pNtWaitForKeyedEvent, pNtReleaseKeyedEvent;
static WaitOnAddress_t pWaitOnAddress;
static WakeByAddressSingle_t pWakeByAddressSingle;

static double qpf_ns;
static volatile LONG sink;

static double now_ns(void) {
    LARGE_INTEGER t;
    QueryPerformanceCounter(&t);
    return (double)t.QuadPart * qpf_ns;
}

static inline LONG ld(volatile LONG *p) { return __atomic_load_n(p, __ATOMIC_ACQUIRE); }
static inline void st(volatile LONG *p, LONG v) { __atomic_store_n(p, v, __ATOMIC_RELEASE); }
static inline void cpu_pause(void) { __builtin_ia32_pause(); }

/* A kernel runs up to n ops, sets *ns to the time its loop took and returns the ops it ran. */
typedef uint32_t (*kfn)(uint32_t n, double *ns);

#define TIMED_LOOP(body)                                                    \
    double t0 = now_ns();                                                   \
    uint32_t i = 0;                                                         \
    while (i < n) {                                                         \
        body;                                                               \
        if ((++i & 63) == 0 && now_ns() - t0 > ROW_CAP_NS) break;           \
    }                                                                       \
    *ns = now_ns() - t0;                                                    \
    return i;

static uint32_t k_switch(uint32_t n, double *ns) { TIMED_LOOP(sink += SwitchToThread()) }
static uint32_t k_sleep0(uint32_t n, double *ns) { TIMED_LOOP(Sleep(0)) }
static uint32_t k_sleepex0_alertable(uint32_t n, double *ns) { TIMED_LOOP(SleepEx(0, TRUE)) }
static uint32_t k_ntyield(uint32_t n, double *ns) { TIMED_LOOP(sink += pNtYieldExecution()) }
static uint32_t k_sleep1(uint32_t n, double *ns) { TIMED_LOOP(Sleep(1)) }
static uint32_t k_ntdelay_100ns(uint32_t n, double *ns) {
    LARGE_INTEGER d;
    d.QuadPart = -1;
    TIMED_LOOP(pNtDelayExecution(FALSE, &d))
}
static uint32_t k_ntdelay_50us(uint32_t n, double *ns) {
    LARGE_INTEGER d;
    d.QuadPart = -500;
    TIMED_LOOP(pNtDelayExecution(FALSE, &d))
}

static SRWLOCK srw0 = SRWLOCK_INIT;
static CRITICAL_SECTION cs0;
static volatile LONG woa_word;
static uint32_t k_srw(uint32_t n, double *ns) { TIMED_LOOP((AcquireSRWLockExclusive(&srw0), ReleaseSRWLockExclusive(&srw0))) }
static uint32_t k_cs(uint32_t n, double *ns) { TIMED_LOOP((EnterCriticalSection(&cs0), LeaveCriticalSection(&cs0))) }
static uint32_t k_wake_nowaiter(uint32_t n, double *ns) { TIMED_LOOP(pWakeByAddressSingle((void *)&woa_word)) }
static uint32_t k_woa_mismatch(uint32_t n, double *ns) {
    LONG other = 1;
    TIMED_LOOP(sink += pWaitOnAddress(&woa_word, &other, 4, INFINITE))
}
static HANDLE ev_set;
static uint32_t k_wait_signaled_manual(uint32_t n, double *ns) { TIMED_LOOP(sink += WaitForSingleObject(ev_set, 0)) }

/* ---- two-thread ping-pong: one op = one round trip (main -> partner -> main) ---- */
enum { PP_PAUSE, PP_YIELD, PP_SLEEP0, PP_EVENT, PP_WOA, PP_KEYED, PP_CV };
static volatile LONG pp_turn, pp_stop;
static HANDLE pp_e1, pp_e2, pp_keyed;
static SRWLOCK pp_l = SRWLOCK_INIT;
static CONDITION_VARIABLE pp_cv = CONDITION_VARIABLE_INIT;

static void spin_until(volatile LONG *w, LONG v, int mode) {
    while (ld(w) != v && !ld(&pp_stop)) {
        if (mode == PP_PAUSE) cpu_pause();
        else if (mode == PP_YIELD) SwitchToThread();
        else Sleep(0);
    }
}
static void woa_until(volatile LONG *w, LONG v) {
    LONG cur;
    while ((cur = ld(w)) != v && !ld(&pp_stop)) pWaitOnAddress(w, &cur, 4, INFINITE);
}
static void cv_until(LONG v) {
    while (pp_turn != v && !pp_stop) SleepConditionVariableSRW(&pp_cv, &pp_l, INFINITE, 0);
}

static DWORD WINAPI pp_partner(void *arg) {
    int mode = (int)(intptr_t)arg;
    for (;;) {
        switch (mode) {
        case PP_PAUSE: case PP_YIELD: case PP_SLEEP0:
            spin_until(&pp_turn, 1, mode);
            if (ld(&pp_stop)) return 0;
            st(&pp_turn, 0);
            break;
        case PP_EVENT:
            WaitForSingleObject(pp_e1, INFINITE);
            if (ld(&pp_stop)) return 0;
            SetEvent(pp_e2);
            break;
        case PP_WOA:
            woa_until(&pp_turn, 1);
            if (ld(&pp_stop)) return 0;
            st(&pp_turn, 0);
            pWakeByAddressSingle((void *)&pp_turn);
            break;
        case PP_KEYED:
            pNtWaitForKeyedEvent(pp_keyed, (void *)(uintptr_t)2, FALSE, NULL);
            if (ld(&pp_stop)) return 0;
            pNtReleaseKeyedEvent(pp_keyed, (void *)(uintptr_t)4, FALSE, NULL);
            break;
        case PP_CV:
            AcquireSRWLockExclusive(&pp_l);
            cv_until(1);
            if (pp_stop) { ReleaseSRWLockExclusive(&pp_l); return 0; }
            pp_turn = 0;
            WakeConditionVariable(&pp_cv);
            ReleaseSRWLockExclusive(&pp_l);
            break;
        }
    }
}

static uint32_t pp_run(int mode, uint32_t n, double *ns) {
    pp_turn = 0;
    pp_stop = 0;
    HANDLE th = CreateThread(NULL, 0, pp_partner, (void *)(intptr_t)mode, 0, NULL);
    double t0 = now_ns();
    uint32_t i = 0;
    while (i < n) {
        switch (mode) {
        case PP_PAUSE: case PP_YIELD: case PP_SLEEP0:
            st(&pp_turn, 1);
            spin_until(&pp_turn, 0, mode);
            break;
        case PP_EVENT:
            SetEvent(pp_e1);
            WaitForSingleObject(pp_e2, INFINITE);
            break;
        case PP_WOA:
            st(&pp_turn, 1);
            pWakeByAddressSingle((void *)&pp_turn);
            woa_until(&pp_turn, 0);
            break;
        case PP_KEYED:
            pNtReleaseKeyedEvent(pp_keyed, (void *)(uintptr_t)2, FALSE, NULL);
            pNtWaitForKeyedEvent(pp_keyed, (void *)(uintptr_t)4, FALSE, NULL);
            break;
        case PP_CV:
            AcquireSRWLockExclusive(&pp_l);
            pp_turn = 1;
            WakeConditionVariable(&pp_cv);
            cv_until(0);
            ReleaseSRWLockExclusive(&pp_l);
            break;
        }
        if ((++i & 15) == 0 && now_ns() - t0 > ROW_CAP_NS) break;
    }
    *ns = now_ns() - t0;
    /* stop the partner: it is waiting for its next turn */
    st(&pp_stop, 1);
    switch (mode) {
    case PP_EVENT: SetEvent(pp_e1); break;
    case PP_WOA: st(&pp_turn, 1); pWakeByAddressSingle((void *)&pp_turn); break;
    case PP_KEYED: pNtReleaseKeyedEvent(pp_keyed, (void *)(uintptr_t)2, FALSE, NULL); break;
    case PP_CV: AcquireSRWLockExclusive(&pp_l); pp_turn = 1; WakeConditionVariable(&pp_cv); ReleaseSRWLockExclusive(&pp_l); break;
    default: break;
    }
    WaitForSingleObject(th, INFINITE);
    CloseHandle(th);
    ResetEvent(pp_e1);
    ResetEvent(pp_e2);
    return i;
}
static uint32_t k_pp_pause(uint32_t n, double *ns) { return pp_run(PP_PAUSE, n, ns); }
static uint32_t k_pp_yield(uint32_t n, double *ns) { return pp_run(PP_YIELD, n, ns); }
static uint32_t k_pp_sleep0(uint32_t n, double *ns) { return pp_run(PP_SLEEP0, n, ns); }
static uint32_t k_pp_event(uint32_t n, double *ns) { return pp_run(PP_EVENT, n, ns); }
static uint32_t k_pp_woa(uint32_t n, double *ns) { return pp_run(PP_WOA, n, ns); }
static uint32_t k_pp_keyed(uint32_t n, double *ns) { return pp_run(PP_KEYED, n, ns); }
static uint32_t k_pp_cv(uint32_t n, double *ns) { return pp_run(PP_CV, n, ns); }

/* ---- join: main bumps a generation, WORKERS threads each check in, main waits for all ---- */
enum { J_PAUSE, J_YIELD, J_EVENT };
static volatile LONG j_gen, j_left, j_stop;
static HANDLE j_go[WORKERS], j_done;

static DWORD WINAPI j_worker(void *arg) {
    intptr_t a = (intptr_t)arg;
    int mode = (int)(a >> 8), id = (int)(a & 0xff);
    LONG seen = 0;
    for (;;) {
        if (mode == J_EVENT) {
            WaitForSingleObject(j_go[id], INFINITE);
        } else {
            while (ld(&j_gen) == seen && !ld(&j_stop)) {
                if (mode == J_PAUSE) cpu_pause();
                else SwitchToThread();
            }
        }
        if (ld(&j_stop)) return 0;
        seen = ld(&j_gen);
        if (InterlockedDecrement(&j_left) == 0 && mode == J_EVENT) SetEvent(j_done);
    }
}

static uint32_t join_run(int mode, uint32_t n, double *ns) {
    HANDLE th[WORKERS];
    j_gen = 0;
    j_stop = 0;
    for (int w = 0; w < WORKERS; w++)
        th[w] = CreateThread(NULL, 0, j_worker, (void *)(intptr_t)((mode << 8) | w), 0, NULL);
    double t0 = now_ns();
    uint32_t i = 0;
    while (i < n) {
        st(&j_left, WORKERS);
        InterlockedIncrement(&j_gen);
        if (mode == J_EVENT) {
            for (int w = 0; w < WORKERS; w++) SetEvent(j_go[w]);
            WaitForSingleObject(j_done, INFINITE);
        } else {
            while (ld(&j_left) != 0) {
                if (mode == J_PAUSE) cpu_pause();
                else SwitchToThread();
            }
        }
        if ((++i & 15) == 0 && now_ns() - t0 > ROW_CAP_NS) break;
    }
    *ns = now_ns() - t0;
    st(&j_stop, 1);
    for (int w = 0; w < WORKERS; w++) SetEvent(j_go[w]);
    WaitForMultipleObjects(WORKERS, th, TRUE, INFINITE);
    for (int w = 0; w < WORKERS; w++) {
        CloseHandle(th[w]);
        ResetEvent(j_go[w]);
    }
    ResetEvent(j_done);
    return i;
}
static uint32_t k_join_pause(uint32_t n, double *ns) { return join_run(J_PAUSE, n, ns); }
static uint32_t k_join_yield(uint32_t n, double *ns) { return join_run(J_YIELD, n, ns); }
static uint32_t k_join_event(uint32_t n, double *ns) { return join_run(J_EVENT, n, ns); }

struct row {
    const char *cls, *name;
    kfn f;
    uint32_t iters;
    const char *unit;
};
static const struct row rows[] = {
    {"yield", "SwitchToThread", k_switch, 20000, "call"},
    {"yield", "Sleep0", k_sleep0, 20000, "call"},
    {"yield", "SleepEx0_alertable", k_sleepex0_alertable, 20000, "call"},
    {"yield", "NtYieldExecution", k_ntyield, 20000, "call"},
    {"sleep", "Sleep1", k_sleep1, 300, "call"},
    {"sleep", "NtDelayExecution_100ns", k_ntdelay_100ns, 2000, "call"},
    {"sleep", "NtDelayExecution_50us", k_ntdelay_50us, 2000, "call"},
    {"lockfree", "SRW_excl_uncontended", k_srw, 2000000, "pair"},
    {"lockfree", "CS_uncontended", k_cs, 2000000, "pair"},
    {"lockfree", "WakeByAddressSingle_nowaiter", k_wake_nowaiter, 1000000, "call"},
    {"lockfree", "WaitOnAddress_mismatch", k_woa_mismatch, 1000000, "call"},
    {"lockfree", "WaitForSingleObject_signaled", k_wait_signaled_manual, 200000, "call"},
    {"pp", "pp_spin_pause", k_pp_pause, 200000, "rt"},
    {"pp", "pp_spin_SwitchToThread", k_pp_yield, 50000, "rt"},
    {"pp", "pp_spin_Sleep0", k_pp_sleep0, 50000, "rt"},
    {"pp", "pp_event", k_pp_event, 20000, "rt"},
    {"pp", "pp_WaitOnAddress", k_pp_woa, 20000, "rt"},
    {"pp", "pp_keyed_event", k_pp_keyed, 20000, "rt"},
    {"pp", "pp_SRW_condvar", k_pp_cv, 20000, "rt"},
    {"join", "join4_spin_pause", k_join_pause, 50000, "round"},
    {"join", "join4_spin_SwitchToThread", k_join_yield, 20000, "round"},
    {"join", "join4_event", k_join_event, 10000, "round"},
};

static int cmp_d(const void *a, const void *b) {
    double x = *(const double *)a, y = *(const double *)b;
    return x < y ? -1 : x > y;
}

int main(int argc, char **argv) {
    const char *filter = argc > 1 ? argv[1] : "all";
    uint32_t div = argc > 2 ? (uint32_t)atoi(argv[2]) : 1;
    if (div == 0) div = 1;
    LARGE_INTEGER f;
    QueryPerformanceFrequency(&f);
    qpf_ns = 1e9 / (double)f.QuadPart;
    HMODULE nt = GetModuleHandleA("ntdll.dll"), kb = GetModuleHandleA("kernelbase.dll");
    pNtYieldExecution = (NtYieldExecution_t)GetProcAddress(nt, "NtYieldExecution");
    pNtDelayExecution = (NtDelayExecution_t)GetProcAddress(nt, "NtDelayExecution");
    pNtCreateKeyedEvent = (NtCreateKeyedEvent_t)GetProcAddress(nt, "NtCreateKeyedEvent");
    pNtWaitForKeyedEvent = (NtKeyed_t)GetProcAddress(nt, "NtWaitForKeyedEvent");
    pNtReleaseKeyedEvent = (NtKeyed_t)GetProcAddress(nt, "NtReleaseKeyedEvent");
    pWaitOnAddress = (WaitOnAddress_t)(kb ? GetProcAddress(kb, "WaitOnAddress") : NULL);
    pWakeByAddressSingle = (WakeByAddressSingle_t)(kb ? GetProcAddress(kb, "WakeByAddressSingle") : NULL);
    if (!pWaitOnAddress) pWaitOnAddress = (WaitOnAddress_t)GetProcAddress(nt, "RtlWaitOnAddress");
    if (!pWakeByAddressSingle) pWakeByAddressSingle = (WakeByAddressSingle_t)GetProcAddress(nt, "RtlWakeAddressSingle");
    InitializeCriticalSection(&cs0);
    ev_set = CreateEventA(NULL, TRUE, TRUE, NULL);
    pp_e1 = CreateEventA(NULL, FALSE, FALSE, NULL);
    pp_e2 = CreateEventA(NULL, FALSE, FALSE, NULL);
    j_done = CreateEventA(NULL, FALSE, FALSE, NULL);
    for (int w = 0; w < WORKERS; w++) j_go[w] = CreateEventA(NULL, FALSE, FALSE, NULL);
    if (pNtCreateKeyedEvent) pNtCreateKeyedEvent(&pp_keyed, EVENT_ALL_ACCESS, NULL, 0);
    SYSTEM_INFO si;
    GetSystemInfo(&si);
    printf("TGAP-BEGIN spinpark arch=" ARCH " cpus=%lu filter=%s divisor=%u\n", (unsigned long)si.dwNumberOfProcessors,
           filter, div);
    fflush(stdout);
    int done = 0;
    for (size_t r = 0; r < sizeof(rows) / sizeof(rows[0]); r++) {
        const struct row *w = &rows[r];
        if (strcmp(filter, "all") && !strstr(w->name, filter) && strcmp(filter, w->cls)) continue;
        if (!pWaitOnAddress && strstr(w->name, "Address")) continue;
        if (!pNtWaitForKeyedEvent && strstr(w->name, "keyed")) continue;
        uint32_t n = w->iters / div ? w->iters / div : 1;
        double ns, per[REPS], first;
        uint32_t got = w->f(n, &ns);
        first = ns / (got ? got : 1);
        uint32_t ran = 0;
        for (int k = 0; k < REPS; k++) {
            got = w->f(n, &ns);
            per[k] = ns / (got ? got : 1);
            ran = got;
        }
        qsort(per, REPS, sizeof(double), cmp_d);
        printf("TGAP " ARCH " %-8s %-34s iters=%u ops=1 unit=%s ns_op_min=%.4f ns_op_med=%.4f ns_op_first=%.4f\n",
               w->cls, w->name, ran, w->unit, per[0], per[REPS / 2], first);
        fflush(stdout);
        done++;
    }
    printf("TGAP-DONE %d\n", done);
    return 0;
}
