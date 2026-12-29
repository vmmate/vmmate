/*
 * Engine probe `kapcstress` (K6e; docs/compat/mac-crashes-20261030.md #1/#2). A system APC (a view mapped in
 * by another process: APC_MAP_VIEW mallocs in get_mapping_info) reaches a busy thread through SIGUSR1, the
 * signal Wine also suspends threads with. Wine ran it inside the signal handler, on top of whatever the thread
 * was doing; a thread interrupted inside the host allocator (free() under NtClose, malloc() under
 * NtQueryDirectoryFile or a path conversion) re-entered the allocator's lock and macOS aborted the process
 * ("BUG IN CLIENT OF LIBPLATFORM: Trying to recursively lock an os_unfair_lock").
 *
 *   kapcstress.exe [seconds] [threads]   the parent (default 20 s, 3 threads): starts a child whose threads
 *                            (`threads` + its main thread) all stay busy in host-allocating system calls (no
 *                            thread waits, so every APC needs the signal), then for `seconds`:
 *                              - maps and unmaps a view into the child (APC_MAP_VIEW / APC_UNMAP_VIEW), from three
 *                                threads
 *                              - reserves, commits and frees memory in it (APC_VIRTUAL_ALLOC / _FREE)
 *                              - suspends a child thread, reads its context, queues another map while it
 *                                is suspended, resumes it
 *                            "kapcstress ok: ..." (exit 0); "kapcstress FAIL ..." (exit 1: the child died, an
 *                            APC call failed); "kapcstress HANG ..." (exit 2: no progress for 60 s)
 *   kapcstress.exe child <dir> <name> <threads>   (internal) the busy child
 *
 * Build: <mingw>-clang -O1 kapcstress.c -lntdll
 */
#include <windows.h>
#include <winternl.h>
#include <tlhelp32.h>
#include <stdio.h>
#include <stdlib.h>

NTSTATUS WINAPI NtQueryDirectoryFile(HANDLE, HANDLE, PIO_APC_ROUTINE, void *, IO_STATUS_BLOCK *, void *, ULONG,
                                     FILE_INFORMATION_CLASS, BOOLEAN, UNICODE_STRING *, BOOLEAN);
NTSTATUS WINAPI NtMapViewOfSection(HANDLE, HANDLE, void **, ULONG_PTR, SIZE_T, LARGE_INTEGER *, SIZE_T *, ULONG,
                                   ULONG, ULONG);
NTSTATUS WINAPI NtUnmapViewOfSection(HANDLE, void *);

#define NFILES 1500

static volatile LONG progress, stopping;
static PROCESS_INFORMATION pi;  /* the child: ended before any failure exit, never left hanging */
static char dir[MAX_PATH];
static HANDLE section;

static void cleanup(void)
{
    char path[MAX_PATH];
    int i;
    for (i = 0; i < NFILES; i++)
    {
        snprintf(path, sizeof(path), "%s\\file-%03d.txt", dir, i);
        DeleteFileA(path);
    }
    RemoveDirectoryA(dir);
}

static void fail_exit(int code)
{
    if (pi.hProcess)
    {
        TerminateProcess(pi.hProcess, 99);
        WaitForSingleObject(pi.hProcess, 5000);
    }
    cleanup();
    fflush(stdout);
    ExitProcess(code);
}

/* child: the main thread lists the directory, the others query and open files by path and close the handles:
 * each call allocates and frees host memory (the listing cache, the NT -> Unix path conversion) */
static const char *cdir;
static volatile LONG cstop;

static DWORD WINAPI busy(void *arg)
{
    char path[MAX_PATH];
    unsigned int n = (unsigned int)(ULONG_PTR)arg * 131;

    while (!cstop)
    {
        HANDLE h;
        int i;
        /* thread 1 changes the directory: the main thread's next listing reads it again (one host allocation
         * per name); listings share one mutex, so the other threads only convert paths */
        if ((ULONG_PTR)arg == 1)
        {
            snprintf(path, sizeof(path), "%s\\tmp-%u.txt", cdir, (unsigned int)(ULONG_PTR)arg);
            h = CreateFileA(path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_FLAG_DELETE_ON_CLOSE, NULL);
            if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
        }
        for (i = 0; i < 16; i++)
        {
            snprintf(path, sizeof(path), "%s\\file-%03u.txt", cdir, (n++ * 7) % NFILES);
            GetFileAttributesA(path);
            h = CreateFileA(path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                            OPEN_EXISTING, 0, NULL);
            if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
        }
    }
    return 0;
}

