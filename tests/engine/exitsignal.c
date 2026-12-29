/* Exit-signal probe: tests process and thread termination, detach I/O, debugging and
 * suspend/resume behaviour under the server change to avoid signalling a process that is exiting.
 *
 *   exitsignal.exe   parent: runs each case once in a child process, prints
 *                    "exitsignal <case> ok" or "exitsignal <case> FAIL <detail>", then
 *                    "exitsignal cases N ok N"; exits 0 only when all cases pass.
 */
#ifndef _WIN32_WINNT
#define _WIN32_WINNT 0x0600
#endif

#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define WAIT_MS        10000
#define CHILD_GUARD_MS 30000

static const char DETACH_PAYLOAD[] = "exitsignal-detach-io-ok";
static const char DETACH_PIPE_MSG[] = "apc-ok";

struct busy_shm
{
    volatile DWORD worker_tid;
};

struct suspend_shm
{
    volatile DWORD worker_tid;
    volatile LONG  counter;
    volatile LONG  stop;
};

static volatile LONG busy_started;

static DWORD WINAPI busy_worker(void *arg)
{
    DWORD t0 = GetTickCount();
    volatile LONG spin = 0;
    unsigned i = 0;

    (void)arg;
    InterlockedIncrement(&busy_started);
    for (;;)
    {
        spin++;
        if ((++i & 0xffffu) == 0 && (DWORD)(GetTickCount() - t0) >= CHILD_GUARD_MS)
            break;
    }
    return 0;
}

static int wait_for_count(volatile LONG *val, LONG want, DWORD timeout_ms)
{
    DWORD t0 = GetTickCount();

    while (InterlockedCompareExchange(val, 0, 0) < want)
    {
        if ((DWORD)(GetTickCount() - t0) >= timeout_ms) return 0;
        Sleep(1);
    }
    return 1;
}

/* ---- child entry points ---- */

static int child_code(const char *arg)
{
    unsigned long val = strtoul(arg, NULL, 0);
    ExitProcess((DWORD)val);
}

static int child_busy(const char *shm_name, const char *ev_name)
{
    HANDLE map, ev;
    struct busy_shm *shm;
    HANDLE th[4];
    DWORD tid = 0, t0;
    volatile LONG spin = 0;
    unsigned n = 0;
    int i;

    map = OpenFileMappingA(FILE_MAP_WRITE, FALSE, shm_name);
    ev = OpenEventA(EVENT_MODIFY_STATE, FALSE, ev_name);
    if (!map || !ev) ExitProcess(90);
    shm = (struct busy_shm *)MapViewOfFile(map, FILE_MAP_WRITE, 0, 0, sizeof(*shm));
    if (!shm) ExitProcess(91);

    busy_started = 0;
    for (i = 0; i < 4; i++)
    {
        th[i] = CreateThread(NULL, 0, busy_worker, NULL, 0, &tid);
        if (!th[i]) ExitProcess(92);
        if (i == 0) shm->worker_tid = tid;
        CloseHandle(th[i]);
    }
    if (!wait_for_count(&busy_started, 4, WAIT_MS)) ExitProcess(93);

    SetEvent(ev);
    t0 = GetTickCount();
    for (;;)
    {
        spin++;
        if ((++n & 0xffffu) == 0 && (DWORD)(GetTickCount() - t0) >= CHILD_GUARD_MS)
            break;
    }
    UnmapViewOfFile(shm);
    CloseHandle(map);
    CloseHandle(ev);
    ExitProcess(98);
}

static int child_self(void)
{
    int i;

    busy_started = 0;
    for (i = 0; i < 4; i++)
    {
        HANDLE th = CreateThread(NULL, 0, busy_worker, NULL, 0, NULL);
        if (!th) ExitProcess(92);
        CloseHandle(th);
    }
    if (!wait_for_count(&busy_started, 4, WAIT_MS)) ExitProcess(93);
    Sleep(10);
    TerminateProcess(GetCurrentProcess(), 0x2345);
    ExitProcess(97);
}

static char detach_path[MAX_PATH];
static OVERLAPPED detach_pipe_ov;
static char detach_pipe_rbuf[32];

