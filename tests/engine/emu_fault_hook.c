/* emu_fault_hook.exe: the PE half of the emulator fault hook check (emu_fault_hook_host.c).
 * Reads the unmapped magic address 0xdead0000. With the host hook installed, the access is
 * resolved before Wine raises anything: the load yields 0x600d, no exception reaches the
 * program (a vectored handler counts any), exit 0. Without it, Wine raises
 * STATUS_ACCESS_VIOLATION: the vectored handler skips the load and the program exits 2.
 * Built like arm64_hello (no CRT, kernel32 only; engine/build-arm64.sh hello).
 */
#include <windows.h>

static HANDLE out;
static volatile LONG raised;

static void put(const char *s)
{
    DWORD n, len = 0;
    while (s[len]) len++;
    WriteFile(out, s, len, &n, NULL);
}

static LONG CALLBACK veh(EXCEPTION_POINTERS *ep)
{
    if (ep->ExceptionRecord->ExceptionCode != EXCEPTION_ACCESS_VIOLATION) return EXCEPTION_CONTINUE_SEARCH;
    raised++;
    ep->ContextRecord->X0 = 0xbad;
    ep->ContextRecord->Pc += 4;
    return EXCEPTION_CONTINUE_EXECUTION;
}

void entry(void)
{
    ULONG_PTR v;

    out = GetStdHandle(STD_OUTPUT_HANDLE);
    AddVectoredExceptionHandler(1, veh);
    __asm__ __volatile__( "mov x1, #0xdead0000\n\tldr x0, [x1]\n\tmov %0, x0" : "=r" (v) :: "x0", "x1", "memory" );
    if (v == 0x600d && !raised) { put("emu fault hook: resolved by the host hook, no exception\n"); ExitProcess(0); }
    if (raised) { put("emu fault hook: no hook, Wine raised STATUS_ACCESS_VIOLATION\n"); ExitProcess(2); }
    put("emu fault hook: unexpected\n");
    ExitProcess(1);
}
