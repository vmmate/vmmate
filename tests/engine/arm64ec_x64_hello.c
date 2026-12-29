/* arm64ec_x64_hello.exe: the phase-3 milestone (docs/designs/arm64-wine.md section 8): an ordinary
 * mingw x86-64 console program (llvm-mingw, UCRT, printf) on the ARM64EC engine. Its own code
 * runs in the x86-64 emulator named by HKLM\Software\Microsoft\Wow64\amd64 (vmmate_x64.dll,
 * lane B); kernel32/ucrtbase/ntdll are the engine's ARM64X DLLs, entered through their ARM64EC
 * halves. With Wine's xtajit64.dll stub instead, the process stops at the emulator entry with
 * "xtajit64: ... not supported" style ERRs before main runs.
 *
 * Build (VMM_ARM64EC=1 engine/build-arm64.sh <work-dir> hello does this):
 *   x86_64-w64-mingw32-clang -O2 -D_WIN32_WINNT=0x0a00 -o arm64ec_x64_hello.exe arm64ec_x64_hello.c
 */
#include <stdio.h>
#include <stdlib.h>
#include <windows.h>

static int cmp(const void *a, const void *b)
{
    return *(const int *)a - *(const int *)b;
}

static DWORD WINAPI worker(void *arg)
{
    *(LONG *)arg = (LONG)GetCurrentThreadId();
    return 7;
}

int main(void)
{
    SYSTEM_INFO si;
    USHORT process_machine = 0, native_machine = 0;
    int v[] = { 5, 3, 9, 1, 7 };
    LONG tid = 0;
    DWORD code = 0;
    HANDLE t;

    GetNativeSystemInfo(&si);
    IsWow64Process2(GetCurrentProcess(), &process_machine, &native_machine);
    printf("x64 hello: arch %u, process machine %#x, native machine %#x\n",
           si.wProcessorArchitecture, process_machine, native_machine);
    qsort(v, 5, sizeof(int), cmp);   /* a callback from ucrtbase (ARM64EC) back into x64 code */
    printf("qsort: %d %d %d %d %d\n", v[0], v[1], v[2], v[3], v[4]);
    t = CreateThread(NULL, 0, worker, &tid, 0, NULL);
    WaitForSingleObject(t, INFINITE);
    GetExitCodeThread(t, &code);
    printf("thread: tid %ld exit %lu\n", tid, code);
    printf("tick %lu\n", GetTickCount());
    printf("x64 hello: OK\n");
    return 0;
}
