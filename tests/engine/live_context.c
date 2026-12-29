/* Engine probe (x86 emulator lane, x86-emulator.md 10.20): Get/SetThreadContext on a running
 * x86 thread without SuspendThread, as ntdll:exception test_set_live_context does. A thread
 * spins in x86 code; the main thread moves it with SetThreadContext to a `jmp $` at a target,
 * then at target + 4, ten times each, and GetThreadContext must report exactly that IP each
 * time (never the emulator's own code, a host pc in its code cache, or a native address). The
 * thread is then sent back to its loop, which ends. An argument sets the number of rounds
 * (a stress run).
 *
 * Exit 0 when every read was right and the thread ended (built for each PE side by
 * scripts/engine-probes.py as livectx; the native arm64 side only says it has nothing to do). */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

#if !defined(__x86_64__) && !defined(__i386__)
int main(void)
{
    printf("live_context: not an x86 side\n");
    return 0;
}
#else
#ifdef __x86_64__
#define IP(c) (c).Rip
#else
#define IP(c) (c).Eip
#endif

static volatile LONG stop;

static DWORD WINAPI sleeper(void *arg)
{
    for (;;) SleepEx(INFINITE, FALSE);
    return 0;
}

static DWORD WINAPI spinner(void *ev)
{
    SetEvent(ev);
    while (!stop)
        ;
    return 0;
}

int main(int argc, char **argv)
{
    static const unsigned char code[] = {0xeb, 0xfe, 0x90, 0x90, 0xeb, 0xfe};
    unsigned char *t = VirtualAlloc(NULL, 65536, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE);
    HANDLE ev = CreateEventW(NULL, TRUE, FALSE, NULL), th;
    CONTEXT c;
    ULONG_PTR old;
    int bad = 0, rounds = argc > 1 ? atoi(argv[1]) : 10;

    memcpy(t, code, sizeof(code));
    th = CreateThread(NULL, 65536, spinner, ev, 0, NULL);
    WaitForSingleObject(ev, 5000);
    memset(&c, 0, sizeof(c));
    c.ContextFlags = CONTEXT_ALL;
    if (!GetThreadContext(th, &c)) bad++;
    old = IP(c);
    for (int i = 0; i < rounds; i++)
    {
        for (int k = 0; k <= 4; k += 4)
        {
            IP(c) = (ULONG_PTR)t + k;
            if (!SetThreadContext(th, &c)) bad++;
            c.ContextFlags = CONTEXT_ALL;
            if (!GetThreadContext(th, &c)) bad++;
            if (IP(c) != (ULONG_PTR)t + k)
            {
                if (bad < 5) printf("round %d: IP %p, expected %p\n", i, (void *)IP(c), t + k);
                bad++;
            }
        }
    }
    stop = 1;
    c.ContextFlags = CONTEXT_ALL;
    IP(c) = old;
    if (!SetThreadContext(th, &c)) bad++;
    if (WaitForSingleObject(th, 5000)) { printf("live_context: the thread did not end\n"); bad++; }
    /* a thread suspended in native code (a wait: inside a system call) set to x64 code must
     * run that code emulated, and report it */
    th = CreateThread(NULL, 65536, sleeper, NULL, 0, NULL);
    Sleep(100);
    for (int i = 0; i < 5; i++)
    {
        SuspendThread(th);
        memset(&c, 0, sizeof(c));
        c.ContextFlags = CONTEXT_ALL;
        GetThreadContext(th, &c);
        if (i == 0) IP(c) = (ULONG_PTR)t;
        else IP(c) = (ULONG_PTR)t + 4 * (i & 1);
        SetThreadContext(th, &c);
        ResumeThread(th);
        Sleep(50);
        c.ContextFlags = CONTEXT_ALL;
        if (!GetThreadContext(th, &c)) bad++;
        if (IP(c) != (ULONG_PTR)t + 4 * (i & 1))
        {
            printf("native %d: IP %p, expected %p\n", i, (void *)IP(c), t + 4 * (i & 1));
            bad++;
        }
    }
    TerminateThread(th, 0);
    printf("live_context: %d wrong\n", bad);
    return bad != 0;
}
#endif
