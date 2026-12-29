/* A request from another process reaches a thread that answers it (engine patch arm64ec/0101). DuplicateHandle with
 * DUPLICATE_CLOSE_SOURCE makes a thread of the source process do the work, and its caller waits without a time limit.
 *
 *   procapc.exe <mode> <rounds>   one child process per round; a call that takes over 4 s counts as stuck
 * Must pass (stuck 0 bad 0):
 *   race: the child starts 300 threads meanwhile   held: it also has a thread created suspended
 *   only: that thread is its only one              newproc: the call comes while the child itself starts
 * For information, not covered by the patch:
 *   kill: the threads that answer are terminated   exit: the child ends itself
 *   speed: no child, the time to create and join <rounds> threads
 * Last line: "procapc total <mode> stuck N bad N of N"; bad = no answer, or the suspended thread ran too early.
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#define N 20000
struct sh
{
    volatile LONG ready, started, stop, made, kills;
    DWORD tid;
    HANDLE h[N];
};
static struct sh *S;
static HANDLE never;
static DWORD WINAPI idle(void *p)
{
    InterlockedIncrement(&S->started);
    WaitForSingleObject(never, INFINITE);
    return 0;
}
static struct sh *map(DWORD pid, HANDLE *m)
{
    char n[64];
    sprintf(n, "procapc-%lu", (unsigned long)pid);
    *m = CreateFileMappingA(INVALID_HANDLE_VALUE, 0, PAGE_READWRITE, 0, sizeof(struct sh), n);
    return MapViewOfFile(*m, FILE_MAP_ALL_ACCESS, 0, 0, 0);
}
static HANDLE mk(DWORD fl) { return CreateThread(0, 65536, idle, 0, fl | STACK_SIZE_PARAM_IS_A_RESERVATION, 0); }
struct gen
{
    HANDLE v[6];
};
static DWORD WINAPI reaper(void *p)
{
    struct gen *g = p, *n;
    int i;
    LARGE_INTEGER a, b, f;
    QueryPerformanceFrequency(&f);
    for (i = 0; i < 6; i++)
    {
        QueryPerformanceCounter(&a);
        do
            QueryPerformanceCounter(&b);
        while ((b.QuadPart - a.QuadPart) * 1000000 / f.QuadPart < 200 + (a.QuadPart * 7919) % 600);
        TerminateThread(g->v[i], 0);
        CloseHandle(g->v[i]);
        InterlockedIncrement(&S->kills);
    }
    if (S->stop)
        ExitProcess(0);
    n = VirtualAlloc(0, sizeof *n, MEM_COMMIT, PAGE_READWRITE);
    for (i = 0; i < 6; i++)
        n->v[i] = mk(0);
    CloseHandle(CreateThread(0, 65536, reaper, n, STACK_SIZE_PARAM_IS_A_RESERVATION, 0));
    VirtualFree(g, 0, MEM_RELEASE);
    return 0;
}
static int child(const char *m)
{
    int i;
    HANDLE x;
    S = map(GetCurrentProcessId(), &x);
    never = CreateEventA(0, 1, 0, 0);
    /* kill: mapping handles, not events: a thread killed while ntdll moves an event into the process leaves it half
     * moved */
    for (i = 0; i < N; i++)
        if (strcmp(m, "kill"))
            S->h[i] = CreateEventA(0, 1, 0, 0);
        else
            DuplicateHandle(GetCurrentProcess(), x, GetCurrentProcess(), (HANDLE *)&S->h[i], 0, 0,
                            DUPLICATE_SAME_ACCESS);
    if (!strcmp(m, "held") || !strcmp(m, "only"))
    {
        DWORD id;
        CreateThread(0, 0, idle, 0, CREATE_SUSPENDED, &id);
        S->tid = id;
        S->ready = 1;
        if (!strcmp(m, "only"))
            ExitThread(0);
    }
    else if (!strcmp(m, "kill"))
    {
        struct gen *g = VirtualAlloc(0, sizeof *g, MEM_COMMIT, PAGE_READWRITE);
        for (i = 0; i < 6; i++)
            g->v[i] = mk(0);
        CreateThread(0, 65536, reaper, g, STACK_SIZE_PARAM_IS_A_RESERVATION, 0);
        S->ready = 1;
        ExitThread(0);
    }
    else if (!strcmp(m, "exit"))
    {
        LARGE_INTEGER q;
        for (i = 0; i < 4; i++)
            mk(0);
        S->ready = 1;
        QueryPerformanceCounter(&q);
        Sleep(q.QuadPart % 25);
        ExitProcess(0);
    }
    else
    {
        S->ready = 1;
        for (i = 0; i < 300 && !S->stop; i++)
        {
            HANDLE t = mk(0);
            if (t)
                CloseHandle(t);
            S->made = i + 1;
            if (i % 8 == 7)
                Sleep(1);
        }
    }
    while (!S->stop)
        Sleep(20);
    return 0;
}
struct job
{
    HANDLE p;
    volatile LONG n, done, err;
    volatile LONG64 t0;
    int max;
    const char *m;
    HANDLE src;
    LONG calls, failed, twice, longest,
        kills; /* twice: failed with an invalid handle; longest call in us, kills during it */
};
static DWORD WINAPI duper(void *a)
{
    struct job *j = a;
    int i;
    HANDLE d;
    LARGE_INTEGER a0, b0, f0;
    QueryPerformanceFrequency(&f0);
    for (i = 0; i < j->max; i++)
    {
        LONG k0 = S->kills, us;
        QueryPerformanceCounter(&a0);
        j->t0 = GetTickCount64();
        d = 0;
        BOOL ok = DuplicateHandle(j->p, j->src ? j->src : S->h[i], GetCurrentProcess(), &d, 0, 0,
                                  DUPLICATE_CLOSE_SOURCE | DUPLICATE_SAME_ACCESS);
        DWORD e = GetLastError();
        j->t0 = 0;
        QueryPerformanceCounter(&b0);
        us = (LONG)((b0.QuadPart - a0.QuadPart) * 1000000 / f0.QuadPart);
        j->calls++;
        if (us > j->longest)
        {
            j->longest = us;
            j->kills = S->kills - k0;
        }
        if (!ok)
            j->failed++;
        if (!ok && e == ERROR_INVALID_HANDLE)
            j->twice++;
        if (ok)
        {
            CloseHandle(d);
            j->n++;
        }
        else
        {
            j->err = e;
            if (strcmp(j->m, "kill"))
                break;
        }
        if (!strcmp(j->m, "race") && S->made >= 300)
            break;
        if (!strcmp(j->m, "kill") && S->kills >= 150)
            break;
    }
    j->done = 1;
    return 0;
}
static DWORD WINAPI nop(void *p) { return 0; }
static void speed(int n)
{
    LARGE_INTEGER a, b, f;
    int i, k;
    QueryPerformanceFrequency(&f);
    for (k = 0; k < 7; k++)
    {
        QueryPerformanceCounter(&a);
        for (i = 0; i < n; i++)
        {
            HANDLE t = CreateThread(0, 65536, nop, 0, STACK_SIZE_PARAM_IS_A_RESERVATION, 0);
            WaitForSingleObject(t, INFINITE);
            CloseHandle(t);
        }
        QueryPerformanceCounter(&b);
        printf("procapc speed %.1f us per thread\n", (b.QuadPart - a.QuadPart) * 1e6 / f.QuadPart / n);
    }
}
int main(int c, char **v)
{
    int r, rounds, stuck = 0, bad = 0;
    char me[300], cl[400];
    if (c < 3)
        return 1;
    if (!strcmp(v[1], "child"))
        return child(v[2]);
    rounds = atoi(v[2]);
    if (!strcmp(v[1], "speed"))
    {
        speed(rounds);
        return 0;
    }
    GetModuleFileNameA(0, me, 300);
    for (r = 0; r < rounds; r++)
    {
        STARTUPINFOA si = {sizeof si};
        PROCESS_INFORMATION pi;
        struct job j = {0};
        int s = 0, b = 0;
        HANDLE mm, t1;
        const char *m = v[1];
        LONG before = 0;
        sprintf(cl, "\"%s\" child %s", me, !strcmp(m, "newproc") ? "race" : m);
        if (!CreateProcessA(me, cl, 0, 0, 0, CREATE_SUSPENDED, 0, 0, &si, &pi))
            return 9;
        S = map(pi.dwProcessId, &mm);
        j.p = pi.hProcess;
        j.m = m;
        j.max = N;
        if (!strcmp(m, "newproc"))
        {
            j.max = 1;
            DuplicateHandle(GetCurrentProcess(), mm, pi.hProcess, &j.src, 0, 0, DUPLICATE_SAME_ACCESS);
            t1 = CreateThread(0, 0, duper, &j, 0, 0);
            Sleep(r % 4);
            ResumeThread(pi.hThread);
        }
        else
        {
            ResumeThread(pi.hThread);
            while (!S->ready)
                Sleep(1);
            if (!strcmp(m, "held") || !strcmp(m, "only"))
                j.max = 1;
            if (!strcmp(m, "only"))
                WaitForSingleObject(pi.hThread, 5000);
            t1 = CreateThread(0, 0, duper, &j, 0, 0);
        }
        while (!j.done)
        {
            LONG64 t0 = j.t0;
            if (t0 && (LONG64)GetTickCount64() - t0 > 4000)
            {
                s = 1;
                break;
            }
            Sleep(2);
        }
        if (!s && (!strcmp(m, "held") || !strcmp(m, "only")))
        {
            HANDLE h = OpenThread(THREAD_ALL_ACCESS, 0, S->tid);
            DWORD k;
            Sleep(20);
            before = S->started;
            k = ResumeThread(h);
            for (int i = 0; i < 200 && !S->started; i++)
                Sleep(5);
            if (before || k != 1 || S->started != 1 || !j.n)
                b = 1;
            CloseHandle(h);
        }
        /* kill: the calls can start after the last kill, then one may be all there is */
        if (!s &&
            ((!j.n && strcmp(m, "exit") && (strcmp(m, "kill") || j.calls > 20)) || (!strcmp(m, "kill") && j.twice)))
            b = 1;
        if (s || b || r < 2)
            printf("procapc %s round %d %s dups %ld err %ld made %ld started %ld kills %ld child %s calls %ld failed "
                   "%ld twice %ld longest %ld us (%ld kills)\n",
                   m, r,
                   s   ? "STUCK"
                   : b ? "BAD"
                       : "ok",
                   (long)j.n, (long)j.err, (long)S->made, (long)S->started, (long)S->kills,
                   WaitForSingleObject(pi.hProcess, 0) == WAIT_TIMEOUT ? "alive" : "ended", (long)j.calls,
                   (long)j.failed, (long)j.twice, (long)j.longest, (long)j.kills);
        stuck += s;
        bad += b;
        S->stop = 1;
        TerminateProcess(pi.hProcess, 0);
        WaitForSingleObject(t1, 3000);
        CloseHandle(t1);
        UnmapViewOfFile(S);
        CloseHandle(mm);
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        fflush(stdout);
    }
    printf("procapc total %s stuck %d bad %d of %d\n", v[1], stuck, bad, rounds);
    return stuck || bad;
}
