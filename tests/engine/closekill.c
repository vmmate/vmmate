/* A busy process ended from outside (engine patch arm64ec/0100): every thread gets SIGQUIT wherever it is,
 * also in the middle of a host malloc. Its exit then ran pthread_exit from the signal handler, whose
 * clean-up took the allocator's lock again: macOS aborted the process ("Trying to recursively lock an
 * os_unfair_lock") and left a crash record (Chrome's page processes).
 *
 *   closekill.exe <runs> [kill|self|exit] [kind]  parent: starts a child <runs> times and ends it after 5-200 ms:
 *                                           kill = TerminateProcess from the parent, self = the child's own
 *                                           TerminateProcess, exit = ExitProcess
 *   closekill.exe child <n> <mode> <ms> <kind>
 * kind: six threads of that number in kinds[] and two of churn, which keeps the process ending for longer
 * (default: one of each)
 * Build with -lgdi32. Prints "closekill <mode> runs N ok N badcode N stuck N" and one "ended <n> <FILETIME>" line per child, for
 * comparison with the host processes' end. The crash records are counted outside.
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* new code all the time: the emulator translates and allocates */
static DWORD WINAPI maker(void *arg)
{
    unsigned n = (unsigned)(ULONG_PTR)arg;
    for (;;)
    {
        unsigned char *p = VirtualAlloc(NULL, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
        int i;
        if (!p) return 2;
        for (i = 0; i < 256; i++)
        {
            unsigned char *f = p + i * 256;
#if defined(__x86_64__) || defined(__i386__)
            f[0] = 0xb8; memcpy(f + 1, &n, 4);  /* mov eax, n */
            f[5] = 0xc3;
#else
            unsigned code[2] = { 0x52800000 | (n & 0xffff) << 5, 0xd65f03c0 };  /* mov w0, n; ret */
            memcpy(f, code, sizeof(code));
#endif
            FlushInstructionCache(GetCurrentProcess(), f, 16);
            ((int (*)(void))f)();
            n++;
        }
        VirtualFree(p, 0, MEM_RELEASE);
    }
}

static DWORD WINAPI nothing(void *arg) { return 0; }
static DWORD WINAPI churn(void *arg)
{
    for (;;)
    {
        HANDLE t = CreateThread(NULL, 0, nothing, NULL, 0, NULL);
        if (t) { WaitForSingleObject(t, INFINITE); CloseHandle(t); }
    }
}

static DWORD WINAPI files(void *arg)
{
    WIN32_FIND_DATAA d;
    for (;;)
    {
        HANDLE h = FindFirstFileA("C:\\windows\\system32\\*", &d);
        if (h != INVALID_HANDLE_VALUE) { while (FindNextFileA(h, &d)) {} FindClose(h); }
    }
}

/* the same code changed and run again and again, as a JavaScript engine does */
static DWORD WINAPI patcher(void *arg)
{
    unsigned char *p = VirtualAlloc(NULL, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
    unsigned n = 0, i;
    DWORD old;
    if (!p) return 2;
    for (;;)
    {
        VirtualProtect(p, 65536, PAGE_READWRITE, &old);
        for (i = 0; i < 64; i++, n++)
        {
            unsigned char *f = p + i * 1024;
#if defined(__x86_64__) || defined(__i386__)
            f[0] = 0xb8; memcpy(f + 1, &n, 4);
            f[5] = 0xc3;
#else
            unsigned code[2] = { 0x52800000 | (n & 0xffff) << 5, 0xd65f03c0 };
            memcpy(f, code, sizeof(code));
#endif
        }
        VirtualProtect(p, 65536, PAGE_EXECUTE_READ, &old);
        FlushInstructionCache(GetCurrentProcess(), p, 65536);
        for (i = 0; i < 64; i++) ((int (*)(void))(p + i * 1024))();
    }
}

/* file names: translated and looked up on the host */
static DWORD WINAPI opener(void *arg)
{
    for (;;)
    {
        HANDLE h = CreateFileA("C:\\windows\\system32\\kernel32.dll", GENERIC_READ, 7, NULL, OPEN_EXISTING, 0, NULL);
        if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
        GetFileAttributesA("C:\\windows\\system32\\no such file.dll");
    }
}

/* 4 KiB of host memory taken and given back each time: most kills land in the host's malloc or free */
static DWORD WINAPI bitmaps(void *arg)
{
    for (;;) DeleteObject(CreateBitmap(32, 32, 1, 32, NULL));
}

static DWORD WINAPI sleeper(void *arg) { for (;;) Sleep(1); }

static int child(const char *mode, unsigned ms, int kind)
{
    static LPTHREAD_START_ROUTINE kinds[] = { maker, patcher, files, opener, churn, bitmaps, bitmaps, sleeper };
    unsigned i;
    for (i = 0; i < 8; i++) CloseHandle(CreateThread(NULL, 0, kinds[kind < 0 ? i : i < 2 ? 4 : (unsigned)kind], (void *)(ULONG_PTR)(i << 12), 0, NULL));
    if (!strcmp(mode, "kill")) Sleep(INFINITE);
    Sleep(ms);
    if (!strcmp(mode, "self")) TerminateProcess(GetCurrentProcess(), 7);
    ExitProcess(7);
}

int main(int argc, char **argv)
{
    unsigned runs, i, ok = 0, bad = 0, stuck = 0, r = 12345;
    const char *mode = argc > 2 ? argv[2] : "kill";
    int kind = argc > 3 ? atoi(argv[3]) : -1;
    char self[MAX_PATH], cmd[MAX_PATH + 64];

    if (argc > 5 && !strcmp(argv[1], "child")) return child(argv[3], atoi(argv[4]), atoi(argv[5]));
    runs = argc > 1 ? atoi(argv[1]) : 300;
    GetModuleFileNameA(NULL, self, sizeof(self));
    for (i = 0; i < runs; i++)
    {
        STARTUPINFOA si = { sizeof(si) };
        PROCESS_INFORMATION pi;
        FILETIME now;
        DWORD code = 0;
        unsigned ms;

        r = r * 1103515245 + 12345;
        ms = 5 + (r >> 16) % 196;
        snprintf(cmd, sizeof(cmd), "\"%s\" child %u %s %u %d", self, i, mode, ms, kind);
        if (!CreateProcessA(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) return 9;
        CloseHandle(pi.hThread);
        if (!strcmp(mode, "kill"))
        {
            Sleep(60 + ms);  /* (its start-up) */
            GetSystemTimeAsFileTime(&now);
            TerminateProcess(pi.hProcess, 7);
        }
        if (WaitForSingleObject(pi.hProcess, 20000)) { stuck++; TerminateProcess(pi.hProcess, 3); }
        else if (GetExitCodeProcess(pi.hProcess, &code) && code == 7) ok++;
        else { bad++; printf("child %u code %08lx\n", i, code); }
        if (strcmp(mode, "kill")) GetSystemTimeAsFileTime(&now);
        printf("ended %u %llu\n", i, (unsigned long long)now.dwHighDateTime << 32 | now.dwLowDateTime);
        CloseHandle(pi.hProcess);
    }
    printf("closekill %s runs %u ok %u badcode %u stuck %u\n", mode, runs, ok, bad, stuck);
    fflush(stdout);
    return bad || stuck;
}
