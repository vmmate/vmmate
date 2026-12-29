/* x64_hello.exe: the first x86-64 Windows program on native arm64 Wine through VMMate's own
 * x86 emulator (docs/designs/x86-emulator.md section 6). An ordinary mingw
 * console program (llvm-mingw x86_64, UCRT): the C runtime start-up, printf through ucrtbase
 * (ARM64EC, native), kernel32 calls, a callback from native code into x86-64 code (qsort), SEH
 * (a vectored handler) for an access violation raised in emulated code, the TEB through gs:, and
 * KUSER_SHARED_DATA read directly at 0x7ffe0000 (the emulator redirects it).
 *
 * Build: crates/vmmate-xtajit/build.sh tests (x86_64-w64-mingw32-clang -O2 x64_hello.c)
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int cmp_int(const void *a, const void *b)
{
    int x = *(const int *)a, y = *(const int *)b;
    return (x > y) - (x < y);
}

/* Access violation in emulated code -> a Windows exception the x64 program handles: the vectored
 * handler sees the x64 CONTEXT at the faulting instruction (touch_bad is a frameless leaf, so
 * [Rsp] is its return address) and resumes in the caller with a marker in Rax. */
static volatile int *volatile bad_ptr = (int *)0x10;
static DWORD seen_code;
static ULONG_PTR seen_addr;

static int __attribute__((noinline)) touch_bad(void)
{
    return *bad_ptr;
}

static LONG WINAPI veh(EXCEPTION_POINTERS *ep)
{
    CONTEXT *c = ep->ContextRecord;
    if (ep->ExceptionRecord->ExceptionCode != EXCEPTION_ACCESS_VIOLATION) return EXCEPTION_CONTINUE_SEARCH;
    seen_code = ep->ExceptionRecord->ExceptionCode;
    seen_addr = ep->ExceptionRecord->ExceptionInformation[1];
    c->Rax = 0x5e;
    c->Rip = *(DWORD64 *)c->Rsp;
    c->Rsp += 8;
    return EXCEPTION_CONTINUE_EXECUTION;
}

int main(int argc, char **argv)
{
    SYSTEM_INFO si;
    int v[8] = { 5, 3, 9, 1, 7, 2, 8, 6 };
    char buf[64];
    NT_TIB *tib;
    ULONG tick_kusd;
    int i;

    printf("hello from x86-64 code on native arm64 Wine (vmmate x86 emulator)\n");
    GetNativeSystemInfo(&si);
    printf("native processor architecture: %u\n", si.wProcessorArchitecture);   /* 12 = ARM64 */
    GetSystemInfo(&si);
    printf("processor architecture seen by x64 code: %u\n", si.wProcessorArchitecture); /* 9 = AMD64 */
    printf("pid %lu tid %lu, argc %d, argv[0] %s\n", GetCurrentProcessId(), GetCurrentThreadId(),
           argc, argc ? argv[0] : "-");

    tib = (NT_TIB *)NtCurrentTeb();   /* gs:[0x30] */
    printf("teb %p stack %p..%p\n", (void *)tib, tib->StackLimit, tib->StackBase);

    qsort(v, 8, sizeof(int), cmp_int);   /* native ucrtbase calls back into x64 code */
    for (i = 0; i < 8; i++) sprintf(buf + 2 * i, "%d ", v[i]);
    printf("qsort: %s\n", buf);

    tick_kusd = *(volatile ULONG *)(0x7ffe0000 + 0x320);   /* KUSER_SHARED_DATA.TickCount.LowPart */
    printf("kuser_shared_data tick %s\n", tick_kusd ? "nonzero" : "zero");

    {
        void *h = AddVectoredExceptionHandler(1, veh);
        int r = touch_bad();
        RemoveVectoredExceptionHandler(h);
        printf("access violation: code %#lx addr %#llx resumed with %#x\n", seen_code,
               (unsigned long long)seen_addr, r);
    }

    {
        char *p = malloc(1 << 20);
        memset(p, 0x5a, 1 << 20);
        printf("malloc+memset: %d\n", p[12345] == 0x5a);
        free(p);
    }
    printf("done\n");
    return 7;
}
