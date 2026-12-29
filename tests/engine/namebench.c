/* K9a (docs/designs/k9-server-trips.md): opens by name of names that are not there, answered in the process.
 *   namebench bench [N]   ns per open of a missing name (section, event, mutex, semaphore) and per
 *                         OutputDebugStringA (its DBWIN_BUFFER open), N iterations each
 *   namebench check       correctness: missing -> not found; created by another process -> found at once
 *                         (DBWIN_BUFFER too: the DebugView case); type mismatch; Local\ and Global\; a case
 *                         variant (not found: Win32 names are case-sensitive); gone again after the creator's close; a directory over the set's cap
 *   namebench create TAG  (child of check) creates the objects, signals TAG-ready, waits for TAG-done */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <wchar.h>

static int failures;
#define CHECK(c, ...) do { if (!(c)) { failures++; printf("namebench check failed line %d: ", __LINE__); \
                           printf(__VA_ARGS__); printf("\n"); } } while (0)

static double now_ns(void)
{
    static LARGE_INTEGER f;
    LARGE_INTEGER c;
    if (!f.QuadPart) QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&c);
    return (double)c.QuadPart * 1e9 / (double)f.QuadPart;
}

static void name(WCHAR *buf, const WCHAR *tag, const WCHAR *what)
{
    swprintf(buf, 128, L"%ls-%ls", tag, what);
}

/* every kind of open of `base`: 1 = found, 0 = not found (ERROR_FILE_NOT_FOUND), -1 = another error */
static int open_kind(int kind, const WCHAR *n, DWORD *err)
{
    HANDLE h = NULL;
    switch (kind)
    {
    case 0: h = OpenFileMappingW(FILE_MAP_READ, FALSE, n); break;
    case 1: h = OpenEventW(SYNCHRONIZE, FALSE, n); break;
    case 2: h = OpenMutexW(SYNCHRONIZE, FALSE, n); break;
    case 3: h = OpenSemaphoreW(SYNCHRONIZE, FALSE, n); break;
    }
    *err = h ? 0 : GetLastError();
    if (h) { CloseHandle(h); return 1; }
    return *err == ERROR_FILE_NOT_FOUND ? 0 : -1;
}

static const WCHAR *kinds[] = { L"map", L"ev", L"mx", L"sem" };

static int create_child(const WCHAR *tag)
{
    WCHAR n[128];
    HANDLE h[5], ready, done;
    int i;
    name(n, tag, kinds[0]);
    h[0] = CreateFileMappingW(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, 4096, n);
    name(n, tag, kinds[1]);
    h[1] = CreateEventW(NULL, TRUE, FALSE, n);
    name(n, tag, kinds[2]);
    h[2] = CreateMutexW(NULL, FALSE, n);
    name(n, tag, kinds[3]);
    h[3] = CreateSemaphoreW(NULL, 0, 1, n);
    h[4] = CreateFileMappingW(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, 4096, L"DBWIN_BUFFER");
    for (i = 0; i < 5; i++) if (!h[i]) return 10 + i;
    name(n, tag, L"ready");
    ready = OpenEventW(EVENT_MODIFY_STATE, FALSE, n);
    name(n, tag, L"done");
    done = OpenEventW(SYNCHRONIZE, FALSE, n);
    if (!ready || !done) return 20;
    SetEvent(ready);
    WaitForSingleObject(done, 60000);
    for (i = 0; i < 5; i++) CloseHandle(h[i]);
    return 0;
}

