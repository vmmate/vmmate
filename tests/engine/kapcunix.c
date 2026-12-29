/*
 * Engine probe `kapcunix` (K6h; docs/designs/k6-threads-signals.md §11.2). K6e (lane patch
 * 0001) defers system APCs when SIGUSR1 interrupted a thread inside host library code. A thread that is not
 * suspended then goes straight back to what it was doing, and that can be a long wait inside a unix library
 * (pthread_cond_wait in an audio or HID driver, a CFRunLoop, a Metal present, a socket poll) that never polls for
 * them: before K6h the APCs waited on that thread for the wait's end, and so did the other process's
 * VirtualAllocEx, VirtualQueryEx, MapViewOfSection or CreateRemoteThread (debuggers, overlays, injectors, CEF).
 * K6h: the deferring thread's process-wide system APCs go to another thread (server vmm_reroute_system_apcs), and
 * the walk defers only over lock-holding system libraries (a pthread_cond_wait in a trap runs them in place).
 *
 *   kapcunix.exe [seconds]   (default 10)
 *     a child whose first thread blocks for good and whose second thread makes short system calls (Sleep(1));
 *     for `seconds`, the remote calls (VirtualAllocEx, Write/ReadProcessMemory, VirtualProtectEx, VirtualQueryEx,
 *     a mapped view, VirtualFreeEx, DuplicateHandle, CreateRemoteThread that sets an event) into it
 *   Run with VMMATE_NT_KAPC=all (every SIGUSR1 inside a system call defers, and blocking waits do not poll), the
 *   first thread's wait is a unix library's that never comes back by itself; the server signals that thread first
 *   (the first of the process's threads that accepts a signal). Without the switch: Wine's in-place path.
 *   "kapcunix ok: ..." (exit 0); "kapcunix FAIL ..." (exit 1); "kapcunix HANG ..." (exit 2: one call took more
 *   than 10 s; the child is terminated). Each remote call's worst latency is printed.
 *   kapcunix.exe [seconds] midi
 *     K6i, a real unix-library wait: the child opens winmm's MIDI driver (mmdevapi -> winecoreaudio.drv), whose
 *     notify thread "mmdevapi_midi_notify" blocks in winecoreaudio.so's midi_notify_wait (pthread_cond_wait),
 *     and then ends its first thread, so the notify thread is the first one the server signals.
 *   Every remote call must finish within 1 s ("kapcunix FAIL: ... slow"; a SIGUSR1 that waited for the blocked
 *   thread would take until the wait's end).
 *   kapcunix.exe child <ready-event> [midi]   (internal) the child (exit 4: no MIDI notify thread)
 *   kapcunix.exe exitpark
 *     K6k, with VMMATE_NT_KAPC=all: a process-wide system APC left on a deferring thread
 *     (every thread of the child deferred it: the server keeps it on the last one, vmm_reroute_system_apcs) must
 *     not be dropped when that thread dies. The child's two threads block (no poll); a VirtualAllocEx into it is
 *     parked on its second thread, which the parent then terminates; the server requeues the APC to the first
 *     thread (patch 0090's dying-thread path), which runs it once woken. Before K6k the APC was dropped:
 *     VirtualAllocEx "succeeded" with NULL (an empty APC result). "kapcunix ok: exitpark ..." (exit 0).
 *   kapcunix.exe xchild <ready-event> <wake-event> <tid-mapping>   (internal) the exitpark child
 *
 * Build: <mingw>-clang -O1 kapcunix.c -lntdll -lwinmm
 */
#include <windows.h>
#include <winternl.h>
#include <tlhelp32.h>
#include <mmsystem.h>
#include <stdio.h>
#include <stdlib.h>

NTSTATUS WINAPI NtMapViewOfSection(HANDLE, HANDLE, void **, ULONG_PTR, SIZE_T, LARGE_INTEGER *, SIZE_T *, ULONG,
                                   ULONG, ULONG);