static int detach_pipe_apc(char *errbuf, size_t errsz)
{
    char pipe_name[96];
    HANDLE srv = INVALID_HANDLE_VALUE, cli = INVALID_HANDLE_VALUE;
    DWORD msg_len = (DWORD)(sizeof(DETACH_PIPE_MSG) - 1);
    DWORD pread = 0, pwritten = 0, t0;
    volatile LONG spin = 0;
    int read_pending = 0, ok = 0;

    snprintf(pipe_name, sizeof(pipe_name), "\\\\.\\pipe\\vmm-exitsignal-detach-%lu",
             (unsigned long)GetCurrentProcessId());

    srv = CreateNamedPipeA(pipe_name, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                           PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                           1, 4096, 4096, 0, NULL);
    if (srv == INVALID_HANDLE_VALUE)
    {
        snprintf(errbuf, errsz, "pipe CreateNamedPipe error %lu",
                 (unsigned long)GetLastError());
        goto done;
    }

    cli = CreateFileA(pipe_name, GENERIC_READ | GENERIC_WRITE, 0, NULL,
                      OPEN_EXISTING, 0, NULL);
    if (cli == INVALID_HANDLE_VALUE)
    {
        snprintf(errbuf, errsz, "pipe CreateFile error %lu",
                 (unsigned long)GetLastError());
        goto done;
    }

    memset(&detach_pipe_ov, 0, sizeof(detach_pipe_ov));
    memset(detach_pipe_rbuf, 0, sizeof(detach_pipe_rbuf));
    if (ReadFile(srv, detach_pipe_rbuf, sizeof(detach_pipe_rbuf), &pread, &detach_pipe_ov))
    {
        snprintf(errbuf, errsz, "pipe ReadFile not pending (completed synchronously)");
        goto done;
    }
    if (GetLastError() != ERROR_IO_PENDING)
    {
        snprintf(errbuf, errsz, "pipe ReadFile error %lu",
                 (unsigned long)GetLastError());
        goto done;
    }
    read_pending = 1;

    if (!WriteFile(cli, DETACH_PIPE_MSG, msg_len, &pwritten, NULL))
    {
        snprintf(errbuf, errsz, "pipe WriteFile error %lu",
                 (unsigned long)GetLastError());
        goto done;
    }
    if (pwritten != msg_len)
    {
        snprintf(errbuf, errsz, "pipe WriteFile short (%lu/%lu)",
                 (unsigned long)pwritten, (unsigned long)msg_len);
        goto done;
    }

    t0 = GetTickCount();
    while (!HasOverlappedIoCompleted(&detach_pipe_ov))
    {
        spin++;
        if ((DWORD)(GetTickCount() - t0) >= WAIT_MS)
            break;
    }
    if (!HasOverlappedIoCompleted(&detach_pipe_ov))
    {
        snprintf(errbuf, errsz, "pipe APC spin timeout");
        goto done;
    }

    pread = 0;
    if (!GetOverlappedResult(srv, &detach_pipe_ov, &pread, FALSE))
    {
        snprintf(errbuf, errsz, "pipe GetOverlappedResult error %lu",
                 (unsigned long)GetLastError());
        goto done;
    }
    if (pread != msg_len || memcmp(detach_pipe_rbuf, DETACH_PIPE_MSG, msg_len) != 0)
    {
        snprintf(errbuf, errsz, "pipe data mismatch (len %lu want %lu)",
                 (unsigned long)pread, (unsigned long)msg_len);
        goto done;
    }
    ok = 1;

done:
    if (read_pending && !HasOverlappedIoCompleted(&detach_pipe_ov))
        CancelIo(srv);
    if (cli != INVALID_HANDLE_VALUE) CloseHandle(cli);
    if (srv != INVALID_HANDLE_VALUE) CloseHandle(srv);
    return ok;
}

static VOID WINAPI detach_fls_cb(PVOID data)
{
    const char *path = (const char *)data;
    const char *payload = DETACH_PAYLOAD;
    char pipe_err[128];
    HANDLE f, ev;
    OVERLAPPED ov;
    DWORD len, written = 0;
    BOOL wr, ok = FALSE;

    if (!path || !path[0]) return;
    pipe_err[0] = '\0';
    if (!detach_pipe_apc(pipe_err, sizeof(pipe_err)))
        payload = pipe_err;
    len = (DWORD)strlen(payload);

    f = CreateFileA(path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED, NULL);
    if (f == INVALID_HANDLE_VALUE) return;
    ev = CreateEventA(NULL, TRUE, FALSE, NULL);
    if (!ev)
    {
        CloseHandle(f);
        DeleteFileA(path);
        return;
    }
    memset(&ov, 0, sizeof(ov));
    ov.hEvent = ev;
    wr = WriteFile(f, payload, len, &written, &ov);
    if (wr)
    {
        ok = GetOverlappedResult(f, &ov, &written, TRUE);
    }
    else if (GetLastError() == ERROR_IO_PENDING)
    {
        if (WaitForSingleObject(ev, WAIT_MS) == WAIT_OBJECT_0)
            ok = GetOverlappedResult(f, &ov, &written, TRUE);
    }
    CloseHandle(ev);
    CloseHandle(f);
    if (!ok || written != len) DeleteFileA(path);
}

static int child_detach(const char *path)
{
    DWORD slot;
    HANDLE th;

    if (strlen(path) >= sizeof(detach_path)) ExitProcess(90);
    strcpy(detach_path, path);

    slot = FlsAlloc(detach_fls_cb);
    if (slot == FLS_OUT_OF_INDEXES) ExitProcess(91);
    if (!FlsSetValue(slot, detach_path)) ExitProcess(92);

    busy_started = 0;
    th = CreateThread(NULL, 0, busy_worker, NULL, 0, NULL);
    if (!th) ExitProcess(93);
    CloseHandle(th);
    if (!wait_for_count(&busy_started, 1, WAIT_MS)) ExitProcess(94);

    ExitProcess(42);
}

static volatile LONG live_counter;
static volatile LONG live_stop;

