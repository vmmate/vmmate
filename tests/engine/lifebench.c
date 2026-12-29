/* K8a lifetime microbenchmark and check (docs/designs/k8a-lifetime.md): thread and process create, exit,
 * terminate, wait and exit-code queries, timed per operation, with every result checked.
 *
 *   lifebench.exe [rounds [tests]]  every test (or those named in the comma list <tests>); one line per test:
 *                               "lifebench <test> n <ops> us/op <median of rounds> min <best round> ok|FAIL <why>"
 *                               exit 0 when every check held
 *   lifebench.exe rounds tests hold  as above, then prints "lifebench hold" and sleeps 5 s (engine probe
 *                               lifeterm counts the host threads left behind)
 *   lifebench.exe child <code>  exits with <code> (the process tests' child)
 *   lifebench.exe exitlock <code>  exitlock's child
 *
 * Tests: thread (CreateThread + wait + GetExitCodeThread + CloseHandle), burst (64 threads at once, then a
 * wait-all), term (a suspended thread TerminateThread'ed), exited (wait + exit code + basic info of a thread
 * that has ended, the cached-answer path), proc (CreateProcess of this exe + wait + GetExitCodeProcess),
 * procinfo (exit code, basic information and times of an ended process), job (a child in a job ended by
 * TerminateJobObject, then the job's accounting), heldseq (K8b review F1: suspend/resume counts of a thread
 * created suspended through a second handle before and after its first resume; a hang = the old bug),
 * heldx (the same with another process suspending or resuming it first), termnow (K8b review F2: a thread
 * terminated right after NtCreateThreadEx never runs its entry afterwards; K8c: and a thread killed inside one of
 * ntdll's unix locks, e.g. fd_cache_mutex in get_inproc_alert_fd, does not leave it held: the next NtClose hung,
 * ref1 included), flkill (K8d M1: a thread whose system call faulted on its buffer inside a lock, NtQueryDirectoryFile
 * into a no-access page under dir_mutex, is still ended by TerminateThread once it runs application code, and the
 * lock is free again: the next listing does not hang; ref1 hung on the listing, k8c2 on the kill), exitlock (K8d
 * M2: a child whose threads loop on lock-taking system calls while others TerminateThread them calls ExitProcess:
 * it ends with its code, no hang or crash), wwkill (a thread looping on write-watch faults, each one
 * resolved by the SIGSEGV handler under virtual_mutex, is TerminateThread'ed at random points: it ends, and the
 * next VirtualAlloc/VirtualQuery/GetWriteWatch of another thread does not hang; with the switch on the kill waits
 * for the handler's unlock, VMMATE_DEBUG_KILL then reports "kill deferred past", never "thread ended holding"),
 * rustkill (the same for vmmate-nt's own locks: a thread looping on SetEvent under the K3 dispatcher
 * lock, VMMATE_TEST_LOCK_SLEEP_US widening it, is killed at random points: the next SetEvent/wait of another
 * thread on the same events completes).
 *
 *   lifebench.exe suspend|resume <tid>  SuspendThread/ResumeThread on that thread, exits with the previous count */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int failures;
static LARGE_INTEGER freq;

#define CHECK(c, ...) do { if (!(c)) { failures++; printf("  check failed line %d: ", __LINE__); printf(__VA_ARGS__); printf("\n"); } } while (0)

static double now_us(void)
{
    LARGE_INTEGER t;
    QueryPerformanceCounter(&t);
    return (double)t.QuadPart * 1e6 / (double)freq.QuadPart;
}

static int cmp_d(const void *a, const void *b)
{
    double x = *(const double *)a, y = *(const double *)b;
    return x < y ? -1 : x > y;
}

static DWORD WINAPI ret_arg(void *arg) { return (DWORD)(ULONG_PTR)arg; }

static wchar_t self_path[MAX_PATH];

typedef NTSTATUS (WINAPI *qip_fn)(HANDLE, int, void *, ULONG, ULONG *);
typedef NTSTATUS (WINAPI *qit_fn)(HANDLE, int, void *, ULONG, ULONG *);
static qip_fn pNtQueryInformationProcess;
static qit_fn pNtQueryInformationThread;

typedef struct
{
    NTSTATUS ExitStatus;
    void *TebBaseAddress;
    CLIENT_ID ClientId;
    ULONG_PTR AffinityMask;
    LONG Priority;
    LONG BasePriority;
} TBI;

static int one_thread(int code)
{
    DWORD got = 0xdead, tid = 0;
    HANDLE t = CreateThread(NULL, 0, ret_arg, (void *)(ULONG_PTR)code, 0, &tid);
    if (!t) { CHECK(0, "CreateThread %lu", GetLastError()); return 0; }
    CHECK(WaitForSingleObject(t, 10000) == WAIT_OBJECT_0, "thread wait");
    CHECK(GetExitCodeThread(t, &got) && got == (DWORD)code, "thread exit code %lu want %d", got, code);
    CHECK(tid != 0, "tid");
    CloseHandle(t);
    return 1;
}

