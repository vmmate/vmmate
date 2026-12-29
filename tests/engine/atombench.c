/* K9b (docs/designs/k9-server-trips.md §6): global atom finds and cross-process virtual-memory APCs.
 *   atombench check        correctness (prints "atombench check PASS|FAIL failures N")
 *   atombench bench [n]    ns per GlobalFindAtomW (present, missing), add+find+delete, and us per VirtualProtectEx
 *                          into a child process (each one a queue_apc + wait + get_apc_result)
 * Built for the three PE sides like namebench (-municode). */
#include <windows.h>
#include <stdio.h>
#include <wchar.h>

static int failures;
#define CHECK(c, ...) do { if (!(c)) { failures++; printf("check failed: "); \
                           printf(__VA_ARGS__); printf("\n"); } } while (0)

static double now_ns(void)
{
    LARGE_INTEGER f, c;
    QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&c);
    return (double)c.QuadPart * 1e9 / (double)f.QuadPart;
}

/* the child: adds the atom, signals, waits, deletes it, signals; or (apc) just waits to be worked on */
static int child(const WCHAR *mode, const WCHAR *tag)
{
    WCHAR n[96];
    HANDLE step, go;
    ATOM a;
    if (!wcscmp(mode, L"apc")) { Sleep(120000); return 0; }
    swprintf(n, 96, L"%ls-step", tag);
    step = OpenEventW(EVENT_MODIFY_STATE, FALSE, n);
    swprintf(n, 96, L"%ls-go", tag);
    go = OpenEventW(SYNCHRONIZE, FALSE, n);
    if (!step || !go) return 20;
    swprintf(n, 96, L"%ls-atom", tag);
    if (!(a = GlobalAddAtomW(n))) return 21;
    SetEvent(step);
    WaitForSingleObject(go, 30000);
    GlobalDeleteAtom(a);
    SetEvent(step);
    return 0;
}

