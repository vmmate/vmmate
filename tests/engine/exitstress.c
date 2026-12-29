/* Exit stress probe (engine patch 0068, early K6): a process whose threads sit in every kind of wait
 * (K3 local objects, server/msync objects, sleeps, alertable sleeps, an owned mutex) while others keep
 * calling ExitThread, then ExitProcess from the main thread. Before 0068 the SIGQUIT that ExitProcess
 * sends could land in a thread already inside pthread_exit: a recursive os_unfair_lock abort and a macOS
 * crash report.
 *
 *   exitstress.exe <runs>      parent: runs the child <runs> times, prints "exitstress runs N ok N
 *                              badcode N stuck N" (exit 0 when every child exited with 7 in time)
 *   exitstress.exe child <seed>
 *   VMMATE_EXITSTRESS_HOLD=<s>  keep a stuck child <s> seconds before terminating it (to attach a debugger)
 *   VMMATE_EXITSTRESS_MORE=<s>  keep waiting for a stuck child <s> more seconds, untouched, and report it
 *   "slow N" counts children that took over 2 s (each one is logged on stderr)
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static HANDLE local_ev, server_ev, mtx;
static volatile LONG stop;

static DWORD WINAPI wait_local(void *arg) { WaitForSingleObject(local_ev, INFINITE); return 0; }
static DWORD WINAPI wait_server(void *arg) { WaitForSingleObject(server_ev, INFINITE); return 0; }
static DWORD WINAPI wait_both(void *arg)
{
    HANDLE hs[2] = { local_ev, server_ev };
    WaitForMultipleObjects(2, hs, FALSE, INFINITE);
    return 0;
}
static DWORD WINAPI sleeper(void *arg) { for (;;) Sleep(1); return 0; }
static DWORD WINAPI alert_sleeper(void *arg) { for (;;) SleepEx(INFINITE, TRUE); return 0; }
static DWORD WINAPI owner(void *arg)
{
    WaitForSingleObject(mtx, INFINITE);
    WaitForSingleObject(local_ev, INFINITE);
    return 0;
}
static DWORD WINAPI exiter(void *arg)
{
    volatile int x = 0;
    int i, n = (int)(ULONG_PTR)arg;
    for (i = 0; i < n; i++) x += i;
    ExitThread(0);
}
/* keeps threads exiting until the process goes */
static DWORD WINAPI spawner(void *arg)
{
    unsigned s = (unsigned)(ULONG_PTR)arg;
    while (!stop)
    {
        HANDLE t;
        s = s * 1103515245 + 12345;
        t = CreateThread(NULL, 0, exiter, (void *)(ULONG_PTR)((s >> 16) % 2000), 0, NULL);
        if (t) CloseHandle(t);
    }
    return 0;
}

static int child(unsigned seed)
{
    static LPTHREAD_START_ROUTINE kinds[] = { wait_local, wait_server, wait_both, sleeper, alert_sleeper, owner };
    char name[64];
    int i;
    snprintf(name, sizeof(name), "vmm-exitstress-%lu-%u", GetCurrentProcessId(), seed);
    local_ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    server_ev = CreateEventA(NULL, TRUE, FALSE, name);
    mtx = CreateMutexW(NULL, FALSE, NULL);
    for (i = 0; i < 24; i++)
    {
        HANDLE t = CreateThread(NULL, 0, kinds[i % 6], NULL, 0, NULL);
        if (t) CloseHandle(t);
    }
    for (i = 0; i < 4; i++)
    {
        HANDLE t = CreateThread(NULL, 0, spawner, (void *)(ULONG_PTR)(seed + i), 0, NULL);
        if (t) CloseHandle(t);
    }
    Sleep(5 + seed % 40);
    ExitProcess(7);
}

int main(int argc, char **argv)
{
    char self[MAX_PATH], cmd[MAX_PATH + 64];
    int runs, i, ok = 0, badcode = 0, stuck = 0, slow = 0;
    if (argc > 2 && !strcmp(argv[1], "child")) return child((unsigned)atoi(argv[2]));
    runs = argc > 1 ? atoi(argv[1]) : 50;
    GetModuleFileNameA(NULL, self, sizeof(self));
    for (i = 0; i < runs; i++)
    {
        STARTUPINFOA si;
        PROCESS_INFORMATION pi;
        DWORD code = 0;
        memset(&si, 0, sizeof(si));
        si.cb = sizeof(si);
        snprintf(cmd, sizeof(cmd), "\"%s\" child %d", self, i);
        DWORD t0 = GetTickCount(), r;
        if (!CreateProcessA(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
        {
            badcode++;
            fprintf(stderr, "run %d: CreateProcess failed, error %lu\n", i, GetLastError());
            /* a failed CreateProcess can leave a suspended child behind that nobody can end: stop early rather
             * than fill the user's process limit (2026-11-01: 3,560 orphans after an msync fault) */
            if (badcode >= 10)
            {
                fprintf(stderr, "run %d: 10 failures, stopping\n", i);
                runs = i + 1;
                break;
            }
            continue;
        }
        r = WaitForSingleObject(pi.hProcess, 20000);
        if (r == WAIT_OBJECT_0 && GetTickCount() - t0 > 2000)
        {
            slow++;
            fprintf(stderr, "run %d: slow child, %lu ms\n", i, GetTickCount() - t0);
        }
        if (r != WAIT_OBJECT_0)
        {
            const char *hold = getenv("VMMATE_EXITSTRESS_HOLD");  /* seconds to keep a stuck child for a debugger */
            const char *more = getenv("VMMATE_EXITSTRESS_MORE");  /* seconds to keep waiting, untouched */
            stuck++;
            fprintf(stderr, "run %d: child still running after 20 s, terminating\n", i);
            if (more)
            {
                DWORD t0 = GetTickCount();
                DWORD r = WaitForSingleObject(pi.hProcess, atoi(more) * 1000);
                GetExitCodeProcess(pi.hProcess, &code);
                fprintf(stderr, "run %d: %s after %lu more ms, code %lu\n", i,
                        r == WAIT_OBJECT_0 ? "child ended by itself" : "child still running", GetTickCount() - t0, code);
                fflush(stderr);
            }
            if (hold)
            {
                fprintf(stderr, "run %d: holding stuck child pid %04lx for %s s\n", i, GetProcessId(pi.hProcess), hold);
                fflush(stderr);
                Sleep(atoi(hold) * 1000);
            }
            TerminateProcess(pi.hProcess, 99);
            if (WaitForSingleObject(pi.hProcess, 5000) != WAIT_OBJECT_0)
                fprintf(stderr, "run %d: child survived TerminateProcess\n", i);
        }
        else
        {
            GetExitCodeProcess(pi.hProcess, &code);
            if (code == 7) ok++; else { badcode++; fprintf(stderr, "run %d exit code %lu\n", i, code); }
        }
        CloseHandle(pi.hProcess);
        CloseHandle(pi.hThread);
    }
    {
        /* the lowest free handle value: a handle leaked per child makes it grow with the runs */
        HANDLE probe = CreateEventA(NULL, TRUE, FALSE, "vmm-exitstress-probe");  /* named: a server handle */
        unsigned long handles = (unsigned long)(ULONG_PTR)probe;
        CloseHandle(probe);
        printf("exitstress runs %d ok %d badcode %d stuck %d slow %d next_handle %#lx\n", runs, ok, badcode, stuck, slow, handles);
    }
    return ok == runs ? 0 : 1;
}