static int child(const char *d, const char *name, int threads)
{
    char ev[80];
    HANDLE stop, ready, th[8];
    int i;

    cdir = d;
    snprintf(ev, sizeof(ev), "%s-stop", name);
    stop = OpenEventA(SYNCHRONIZE, FALSE, ev);
    snprintf(ev, sizeof(ev), "%s-ready", name);
    ready = OpenEventA(EVENT_MODIFY_STATE, FALSE, ev);
    if (threads > 8) threads = 8;
    for (i = 0; i < threads; i++) th[i] = CreateThread(NULL, 0, busy, (void *)(ULONG_PTR)(i + 1), 0, NULL);
    SetEvent(ready);
    /* the main thread is busy too; it looks at the stop event only every few rounds (a zero-timeout
     * wait is a short interruptible wait, where the server could hand it the APCs outside a signal) */
    for (;;)
    {
        static BYTE buf[32 * 1024];
        IO_STATUS_BLOCK io;
        HANDLE h;
        BOOLEAN restart = TRUE;
        int k;
        for (k = 0; k < 20; k++)
        {
            h = CreateFileA(d, FILE_LIST_DIRECTORY, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING,
                            FILE_FLAG_BACKUP_SEMANTICS, NULL);
            if (h == INVALID_HANDLE_VALUE) return 3;
            restart = TRUE;
            while (!NtQueryDirectoryFile(h, NULL, NULL, NULL, &io, buf, sizeof(buf), FileNamesInformation,
                                         FALSE, NULL, restart))
                restart = FALSE;
            CloseHandle(h);
        }
        if (WaitForSingleObject(stop, 0) != WAIT_TIMEOUT) break;
    }
    cstop = 1;
    for (i = 0; i < threads; i++)
    {
        DWORD code = 0;
        WaitForSingleObject(th[i], INFINITE);
        GetExitCodeThread(th[i], &code);
        if (code) return code;
    }
    return 0;
}

static DWORD WINAPI watchdog(void *arg)
{
    LONG last = -1;
    int s;
    for (s = 1;; s++)
    {
        Sleep(1000);
        /* a child that died (the old engine's abort) leaves the APC callers waiting: report it at once */
        if (!stopping && WaitForSingleObject(pi.hProcess, 0) == WAIT_OBJECT_0)
        {
            DWORD code = 0;
            GetExitCodeProcess(pi.hProcess, &code);
            printf("kapcstress FAIL the child died (exit %lx) after %ld operations\n", code, progress);
            fail_exit(1);
        }
        if (s % 60) continue;
        if (progress == last)
        {
            printf("kapcstress HANG after %ld operations\n", progress);
            fail_exit(2);
        }
        last = progress;
    }
    return 0;
}

static int map_unmap(const char *what)
{
    void *base = NULL;
    SIZE_T view = 0;
    NTSTATUS st = NtMapViewOfSection(section, pi.hProcess, &base, 0, 0, NULL, &view, 1 /* ViewShare */, 0,
                                     PAGE_READWRITE);
    if (st)
    {
        printf("kapcstress FAIL map (%s): %lx\n", what, st);
        return 0;
    }
    NtUnmapViewOfSection(pi.hProcess, base);
    InterlockedIncrement(&progress);
    return 1;
}

/* more mappers in the parent: more system APCs per second reach the child */
static volatile LONG mstop, mfail;
static volatile LONG mmaps;

static DWORD WINAPI mapper(void *arg)
{
    while (!mstop)
    {
        if (!map_unmap("mapper"))
        {
            InterlockedIncrement(&mfail);
            break;
        }
        InterlockedIncrement(&mmaps);
    }
    return 0;
}

/* the child's thread ids (taken once; the busy threads live until the stop event) */
static DWORD tids[16];
static int ntids;

static void child_threads(void)
{
    HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
    THREADENTRY32 te = { sizeof(te) };
    if (snap == INVALID_HANDLE_VALUE) return;
    if (Thread32First(snap, &te))
        do
            if (te.th32OwnerProcessID == pi.dwProcessId && ntids < 16) tids[ntids++] = te.th32ThreadID;
        while (Thread32Next(snap, &te));
    CloseHandle(snap);
}

