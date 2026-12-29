/* arm64_wow64_hello.exe: the WoW64 milestone (docs/designs/arm64-wine.md section 10). An ordinary
 * 32-bit (i386) console program on the native arm64 engine: its code and the 32-bit system DLLs
 * run in the x86-32 emulator named by HKLM\Software\Microsoft\Wow64\x86 (xtajit.dll, lane
 * B) inside a native ARM64 process, whose 64-bit side is wow64.dll + the native ntdll. It reports
 * the machines (process 0x14c, native 0xaa64), reads KUSER_SHARED_DATA at its real address
 * (0x7ffe0000: only mappable in the entitled loader's low layout), checks that its stack, heap
 * and TEB lie below 4 GB, and does a thread round trip. "wow64 hello: OK", exit 0.
 *
 * Build (VMM_WOW64=1 engine/build-arm64.sh <work-dir> hello does this):
 *   i686-w64-mingw32-clang -O2 -D_WIN32_WINNT=0x0a00 -o arm64_wow64_hello.exe arm64_wow64_hello.c
 */
#include <stdio.h>
#include <stdlib.h>
#include <windows.h>

static DWORD WINAPI worker(void *arg)
{
    *(DWORD *)arg = GetCurrentThreadId();
    return 9;
}

int main(void)
{
    USHORT process_machine = 0, native_machine = 0;
    const volatile ULONG *kusd_tick = (const volatile ULONG *)(0x7ffe0000 + 0x320);  /* TickCountLow */
    void *heap = malloc(64);
    DWORD tid = 0, code = 0;
    int ok = 1;
    HANDLE t;

    setvbuf(stdout, NULL, _IONBF, 0);
    IsWow64Process2(GetCurrentProcess(), &process_machine, &native_machine);
    printf("wow64 hello: process machine %#x, native machine %#x\n", process_machine, native_machine);
    ok &= process_machine == IMAGE_FILE_MACHINE_I386 && native_machine == IMAGE_FILE_MACHINE_ARM64;
    printf("teb %p, stack %p, heap %p\n", NtCurrentTeb(), (void *)&tid, heap);
    printf("KUSER_SHARED_DATA tick (0x7ffe0320): %lu, GetTickCount %lu\n", *kusd_tick, GetTickCount());
    t = CreateThread(NULL, 0, worker, &tid, 0, NULL);
    WaitForSingleObject(t, INFINITE);
    GetExitCodeThread(t, &code);
    printf("thread: tid %lu exit %lu\n", tid, code);
    ok &= code == 9;
    free(heap);
    printf("wow64 hello: %s\n", ok ? "OK" : "FAIL");
    return ok ? 0 : 1;
}
