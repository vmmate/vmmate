/*
 * Engine probe `kapcinject` (K6f; docs/designs/k6-threads-signals.md §11). K6e
 * (engine patch arm64ec/0023) holds system APCs back from a thread whose SIGUSR1 interrupted host library code inside a
 * system call, and a thread suspended there takes none until it is resumed. Injectors and debuggers work on a
 * suspended target: CreateProcess(CREATE_SUSPENDED) or SuspendThread, then VirtualAllocEx / WriteProcessMemory /
 * VirtualProtectEx / DuplicateHandle / a mapped view / CreateRemoteThread, then ResumeThread. On Windows the
 * kernel does all of it without the target's threads; on Wine every one of these that is a system APC must still
 * be answered by the suspended target, or the injector waits forever for a target it would resume afterwards.
 *
 *   kapcinject.exe [seconds]   (default 15)
 *     A: a child created suspended: the remote calls above, a remote thread before its first instruction ran
 *        (it runs SetEvent on a handle duplicated in, once resumed), then ResumeThread
 *     B: a child whose only thread is busy in host-allocating system calls (directory listings, path
 *        conversions): for `seconds`, SuspendThread + GetThreadContext + the remote calls + CreateRemoteThread,
 *        ResumeThread, the remote thread's event
 *   "kapcinject ok: ..." (exit 0); "kapcinject FAIL ..." (exit 1); "kapcinject HANG ..." (exit 2: one call took
 *   more than 20 s; the child is terminated). Each remote call's worst latency is printed.
 *   kapcinject.exe child <ready-event>   (internal) the busy child
 *
 * Build: <mingw>-clang -O1 kapcinject.c -lntdll
 */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <stdlib.h>

NTSTATUS WINAPI NtQueryDirectoryFile(HANDLE, HANDLE, PIO_APC_ROUTINE, void *, IO_STATUS_BLOCK *, void *, ULONG,
                                     FILE_INFORMATION_CLASS, BOOLEAN, UNICODE_STRING *, BOOLEAN);
NTSTATUS WINAPI NtMapViewOfSection(HANDLE, HANDLE, void **, ULONG_PTR, SIZE_T, LARGE_INTEGER *, SIZE_T *, ULONG,
                                   ULONG, ULONG);
NTSTATUS WINAPI NtUnmapViewOfSection(HANDLE, void *);

enum { OP_ALLOC, OP_WRITE, OP_READ, OP_PROTECT, OP_QUERY, OP_DUP, OP_MAP, OP_UNMAP, OP_FREE, OP_THREAD, OP_COUNT };
static const char *op_names[OP_COUNT] = { "VirtualAllocEx", "WriteProcessMemory", "ReadProcessMemory",
                                          "VirtualProtectEx", "VirtualQueryEx", "DuplicateHandle", "MapView",
                                          "UnmapView", "VirtualFreeEx", "CreateRemoteThread" };
static double worst[OP_COUNT];
static volatile LONG current_op = -1;
static volatile LONGLONG op_start;
static PROCESS_INFORMATION pi;
static LARGE_INTEGER freq;
static HANDLE section;

static LONGLONG now(void)
{
    LARGE_INTEGER t;
    QueryPerformanceCounter(&t);
    return t.QuadPart;
}

static void end_child(void)
{
    if (pi.hProcess)
    {
        TerminateProcess(pi.hProcess, 99);
        WaitForSingleObject(pi.hProcess, 5000);
    }
}

static void fail(const char *phase, const char *what, DWORD err)
{
    printf("kapcinject FAIL %s: %s (error %lu)\n", phase, what, (unsigned long)err);
    end_child();
    fflush(stdout);
    ExitProcess(1);
}

/* no remote call may take 20 s: the target answers system APCs while suspended */
static DWORD WINAPI watchdog(void *arg)
{
    (void)arg;
    for (;;)
    {
        LONG op;
        Sleep(500);
        op = current_op;
        if (op >= 0 && (now() - op_start) > 20 * freq.QuadPart)
        {
            printf("kapcinject HANG: %s on a suspended target took more than 20 s\n", op_names[op]);
            end_child();
            fflush(stdout);
            ExitProcess(2);
        }
    }
}

static void begin(int op)
{
    op_start = now();
    current_op = op;
}