static DWORD WINAPI live_worker(void *arg)
{
    DWORD t0 = GetTickCount();
    unsigned n = 0;

    (void)arg;
    while (!InterlockedCompareExchange(&live_stop, 0, 0))
    {
        InterlockedIncrement(&live_counter);
        if ((++n & 0xffffu) == 0 && (DWORD)(GetTickCount() - t0) >= CHILD_GUARD_MS)
            break;
    }
    return 0;
}

static DWORD WINAPI exit_thread_worker(void *arg)
{
    (void)arg;
    ExitThread(5);
}

static int child_threadexit(void)
{
    HANDLE lth, eth;
    DWORD tcode = 0, prev, t0;
    LONG c0, c1;
    CONTEXT ctx;
    int moved = 0;

    live_counter = 0;
    live_stop = 0;
    lth = CreateThread(NULL, 0, live_worker, NULL, 0, NULL);
    if (!lth) ExitProcess(10);
    if (!wait_for_count(&live_counter, 1, WAIT_MS)) ExitProcess(11);

    eth = CreateThread(NULL, 0, exit_thread_worker, NULL, 0, NULL);
    if (!eth) ExitProcess(12);
    if (WaitForSingleObject(eth, WAIT_MS) != WAIT_OBJECT_0) ExitProcess(13);
    if (!GetExitCodeThread(eth, &tcode) || tcode != 5) ExitProcess(14);
    CloseHandle(eth);

    prev = SuspendThread(lth);
    if (prev == (DWORD)-1) ExitProcess(15);

    memset(&ctx, 0, sizeof(ctx));
    ctx.ContextFlags = CONTEXT_CONTROL;
    if (!GetThreadContext(lth, &ctx))
    {
        ResumeThread(lth);
        ExitProcess(16);
    }

    c0 = InterlockedCompareExchange(&live_counter, 0, 0);
    Sleep(20);
    c1 = InterlockedCompareExchange(&live_counter, 0, 0);

    prev = ResumeThread(lth);
    if (prev == (DWORD)-1) ExitProcess(17);
    if (c1 != c0) ExitProcess(18);

    t0 = GetTickCount();
    while ((DWORD)(GetTickCount() - t0) < 2000)
    {
        if (InterlockedCompareExchange(&live_counter, 0, 0) != c1)
        {
            moved = 1;
            break;
        }
        Sleep(5);
    }
    if (!moved) ExitProcess(19);

    InterlockedExchange(&live_stop, 1);
    if (WaitForSingleObject(lth, WAIT_MS) != WAIT_OBJECT_0) ExitProcess(20);
    CloseHandle(lth);
    ExitProcess(0);
}

static int child_debugger(const char *ev_name)
{
    HANDLE ev;
    DWORD t0;
    volatile LONG spin = 0;
    unsigned n = 0;
    int i;

    ev = OpenEventA(EVENT_MODIFY_STATE, FALSE, ev_name);
    if (!ev) ExitProcess(90);

    busy_started = 0;
    for (i = 0; i < 2; i++)
    {
        HANDLE th = CreateThread(NULL, 0, busy_worker, NULL, 0, NULL);
        if (!th) ExitProcess(92);
        CloseHandle(th);
    }
    if (!wait_for_count(&busy_started, 2, WAIT_MS)) ExitProcess(93);

    SetEvent(ev);
    t0 = GetTickCount();
    for (;;)
    {
        spin++;
        if ((++n & 0xffffu) == 0 && (DWORD)(GetTickCount() - t0) >= CHILD_GUARD_MS)
            break;
    }
    CloseHandle(ev);
    ExitProcess(98);
}

static DWORD WINAPI suspend_worker(void *arg)
{
    struct suspend_shm *shm = (struct suspend_shm *)arg;
    DWORD t0 = GetTickCount();
    unsigned n = 0;

    while (!InterlockedCompareExchange(&shm->stop, 0, 0))
    {
        InterlockedIncrement(&shm->counter);
        if ((++n & 0xffffu) == 0 && (DWORD)(GetTickCount() - t0) >= CHILD_GUARD_MS)
            break;
    }
    return 0;
}

static int child_suspend(const char *shm_name, const char *ready_name, const char *quit_name)
{
    HANDLE map, ready, quit, th;
    struct suspend_shm *shm;
    DWORD tid = 0;

    map = OpenFileMappingA(FILE_MAP_WRITE, FALSE, shm_name);
    ready = OpenEventA(EVENT_MODIFY_STATE, FALSE, ready_name);
    quit = OpenEventA(SYNCHRONIZE, FALSE, quit_name);
    if (!map || !ready || !quit) ExitProcess(90);

    shm = (struct suspend_shm *)MapViewOfFile(map, FILE_MAP_WRITE, 0, 0, sizeof(*shm));
    if (!shm) ExitProcess(91);

    th = CreateThread(NULL, 0, suspend_worker, shm, 0, &tid);
    if (!th) ExitProcess(92);
    shm->worker_tid = tid;

    if (!wait_for_count(&shm->counter, 1, WAIT_MS)) ExitProcess(93);
    SetEvent(ready);

    WaitForSingleObject(quit, CHILD_GUARD_MS);
    InterlockedExchange(&shm->stop, 1);
    WaitForSingleObject(th, WAIT_MS);
    CloseHandle(th);
    UnmapViewOfFile(shm);
    CloseHandle(map);
    CloseHandle(ready);
    CloseHandle(quit);
    ExitProcess(0);
}