static int check(const WCHAR *self)
{
    WCHAR tag[32], n[96], cmd[MAX_PATH + 96], big[300];
    STARTUPINFOW si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    HANDLE step, go;
    ATOM a, b;
    DWORD code = 99, err;
    int i;

    swprintf(tag, 32, L"k9ab%lu", GetCurrentProcessId());
    /* present (ours), its case variants, missing */
    swprintf(n, 96, L"%ls-Mine", tag);
    a = GlobalAddAtomW(n);
    CHECK(a >= 0xc000, "add %ls: %#x err %lu", n, a, GetLastError());
    CHECK(GlobalFindAtomW(n) == a, "find %ls", n);
    CharUpperW(n);
    CHECK(GlobalFindAtomW(n) == a, "find, upper case %ls", n);
    CharLowerW(n);
    CHECK(GlobalFindAtomW(n) == a, "find, lower case %ls", n);
    swprintf(n, 96, L"%ls-absent", tag);
    SetLastError(0);
    b = GlobalFindAtomW(n);
    err = GetLastError();
    CHECK(!b && err == ERROR_FILE_NOT_FOUND, "missing %ls: %#x err %lu", n, b, err);
    /* integer atoms, and #nnn over the range (Windows and ntdll: STATUS_INVALID_PARAMETER) */
    CHECK(GlobalFindAtomW(L"#123") == 123, "#123");
    SetLastError(0);
    b = GlobalFindAtomW(L"#49152");
    err = GetLastError();
    CHECK(!b && err == ERROR_INVALID_PARAMETER, "#49152 (ntdll's is_integral_atom: out of range): %#x err %lu", b, err);
    /* empty and over-long names: the server's statuses */
    SetLastError(0);
    b = GlobalFindAtomW(L"");
    printf("atombench empty %#x err %lu\n", b, GetLastError());
    for (i = 0; i < 256; i++) big[i] = L'q';
    big[256] = 0;
    SetLastError(0);
    b = GlobalFindAtomW(big);
    printf("atombench long256 %#x err %lu\n", b, GetLastError());
    big[255] = 0;
    SetLastError(0);
    b = GlobalFindAtomW(big);
    err = GetLastError();
    CHECK(!b && err == ERROR_FILE_NOT_FOUND, "255 characters, absent: %#x err %lu", b, err);
    /* another process adds one: found on the first find after its signal; gone after its delete */
    swprintf(n, 96, L"%ls-step", tag);
    step = CreateEventW(NULL, FALSE, FALSE, n);
    swprintf(n, 96, L"%ls-go", tag);
    go = CreateEventW(NULL, TRUE, FALSE, n);
    swprintf(cmd, MAX_PATH + 96, L"\"%ls\" child add %ls", self, tag);
    if (!CreateProcessW(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
    {
        CHECK(0, "CreateProcess %lu", GetLastError());
        return 1;
    }
    CHECK(WaitForSingleObject(step, 30000) == WAIT_OBJECT_0, "child added");
    swprintf(n, 96, L"%ls-atom", tag);
    b = GlobalFindAtomW(n);
    CHECK(b >= 0xc000, "added by another process: %#x err %lu", b, GetLastError());
    SetEvent(go);
    CHECK(WaitForSingleObject(step, 30000) == WAIT_OBJECT_0, "child deleted");
    SetLastError(0);
    b = GlobalFindAtomW(n);
    err = GetLastError();
    CHECK(!b && err == ERROR_FILE_NOT_FOUND, "deleted by another process: %#x err %lu", b, err);
    WaitForSingleObject(pi.hProcess, 30000);
    GetExitCodeProcess(pi.hProcess, &code);
    CHECK(code == 0, "child exit %lu", code);
    CloseHandle(pi.hProcess);
    CloseHandle(pi.hThread);
    /* a refcount-only add keeps the atom; the last delete removes it */
    swprintf(n, 96, L"%ls-Mine", tag);
    CHECK(GlobalAddAtomW(n) == a, "second add");
    GlobalDeleteAtom(a);
    CHECK(GlobalFindAtomW(n) == a, "after one of two deletes");
    GlobalDeleteAtom(a);
    SetLastError(0);
    b = GlobalFindAtomW(n);
    CHECK(!b && GetLastError() == ERROR_FILE_NOT_FOUND, "after the last delete: %#x", b);

    /* cross-process virtual memory (APCs): results right */
    swprintf(cmd, MAX_PATH + 96, L"\"%ls\" child apc %ls", self, tag);
    if (CreateProcessW(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
    {
        void *p = VirtualAllocEx(pi.hProcess, NULL, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        CHECK(p != NULL, "VirtualAllocEx %lu", GetLastError());
        if (p)
        {
            for (i = 0; i < 20; i++)
            {
                DWORD want = i & 1 ? PAGE_READONLY : PAGE_READWRITE, got = 0;
                CHECK(VirtualProtectEx(pi.hProcess, p, 4096, i & 1 ? PAGE_READWRITE : PAGE_READONLY, &got) &&
                      got == want, "VirtualProtectEx %d old %#lx want %#lx", i, got, want);
            }
            /* (no "protect of freed memory must fail" check: the freed range can be reused by the child at
             * once, 1 in 4 i386 runs on ref1 too) */
            CHECK(VirtualFreeEx(pi.hProcess, p, 0, MEM_RELEASE), "VirtualFreeEx %lu", GetLastError());
        }
        /* k9b review: the APC error path, deterministically. A range this process reserves in the child stays
         * reserved (the child only sleeps; reserved memory is never handed out again), so a protect of it fails
         * in the child's APC every time (STATUS_NOT_COMMITTED -> ERROR_INVALID_ADDRESS, kernel32:virtual), and
         * the failed result must not spoil the next APC's (apcsync primes one sync record per queue_apc) */
        p = VirtualAllocEx(pi.hProcess, NULL, 65536, MEM_RESERVE, PAGE_NOACCESS);
        CHECK(p != NULL, "VirtualAllocEx reserve %lu", GetLastError());
        if (p)
        {
            void *c = VirtualAllocEx(pi.hProcess, p, 4096, MEM_COMMIT, PAGE_READWRITE);
            CHECK(c == p, "VirtualAllocEx commit %p %lu", c, GetLastError());
            for (i = 0; c && i < 20; i++)
            {
                DWORD got = 0xdeadbeef, want = i & 2 ? PAGE_READONLY : PAGE_READWRITE;
                BOOL ok;
                SetLastError(0xdeadbeef);
                ok = VirtualProtectEx(pi.hProcess, (char *)p + 8192, 4096, PAGE_READONLY, &got);
                err = GetLastError();
                CHECK(!ok && err == ERROR_INVALID_ADDRESS, "VirtualProtectEx reserved %d: %d err %lu", i, ok, err);
                if (i & 1)  /* every other failure, a good protect of the committed page: the right old value */
                {
                    CHECK(VirtualProtectEx(pi.hProcess, p, 4096, i & 2 ? PAGE_READWRITE : PAGE_READONLY, &got) &&
                          got == want, "VirtualProtectEx after a failure %d old %#lx want %#lx", i, got, want);
                }
            }
            CHECK(VirtualFreeEx(pi.hProcess, p, 0, MEM_RELEASE), "VirtualFreeEx reserve %lu", GetLastError());
        }
        TerminateProcess(pi.hProcess, 0);
        WaitForSingleObject(pi.hProcess, 10000);
        CloseHandle(pi.hProcess);
        CloseHandle(pi.hThread);
    }
    else CHECK(0, "CreateProcess apc %lu", GetLastError());
    CloseHandle(step);
    CloseHandle(go);
    printf("atombench check %s failures %d\n", failures ? "FAIL" : "PASS", failures);
    return failures ? 1 : 0;
}

static void bench(const WCHAR *self, int iters)
{
    WCHAR n[96], cmd[MAX_PATH + 96];
    STARTUPINFOW si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    double t0, t1;
    ATOM a;
    int i, m = iters / 10;

    swprintf(n, 96, L"k9ab%lu-bench", GetCurrentProcessId());
    a = GlobalAddAtomW(n);
    t0 = now_ns();
    for (i = 0; i < iters; i++) GlobalFindAtomW(n);
    t1 = now_ns();
    printf("atombench %-8ls n %d ns/op %.0f\n", L"present", iters, (t1 - t0) / iters);
    t0 = now_ns();
    for (i = 0; i < iters; i++) GlobalFindAtomW(L"k9ab-bench-absent");
    t1 = now_ns();
    printf("atombench %-8ls n %d ns/op %.0f\n", L"missing", iters, (t1 - t0) / iters);
    swprintf(n, 96, L"k9ab%lu-churn", GetCurrentProcessId());
    t0 = now_ns();
    for (i = 0; i < m; i++)
    {
        ATOM c = GlobalAddAtomW(n);
        GlobalFindAtomW(n);
        GlobalDeleteAtom(c);
    }
    t1 = now_ns();
    printf("atombench %-8ls n %d ns/op %.0f\n", L"churn", m, (t1 - t0) / m);
    GlobalDeleteAtom(a);
    swprintf(cmd, MAX_PATH + 96, L"\"%ls\" child apc x", self);
    if (CreateProcessW(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
    {
        void *p = VirtualAllocEx(pi.hProcess, NULL, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        DWORD old;
        if (p)
        {
            t0 = now_ns();
            for (i = 0; i < m; i++) VirtualProtectEx(pi.hProcess, p, 4096, i & 1 ? PAGE_READWRITE : PAGE_READONLY, &old);
            t1 = now_ns();
            printf("atombench %-8ls n %d ns/op %.0f\n", L"vprotex", m, (t1 - t0) / m);
        }
        TerminateProcess(pi.hProcess, 0);
        WaitForSingleObject(pi.hProcess, 10000);
        CloseHandle(pi.hProcess);
        CloseHandle(pi.hThread);
    }
}

int wmain(int argc, WCHAR **argv)
{
    WCHAR self[MAX_PATH];
    GetModuleFileNameW(NULL, self, MAX_PATH);
    if (argc >= 4 && !wcscmp(argv[1], L"child")) return child(argv[2], argv[3]);
    if (argc >= 2 && !wcscmp(argv[1], L"check")) return check(self);
    bench(self, argc >= 3 ? _wtoi(argv[2]) : 20000);
    return 0;
}