static void done(int op)
{
    double ms = (double)(now() - op_start) * 1000.0 / (double)freq.QuadPart;
    current_op = -1;
    if (ms > worst[op]) worst[op] = ms;
}

/* every remote call on a target whose threads are all suspended; returns the event the remote thread sets
 * (a handle in this process) or NULL when `remote_thread` is 0 */
static HANDLE inject(const char *phase, int remote_thread, HANDLE *thread_out)
{
    static const BYTE payload[64] = "vmmate kapcinject payload";
    BYTE back[64];
    SIZE_T n = 0, vsize = 0;
    DWORD old;
    MEMORY_BASIC_INFORMATION mbi;
    void *mem, *view = NULL;
    HANDLE ev = NULL, remote_ev = NULL;
    NTSTATUS st;

    begin(OP_ALLOC);
    mem = VirtualAllocEx(pi.hProcess, NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    done(OP_ALLOC);
    if (!mem) fail(phase, "VirtualAllocEx", GetLastError());
    begin(OP_WRITE);
    if (!WriteProcessMemory(pi.hProcess, mem, payload, sizeof(payload), &n) || n != sizeof(payload))
        fail(phase, "WriteProcessMemory", GetLastError());
    done(OP_WRITE);
    begin(OP_READ);
    if (!ReadProcessMemory(pi.hProcess, mem, back, sizeof(back), &n) || memcmp(back, payload, sizeof(back)))
        fail(phase, "ReadProcessMemory", GetLastError());
    done(OP_READ);
    begin(OP_PROTECT);
    if (!VirtualProtectEx(pi.hProcess, mem, 0x1000, PAGE_EXECUTE_READ, &old) || old != PAGE_READWRITE)
        fail(phase, "VirtualProtectEx", GetLastError());
    done(OP_PROTECT);
    begin(OP_QUERY);
    if (!VirtualQueryEx(pi.hProcess, mem, &mbi, sizeof(mbi)) || mbi.Protect != PAGE_EXECUTE_READ)
        fail(phase, "VirtualQueryEx", GetLastError());
    done(OP_QUERY);
    begin(OP_MAP);
    st = NtMapViewOfSection(section, pi.hProcess, &view, 0, 0, NULL, &vsize, 1 /* ViewShare */, 0, PAGE_READWRITE);
    done(OP_MAP);
    if (st) fail(phase, "NtMapViewOfSection", st);
    begin(OP_UNMAP);
    st = NtUnmapViewOfSection(pi.hProcess, view);
    done(OP_UNMAP);
    if (st) fail(phase, "NtUnmapViewOfSection", st);
    begin(OP_FREE);
    if (!VirtualFreeEx(pi.hProcess, mem, 0, MEM_RELEASE)) fail(phase, "VirtualFreeEx", GetLastError());
    done(OP_FREE);
    if (!remote_thread) return NULL;

    ev = CreateEventA(NULL, TRUE, FALSE, NULL);
    begin(OP_DUP);
    if (!DuplicateHandle(GetCurrentProcess(), ev, pi.hProcess, &remote_ev, EVENT_MODIFY_STATE, FALSE, 0))
        fail(phase, "DuplicateHandle", GetLastError());
    done(OP_DUP);
    begin(OP_THREAD);
    /* kernel32 is at the same address in a process of the same architecture */
    *thread_out = CreateRemoteThread(pi.hProcess, NULL, 0,
                                     (LPTHREAD_START_ROUTINE)GetProcAddress(GetModuleHandleA("kernel32.dll"),
                                                                            "SetEvent"),
                                     remote_ev, 0, NULL);
    done(OP_THREAD);
    if (!*thread_out) fail(phase, "CreateRemoteThread", GetLastError());
    return ev;
}

/* the remote thread may need the target's allocator, which a suspended thread can hold: wait after the resume */
static void remote_thread_ran(const char *phase, HANDLE ev, HANDLE th)
{
    if (WaitForSingleObject(ev, 15000)) fail(phase, "the remote thread did not run SetEvent", GetLastError());
    if (WaitForSingleObject(th, 15000)) fail(phase, "the remote thread did not end", GetLastError());
    CloseHandle(th);
    CloseHandle(ev);
}

/* child: its only thread lists system32 and converts paths in a loop (host allocations in every call) */
static int child(const char *ready_name)
{
    static BYTE buf[32 * 1024];
    char sys[MAX_PATH], path[MAX_PATH];
    HANDLE ready = OpenEventA(EVENT_MODIFY_STATE, FALSE, ready_name);
    unsigned int n = 0;

    GetSystemDirectoryA(sys, sizeof(sys));
    if (ready) SetEvent(ready);
    for (;;)
    {
        IO_STATUS_BLOCK io;
        BOOLEAN restart = TRUE;
        HANDLE h = CreateFileA(sys, FILE_LIST_DIRECTORY, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING,
                               FILE_FLAG_BACKUP_SEMANTICS, NULL);
        int i;
        if (h == INVALID_HANDLE_VALUE) return 3;
        while (!NtQueryDirectoryFile(h, NULL, NULL, NULL, &io, buf, sizeof(buf), FileNamesInformation, FALSE, NULL,
                                     restart))
            restart = FALSE;
        CloseHandle(h);
        for (i = 0; i < 32; i++)
        {
            snprintf(path, sizeof(path), "%s\\no-such-file-%u.dll", sys, n++);
            GetFileAttributesA(path);
        }
    }
}

int main(int argc, char **argv)
{
    char cmd[MAX_PATH + 64], self[MAX_PATH], ready_name[64];
    STARTUPINFOA si = { sizeof(si) };
    HANDLE ready, ev, th;
    DWORD secs = 15, rounds = 0, end;
    int i;

    if (argc >= 3 && !strcmp(argv[1], "child")) return child(argv[2]);
    if (argc >= 2) secs = atoi(argv[1]);
    setvbuf(stdout, NULL, _IONBF, 0);
    QueryPerformanceFrequency(&freq);
    CloseHandle(CreateThread(NULL, 0, watchdog, NULL, 0, NULL));
    section = CreateFileMappingA(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, 0x10000, NULL);
    if (!section) fail("setup", "CreateFileMapping", GetLastError());
    GetModuleFileNameA(NULL, self, sizeof(self));
    snprintf(ready_name, sizeof(ready_name), "kapcinject-ready-%lu", (unsigned long)GetCurrentProcessId());
    ready = CreateEventA(NULL, TRUE, FALSE, ready_name);

    /* A: created suspended, nothing of it has run yet */
    snprintf(cmd, sizeof(cmd), "\"%s\" child %s", self, ready_name);
    if (!CreateProcessA(self, cmd, NULL, NULL, FALSE, CREATE_SUSPENDED, NULL, NULL, &si, &pi))
        fail("A", "CreateProcess", GetLastError());
    ev = inject("A", 1, &th);
    if (WaitForSingleObject(ready, 0) != WAIT_TIMEOUT) fail("A", "the suspended child ran", 0);
    if (ResumeThread(pi.hThread) != 1) fail("A", "ResumeThread", GetLastError());
    remote_thread_ran("A", ev, th);
    if (WaitForSingleObject(ready, 30000)) fail("A", "the child did not start", GetLastError());
    printf("kapcinject A: created suspended: remote calls and an early remote thread ok\n");

    /* B: its only thread busy in host-allocating system calls, suspended at a random point each round */
    end = GetTickCount() + secs * 1000;
    while ((LONG)(GetTickCount() - end) < 0)
    {
        CONTEXT ctx;
        DWORD prev;
        if ((prev = SuspendThread(pi.hThread)) != 0) fail("B", "SuspendThread count", prev);
        memset(&ctx, 0, sizeof(ctx));
        ctx.ContextFlags = CONTEXT_CONTROL;
        if (!GetThreadContext(pi.hThread, &ctx)) fail("B", "GetThreadContext", GetLastError());
        ev = inject("B", 1, &th);
        if (ResumeThread(pi.hThread) != 1) fail("B", "ResumeThread", GetLastError());
        remote_thread_ran("B", ev, th);
        rounds++;
        Sleep(rounds % 7);
    }
    for (i = 0; i < OP_COUNT; i++) printf("  %-20s worst %.1f ms\n", op_names[i], worst[i]);
    TerminateProcess(pi.hProcess, 0);
    WaitForSingleObject(pi.hProcess, 5000);
    printf("kapcinject ok: A + %lu suspended-injection rounds in %lu s\n", (unsigned long)rounds,
           (unsigned long)secs);
    return 0;
}
