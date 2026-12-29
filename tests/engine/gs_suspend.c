/* Engine probe (patch 0006): Suspend/GetThreadContext/SetThreadContext/Resume a thread that
 * spins in PE code reading %gs:0x8, 200 times. In "%gs = TEB" mode the suspended thread's
 * signal handler must switch %gs back to the TSD before any Unix code runs (a regression here
 * hangs GetThreadContext), and %gs:0x8 must be the StackBase on every iteration.
 *
 * Usage: gs_suspend.exe [dll-to-load-first]   (pass the msys-2.0.dll stand-in to enable the mode)
 *   Exit 0 if all 200 cycles completed and, in that mode, %gs:0x8 never disagreed. */
#include <windows.h>
#include <stdio.h>

static volatile LONG64 spins, bad;
static int gs_mode;

static DWORD WINAPI spinner(void *arg)
{
    NT_TIB *tib;
    __asm__ volatile("mov %%gs:0x30,%0" : "=r"(tib));
    for (;;)
    {
        void *v;
        __asm__ volatile("mov %%gs:0x8,%0" : "=r"(v));
        if (gs_mode && v != tib->StackBase) bad++;
        spins++;
    }
    return 0;
}

int main(int argc, char **argv)
{
    HANDLE h;
    CONTEXT ctx;
    int i, ok = 0;

    if (argc > 1)
    {
        if (!LoadLibraryA(argv[1])) { printf("LoadLibrary failed %lu\n", GetLastError()); return 2; }
        gs_mode = 1;
    }
    h = CreateThread(NULL, 0, spinner, NULL, 0, NULL);
    Sleep(50);
    for (i = 0; i < 200; i++)
    {
        if (SuspendThread(h) == (DWORD)-1) break;
        ctx.ContextFlags = CONTEXT_FULL;
        if (!GetThreadContext(h, &ctx) || !SetThreadContext(h, &ctx)) { ResumeThread(h); break; }
        ResumeThread(h);
        ok++;
        Sleep(1);
    }
    printf("cycles=%d/200 spins=%lld bad_gs=%lld\n", ok, spins, bad);
    fflush(stdout);
    ExitProcess(ok == 200 && !bad ? 0 : 1);
}