static int burst(int code)
{
    HANDLE t[64];
    int i, n = 0;
    for (i = 0; i < 64; i++)
        if ((t[n] = CreateThread(NULL, 0, ret_arg, (void *)(ULONG_PTR)(code + i), 0, NULL))) n++;
    CHECK(n == 64, "burst created %d", n);
    CHECK(WaitForMultipleObjects(n, t, TRUE, 20000) < WAIT_OBJECT_0 + (DWORD)n, "burst wait-all");
    for (i = 0; i < n; i++)
    {
        DWORD got = 0;
        CHECK(GetExitCodeThread(t[i], &got) && got == (DWORD)(code + i), "burst exit code %lu", got);
        CloseHandle(t[i]);
    }
    return n;
}

static int term(int code)
{
    DWORD got = 0;
    HANDLE t = CreateThread(NULL, 0, ret_arg, 0, CREATE_SUSPENDED, NULL);
    if (!t)
    {
#ifdef _WIN64
        ULONG st = *(ULONG *)((char *)NtCurrentTeb() + 0x1250); /* TEB LastStatusValue */
#else
        ULONG st = *(ULONG *)((char *)NtCurrentTeb() + 0xbf4);
#endif
        CHECK(0, "CreateThread suspended %lu (status %#lx)", GetLastError(), st);
        return 0;
    }
    CHECK(GetExitCodeThread(t, &got) && got == STILL_ACTIVE, "suspended thread still active (%lu)", got);
    CHECK(TerminateThread(t, code), "TerminateThread");
    CHECK(WaitForSingleObject(t, 10000) == WAIT_OBJECT_0, "term wait");
    CHECK(GetExitCodeThread(t, &got) && got == (DWORD)code, "term exit code %lu want %d", got, code);
    CloseHandle(t);
    return 1;
}

static HANDLE exited_thread;
static DWORD exited_tid;
static int exited(int code)
{
    DWORD got = 0;
    TBI tbi;
    ULONG len = 0;
    NTSTATUS st;
    CHECK(WaitForSingleObject(exited_thread, 0) == WAIT_OBJECT_0, "exited wait");
    CHECK(GetExitCodeThread(exited_thread, &got) && got == 42, "exited code %lu", got);
    memset(&tbi, 0xcc, sizeof(tbi));
    st = pNtQueryInformationThread(exited_thread, 0 /* ThreadBasicInformation */, &tbi, sizeof(tbi), &len);
    CHECK(!st && len == sizeof(tbi) && tbi.ExitStatus == 42 && (DWORD)(ULONG_PTR)tbi.ClientId.UniqueThread == exited_tid
          && (DWORD)(ULONG_PTR)tbi.ClientId.UniqueProcess == GetCurrentProcessId(),
          "exited basic info st %lx len %lu exit %lx tid %p", st, len, tbi.ExitStatus, tbi.ClientId.UniqueThread);
    return 1;
}

static DWORD WINAPI wait_go(void *arg)
{
    WaitForSingleObject((HANDLE)arg, INFINITE);
    return 77;
}

/* the thread ends (code 77) once go is set; a thread left suspended fails the wait instead of hanging */
static void held_finish(HANDLE t, HANDLE go, const char *what)
{
    DWORD got = 0;
    SetEvent(go);
    CHECK(WaitForSingleObject(t, 10000) == WAIT_OBJECT_0, "%s: thread never ran (left suspended)", what);
    CHECK(GetExitCodeThread(t, &got) && got == 77, "%s: exit code %lu", what, got);
    CloseHandle(t);
    CloseHandle(go);
}

static HANDLE held_new(HANDLE *go, DWORD *tid)
{
    *go = CreateEventW(NULL, TRUE, FALSE, NULL);
    return CreateThread(NULL, 0, wait_go, *go, CREATE_SUSPENDED, tid);
}

static int heldseq(int code)
{
    HANDLE t, h2, go;
    DWORD tid, c;

    (void)code;
    /* first resume through a duplicate, suspend through it, resume through the creator's handle */
    if (!(t = held_new(&go, &tid))) { CHECK(0, "CreateThread %lu", GetLastError()); return 0; }
    CHECK(DuplicateHandle(GetCurrentProcess(), t, GetCurrentProcess(), &h2, 0, FALSE, DUPLICATE_SAME_ACCESS), "dup");
    CHECK((c = ResumeThread(h2)) == 1, "dup resume %lu", c);
    CHECK((c = SuspendThread(h2)) == 0, "dup suspend %lu", c);
    CHECK((c = ResumeThread(t)) == 1, "creator resume %lu", c);
    CloseHandle(h2);
    held_finish(t, go, "dup");

    /* the same through OpenThread */
    if (!(t = held_new(&go, &tid))) return 0;
    h2 = OpenThread(THREAD_SUSPEND_RESUME | SYNCHRONIZE, FALSE, tid);
    CHECK(h2 != NULL, "OpenThread %lu", GetLastError());
    CHECK((c = ResumeThread(h2)) == 1, "open resume %lu", c);
    CHECK((c = SuspendThread(h2)) == 0, "open suspend %lu", c);
    CHECK((c = ResumeThread(t)) == 1, "creator resume %lu", c);
    CloseHandle(h2);
    held_finish(t, go, "open");

    /* suspended once more before the first resume: the creator's resumes return 2, then 1 */
    if (!(t = held_new(&go, &tid))) return 0;
    CHECK((c = SuspendThread(t)) == 1, "suspend before first resume %lu", c);
    CHECK((c = ResumeThread(t)) == 2, "first resume %lu want 2", c);
    CHECK((c = ResumeThread(t)) == 1, "second resume %lu want 1", c);
    held_finish(t, go, "suspended twice");

    /* the first resume through the creator's handle, then a suspend/resume pair through a duplicate */
    if (!(t = held_new(&go, &tid))) return 0;
    CHECK((c = ResumeThread(t)) == 1, "creator resume %lu", c);
    DuplicateHandle(GetCurrentProcess(), t, GetCurrentProcess(), &h2, 0, FALSE, DUPLICATE_SAME_ACCESS);
    CHECK((c = SuspendThread(h2)) == 0, "dup suspend %lu", c);
    CHECK((c = ResumeThread(h2)) == 1, "dup resume %lu", c);
    CloseHandle(h2);
    held_finish(t, go, "after");
    return 4;
}