NTSTATUS WINAPI NtUnmapViewOfSection(HANDLE, void *);

enum { OP_ALLOC, OP_WRITE, OP_READ, OP_PROTECT, OP_QUERY, OP_DUP, OP_MAP, OP_UNMAP, OP_FREE, OP_THREAD, OP_RAN,
       OP_COUNT };
static const char *op_names[OP_COUNT] = { "VirtualAllocEx", "WriteProcessMemory", "ReadProcessMemory",
                                          "VirtualProtectEx", "VirtualQueryEx", "DuplicateHandle", "MapView",
                                          "UnmapView", "VirtualFreeEx", "CreateRemoteThread", "remote SetEvent" };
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

static void fail(const char *what, DWORD err)
{
    printf("kapcunix FAIL: %s (error %lu)\n", what, (unsigned long)err);
    end_child();
    fflush(stdout);
    ExitProcess(1);
}

/* no remote call may take 10 s: another thread of the target answers */
static DWORD WINAPI watchdog(void *arg)
{
    (void)arg;
    for (;;)
    {
        LONG op;
        Sleep(250);
        op = current_op;
        if (op >= 0 && (now() - op_start) > 10 * freq.QuadPart)
        {
            printf("kapcunix HANG: %s took more than 10 s (the target's first thread is blocked)\n", op_names[op]);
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

static void inject(void)
{
    static const BYTE payload[64] = "vmmate kapcunix payload";
    BYTE back[64];
    SIZE_T n = 0, vsize = 0;
    DWORD old;
    MEMORY_BASIC_INFORMATION mbi;
    void *mem, *view = NULL;
    HANDLE ev, remote_ev = NULL, th;
    NTSTATUS st;

    begin(OP_ALLOC);
    mem = VirtualAllocEx(pi.hProcess, NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    done(OP_ALLOC);
    if (!mem) fail("VirtualAllocEx", GetLastError());
    begin(OP_WRITE);
    if (!WriteProcessMemory(pi.hProcess, mem, payload, sizeof(payload), &n) || n != sizeof(payload))
        fail("WriteProcessMemory", GetLastError());
    done(OP_WRITE);
    begin(OP_READ);
    if (!ReadProcessMemory(pi.hProcess, mem, back, sizeof(back), &n) || memcmp(back, payload, sizeof(back)))
        fail("ReadProcessMemory", GetLastError());
    done(OP_READ);
    begin(OP_PROTECT);
    if (!VirtualProtectEx(pi.hProcess, mem, 0x1000, PAGE_READONLY, &old) || old != PAGE_READWRITE)
        fail("VirtualProtectEx", GetLastError());
    done(OP_PROTECT);
    begin(OP_QUERY);
    if (!VirtualQueryEx(pi.hProcess, mem, &mbi, sizeof(mbi)) || mbi.Protect != PAGE_READONLY)
        fail("VirtualQueryEx", GetLastError());
    done(OP_QUERY);
    begin(OP_MAP);
    st = NtMapViewOfSection(section, pi.hProcess, &view, 0, 0, NULL, &vsize, 1 /* ViewShare */, 0, PAGE_READWRITE);
    done(OP_MAP);
    if (st) fail("NtMapViewOfSection", st);
    begin(OP_UNMAP);
    st = NtUnmapViewOfSection(pi.hProcess, view);
    done(OP_UNMAP);
    if (st) fail("NtUnmapViewOfSection", st);
    begin(OP_FREE);
    if (!VirtualFreeEx(pi.hProcess, mem, 0, MEM_RELEASE)) fail("VirtualFreeEx", GetLastError());
    done(OP_FREE);

    ev = CreateEventA(NULL, TRUE, FALSE, NULL);
    begin(OP_DUP);
    if (!DuplicateHandle(GetCurrentProcess(), ev, pi.hProcess, &remote_ev, EVENT_MODIFY_STATE, FALSE, 0))
        fail("DuplicateHandle", GetLastError());
    done(OP_DUP);
    begin(OP_THREAD);
    /* kernel32 is at the same address in a process of the same architecture */
    th = CreateRemoteThread(pi.hProcess, NULL, 0,
                            (LPTHREAD_START_ROUTINE)GetProcAddress(GetModuleHandleA("kernel32.dll"), "SetEvent"),
                            remote_ev, 0, NULL);
    done(OP_THREAD);
    if (!th) fail("CreateRemoteThread", GetLastError());
    begin(OP_RAN);
    if (WaitForSingleObject(ev, 10000)) fail("the remote thread did not run SetEvent", GetLastError());
    if (WaitForSingleObject(th, 10000)) fail("the remote thread did not end", GetLastError());
    done(OP_RAN);
    CloseHandle(th);
    CloseHandle(ev);
}

static volatile LONG sleeps;

/* the child's second thread: short system calls, each one's end a safe point */
static DWORD WINAPI sleeper(void *arg)
{
    (void)arg;
    for (;;)
    {
        Sleep(1);
        InterlockedIncrement(&sleeps);
    }
}

/* K6i: is one of this process's threads mmdevapi's MIDI notify thread (blocked in winecoreaudio.so)? */
static BOOL has_midi_notify_thread(void)
{
    HRESULT (WINAPI *get_desc)(HANDLE, WCHAR **) =
        (void *)GetProcAddress(GetModuleHandleA("kernelbase.dll"), "GetThreadDescription");
    HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
    THREADENTRY32 te = { sizeof(te) };
    BOOL found = FALSE;

    if (!get_desc || snap == INVALID_HANDLE_VALUE) return FALSE;
    for (BOOL more = Thread32First(snap, &te); more && !found; more = Thread32Next(snap, &te))
    {
        HANDLE th;
        WCHAR *desc = NULL;
        if (te.th32OwnerProcessID != GetCurrentProcessId()) continue;
        if (!(th = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, FALSE, te.th32ThreadID))) continue;
        if (SUCCEEDED(get_desc(th, &desc)) && desc)
        {
            found = !lstrcmpW(desc, L"mmdevapi_midi_notify");
            LocalFree(desc);
        }
        CloseHandle(th);
    }
    CloseHandle(snap);
    return found;
}

/* child: the first thread blocks for good (with VMMATE_NT_KAPC=all: a wait that never polls, a unix library's
 * stand-in), the second sleeps 1 ms at a time. K6i midi: the MIDI driver's notify thread waits in
 * winecoreaudio.so instead and the first thread ends. */
static int child(const char *ready_name, BOOL midi)
{
    HANDLE ready = OpenEventA(EVENT_MODIFY_STATE, FALSE, ready_name);
    HANDLE never = CreateEventA(NULL, TRUE, FALSE, NULL);
    int i;

    if (midi)
    {
        midiOutGetNumDevs();  /* DRV_LOAD: midi_init, then the notify thread */
        for (i = 0; i < 100 && !has_midi_notify_thread(); i++) Sleep(10);
        if (i == 100) return 4;
    }
    CloseHandle(CreateThread(NULL, 0, sleeper, NULL, 0, NULL));
    while (!sleeps) Sleep(1);
    if (ready) SetEvent(ready);
    if (midi) ExitThread(0);  /* the notify thread is the process's first thread now */
    WaitForSingleObject(never, INFINITE);
    return 3;
}

/* K6k exitpark child: the second thread blocks for good (it is terminated), the first until <wake-event> */
static DWORD WINAPI parked(void *arg)
{
    WaitForSingleObject((HANDLE)arg, INFINITE);
    return 0;
}

static int xchild(const char *ready_name, const char *wake_name, const char *map_name)
{
    HANDLE ready = OpenEventA(EVENT_MODIFY_STATE, FALSE, ready_name);
    HANDLE wake = OpenEventA(SYNCHRONIZE, FALSE, wake_name);
    HANDLE map = OpenFileMappingA(FILE_MAP_WRITE, FALSE, map_name);
    HANDLE never = CreateEventA(NULL, TRUE, FALSE, NULL);
    volatile DWORD *tid = map ? MapViewOfFile(map, FILE_MAP_WRITE, 0, 0, 0) : NULL;
    DWORD id = 0;

    if (!ready || !wake || !tid) return 5;
    CloseHandle(CreateThread(NULL, 0, parked, never, 0, &id));
    *tid = id;
    SetEvent(ready);
    WaitForSingleObject(wake, INFINITE);  /* returning from it, the deferred APCs run (syscall exit) */
    WaitForSingleObject(never, 2000);
    return 0;
}

static void *exitpark_mem;
static volatile LONG exitpark_done;

static DWORD WINAPI exitpark_alloc(void *arg)
{
    (void)arg;
    exitpark_mem = VirtualAllocEx(pi.hProcess, NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    InterlockedExchange(&exitpark_done, 1);
    return 0;
}

static int exitpark(void)
{
    char cmd[MAX_PATH + 160], self[MAX_PATH], ready_name[64], wake_name[64], map_name[64];
    STARTUPINFOA si = { sizeof(si) };
    HANDLE ready, wake, map, xt, both[2];
    volatile DWORD *tid;
    MEMORY_BASIC_INFORMATION mbi;
    const char *mode = getenv("VMMATE_NT_KAPC");
    BOOL parked_seen;
    DWORD w;

    GetModuleFileNameA(NULL, self, sizeof(self));
    snprintf(ready_name, sizeof(ready_name), "kapcxp-ready-%lu", (unsigned long)GetCurrentProcessId());
    snprintf(wake_name, sizeof(wake_name), "kapcxp-wake-%lu", (unsigned long)GetCurrentProcessId());
    snprintf(map_name, sizeof(map_name), "kapcxp-tid-%lu", (unsigned long)GetCurrentProcessId());
    ready = CreateEventA(NULL, TRUE, FALSE, ready_name);
    wake = CreateEventA(NULL, TRUE, FALSE, wake_name);
    map = CreateFileMappingA(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, 0x1000, map_name);
    tid = map ? MapViewOfFile(map, FILE_MAP_READ, 0, 0, 0) : NULL;
    if (!ready || !wake || !tid) fail("exitpark set-up", GetLastError());
    snprintf(cmd, sizeof(cmd), "\"%s\" xchild %s %s %s", self, ready_name, wake_name, map_name);
    if (!CreateProcessA(self, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) fail("CreateProcess", GetLastError());
    both[0] = ready;
    both[1] = pi.hProcess;
    if (WaitForMultipleObjects(2, both, FALSE, 30000) != WAIT_OBJECT_0) fail("the exitpark child did not start", 0);
    Sleep(200);  /* both child threads in their waits */

    CloseHandle(CreateThread(NULL, 0, exitpark_alloc, NULL, 0, NULL));
    Sleep(700);
    parked_seen = !exitpark_done;  /* every child thread deferred it: parked on the second */
    if (!(xt = OpenThread(THREAD_TERMINATE | SYNCHRONIZE, FALSE, *tid)))
        fail("OpenThread (the second child thread)", GetLastError());
    if (!TerminateThread(xt, 0)) fail("TerminateThread", GetLastError());
    if (WaitForSingleObject(xt, 5000)) fail("the second child thread did not end", GetLastError());
    CloseHandle(xt);
    Sleep(300);
    if (exitpark_done && !exitpark_mem) fail("VirtualAllocEx dropped with the thread that held it (NULL)", 0);
    SetEvent(wake);
    for (w = 0; w < 1000 && !exitpark_done; w++) Sleep(10);
    if (!exitpark_done) fail("VirtualAllocEx did not finish after the first child thread woke", 0);
    if (!exitpark_mem) fail("VirtualAllocEx returned NULL", GetLastError());
    if (!VirtualQueryEx(pi.hProcess, exitpark_mem, &mbi, sizeof(mbi)) || mbi.State != MEM_COMMIT)
        fail("the remote allocation is not committed", GetLastError());
    TerminateProcess(pi.hProcess, 0);
    WaitForSingleObject(pi.hProcess, 5000);
    printf("kapcunix ok: exitpark (%s; VMMATE_NT_KAPC=%s)\n",
           parked_seen ? "parked on the terminated thread, requeued" : "not parked: it ran before the exit",
           mode ? mode : "unset");
    return 0;
}

int main(int argc, char **argv)
{
    char cmd[MAX_PATH + 64], self[MAX_PATH], ready_name[64];
    STARTUPINFOA si = { sizeof(si) };
    HANDLE ready;
    DWORD secs = 10, rounds = 0, end;
    const char *mode = getenv("VMMATE_NT_KAPC");
    BOOL midi = argc >= 3 && !strcmp(argv[2], "midi");
    int i;

    if (argc >= 3 && !strcmp(argv[1], "child")) return child(argv[2], argc >= 4 && !strcmp(argv[3], "midi"));
    if (argc >= 5 && !strcmp(argv[1], "xchild")) return xchild(argv[2], argv[3], argv[4]);
    setvbuf(stdout, NULL, _IONBF, 0);
    QueryPerformanceFrequency(&freq);
    CloseHandle(CreateThread(NULL, 0, watchdog, NULL, 0, NULL));
    if (argc >= 2 && !strcmp(argv[1], "exitpark")) return exitpark();
    if (argc >= 2) secs = atoi(argv[1]);
    section = CreateFileMappingA(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, 0x10000, NULL);
    if (!section) fail("CreateFileMapping", GetLastError());
    GetModuleFileNameA(NULL, self, sizeof(self));
    snprintf(ready_name, sizeof(ready_name), "kapcunix-ready-%lu", (unsigned long)GetCurrentProcessId());
    ready = CreateEventA(NULL, TRUE, FALSE, ready_name);
    snprintf(cmd, sizeof(cmd), "\"%s\" child %s%s", self, ready_name, midi ? " midi" : "");
    if (!CreateProcessA(self, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) fail("CreateProcess", GetLastError());
    {
        HANDLE both[2] = { ready, pi.hProcess };
        DWORD w = WaitForMultipleObjects(2, both, FALSE, 30000), code = 0;
        if (w == WAIT_OBJECT_0 + 1)
        {
            GetExitCodeProcess(pi.hProcess, &code);
            fail(code == 4 ? "no MIDI notify thread in the child (winmm/mmdevapi/winecoreaudio)" : "the child ended",
                 code);
        }
        if (w != WAIT_OBJECT_0) fail("the child did not start", GetLastError());
    }
    Sleep(100);  /* the first thread is in its wait */

    end = GetTickCount() + secs * 1000;
    while ((LONG)(GetTickCount() - end) < 0)
    {
        inject();
        rounds++;
        Sleep(rounds % 5);
    }
    for (i = 0; i < OP_COUNT; i++) printf("  %-20s worst %.1f ms\n", op_names[i], worst[i]);
    if (WaitForSingleObject(pi.hProcess, 0) == WAIT_OBJECT_0) fail("the child ended during the run", 0);
    for (i = 0; i < OP_COUNT; i++)
        if (worst[i] > 1000.0)
        {
            char what[96];
            snprintf(what, sizeof(what), "%s slow (%.0f ms > 1 s)", op_names[i], worst[i]);
            fail(what, 0);
        }
    TerminateProcess(pi.hProcess, 0);
    WaitForSingleObject(pi.hProcess, 5000);
    printf("kapcunix ok: %lu rounds in %lu s (VMMATE_NT_KAPC=%s%s)\n", (unsigned long)rounds, (unsigned long)secs,
           mode ? mode : "unset", midi ? ", MIDI notify thread" : "");
    return 0;
}