static int check(const WCHAR *self)
{
    WCHAR tag[32], n[128], cmd[MAX_PATH + 64];
    STARTUPINFOW si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    HANDLE ready, done, many[1100];
    DWORD err, code = 99;
    int k, r, i;

    swprintf(tag, 32, L"k9nb%lu", GetCurrentProcessId());
    /* missing, also the DBWIN_BUFFER every OutputDebugString opens */
    for (k = 0; k < 4; k++)
    {
        name(n, tag, kinds[k]);
        r = open_kind(k, n, &err);
        CHECK(r == 0, "missing %ls: %d err %lu", n, r, err);
    }
    r = open_kind(0, L"DBWIN_BUFFER", &err);
    CHECK(r == 0, "missing DBWIN_BUFFER: %d err %lu", r, err);
    OutputDebugStringA("namebench: no listener\n");

    /* another process creates them: found on the first try after its signal */
    name(n, tag, L"ready");
    ready = CreateEventW(NULL, TRUE, FALSE, n);
    name(n, tag, L"done");
    done = CreateEventW(NULL, TRUE, FALSE, n);
    swprintf(cmd, MAX_PATH + 64, L"\"%ls\" create %ls", self, tag);
    if (!CreateProcessW(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) { CHECK(0, "CreateProcess %lu", GetLastError()); return 1; }
    CHECK(WaitForSingleObject(ready, 30000) == WAIT_OBJECT_0, "child ready");
    for (k = 0; k < 4; k++)
    {
        WCHAR v[160];
        name(n, tag, kinds[k]);
        r = open_kind(k, n, &err);
        CHECK(r == 1, "created %ls: %d err %lu", n, r, err);
        swprintf(v, 160, L"Local\\%ls", n);
        r = open_kind(k, v, &err);
        CHECK(r == 1, "created %ls: %d err %lu", v, r, err);
        swprintf(v, 160, L"Global\\%ls", n);
        r = open_kind(k, v, &err);
        CHECK(r >= 0, "%ls (in the global directory only in session 0): %d err %lu", v, r, err);
        wcscpy(v, n);
        CharUpperW(v);
        r = open_kind(k, v, &err);
        /* Win32 names are case-sensitive (no OBJ_CASE_INSENSITIVE): the folded set holds this name, so the
         * request path answers, and it says not found */
        CHECK(r == 0, "created, case variant %ls: %d err %lu", v, r, err);
    }
    r = open_kind(0, L"DBWIN_BUFFER", &err);
    CHECK(r == 1, "DBWIN_BUFFER after a listener made it: %d err %lu", r, err);
    name(n, tag, kinds[2]);  /* a mutex opened as an event: type mismatch, not "not found" */
    r = open_kind(1, n, &err);
    CHECK(r == -1 && err == ERROR_INVALID_HANDLE, "event open of a mutex: %d err %lu", r, err);
    SetEvent(done);
    WaitForSingleObject(pi.hProcess, 30000);
    GetExitCodeProcess(pi.hProcess, &code);
    CHECK(code == 0, "child exit %lu", code);
    CloseHandle(pi.hProcess);
    CloseHandle(pi.hThread);
    /* gone again with the creator */
    for (k = 0; k < 4; k++)
    {
        name(n, tag, kinds[k]);
        r = open_kind(k, n, &err);
        CHECK(r == 0, "after the creator's exit %ls: %d err %lu", n, r, err);
    }
    r = open_kind(0, L"DBWIN_BUFFER", &err);
    CHECK(r == 0, "DBWIN_BUFFER after the listener left: %d err %lu", r, err);

    /* more names than a published set holds: still right (the request path) */
    for (i = 0; i < 1100; i++)
    {
        swprintf(n, 128, L"%ls-many%d", tag, i);
        many[i] = CreateEventW(NULL, TRUE, FALSE, n);
        if (!many[i]) { CHECK(0, "create %ls %lu", n, GetLastError()); break; }
    }
    name(n, tag, L"absent");
    r = open_kind(1, n, &err);
    CHECK(r == 0, "missing over the cap: %d err %lu", r, err);
    swprintf(n, 128, L"%ls-many%d", tag, 1050);
    r = open_kind(1, n, &err);
    CHECK(r == 1, "present over the cap: %d err %lu", r, err);
    /* K9b: back under the cap the set is published again, with every name still there */
    while (i > 1000) CloseHandle(many[--i]);
    swprintf(n, 128, L"%ls-many%d", tag, 500);
    r = open_kind(1, n, &err);
    CHECK(r == 1, "present, back under the cap: %d err %lu", r, err);
    swprintf(n, 128, L"%ls-many%d", tag, 1050);
    r = open_kind(1, n, &err);
    CHECK(r == 0, "closed, back under the cap: %d err %lu", r, err);
    while (i-- > 0) CloseHandle(many[i]);
    name(n, tag, L"many5");
    r = open_kind(1, n, &err);
    CHECK(r == 0, "closed again under the cap: %d err %lu", r, err);

    /* K9b: a name outside ASCII makes the set unusable; names linked meanwhile are in it once that name goes */
    {
        HANDLE uni, u1, u2;
        swprintf(n, 128, L"%ls-caf\x00e9", tag);
        uni = CreateEventW(NULL, TRUE, FALSE, n);
        CHECK(uni != NULL, "create %ls %lu", n, GetLastError());
        name(n, tag, L"u1");
        u1 = CreateEventW(NULL, TRUE, FALSE, n);
        r = open_kind(1, n, &err);
        CHECK(r == 1, "present beside a name outside ASCII: %d err %lu", r, err);
        name(n, tag, L"absent");
        r = open_kind(1, n, &err);
        CHECK(r == 0, "missing beside a name outside ASCII: %d err %lu", r, err);
        if (uni) CloseHandle(uni);
        name(n, tag, L"u1");
        r = open_kind(1, n, &err);
        CHECK(r == 1, "linked while unusable, present after: %d err %lu", r, err);
        name(n, tag, L"u2");
        u2 = CreateEventW(NULL, TRUE, FALSE, n);
        r = open_kind(1, n, &err);
        CHECK(r == 1, "linked after the set came back: %d err %lu", r, err);
        if (u1) CloseHandle(u1);
        name(n, tag, L"u1");
        r = open_kind(1, n, &err);
        CHECK(r == 0, "closed after the set came back: %d err %lu", r, err);
        if (u2) CloseHandle(u2);
    }
    CloseHandle(ready);
    CloseHandle(done);
    printf("namebench check %s failures %d\n", failures ? "FAIL" : "PASS", failures);
    return failures ? 1 : 0;
}

static void bench(int iters)
{
    DWORD err;
    int k, i;
    double t0, t1;
    for (k = 0; k < 5; k++)
    {
        t0 = now_ns();
        for (i = 0; i < iters; i++)
        {
            if (k < 4) open_kind(k, L"k9nb-missing-name", &err);
            else OutputDebugStringA("namebench\n");
        }
        t1 = now_ns();
        printf("namebench %-6ls n %d ns/op %.0f\n", k < 4 ? kinds[k] : L"ods", iters, (t1 - t0) / iters);
    }
    /* the server's cost of a name change (K9a updates the directory's published set in place): create + close of a
     * named event, with the directory as it is, with 900 and 2,000 more names in it (K9b: a set over the 1,024-name
     * cap stays unusable without a rewrite per change), and with 900 names and one outside ASCII in it (unusable too) */
    {
        static HANDLE extra[2000];
        static const int have[3] = { 0, 900, 2000 };
        static const WCHAR *tags[4] = { L"churn", L"churn9", L"churn20", L"churnU" };
        HANDLE uni = NULL;
        WCHAR n[64];
        int round, m = iters / 10;
        for (round = 0; round < 4; round++)
        {
            if (round < 3)
                for (i = have[round ? round - 1 : 0]; i < have[round]; i++)
                {
                    swprintf(n, 64, L"k9nb-extra-%lu-%d", GetCurrentProcessId(), i);
                    extra[i] = CreateEventW(NULL, TRUE, FALSE, n);
                }
            else
            {
                for (i = 900; i < 2000; i++) if (extra[i]) { CloseHandle(extra[i]); extra[i] = NULL; }  /* 900 stay */
                swprintf(n, 64, L"k9nb-caf\x00e9-%lu", GetCurrentProcessId());
                uni = CreateEventW(NULL, TRUE, FALSE, n);
            }
            swprintf(n, 64, L"k9nb-churn-%lu", GetCurrentProcessId());
            t0 = now_ns();
            for (i = 0; i < m; i++) CloseHandle(CreateEventW(NULL, TRUE, FALSE, n));
            t1 = now_ns();
            printf("namebench %-6ls n %d ns/op %.0f\n", tags[round], m, (t1 - t0) / m);
        }
        for (i = 0; i < 2000; i++) if (extra[i]) CloseHandle(extra[i]);
        if (uni) CloseHandle(uni);
    }
}

int wmain(int argc, WCHAR **argv)
{
    WCHAR self[MAX_PATH];
    GetModuleFileNameW(NULL, self, MAX_PATH);
    if (argc >= 3 && !wcscmp(argv[1], L"create")) return create_child(argv[2]);
    if (argc >= 2 && !wcscmp(argv[1], L"check")) return check(self);
    bench(argc >= 3 ? _wtoi(argv[2]) : 20000);
    return 0;
}