/* ---- parent helpers and cases ---- */

static char self_exe[MAX_PATH];

static int spawn_child(const char *args, DWORD flags, PROCESS_INFORMATION *pi)
{
    char cmd[MAX_PATH * 2 + 128];
    STARTUPINFOA si;

    memset(&si, 0, sizeof(si));
    si.cb = sizeof(si);
    memset(pi, 0, sizeof(*pi));
    snprintf(cmd, sizeof(cmd), "\"%s\" %s", self_exe, args);
    return CreateProcessA(NULL, cmd, NULL, NULL, FALSE, flags, NULL, NULL, &si, pi) != 0;
}

static void ensure_gone(HANDLE proc)
{
    if (WaitForSingleObject(proc, 0) != WAIT_OBJECT_0)
    {
        TerminateProcess(proc, 99);
        WaitForSingleObject(proc, WAIT_MS);
    }
}

static int report_case(const char *name, int ok, const char *detail)
{
    if (ok)
        printf("exitsignal %s ok\n", name);
    else
        printf("exitsignal %s FAIL %s\n", name, detail);
    fflush(stdout);
    return ok ? 1 : 0;
}

static int case_codes(void)
{
    static const DWORD want_codes[] = { 0u, 7u, 1627u, 0xC0000005u };
    char args[64], detail[128];
    int i;

    for (i = 0; i < (int)(sizeof(want_codes) / sizeof(want_codes[0])); i++)
    {
        PROCESS_INFORMATION pi;
        DWORD r, got = 0;

        snprintf(args, sizeof(args), "child_code 0x%lx", (unsigned long)want_codes[i]);
        if (!spawn_child(args, 0, &pi))
        {
            snprintf(detail, sizeof(detail), "CreateProcess error %lu for 0x%lx",
                     (unsigned long)GetLastError(), (unsigned long)want_codes[i]);
            return report_case("codes", 0, detail);
        }
        r = WaitForSingleObject(pi.hProcess, WAIT_MS);
        if (r != WAIT_OBJECT_0)
        {
            ensure_gone(pi.hProcess);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            snprintf(detail, sizeof(detail), "wait %lu for 0x%lx",
                     (unsigned long)r, (unsigned long)want_codes[i]);
            return report_case("codes", 0, detail);
        }
        if (!GetExitCodeProcess(pi.hProcess, &got) || got != want_codes[i])
        {
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            snprintf(detail, sizeof(detail), "got 0x%lx want 0x%lx",
                     (unsigned long)got, (unsigned long)want_codes[i]);
            return report_case("codes", 0, detail);
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    return report_case("codes", 1, "");
}

static int case_busy_common(const char *name, int do_suspend)
{
    char shm_name[64], ev_name[64], args[160], detail[160];
    HANDLE map = NULL, ev = NULL, wth = NULL;
    struct busy_shm *shm = NULL;
    PROCESS_INFORMATION pi;
    DWORD r, code = 0, pid = GetCurrentProcessId();
    int spawned = 0, ok = 0;

    detail[0] = '\0';
    snprintf(shm_name, sizeof(shm_name), "vmm-exitsignal-%lu-%s-shm", (unsigned long)pid, name);
    snprintf(ev_name, sizeof(ev_name), "vmm-exitsignal-%lu-%s-ev", (unsigned long)pid, name);

    map = CreateFileMappingA(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, sizeof(*shm), shm_name);
    if (!map)
    {
        snprintf(detail, sizeof(detail), "CreateFileMapping error %lu", (unsigned long)GetLastError());
        goto done;
    }
    shm = (struct busy_shm *)MapViewOfFile(map, FILE_MAP_ALL_ACCESS, 0, 0, sizeof(*shm));
    if (!shm)
    {
        snprintf(detail, sizeof(detail), "MapViewOfFile error %lu", (unsigned long)GetLastError());
        goto done;
    }
    memset(shm, 0, sizeof(*shm));

    ev = CreateEventA(NULL, TRUE, FALSE, ev_name);
    if (!ev)
    {
        snprintf(detail, sizeof(detail), "CreateEvent error %lu", (unsigned long)GetLastError());
        goto done;
    }

    snprintf(args, sizeof(args), "child_busy %s %s", shm_name, ev_name);
    if (!spawn_child(args, 0, &pi))
    {
        snprintf(detail, sizeof(detail), "CreateProcess error %lu", (unsigned long)GetLastError());
        goto done;
    }
    spawned = 1;

    r = WaitForSingleObject(ev, WAIT_MS);
    if (r != WAIT_OBJECT_0)
    {
        snprintf(detail, sizeof(detail), "ready wait %lu", (unsigned long)r);
        goto done;
    }

    wth = OpenThread(SYNCHRONIZE, FALSE, shm->worker_tid);
    if (!wth)
    {
        snprintf(detail, sizeof(detail), "OpenThread(%lu) error %lu",
                 (unsigned long)shm->worker_tid, (unsigned long)GetLastError());
        goto done;
    }

    if (do_suspend)
    {
        CONTEXT ctx;
        if (SuspendThread(pi.hThread) == (DWORD)-1)
        {
            snprintf(detail, sizeof(detail), "SuspendThread error %lu", (unsigned long)GetLastError());
            goto done;
        }
        memset(&ctx, 0, sizeof(ctx));
        ctx.ContextFlags = CONTEXT_CONTROL;
        if (!GetThreadContext(pi.hThread, &ctx))
        {
            snprintf(detail, sizeof(detail), "GetThreadContext error %lu", (unsigned long)GetLastError());
            goto done;
        }
    }

    if (!TerminateProcess(pi.hProcess, 0x1234))
    {
        snprintf(detail, sizeof(detail), "TerminateProcess error %lu", (unsigned long)GetLastError());
        goto done;
    }

    r = WaitForSingleObject(pi.hProcess, WAIT_MS);
    if (r != WAIT_OBJECT_0)
    {
        snprintf(detail, sizeof(detail), "process wait %lu", (unsigned long)r);
        goto done;
    }
    if (!GetExitCodeProcess(pi.hProcess, &code) || code != 0x1234)
    {
        snprintf(detail, sizeof(detail), "exit code 0x%lx want 0x1234", (unsigned long)code);
        goto done;
    }
    r = WaitForSingleObject(wth, WAIT_MS);
    if (r != WAIT_OBJECT_0)
    {
        snprintf(detail, sizeof(detail), "worker thread wait %lu", (unsigned long)r);
        goto done;
    }
    r = WaitForSingleObject(pi.hThread, WAIT_MS);
    if (r != WAIT_OBJECT_0)
    {
        snprintf(detail, sizeof(detail), "main thread wait %lu", (unsigned long)r);
        goto done;
    }
    ok = 1;

done:
    if (spawned)
    {
        ensure_gone(pi.hProcess);
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    if (wth) CloseHandle(wth);
    if (ev) CloseHandle(ev);
    if (shm) UnmapViewOfFile(shm);
    if (map) CloseHandle(map);
    return report_case(name, ok, detail);
}

static int case_self(void)
{
    PROCESS_INFORMATION pi;
    DWORD r, code = 0;
    char detail[128];

    if (!spawn_child("child_self", 0, &pi))
    {
        snprintf(detail, sizeof(detail), "CreateProcess error %lu", (unsigned long)GetLastError());
        return report_case("self", 0, detail);
    }
    r = WaitForSingleObject(pi.hProcess, WAIT_MS);
    if (r != WAIT_OBJECT_0)
    {
        ensure_gone(pi.hProcess);
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        snprintf(detail, sizeof(detail), "process wait %lu", (unsigned long)r);
        return report_case("self", 0, detail);
    }
    if (!GetExitCodeProcess(pi.hProcess, &code) || code != 0x2345)
    {
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        snprintf(detail, sizeof(detail), "exit code 0x%lx want 0x2345", (unsigned long)code);
        return report_case("self", 0, detail);
    }
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    return report_case("self", 1, "");
}

static int case_detach(void)
{
    char tmpdir[MAX_PATH], path[MAX_PATH], args[MAX_PATH + 32], buf[128], detail[192];
    PROCESS_INFORMATION pi;
    HANDLE f = INVALID_HANDLE_VALUE;
    DWORD r, code = 0, nread = 0;
    DWORD want_len = (DWORD)(sizeof(DETACH_PAYLOAD) - 1);
    int spawned = 0, ok = 0;

    detail[0] = '\0';
    r = GetTempPathA(sizeof(tmpdir), tmpdir);
    if (!r || r >= sizeof(tmpdir) - 40)
    {
        snprintf(detail, sizeof(detail), "GetTempPath error %lu", (unsigned long)GetLastError());
        return report_case("detach", 0, detail);
    }
    snprintf(path, sizeof(path), "%svmm-exitsignal-detach-%lu.tmp",
             tmpdir, (unsigned long)GetCurrentProcessId());
    DeleteFileA(path);

    snprintf(args, sizeof(args), "child_detach \"%s\"", path);
    if (!spawn_child(args, 0, &pi))
    {
        snprintf(detail, sizeof(detail), "CreateProcess error %lu", (unsigned long)GetLastError());
        goto done;
    }
    spawned = 1;

    r = WaitForSingleObject(pi.hProcess, WAIT_MS * 2);
    if (r != WAIT_OBJECT_0)
    {
        snprintf(detail, sizeof(detail), "process wait %lu", (unsigned long)r);
        goto done;
    }
    if (!GetExitCodeProcess(pi.hProcess, &code) || code != 42)
    {
        snprintf(detail, sizeof(detail), "exit code %lu want 42", (unsigned long)code);
        goto done;
    }

    f = CreateFileA(path, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL, NULL);
    if (f == INVALID_HANDLE_VALUE)
    {
        snprintf(detail, sizeof(detail), "open temp file error %lu", (unsigned long)GetLastError());
        goto done;
    }
    memset(buf, 0, sizeof(buf));
    if (!ReadFile(f, buf, sizeof(buf) - 1, &nread, NULL))
    {
        snprintf(detail, sizeof(detail), "ReadFile error %lu", (unsigned long)GetLastError());
        goto done;
    }
    if (nread != want_len || memcmp(buf, DETACH_PAYLOAD, want_len) != 0)
    {
        if (nread > 0)
            snprintf(detail, sizeof(detail), "content \"%.*s\" (len %lu want %lu)",
                     (int)nread, buf, (unsigned long)nread, (unsigned long)want_len);
        else
            snprintf(detail, sizeof(detail), "content len %lu want %lu",
                     (unsigned long)nread, (unsigned long)want_len);
        goto done;
    }
    ok = 1;

done:
    if (f != INVALID_HANDLE_VALUE) CloseHandle(f);
    if (spawned)
    {
        ensure_gone(pi.hProcess);
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    DeleteFileA(path);
    return report_case("detach", ok, detail);
}

static int case_threadexit(void)
{
    PROCESS_INFORMATION pi;
    DWORD r, code = 0;
    char detail[128];

    if (!spawn_child("child_threadexit", 0, &pi))
    {
        snprintf(detail, sizeof(detail), "CreateProcess error %lu", (unsigned long)GetLastError());
        return report_case("threadexit", 0, detail);
    }
    r = WaitForSingleObject(pi.hProcess, WAIT_MS);
    if (r != WAIT_OBJECT_0)
    {
        ensure_gone(pi.hProcess);
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        snprintf(detail, sizeof(detail), "process wait %lu", (unsigned long)r);
        return report_case("threadexit", 0, detail);
    }
    if (!GetExitCodeProcess(pi.hProcess, &code) || code != 0)
    {
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        snprintf(detail, sizeof(detail), "child step failed (code %lu)", (unsigned long)code);
        return report_case("threadexit", 0, detail);
    }
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    return report_case("threadexit", 1, "");
}

static DWORD debug_continue_status(const DEBUG_EVENT *de)
{
    if (de->dwDebugEventCode == EXCEPTION_DEBUG_EVENT)
    {
        DWORD ec = de->u.Exception.ExceptionRecord.ExceptionCode;
        if (ec != EXCEPTION_BREAKPOINT && ec != 0x4000001fu)
            return DBG_EXCEPTION_NOT_HANDLED;
    }
    return DBG_CONTINUE;
}

static void debug_close_event_handle(const DEBUG_EVENT *de)
{
    if (de->dwDebugEventCode == CREATE_PROCESS_DEBUG_EVENT && de->u.CreateProcessInfo.hFile)
        CloseHandle(de->u.CreateProcessInfo.hFile);
    else if (de->dwDebugEventCode == LOAD_DLL_DEBUG_EVENT && de->u.LoadDll.hFile)
        CloseHandle(de->u.LoadDll.hFile);
}

static int case_debugger(void)
{
    char ev_name[64], args[128], detail[160];
    HANDLE ev = NULL;
    PROCESS_INFORMATION pi;
    DEBUG_EVENT de;
    DWORD t0, elapsed, r, code = 0, exit_ev_code = 0;
    int spawned = 0, ready_seen = 0, got_exit = 0, ok = 0;

    detail[0] = '\0';
    snprintf(ev_name, sizeof(ev_name), "vmm-exitsignal-%lu-dbg-ev",
             (unsigned long)GetCurrentProcessId());
    ev = CreateEventA(NULL, TRUE, FALSE, ev_name);
    if (!ev)
    {
        snprintf(detail, sizeof(detail), "CreateEvent error %lu", (unsigned long)GetLastError());
        goto done;
    }

    snprintf(args, sizeof(args), "child_debugger %s", ev_name);
    if (!spawn_child(args, DEBUG_ONLY_THIS_PROCESS, &pi))
    {
        snprintf(detail, sizeof(detail), "CreateProcess error %lu", (unsigned long)GetLastError());
        goto done;
    }
    spawned = 1;

    t0 = GetTickCount();
    while (!ready_seen)
    {
        DWORD slice;
        if (WaitForSingleObject(ev, 0) == WAIT_OBJECT_0)
        {
            ready_seen = 1;
            break;
        }
        elapsed = (DWORD)(GetTickCount() - t0);
        if (elapsed >= WAIT_MS) break;
        slice = WAIT_MS - elapsed;
        if (slice > 50) slice = 50;
        if (WaitForDebugEvent(&de, slice))
        {
            debug_close_event_handle(&de);
            if (de.dwDebugEventCode == EXIT_PROCESS_DEBUG_EVENT)
            {
                exit_ev_code = de.u.ExitProcess.dwExitCode;
                got_exit = 1;
                ContinueDebugEvent(de.dwProcessId, de.dwThreadId, DBG_CONTINUE);
                break;
            }
            ContinueDebugEvent(de.dwProcessId, de.dwThreadId, debug_continue_status(&de));
        }
    }

    if (!ready_seen)
    {
        snprintf(detail, sizeof(detail), "ready not seen (got_exit=%d code=0x%lx)",
                 got_exit, (unsigned long)exit_ev_code);
        goto done;
    }

    if (!TerminateProcess(pi.hProcess, 0x3456))
    {
        snprintf(detail, sizeof(detail), "TerminateProcess error %lu", (unsigned long)GetLastError());
        goto done;
    }

    t0 = GetTickCount();
    while (!got_exit)
    {
        elapsed = (DWORD)(GetTickCount() - t0);
        if (elapsed >= WAIT_MS) break;
        if (WaitForDebugEvent(&de, WAIT_MS - elapsed))
        {
            debug_close_event_handle(&de);
            if (de.dwDebugEventCode == EXIT_PROCESS_DEBUG_EVENT)
            {
                exit_ev_code = de.u.ExitProcess.dwExitCode;
                got_exit = 1;
            }
            ContinueDebugEvent(de.dwProcessId, de.dwThreadId, debug_continue_status(&de));
        }
    }

    if (!got_exit)
    {
        snprintf(detail, sizeof(detail), "no EXIT_PROCESS_DEBUG_EVENT");
        goto done;
    }
    if (exit_ev_code != 0x3456)
    {
        snprintf(detail, sizeof(detail), "debug event code 0x%lx want 0x3456",
                 (unsigned long)exit_ev_code);
        goto done;
    }

    r = WaitForSingleObject(pi.hProcess, WAIT_MS);
    if (r != WAIT_OBJECT_0)
    {
        snprintf(detail, sizeof(detail), "process wait %lu", (unsigned long)r);
        goto done;
    }
    if (!GetExitCodeProcess(pi.hProcess, &code) || code != 0x3456)
    {
        snprintf(detail, sizeof(detail), "GetExitCodeProcess 0x%lx want 0x3456",
                 (unsigned long)code);
        goto done;
    }
    ok = 1;

done:
    if (spawned)
    {
        if (!got_exit)
        {
            TerminateProcess(pi.hProcess, 99);
            t0 = GetTickCount();
            while (!got_exit && (DWORD)(GetTickCount() - t0) < WAIT_MS)
            {
                if (WaitForDebugEvent(&de, 200))
                {
                    debug_close_event_handle(&de);
                    if (de.dwDebugEventCode == EXIT_PROCESS_DEBUG_EVENT) got_exit = 1;
                    ContinueDebugEvent(de.dwProcessId, de.dwThreadId, DBG_CONTINUE);
                }
            }
        }
        ensure_gone(pi.hProcess);
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    if (ev) CloseHandle(ev);
    return report_case("debugger", ok, detail);
}

static int case_suspend(void)
{
    char shm_name[64], ready_name[64], quit_name[64], args[240], detail[160];
    HANDLE map = NULL, ready = NULL, quit = NULL, wth = NULL;
    struct suspend_shm *shm = NULL;
    PROCESS_INFORMATION pi;
    DWORD r, code = 0, pid = GetCurrentProcessId();
    int spawned = 0, suspended = 0, ok = 0, i;

    detail[0] = '\0';
    snprintf(shm_name, sizeof(shm_name), "vmm-exitsignal-%lu-susp20-shm", (unsigned long)pid);
    snprintf(ready_name, sizeof(ready_name), "vmm-exitsignal-%lu-susp20-rdy", (unsigned long)pid);
    snprintf(quit_name, sizeof(quit_name), "vmm-exitsignal-%lu-susp20-quit", (unsigned long)pid);

    map = CreateFileMappingA(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, sizeof(*shm), shm_name);
    if (!map)
    {
        snprintf(detail, sizeof(detail), "CreateFileMapping error %lu", (unsigned long)GetLastError());
        goto done;
    }
    shm = (struct suspend_shm *)MapViewOfFile(map, FILE_MAP_ALL_ACCESS, 0, 0, sizeof(*shm));
    if (!shm)
    {
        snprintf(detail, sizeof(detail), "MapViewOfFile error %lu", (unsigned long)GetLastError());
        goto done;
    }
    memset(shm, 0, sizeof(*shm));

    ready = CreateEventA(NULL, TRUE, FALSE, ready_name);
    quit = CreateEventA(NULL, TRUE, FALSE, quit_name);
    if (!ready || !quit)
    {
        snprintf(detail, sizeof(detail), "CreateEvent error %lu", (unsigned long)GetLastError());
        goto done;
    }

    snprintf(args, sizeof(args), "child_suspend %s %s %s", shm_name, ready_name, quit_name);
    if (!spawn_child(args, 0, &pi))
    {
        snprintf(detail, sizeof(detail), "CreateProcess error %lu", (unsigned long)GetLastError());
        goto done;
    }
    spawned = 1;

    r = WaitForSingleObject(ready, WAIT_MS);
    if (r != WAIT_OBJECT_0)
    {
        snprintf(detail, sizeof(detail), "ready wait %lu", (unsigned long)r);
        goto done;
    }

    wth = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | SYNCHRONIZE,
                     FALSE, shm->worker_tid);
    if (!wth)
    {
        snprintf(detail, sizeof(detail), "OpenThread(%lu) error %lu",
                 (unsigned long)shm->worker_tid, (unsigned long)GetLastError());
        goto done;
    }

    for (i = 0; i < 20; i++)
    {
        CONTEXT ctx;
        LONG c0, c1;
        DWORD t0;
        int moved = 0;

        if (SuspendThread(wth) == (DWORD)-1)
        {
            snprintf(detail, sizeof(detail), "iter %d SuspendThread error %lu",
                     i, (unsigned long)GetLastError());
            goto done;
        }
        suspended = 1;

        memset(&ctx, 0, sizeof(ctx));
        ctx.ContextFlags = CONTEXT_CONTROL;
        if (!GetThreadContext(wth, &ctx))
        {
            snprintf(detail, sizeof(detail), "iter %d GetThreadContext error %lu",
                     i, (unsigned long)GetLastError());
            goto done;
        }

        c0 = InterlockedCompareExchange(&shm->counter, 0, 0);
        Sleep(5);
        c1 = InterlockedCompareExchange(&shm->counter, 0, 0);
        if (c1 != c0)
        {
            snprintf(detail, sizeof(detail), "iter %d counter moved while suspended (%ld -> %ld)",
                     i, (long)c0, (long)c1);
            goto done;
        }

        if (ResumeThread(wth) == (DWORD)-1)
        {
            snprintf(detail, sizeof(detail), "iter %d ResumeThread error %lu",
                     i, (unsigned long)GetLastError());
            goto done;
        }
        suspended = 0;

        Sleep(5);
        t0 = GetTickCount();
        for (;;)
        {
            if (InterlockedCompareExchange(&shm->counter, 0, 0) != c1)
            {
                moved = 1;
                break;
            }
            if ((DWORD)(GetTickCount() - t0) >= 2000) break;
            Sleep(5);
        }
        if (!moved)
        {
            snprintf(detail, sizeof(detail), "iter %d counter stuck after resume (%ld)",
                     i, (long)c1);
            goto done;
        }
    }

    SetEvent(quit);
    r = WaitForSingleObject(pi.hProcess, WAIT_MS);
    if (r != WAIT_OBJECT_0)
    {
        snprintf(detail, sizeof(detail), "normal exit wait %lu", (unsigned long)r);
        goto done;
    }
    if (!GetExitCodeProcess(pi.hProcess, &code) || code != 0)
    {
        snprintf(detail, sizeof(detail), "normal exit code %lu want 0", (unsigned long)code);
        goto done;
    }
    r = WaitForSingleObject(wth, WAIT_MS);
    if (r != WAIT_OBJECT_0)
    {
        snprintf(detail, sizeof(detail), "worker exit wait %lu", (unsigned long)r);
        goto done;
    }
    ok = 1;

done:
    if (suspended && wth) ResumeThread(wth);
    if (quit) SetEvent(quit);
    if (spawned)
    {
        if (WaitForSingleObject(pi.hProcess, ok ? 0 : 2000) != WAIT_OBJECT_0)
            ensure_gone(pi.hProcess);
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    if (wth) CloseHandle(wth);
    if (quit) CloseHandle(quit);
    if (ready) CloseHandle(ready);
    if (shm) UnmapViewOfFile(shm);
    if (map) CloseHandle(map);
    return report_case("suspend", ok, detail);
}

int main(int argc, char **argv)
{
    int cases = 0, ok = 0;

    if (argc >= 3 && !strcmp(argv[1], "child_code"))
        return child_code(argv[2]);
    if (argc >= 4 && !strcmp(argv[1], "child_busy"))
        return child_busy(argv[2], argv[3]);
    if (argc >= 2 && !strcmp(argv[1], "child_self"))
        return child_self();
    if (argc >= 3 && !strcmp(argv[1], "child_detach"))
        return child_detach(argv[2]);
    if (argc >= 2 && !strcmp(argv[1], "child_threadexit"))
        return child_threadexit();
    if (argc >= 3 && !strcmp(argv[1], "child_debugger"))
        return child_debugger(argv[2]);
    if (argc >= 5 && !strcmp(argv[1], "child_suspend"))
        return child_suspend(argv[2], argv[3], argv[4]);

    if (!GetModuleFileNameA(NULL, self_exe, sizeof(self_exe)))
    {
        printf("exitsignal setup FAIL GetModuleFileNameA error %lu\n",
               (unsigned long)GetLastError());
        printf("exitsignal cases 0 ok 0\n");
        fflush(stdout);
        return 1;
    }

    cases++; ok += case_codes();
    cases++; ok += case_busy_common("busy", 0);
    cases++; ok += case_busy_common("suspended", 1);
    cases++; ok += case_self();
    cases++; ok += case_detach();
    cases++; ok += case_threadexit();
    cases++; ok += case_debugger();
    cases++; ok += case_suspend();

    printf("exitsignal cases %d ok %d\n", cases, ok);
    fflush(stdout);
    return ok == cases ? 0 : 1;
}