int main(int argc, char **argv)
{
    char self[MAX_PATH], cmd[2 * MAX_PATH + 48], path[MAX_PATH], name[64];
    STARTUPINFOA si = { sizeof(si) };
    HANDLE stop, ready, mappers[2];
    int secs = argc > 1 && strcmp(argv[1], "child") ? atoi(argv[1]) : 20;
    int threads = argc > 2 && strcmp(argv[1], "child") ? atoi(argv[2]) : 3, i;
    long maps = 0, allocs = 0, suspends = 0, ctx_fail = 0;
    DWORD code = 0, end;

    if (argc > 4 && !strcmp(argv[1], "child")) return child(argv[2], argv[3], atoi(argv[4]));
    if (secs <= 0) secs = 20;

    GetModuleFileNameA(NULL, self, sizeof(self));
    GetTempPathA(sizeof(dir), dir);
    snprintf(name, sizeof(name), "vmmate-kapc-%lu", GetCurrentProcessId());
    lstrcatA(dir, name);
    CreateDirectoryA(dir, NULL);
    for (i = 0; i < NFILES; i++)
    {
        HANDLE f;
        snprintf(path, sizeof(path), "%s\\file-%03d.txt", dir, i);
        f = CreateFileA(path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
        if (f != INVALID_HANDLE_VALUE) CloseHandle(f);
    }
    snprintf(path, sizeof(path), "%s-stop", name);
    stop = CreateEventA(NULL, TRUE, FALSE, path);
    snprintf(path, sizeof(path), "%s-ready", name);
    ready = CreateEventA(NULL, TRUE, FALSE, path);
    snprintf(cmd, sizeof(cmd), "\"%s\" child \"%s\" %s %d", self, dir, name, threads);
    if (!CreateProcessA(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
    {
        printf("kapcstress FAIL CreateProcess %lu\n", GetLastError());
        pi.hProcess = NULL;
        fail_exit(1);
    }
    if (WaitForSingleObject(ready, 30000) != WAIT_OBJECT_0)
    {
        printf("kapcstress FAIL child not ready\n");
        fail_exit(1);
    }
    child_threads();
    section = CreateFileMappingA(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, 0x10000, NULL);
    CreateThread(NULL, 0, watchdog, NULL, 0, NULL);
    mappers[0] = CreateThread(NULL, 0, mapper, NULL, 0, NULL);
    mappers[1] = CreateThread(NULL, 0, mapper, NULL, 0, NULL);
    end = GetTickCount() + secs * 1000;
    for (i = 0; (LONG)(GetTickCount() - end) < 0; i++)
    {
        void *p = NULL;

        if (WaitForSingleObject(pi.hProcess, 0) == WAIT_OBJECT_0)
        {
            GetExitCodeProcess(pi.hProcess, &code);
            printf("kapcstress FAIL the child died (exit %lx) after %ld maps, %ld allocs, %ld suspends\n", code,
                   maps, allocs, suspends);
            pi.hProcess = NULL;
            fail_exit(1);
        }
        if (!map_unmap("plain")) fail_exit(1);
        maps++;
        if (i % 4 == 0)
        {
            p = VirtualAllocEx(pi.hProcess, NULL, 0x20000, MEM_RESERVE, PAGE_NOACCESS);
            if (!p || !VirtualAllocEx(pi.hProcess, p, 0x4000, MEM_COMMIT, PAGE_READWRITE) ||
                !VirtualFreeEx(pi.hProcess, p, 0, MEM_RELEASE))
            {
                printf("kapcstress FAIL VirtualAllocEx/FreeEx %lu\n", GetLastError());
                fail_exit(1);
            }
            allocs++;
            InterlockedIncrement(&progress);
        }
        if (i % 8 == 0 && ntids)
        {
            HANDLE t = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT, FALSE, tids[(i / 8) % ntids]);
            if (t)
            {
                CONTEXT ctx;
                if (SuspendThread(t) != (DWORD)-1)
                {
                    ctx.ContextFlags = CONTEXT_CONTROL | CONTEXT_INTEGER;
                    if (!GetThreadContext(t, &ctx)) ctx_fail++;
                    /* a system APC while one of the child's threads is suspended */
                    if (!map_unmap("suspended")) { ResumeThread(t); fail_exit(1); }
                    ResumeThread(t);
                    suspends++;
                }
                CloseHandle(t);
            }
        }
    }
    mstop = 1;
    WaitForMultipleObjects(2, mappers, TRUE, INFINITE);  /* the watchdog covers a mapper that never returns */
    if (mfail) fail_exit(1);
    maps += mmaps;
    stopping = 1;
    SetEvent(stop);
    if (WaitForSingleObject(pi.hProcess, 30000) != WAIT_OBJECT_0)
    {
        printf("kapcstress HANG: the child did not stop\n");
        fail_exit(2);
    }
    GetExitCodeProcess(pi.hProcess, &code);
    if (code || ctx_fail)
    {
        printf("kapcstress FAIL child exit %lx, %ld GetThreadContext failures\n", code, ctx_fail);
        fail_exit(1);
    }
    cleanup();
    printf("kapcstress ok: %ld maps, %ld remote allocs, %ld suspends over %d s into a busy child (%d busy threads, %d listed)\n",
           maps, allocs, suspends, secs, threads + 1, ntids);
    return 0;
}
