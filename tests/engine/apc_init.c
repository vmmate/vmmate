/* Engine probe (x86 emulator lane, x86-emulator.md 10.21): system APCs that land while the
 * emulator's host runtime runs. Another process's NtMapViewOfSection into a process runs as a
 * system APC there, from the SIGUSR1 handler; the APC allocates. When the signal interrupted
 * the emulator's host-side runtime inside malloc (its process set-up, for one), the APC
 * re-entered malloc's lock: the child aborted (_os_unfair_lock_recursive_abort) and the
 * mapping process waited for the APC's result forever (found by the files lane's stress loop
 * of ntdll:virtual, k4-file-io.md).
 *
 * The parent starts children and maps a section into each while it starts up (its emulator's
 * process and thread set-up), then unmaps it, many times; a watchdog fails the run when a map
 * or unmap does not return in 20 s. Usage: apc_init.exe [children] (default 60).
 * Exit 0 when every child was mapped into and ended normally. */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <stdlib.h>

#if !defined(__x86_64__) && !defined(__i386__)
int main(void)
{
    printf("apc_init: not an x86 side\n");
    return 0;
}
#else
typedef NTSTATUS (WINAPI *map_fn)(HANDLE, HANDLE, PVOID *, ULONG_PTR, SIZE_T, PLARGE_INTEGER, PSIZE_T, DWORD,
                                  ULONG, ULONG);
typedef NTSTATUS (WINAPI *unmap_fn)(HANDLE, PVOID);

static volatile LONG progress;

static DWORD WINAPI watchdog(void *arg)
{
    LONG last = -1;
    for (;;)
    {
        Sleep(20000);
        if (progress == last)
        {
            printf("apc_init: a map or unmap into a starting child did not return (child %ld)\n", last);
            fflush(stdout);
            ExitProcess(2);
        }
        last = progress;
    }
    return 0;
}

int main(int argc, char **argv)
{
    HMODULE ntdll = GetModuleHandleA("ntdll.dll");
    map_fn map = (map_fn)GetProcAddress(ntdll, "NtMapViewOfSection");
    unmap_fn unmap = (unmap_fn)GetProcAddress(ntdll, "NtUnmapViewOfSection");
    int children = 60, bad = 0, total = 0;
    char cmd[MAX_PATH + 16];
    HANDLE section;

    if (argc > 1 && !strcmp(argv[1], "child"))
    {
        Sleep(30000);
        return 0;
    }
    if (argc > 1) children = atoi(argv[1]);
    section = CreateFileMappingA(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, 0x10000, NULL);
    CloseHandle(CreateThread(NULL, 0, watchdog, NULL, 0, NULL));
    GetModuleFileNameA(NULL, cmd, MAX_PATH);
    strcat(cmd, " child");
    for (int i = 0; i < children; i++)
    {
        STARTUPINFOA si = { sizeof(si) };
        PROCESS_INFORMATION pi;
        DWORD code = 0;
        int maps = 0;

        if (!CreateProcessA(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
        {
            printf("apc_init: CreateProcess failed %lu\n", GetLastError());
            return 1;
        }
        /* map and unmap while the child sets itself up (about the first 300 ms) */
        for (DWORD t0 = GetTickCount(); GetTickCount() - t0 < 300; maps++)
        {
            void *base = NULL;
            SIZE_T size = 0;
            NTSTATUS st = map(section, pi.hProcess, &base, 0, 0, NULL, &size, 2 /* ViewUnmap */, 0, PAGE_READWRITE);
            progress++;
            if (st) break;
            total++;
            unmap(pi.hProcess, base);
            progress++;
        }
        if (WaitForSingleObject(pi.hProcess, 0) == WAIT_OBJECT_0 && GetExitCodeProcess(pi.hProcess, &code))
        {
            if (bad < 5) printf("child %d ended early with %#lx after %d maps\n", i, code, maps);
            bad++;
        }
        TerminateProcess(pi.hProcess, 0);
        WaitForSingleObject(pi.hProcess, 10000);
        CloseHandle(pi.hProcess);
        CloseHandle(pi.hThread);
    }
    printf("apc_init: %d of %d children died (%d maps)\n", bad, children, total);
    /* (no map at all: nothing was tested) */
    return bad != 0 || !total;
}
#endif