static DWORD run_tool(const char *verb, DWORD tid)
{
    wchar_t cmd[MAX_PATH + 64];
    STARTUPINFOW si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    DWORD got = 0xdead;
    swprintf(cmd, MAX_PATH + 64, L"\"%ls\" %hs %lu", self_path, verb, tid);
    if (!CreateProcessW(self_path, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
    {
        CHECK(0, "CreateProcess %lu", GetLastError());
        return got;
    }
    CloseHandle(pi.hThread);
    CHECK(WaitForSingleObject(pi.hProcess, 20000) == WAIT_OBJECT_0, "%s child wait", verb);
    GetExitCodeProcess(pi.hProcess, &got);
    CloseHandle(pi.hProcess);
    return got;
}

static int heldx(int code)
{
    HANDLE t, go;
    DWORD tid, c;

    (void)code;
    /* another process suspends it before the creator's first resume: 2, then 1 */
    if (!(t = held_new(&go, &tid))) { CHECK(0, "CreateThread %lu", GetLastError()); return 0; }
    CHECK((c = run_tool("suspend", tid)) == 1, "other process's suspend %lu want 1", c);
    CHECK((c = ResumeThread(t)) == 2, "first resume after another process's suspend %lu want 2", c);
    CHECK((c = ResumeThread(t)) == 1, "second resume %lu want 1", c);
    held_finish(t, go, "cross suspend");

    /* another process resumes it first: the creator's resume finds it running (0) */
    if (!(t = held_new(&go, &tid))) return 0;
    CHECK((c = run_tool("resume", tid)) == 1, "other process's resume %lu want 1", c);
    CHECK((c = ResumeThread(t)) == 0, "creator resume after another process's %lu want 0", c);
    held_finish(t, go, "cross resume");
    return 2;
}

/* K8b review F2: a thread killed before it started must never run its entry afterwards. The victims skip the
 * loader (THREAD_CREATE_FLAGS_SKIP_THREAD_ATTACH | SKIP_LOADER_INIT): a thread killed at a random point of its
 * DllMain/loader work can leave the loader lock or a cache mutex held, on Windows as on Wine, and hang the next
 * thread start; that is not what this test is about */
typedef NTSTATUS (WINAPI *cte_fn)(HANDLE *, ACCESS_MASK, void *, HANDLE, void *, void *, ULONG, SIZE_T, SIZE_T,
                                  SIZE_T, void *);
static cte_fn pNtCreateThreadEx;
static volatile LONG termnow_flags[8192];
static volatile LONG termnow_next, termnow_zombies, termnow_late;
static DWORD WINAPI termnow_entry(void *arg)
{
    volatile LONG *dead = arg;
    volatile unsigned int spin;
    /* K8c: dead before the first instruction = it ran its entry after it was terminated (F2, a failure); dead only
     * later = it was running when killed and saw the creator's flag before the kill reached it ("late": the
     * server signals a killed thread's object at once, Windows only once the thread has stopped; reported) */
    if (*dead) { InterlockedIncrement(&termnow_zombies); for (;;) {} }
    /* no system call before the check (K8c: the kill of a thread in its unix start, inside fd_cache_mutex, is
     * this test's second subject: the next NtClose of the creator hangs if the lock is left held) */
    for (spin = 0; spin < 20000000u && !*dead; spin++) {}
    if (*dead) InterlockedIncrement(&termnow_late);
    for (;;) {}  /* a legitimate run is ended here by TerminateThread */
    return 0;
}

static int termnow(int code)
{
    DWORD got = 0;
    volatile LONG *flag = &termnow_flags[InterlockedIncrement(&termnow_next) & 8191];
    HANDLE t = NULL;
    NTSTATUS st;
    *flag = 0;
    /* K8e: SKIP_LOADER_INIT only on the native side: Windows runs such a thread's start natively, without the
     * wow64/ARM64EC CPU's thread init (Wine's ntdll:thread test_arm64_skip_loader_init checks it), so an x86
     * entry would fault there; K8c's loader.c change that gave it the CPU init is gone again */
    if (!pNtCreateThreadEx) { CHECK(0, "no NtCreateThreadEx"); return 0; }
#ifdef __aarch64__
    st = pNtCreateThreadEx(&t, THREAD_ALL_ACCESS, NULL, GetCurrentProcess(), (void *)termnow_entry, (void *)flag,
                           0x2 | 0x20 /* SKIP_THREAD_ATTACH | SKIP_LOADER_INIT */, 0, 0, 0, NULL);
#else
    /* created suspended: a thread killed while it runs loader init can leave PE ntdll's RtlWaitOnAddress
     * spin_lock held (Wine's own hazard, user mode; the next waiter spins for good: lifeterm x64 on k8e1).
     * K9: the first round of a run also kills one victim that runs at once (its kill lands in the
     * host side of the thread start), in a child process that ends by TerminateProcess: a PE lock the victim may
     * leave held there (the k9a lifeterm x64 hang: the main thread waited for good in NtWaitForAlertByThreadId)
     * dies with the child, which takes no PE lock after the kill */
    if (termnow_next == 1)
    {
        wchar_t cmd[MAX_PATH + 64];
        STARTUPINFOW si = { sizeof(si) };
        PROCESS_INFORMATION pi;
        DWORD cc = 99;
        swprintf(cmd, MAX_PATH + 64, L"\"%ls\" termnow1 %d", self_path, code);
        if (CreateProcessW(self_path, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
        {
            DWORD w = WaitForSingleObject(pi.hProcess, 20000);
            if (w != WAIT_OBJECT_0) TerminateProcess(pi.hProcess, 98);
            GetExitCodeProcess(pi.hProcess, &cc);
            CHECK(w == WAIT_OBJECT_0 && (cc & ~8u) == 0, "termnow1 child wait %lu exit %lu (3 code, 4 zombie, "
                  "5 close)", w, cc);
            if (w == WAIT_OBJECT_0 && cc == 8) InterlockedIncrement(&termnow_late);  /* (its victim was late) */
            CloseHandle(pi.hProcess);
            CloseHandle(pi.hThread);
        }
        else CHECK(0, "termnow1 CreateProcess %lu", GetLastError());
    }
    st = pNtCreateThreadEx(&t, THREAD_ALL_ACCESS, NULL, GetCurrentProcess(), (void *)termnow_entry, (void *)flag,
                           0x1 | 0x2 /* CREATE_SUSPENDED | SKIP_THREAD_ATTACH */, 0, 0, 0, NULL);
#endif
    if (st || !t) { CHECK(0, "NtCreateThreadEx %#lx", st); return 0; }
    CHECK(TerminateThread(t, code), "TerminateThread");
    CHECK(WaitForSingleObject(t, 10000) == WAIT_OBJECT_0, "termnow wait");
    CHECK(GetExitCodeThread(t, &got) && got == (DWORD)code, "termnow exit code %lu want %d", got, code);
    *flag = 1;
    CloseHandle(t);
    return 1;
}

/* K8d M1: the system call faults on the application's buffer inside dir_mutex (no __TRY there: it returns the
 * fault's status to user mode); the thread then runs application code and must still be killable */
typedef NTSTATUS (WINAPI *qdf_fn)(HANDLE, HANDLE, void *, void *, IO_STATUS_BLOCK *, void *, ULONG, int, BOOLEAN,
                                  UNICODE_STRING *, BOOLEAN);
static qdf_fn pNtQueryDirectoryFile;
static void *flkill_bad;
static volatile LONG flkill_state[8192][2];  /* [0] state, [1] the victim's spin count */
static volatile LONG flkill_next;
static DWORD WINAPI flkill_entry(void *arg)
{
    volatile LONG *state = arg;
    IO_STATUS_BLOCK io;
    HANDLE d = CreateFileW(L"C:\\windows", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                           NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    NTSTATUS st;
    if (d == INVALID_HANDLE_VALUE) { *state = 3; return 1; }
    st = pNtQueryDirectoryFile(d, NULL, NULL, NULL, &io, flkill_bad, 4096, 1 /* FileDirectoryInformation */, FALSE,
                               NULL, TRUE);
    *state = st == (NTSTATUS)0xc0000005 ? 1 : 2;  /* 2: the call did not fault (the test then proves nothing) */
    /* application code; the leftover count once deferred this kill for good (the wait below still returned:
     * the server signals a killed thread at once, so the check is that the loop stops) */
    for (;;) state[1]++;
    return 0;
}

static DWORD WINAPI flkill_list(void *arg)
{
    char buf[4096];
    IO_STATUS_BLOCK io;
    HANDLE d = CreateFileW(L"C:\\windows", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                           NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    NTSTATUS st;
    if (d == INVALID_HANDLE_VALUE) return 1;
    st = pNtQueryDirectoryFile(d, NULL, NULL, NULL, &io, buf, sizeof(buf), 1, FALSE, NULL, TRUE);
    CloseHandle(d);
    return st ? 2 : 0;
}

static int flkill(int code)
{
    volatile LONG *state = flkill_state[InterlockedIncrement(&flkill_next) & 8191];
    DWORD got = 0, i;
    HANDLE t, l;
    state[0] = state[1] = 0;
    if (!pNtQueryDirectoryFile || !flkill_bad) { CHECK(0, "flkill setup"); return 0; }
    t = CreateThread(NULL, 0, flkill_entry, (void *)state, 0, NULL);
    if (!t) { CHECK(0, "flkill CreateThread %lu", GetLastError()); return 0; }
    for (i = 0; i < 5000 && !*state; i++) Sleep(1);
    CHECK(*state == 1, "flkill: the listing into a no-access page returned state %ld (1 = access violation)", *state);
    CHECK(TerminateThread(t, code), "flkill TerminateThread");
    CHECK(WaitForSingleObject(t, 5000) == WAIT_OBJECT_0, "flkill: a thread whose call faulted inside a lock outlived TerminateThread");
    CHECK(GetExitCodeThread(t, &got) && got == (DWORD)code, "flkill exit code %lu want %d", got, code);
    {
        LONG before;
        Sleep(20);
        before = state[1];
        Sleep(30);
        CHECK(state[1] == before, "flkill: a thread whose call faulted inside a lock still runs after TerminateThread");
    }
    CloseHandle(t);
    l = CreateThread(NULL, 0, flkill_list, NULL, 0, NULL);
    CHECK(l && WaitForSingleObject(l, 5000) == WAIT_OBJECT_0, "flkill: the next listing hung (dir_mutex left held)");
    CHECK(l && GetExitCodeThread(l, &got) && got == 0, "flkill: the next listing failed %lu", got);
    if (l) CloseHandle(l);
    return 1;
}

/* K8d M2: exitlock's child. Workers loop on system calls that take ntdll's unix locks (listings: dir_mutex;
 * handle closes: fd_cache_mutex; allocations: virtual_mutex; time-of-day: timezone_mutex); killers
 * TerminateThread workers at random points (their kills are deferred inside the locks); then ExitProcess */
static volatile LONG exitlock_ready;
static DWORD WINAPI exitlock_worker(void *arg)
{
    char buf[1024];
    IO_STATUS_BLOCK io;
    HANDLE d = CreateFileW(L"C:\\windows", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                           NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    unsigned int k = (unsigned int)(ULONG_PTR)arg;
    InterlockedIncrement(&exitlock_ready);  /* K8e: past loader init and CreateFileW (their PE locks, see below) */
    for (;;)
    {
        void *p;
        HANDLE e;
        switch (k++ & 3)
        {
        case 0: if (d != INVALID_HANDLE_VALUE) pNtQueryDirectoryFile(d, NULL, NULL, NULL, &io, buf, sizeof(buf), 1, FALSE, NULL, TRUE); break;
        case 1: if ((e = CreateEventW(NULL, FALSE, FALSE, NULL))) CloseHandle(e); break;
        case 2: if ((p = VirtualAlloc(NULL, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE))) VirtualFree(p, 0, MEM_RELEASE); break;
        case 3: { SYSTEMTIME st; FILETIME ft; GetLocalTime(&st); SystemTimeToFileTime(&st, &ft); } break;
        }
    }
    return 0;
}

static int exitlock_child(int code)
{
    HANDLE w[24];
    unsigned int i, n = 0;
    pNtQueryDirectoryFile = (qdf_fn)GetProcAddress(GetModuleHandleA("ntdll.dll"), "NtQueryDirectoryFile");
    for (i = 0; i < 24; i++)
        if ((w[n] = CreateThread(NULL, 0, exitlock_worker, (void *)(ULONG_PTR)i, 0, NULL))) n++;
    /* K8e: the kills only once every worker is in its loop of system calls: a worker killed in its loader init or
     * in CreateFileW could leave a PE-side lock held (loader lock, process heap: a user-mode lock, Wine and
     * Windows alike), and ExitProcess then waits on it for good (catch-k8e: 1 child in ~50 hung so) */
    for (i = 0; i < 2000 && exitlock_ready < (LONG)n; i++) Sleep(1);
    Sleep(5 + (GetCurrentProcessId() % 7));
    for (i = 0; i < n; i += 3) TerminateThread(w[i], 9);  /* deferred kills (inside the locks) */
    ExitProcess(code);  /* the rest are killed by the exit, some of them mid-section */
}

static int exitlock(int code)
{
    wchar_t cmd[MAX_PATH + 64];
    STARTUPINFOW si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    DWORD got = 0;
    swprintf(cmd, MAX_PATH + 64, L"\"%ls\" exitlock %d", self_path, code);
    if (!CreateProcessW(self_path, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
    {
        CHECK(0, "exitlock CreateProcess %lu", GetLastError());
        return 0;
    }
    CloseHandle(pi.hThread);
    if (WaitForSingleObject(pi.hProcess, 20000) != WAIT_OBJECT_0)
    {
        CHECK(0, "exitlock: ExitProcess with lock-holding threads hung");
        TerminateProcess(pi.hProcess, 1);
    }
    else CHECK(GetExitCodeProcess(pi.hProcess, &got) && got == (DWORD)code, "exitlock exit code %#lx want %d", got, code);
    CloseHandle(pi.hProcess);
    return 1;
}

/* K8e: wwkill (see the top) */
static volatile LONG wwkill_writes;
static DWORD WINAPI wwkill_entry(void *arg)
{
    volatile char *p = arg;
    unsigned int i;
    for (;;)
    {
        ResetWriteWatch((void *)p, 1 << 20);
        for (i = 0; i < (1 << 20); i += 4096) p[i]++;  /* each page: a write-watch fault */
        InterlockedIncrement(&wwkill_writes);
    }
    return 0;
}

static DWORD WINAPI wwkill_check(void *arg)
{
    MEMORY_BASIC_INFORMATION mbi;
    void *addrs[16];
    ULONG_PTR count = 16;
    DWORD gran;
    void *q = VirtualAlloc(NULL, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
    if (!q) return 1;
    if (!VirtualQuery(q, &mbi, sizeof(mbi)) || mbi.State != MEM_COMMIT) return 2;
    if (!VirtualFree(q, 0, MEM_RELEASE)) return 3;
    if (GetWriteWatch(0, arg, 1 << 20, addrs, &count, &gran)) return 4;
    return 0;
}

static int wwkill(int code)
{
    static char *region;
    DWORD got = 7, i;
    HANDLE t, c;
    LONG before = wwkill_writes;
    if (!region) region = VirtualAlloc(NULL, 1 << 20, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE);
    if (!region) { CHECK(0, "wwkill VirtualAlloc(MEM_WRITE_WATCH) %lu", GetLastError()); return 0; }
    t = CreateThread(NULL, 0, wwkill_entry, region, 0, NULL);
    if (!t) { CHECK(0, "wwkill CreateThread %lu", GetLastError()); return 0; }
    for (i = 0; i < 2000 && wwkill_writes == before; i++) Sleep(1);
    Sleep(code & 3);
    CHECK(TerminateThread(t, code), "wwkill TerminateThread");
    CHECK(WaitForSingleObject(t, 5000) == WAIT_OBJECT_0, "wwkill: the faulting thread outlived TerminateThread");
    CHECK(GetExitCodeThread(t, &got) && got == (DWORD)code, "wwkill exit code %lu want %d", got, code);
    CloseHandle(t);
    c = CreateThread(NULL, 0, wwkill_check, region, 0, NULL);
    CHECK(c && WaitForSingleObject(c, 5000) == WAIT_OBJECT_0, "wwkill: the next VirtualAlloc/GetWriteWatch hung (virtual_mutex left held)");
    CHECK(c && GetExitCodeThread(c, &got) && got == 0, "wwkill: the next allocation/query failed (step %lu)", got);
    if (c) CloseHandle(c);
    return 1;
}

static HANDLE spawn_child(int code, HANDLE job)
{
    wchar_t cmd[MAX_PATH + 64];
    STARTUPINFOW si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    swprintf(cmd, MAX_PATH + 64, L"\"%ls\" child %d", self_path, code);
    if (!CreateProcessW(self_path, cmd, NULL, NULL, FALSE, job ? CREATE_SUSPENDED : 0, NULL, NULL, &si, &pi))
    {
        CHECK(0, "CreateProcess %lu", GetLastError());
        return NULL;
    }
    if (job)
    {
        CHECK(AssignProcessToJobObject(job, pi.hProcess), "AssignProcessToJobObject %lu", GetLastError());
        ResumeThread(pi.hThread);
    }
    CloseHandle(pi.hThread);
    return pi.hProcess;
}

static int proc(int code)
{
    DWORD got = 0;
    HANDLE p = spawn_child(code, NULL);
    if (!p) return 0;
    CHECK(WaitForSingleObject(p, 20000) == WAIT_OBJECT_0, "process wait");
    CHECK(GetExitCodeProcess(p, &got) && got == (DWORD)code, "process exit code %lu want %d", got, code);
    CloseHandle(p);
    return 1;
}

static HANDLE ended_proc;
static DWORD ended_pid;
static int procinfo(int code)
{
    DWORD got = 0;
    PROCESS_BASIC_INFORMATION pbi;
    FILETIME c, e, k, u;
    ULONG len = 0;
    NTSTATUS st;
    CHECK(GetExitCodeProcess(ended_proc, &got) && got == 3, "ended code %lu", got);
    memset(&pbi, 0xcc, sizeof(pbi));
    st = pNtQueryInformationProcess(ended_proc, 0 /* ProcessBasicInformation */, &pbi, sizeof(pbi), &len);
    CHECK(!st && len == sizeof(pbi) && (DWORD)pbi.ExitStatus == 3 && pbi.UniqueProcessId == ended_pid,
          "ended basic info st %lx len %lu exit %lx pid %lu", st, len, (DWORD)pbi.ExitStatus, (DWORD)pbi.UniqueProcessId);
    CHECK(GetProcessTimes(ended_proc, &c, &e, &k, &u) && CompareFileTime(&e, &c) >= 0, "ended times");
    CHECK(WaitForSingleObject(ended_proc, 0) == WAIT_OBJECT_0, "ended wait");
    return 1;
}

static int job(int code)
{
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION acct;
    HANDLE j = CreateJobObjectW(NULL, NULL), p;
    DWORD got = 0;
    BOOL in = FALSE;
    if (!j) { CHECK(0, "CreateJobObject"); return 0; }
    p = spawn_child(-1, j); /* "child -1" waits for its termination */
    if (!p) { CloseHandle(j); return 0; }
    CHECK(IsProcessInJob(p, j, &in) && in, "IsProcessInJob");
    CHECK(TerminateJobObject(j, code), "TerminateJobObject %lu", GetLastError());
    CHECK(WaitForSingleObject(p, 20000) == WAIT_OBJECT_0, "job child wait");
    CHECK(GetExitCodeProcess(p, &got) && got == (DWORD)code, "job child exit %lu want %d", got, code);
    memset(&acct, 0, sizeof(acct));
    CHECK(QueryInformationJobObject(j, JobObjectBasicAccountingInformation, &acct, sizeof(acct), NULL)
          && acct.TotalProcesses == 1 && acct.ActiveProcesses == 0,
          "job accounting total %lu active %lu", acct.TotalProcesses, acct.ActiveProcesses);
    CloseHandle(p);
    CloseHandle(j);
    return 1;
}

static const char *only;

/* rustkill: a thread looping on SetEvent, served by vmmate-nt under its dispatcher lock (the probe sets
 * VMMATE_TEST_LOCK_SLEEP_US, so most kills land inside the lock), is TerminateThread'ed at random points: it ends,
 * and another thread's SetEvent/ResetEvent/wait on the same events then completes: a kill inside the lock left it
 * held and every later call on a K3 object of the process hung */
static volatile LONG rustkill_sets;
static HANDLE rustkill_ev[2];

static DWORD WINAPI rustkill_entry(void *arg)
{
    for (;;)
    {
        SetEvent(rustkill_ev[0]);
        SetEvent(rustkill_ev[1]);
        InterlockedIncrement(&rustkill_sets);
    }
    return 0;
}

static DWORD WINAPI rustkill_check(void *arg)
{
    if (!ResetEvent(rustkill_ev[0])) return 1;
    if (!SetEvent(rustkill_ev[0])) return 2;
    if (WaitForSingleObject(rustkill_ev[0], 0) != WAIT_OBJECT_0) return 3;
    if (WaitForMultipleObjects(2, rustkill_ev, TRUE, 0) != WAIT_OBJECT_0) return 4;
    return 0;
}

static int rustkill(int code)
{
    DWORD got = 7, i;
    HANDLE t, c;
    LONG before = rustkill_sets;
    if (!rustkill_ev[0]) rustkill_ev[0] = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!rustkill_ev[1]) rustkill_ev[1] = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!rustkill_ev[0] || !rustkill_ev[1]) { CHECK(0, "rustkill CreateEvent %lu", GetLastError()); return 0; }
    t = CreateThread(NULL, 0, rustkill_entry, NULL, 0, NULL);
    if (!t) { CHECK(0, "rustkill CreateThread %lu", GetLastError()); return 0; }
    for (i = 0; i < 2000 && rustkill_sets == before; i++) Sleep(1);
    Sleep(code & 3);
    CHECK(TerminateThread(t, code), "rustkill TerminateThread");
    CHECK(WaitForSingleObject(t, 5000) == WAIT_OBJECT_0, "rustkill: the SetEvent thread outlived TerminateThread");
    CHECK(GetExitCodeThread(t, &got) && got == (DWORD)code, "rustkill exit code %lu want %d", got, code);
    CloseHandle(t);
    c = CreateThread(NULL, 0, rustkill_check, NULL, 0, NULL);
    CHECK(c && WaitForSingleObject(c, 5000) == WAIT_OBJECT_0, "rustkill: the next SetEvent/wait hung (vmmate-nt lock left held)");
    CHECK(c && GetExitCodeThread(c, &got) && got == 0, "rustkill: the next event call failed (step %lu)", got);
    if (c) CloseHandle(c);
    return 1;
}

static void run(const char *name, int (*fn)(int), int per_round, int rounds)
{
    double r[64], t0;
    int i, k, ops = 0, before = failures;
    if (only && !strstr(only, name)) return;
    if (rounds > 64) rounds = 64;
    fn(7); /* warm-up */
    for (i = 0; i < rounds; i++)
    {
        int n = 0;
        t0 = now_us();
        for (k = 0; k < per_round; k++) n += fn(7 + k);
        r[i] = (now_us() - t0) / (n ? n : 1);
        ops += n;
    }
    qsort(r, rounds, sizeof(r[0]), cmp_d);
    printf("lifebench %-8s n %5d us/op %9.1f min %9.1f %s\n", name, ops, r[rounds / 2], r[0],
           failures == before ? "ok" : "FAIL");
    fflush(stdout);
}

int main(int argc, char **argv)
{
    int rounds = 5;
    HMODULE nt = GetModuleHandleA("ntdll.dll");

    if (argc >= 3 && !strcmp(argv[1], "child"))
    {
        int code = atoi(argv[2]);
        if (code < 0) Sleep(60000);
        return code;
    }
    if (argc >= 3 && !strcmp(argv[1], "exitlock")) return exitlock_child(atoi(argv[2]));
    if (argc >= 3 && !strcmp(argv[1], "termnow1"))
    {
        /* K9: a victim killed while it runs its start; then no PE lock is taken (only object waits, server
         * calls and TerminateProcess). K9b: after the wait the victim's flag says "dead" (as
         * termnow's), so an entry run after the kill counts as a zombie and one that saw the flag while running as
         * late; then NtClose (CloseHandle: the fd cache, whose fd_cache_mutex a victim killed in its unix start
         * must not leave held) and a second NtClose of a new handle. Exit code: 0 ok, 3 no exit with the code,
         * 4 zombie, 5 a close failed; +8 when it was late (reported, not a failure) */
        volatile LONG dead = 0;
        int code = atoi(argv[2]), rc;
        DWORD got = 0, ok;
        HANDLE t = CreateThread(NULL, 0, (LPTHREAD_START_ROUTINE)termnow_entry, (void *)&dead, 0, NULL), e;
        if (!t) TerminateProcess(GetCurrentProcess(), 2);
        TerminateThread(t, code);
        ok = WaitForSingleObject(t, 10000) == WAIT_OBJECT_0 && GetExitCodeThread(t, &got) && got == (DWORD)code;
        dead = 1;
        rc = ok ? 0 : 3;
        if (!CloseHandle(t) && !rc) rc = 5;
        e = CreateEventW(NULL, TRUE, FALSE, NULL);
        if ((!e || !CloseHandle(e)) && !rc) rc = 5;
        Sleep(20);  /* a zombie that runs its entry now still counts */
        if (termnow_zombies && !rc) rc = 4;
        TerminateProcess(GetCurrentProcess(), rc | (termnow_late ? 8 : 0));
    }
    if (argc >= 3 && (!strcmp(argv[1], "suspend") || !strcmp(argv[1], "resume")))
    {
        HANDLE t = OpenThread(THREAD_SUSPEND_RESUME, FALSE, (DWORD)strtoul(argv[2], NULL, 10));
        if (!t) return 1000;
        return (int)(argv[1][0] == 's' ? SuspendThread(t) : ResumeThread(t));
    }
    if (argc >= 2 && !strcmp(argv[1], "badstart"))
    {
        /* probe lifebadstart: a thread whose start address is 1, killed before it ran, still counts as gone:
         * the last thread's ExitThread then ends the process (the TEB reaper once used start == 1 as its
         * "already exiting" mark, so the kill skipped ntdll's thread count; smoke check only, the wineserver
         * ends a process whose last thread is gone either way) */
        HANDLE t = CreateThread(NULL, 0, (LPTHREAD_START_ROUTINE)(ULONG_PTR)1, NULL, CREATE_SUSPENDED, NULL);
        if (!t) { printf("lifebench badstart: CreateThread %lu\n", GetLastError()); return 1; }
        TerminateThread(t, 5);
        WaitForSingleObject(t, 10000);
        CloseHandle(t);
        printf("lifebench badstart: main thread exits\n");
        fflush(stdout);
        ExitThread(0);
    }
    if (argc >= 2) rounds = atoi(argv[1]);
    if (argc >= 3) only = argv[2]; /* comma list of tests */
    if (rounds < 1) rounds = 1;
    QueryPerformanceFrequency(&freq);
    GetModuleFileNameW(NULL, self_path, MAX_PATH);
    pNtQueryInformationProcess = (qip_fn)GetProcAddress(nt, "NtQueryInformationProcess");
    pNtQueryInformationThread = (qit_fn)GetProcAddress(nt, "NtQueryInformationThread");
    pNtCreateThreadEx = (cte_fn)GetProcAddress(nt, "NtCreateThreadEx");
    pNtQueryDirectoryFile = (qdf_fn)GetProcAddress(nt, "NtQueryDirectoryFile");
    {
        DWORD old;
        flkill_bad = VirtualAlloc(NULL, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        if (flkill_bad && !VirtualProtect(flkill_bad, 65536, PAGE_NOACCESS, &old)) flkill_bad = NULL;
    }

    exited_thread = CreateThread(NULL, 0, ret_arg, (void *)42, 0, &exited_tid);
    WaitForSingleObject(exited_thread, INFINITE);
    ended_proc = spawn_child(3, NULL);
    ended_pid = GetProcessId(ended_proc);
    WaitForSingleObject(ended_proc, INFINITE);

    run("thread", one_thread, 200, rounds);
    run("burst", burst, 4, rounds);
    run("term", term, 100, rounds);
    run("heldseq", heldseq, 25, rounds);
    run("heldx", heldx, 1, rounds);
    /* K8d: before termnow: on i386 with VMMATE_NT_ON=lifetime some termnow victims are left trapped in _sigtramp
     * with every signal blocked (pre-existing, k8c2 too; STATE-k8a.md), and a thread started after them could
     * inherit a broken mask (its fault was never delivered) */
    run("flkill", flkill, 5, rounds);
    run("exitlock", exitlock, 1, rounds);
    run("wwkill", wwkill, 20, rounds);
    run("rustkill", rustkill, 20, rounds);
    run("termnow", termnow, 100, rounds);
    if (!only || strstr(only, "termnow"))
    {
        Sleep(300);
        CHECK(!termnow_zombies, "termnow: %ld threads ran their entry after TerminateThread", termnow_zombies);
        printf("lifebench termnow zombies %ld late %ld\n", termnow_zombies, termnow_late);
    }
    run("exited", exited, 2000, rounds);
    run("procinfo", procinfo, 2000, rounds);
    run("proc", proc, 10, rounds);
    run("job", job, 3, rounds);
    printf("lifebench %s failures %d\n", failures ? "FAIL" : "PASS", failures);
    if (argc >= 4 && !strcmp(argv[3], "hold"))
    {
        /* engine probe lifeterm: the host counts this process's threads now (a thread killed before it
         * started must not stay behind as a blocked host thread) */
        printf("lifebench hold\n");
        fflush(stdout);
        Sleep(5000);
    }
    return failures ? 1 : 0;
}
