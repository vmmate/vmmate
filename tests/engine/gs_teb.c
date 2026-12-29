/* Engine probe (patch 0006): does %gs:0x8 read the TEB's Tib.StackBase, and does a write
 * through NtCurrentTeb() show up there, on the main thread and a second thread?
 * Cygwin/MSYS2 locate their per-thread data through %gs:0x8.
 *
 * Usage: gs_teb.exe [dll-to-load-first]
 *   Exit 0 if %gs:0x8 tracks the TEB on both threads, 1 if not (expected without the
 *   "%gs = TEB" mode: plain processes keep the macOS TSD in %gs). */
#include <windows.h>
#include <stdio.h>

static void *gs8(void) { void *v; __asm__ volatile("mov %%gs:0x8,%0" : "=r"(v)); return v; }
static void *gs30(void) { void *v; __asm__ volatile("mov %%gs:0x30,%0" : "=r"(v)); return v; }

static int probe(const char *who)
{
    NT_TIB *tib = (NT_TIB *)gs30();
    void *orig = tib->StackBase;
    int ok = gs8() == orig;
    tib->StackBase = (char *)orig - 0x10000;
    Sleep(1);  /* a syscall round trip must not lose it */
    ok = ok && gs8() == tib->StackBase;
    tib->StackBase = orig;
    printf("%s: %s\n", who, ok ? "TRACKS" : "STALE");
    fflush(stdout);
    return ok;
}

static DWORD WINAPI thread_main(void *arg) { return probe("thread"); }

int main(int argc, char **argv)
{
    DWORD thread_ok = 0;
    HANDLE h;
    int main_ok;

    if (argc > 1 && !LoadLibraryA(argv[1])) { printf("LoadLibrary failed %lu\n", GetLastError()); return 2; }
    main_ok = probe("main");
    h = CreateThread(NULL, 0, thread_main, NULL, 0, NULL);
    WaitForSingleObject(h, INFINITE);
    GetExitCodeThread(h, &thread_ok);
    return main_ok && thread_ok ? 0 : 1;
}
