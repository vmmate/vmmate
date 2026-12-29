/* arm64ec_x64_raise.exe: x86-64 code raising a software exception on the ARM64EC engine
 * (arm64-wine.md §9). RaiseException from x64 code enters kernelbase/ntdll through their ARM64EC
 * halves; the vectored handler must see it and continue. A C++ throw or a Rust panic takes this
 * path. Exit 0 with "x64 raise: OK".
 *
 * Build: x86_64-w64-mingw32-clang -O2 -o arm64ec_x64_raise.exe arm64ec_x64_raise.c
 */
#include <stdio.h>
#include <windows.h>

static volatile LONG seen;

static LONG CALLBACK veh(EXCEPTION_POINTERS *ep)
{
    if (ep->ExceptionRecord->ExceptionCode != 0xe0000001) return EXCEPTION_CONTINUE_SEARCH;
    seen++;
    return EXCEPTION_CONTINUE_EXECUTION;
}

int main(void)
{
    ULONG_PTR args[2] = { 1, 2 };
    NT_TIB *tib = (NT_TIB *)NtCurrentTeb();
    void *sp = &args;

    setvbuf(stdout, NULL, _IONBF, 0);
    printf("stack %p..%p, a local at %p\n", tib->StackLimit, tib->StackBase, sp);
    AddVectoredExceptionHandler(1, veh);
    RaiseException(0xe0000001, 0, 2, args);
    printf("after RaiseException: handler saw %ld\n", seen);
    if (seen != 1) { printf("x64 raise: FAIL\n"); return 2; }
    printf("x64 raise: OK\n");
    return 0;
}
