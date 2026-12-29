/*
 * Engine probe `dirapc` (vmmate patch 0128). A directory listing of a directory the
 * process opened itself holds ntdll's dir_mutex (patch 0070's listing cache). A system APC delivered to that
 * thread by a suspend signal, here the parent mapping a view into the child (APC_MAP_VIEW, which closes its
 * section handle: NtClose -> vmm_dir_forget -> dir_mutex), used to deadlock the thread on its own mutex
 * (ntdll:virtual x86_64 hung that way under stress). NtClose and NtDuplicateObject now only try-lock it.
 *
 *   dirapc.exe [rounds]      the parent: a child lists its own directory in a loop while the parent maps and
 *                            unmaps a view into it `rounds` times (default 3000); "dirapc ok" (exit 0), or
 *                            "dirapc HANG" (exit 2) when a map does not come back within 60 s
 *   dirapc.exe child <dir> <name>   (internal) the lister
 *
 * The re-entry needs patch 0070's listing cache (off by default; switched on with VMMATE_NT_ON=file_inproc):
 * a directory the process opened itself, with the handle mirror and the file family on. In the default state,
 * or with VMMATE_NT_OFF=dir_cache / VMMATE_NT_FILE=0, the probe passes without exercising it.
 *
 * Build: <mingw>-clang -O1 dirapc.c -lntdll
 */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <stdlib.h>

#ifndef STATUS_NO_MORE_FILES
#define STATUS_NO_MORE_FILES ((NTSTATUS)0x80000006)
#endif

NTSTATUS WINAPI NtQueryDirectoryFile(HANDLE, HANDLE, PIO_APC_ROUTINE, void *, IO_STATUS_BLOCK *, void *, ULONG,
                                     FILE_INFORMATION_CLASS, BOOLEAN, UNICODE_STRING *, BOOLEAN);
NTSTATUS WINAPI NtMapViewOfSection(HANDLE, HANDLE, void **, ULONG_PTR, SIZE_T, LARGE_INTEGER *, SIZE_T *, ULONG,
                                   ULONG, ULONG);
NTSTATUS WINAPI NtUnmapViewOfSection(HANDLE, void *);

static volatile LONG mapped;
static PROCESS_INFORMATION pi;  /* the child: ended before any failure exit, never left hanging */
static char dir[MAX_PATH];

static void cleanup(void)
{
    char path[MAX_PATH];
    int i;
    for (i = 0; i < 400; i++)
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
        WaitForSingleObject(pi.hProcess, 5000);  /* its directory handle closed before the cleanup */
    }
    cleanup();
    fflush(stdout);
    ExitProcess(code);
}

static int child(const char *dir, const char *name)
{
    static BYTE buf[64 * 1024];
    char ev[80];
    HANDLE stop, ready;

    snprintf(ev, sizeof(ev), "%s-stop", name);
    stop = OpenEventA(SYNCHRONIZE, FALSE, ev);
    snprintf(ev, sizeof(ev), "%s-ready", name);
    ready = OpenEventA(EVENT_MODIFY_STATE, FALSE, ev);
    IO_STATUS_BLOCK io;
    BOOL first = TRUE;

    while (WaitForSingleObject(stop, 0) == WAIT_TIMEOUT)
    {
        HANDLE h = CreateFileA(dir, FILE_LIST_DIRECTORY, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING,
                               FILE_FLAG_BACKUP_SEMANTICS, NULL);
        BOOLEAN restart = TRUE;
        if (h == INVALID_HANDLE_VALUE) return 3;
        while (!NtQueryDirectoryFile(h, NULL, NULL, NULL, &io, buf, sizeof(buf), FileBothDirectoryInformation,
                                     FALSE, NULL, restart))
            restart = FALSE;
        CloseHandle(h);
        if (first) { SetEvent(ready); first = FALSE; }
    }
    return 0;
}

static DWORD WINAPI watchdog(void *arg)
{
    LONG last = -1;
    for (;;)
    {
        Sleep(60000);
        if (mapped == last)
        {
            printf("dirapc HANG after %ld maps\n", mapped);
            fail_exit(2);
        }
        last = mapped;
    }
    return 0;
}

int main(int argc, char **argv)
{
    char self[MAX_PATH], cmd[2 * MAX_PATH + 32], path[MAX_PATH], name[64];
    STARTUPINFOA si = { sizeof(si) };
    HANDLE stop, ready, section;
    LARGE_INTEGER size;
    int rounds = argc > 1 && strcmp(argv[1], "child") ? atoi(argv[1]) : 3000, i;
    DWORD code = 0;

    if (argc > 3 && !strcmp(argv[1], "child")) return child(argv[2], argv[3]);

    GetModuleFileNameA(NULL, self, sizeof(self));
    GetTempPathA(sizeof(dir), dir);
    snprintf(name, sizeof(name), "vmmate-dirapc-%lu", GetCurrentProcessId());
    lstrcatA(dir, name);
    CreateDirectoryA(dir, NULL);
    for (i = 0; i < 400; i++)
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
    snprintf(cmd, sizeof(cmd), "\"%s\" child \"%s\" %s", self, dir, name);
    if (!CreateProcessA(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
    {
        printf("dirapc FAIL CreateProcess %lu\n", GetLastError());
        pi.hProcess = NULL;
        fail_exit(1);
    }
    if (WaitForSingleObject(ready, 30000) != WAIT_OBJECT_0)
    {
        printf("dirapc FAIL child not ready\n");
        fail_exit(1);
    }
    size.QuadPart = 0x10000;
    section = CreateFileMappingA(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, 0x10000, NULL);
    CreateThread(NULL, 0, watchdog, NULL, 0, NULL);
    for (i = 0; i < rounds; i++)
    {
        void *base = NULL;
        SIZE_T view = 0;
        NTSTATUS st = NtMapViewOfSection(section, pi.hProcess, &base, 0, 0, NULL, &view, 1 /* ViewShare */, 0,
                                         PAGE_READWRITE);
        if (st)
        {
            printf("dirapc FAIL map %d: %lx\n", i, st);
            break;
        }
        NtUnmapViewOfSection(pi.hProcess, base);
        InterlockedIncrement(&mapped);
    }
    SetEvent(stop);
    if (WaitForSingleObject(pi.hProcess, 30000) != WAIT_OBJECT_0)
    {
        printf("dirapc HANG: the child did not stop\n");
        fail_exit(2);
    }
    GetExitCodeProcess(pi.hProcess, &code);
    if (i < rounds || code)
    {
        printf("dirapc FAIL rounds %d of %d, child exit %lu\n", i, rounds, code);
        fail_exit(1);
    }
    cleanup();
    printf("dirapc ok: %d maps into a listing child\n", rounds);
    return 0;
}
