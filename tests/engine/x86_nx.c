/* x86_nx.exe (x86_64 and i686): execute permission under the x86 emulators (DEP, guard pages,
 * ATL thunk emulation), as kernel32:virtual's test_atl_thunk_emulation checks it.
 * - Executing a PAGE_READWRITE page raises STATUS_ACCESS_VIOLATION once, with
 *   ExceptionInformation[0] = 8 (execute) and [1] = the address.
 * - A PAGE_READWRITE | PAGE_GUARD page first raises STATUS_GUARD_PAGE_VIOLATION (8), then the
 *   access violation.
 * - A page that loses execute rights after it ran faults again: the emulator drops its
 *   translations on the protection change.
 * - i686 with DEP on and ATL thunk emulation allowed (ProcessExecuteFlags 1, Wine's default for
 *   32-bit processes): `mov ecx, imm32; jmp rel32` on a PAGE_READWRITE page runs without an
 *   exception.
 * The emulators used to run all of these without any exception (code was read as data).
 * Page edges (Firefox's SpiderMonkey code at page offset 0xff3):
 * - code that ends exactly at a page end with nothing committed after it runs (the emulator
 *   used to need 15 readable bytes and raised an execute fault at the instruction);
 * - an instruction crossing into a page committed and made PAGE_EXECUTE_READ afterwards runs,
 *   and sees a byte rewritten through RW -> RX flips of that 4 KiB page alone;
 * - one crossing into a PAGE_NOACCESS page raises an execute fault at that page's start
 *   (x86_64).
 *
 * Build: x86_64-w64-mingw32-clang -O1 x86_nx.c; i686-w64-mingw32-clang -O1 x86_nx.c
 * Prints "nx ok" on success (also on Rosetta, vmm7).
 */
#include <windows.h>
#include <stdio.h>
#include <string.h>

static volatile LONG av, guard;
static volatile ULONG_PTR av_info0, av_info1, guard_info0;
static unsigned char *base;
/* the page-edge case: an access violation anywhere in [edge_lo, base] counts (Windows reports
 * the inaccessible page's start; Rosetta's i386 Wine the instruction's address) */
static unsigned char *edge_lo;

static LONG WINAPI handler( EXCEPTION_POINTERS *e )
{
    EXCEPTION_RECORD *rec = e->ExceptionRecord;
    DWORD old;
    if (rec->ExceptionCode == STATUS_GUARD_PAGE_VIOLATION && rec->ExceptionInformation[1] == (ULONG_PTR)base)
    {
        guard++;
        guard_info0 = rec->ExceptionInformation[0];
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    if (rec->ExceptionCode == STATUS_ACCESS_VIOLATION &&
        (rec->ExceptionInformation[1] == (ULONG_PTR)base ||
         (edge_lo && rec->ExceptionInformation[1] >= (ULONG_PTR)edge_lo &&
          rec->ExceptionInformation[1] <= (ULONG_PTR)base)))
    {
        av++;
        av_info0 = rec->ExceptionInformation[0];
        av_info1 = rec->ExceptionInformation[1];
        VirtualProtect( base, 16, PAGE_EXECUTE_READWRITE, &old );
        if (edge_lo) VirtualProtect( edge_lo, 16, PAGE_EXECUTE_READWRITE, &old );
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    return EXCEPTION_CONTINUE_SEARCH;
}

typedef int (*fn_t)(void);

static int expect( const char *what, int r, LONG want_av, LONG want_guard )
{
    int bad = r != 42 || av != want_av || guard != want_guard ||
              (want_av && (av_info0 != 8 || av_info1 != (ULONG_PTR)base)) ||
              (want_guard && guard_info0 != 8);
    if (bad)
        printf( "%s: result %d av %ld (info %lu %p) guard %ld (info %lu), expected 42 av %ld guard %ld\n",
                what, r, av, (unsigned long)av_info0, (void *)av_info1, guard, (unsigned long)guard_info0,
                want_av, want_guard );
    av = guard = 0;
    return bad;
}

static int page_edges(void)
{
    int bad = 0, r;
    DWORD old;
    unsigned char *p = VirtualAlloc( NULL, 0x3000, MEM_RESERVE, PAGE_NOACCESS ), *f;
    fn_t fn;

    VirtualAlloc( p, 0x1000, MEM_COMMIT, PAGE_READWRITE );
    f = p + 0x1000 - 6;                           /* mov eax, 42; ret: ends at the page end */
    memcpy( f, "\xb8\x2a\x00\x00\x00\xc3", 6 );
    VirtualProtect( p, 0x1000, PAGE_EXECUTE_READ, &old );
    fn = (fn_t)f;
    if ((r = fn()) != 42) { printf( "end of page: %d\n", r ); bad = 1; }

    VirtualAlloc( p + 0x1000, 0x1000, MEM_COMMIT, PAGE_READWRITE );
    VirtualProtect( p, 0x1000, PAGE_READWRITE, &old );
    f = p + 0x1000 - 3;                           /* mov eax, 43 across the page boundary; ret */
    memcpy( f, "\xb8\x2b\x00\x00\x00\xc3", 6 );
    VirtualProtect( p, 0x2000, PAGE_EXECUTE_READ, &old );
    fn = (fn_t)f;
    if ((r = fn()) != 43) { printf( "across into a new RX page: %d\n", r ); bad = 1; }

    VirtualProtect( p + 0x1000, 0x1000, PAGE_READWRITE, &old );
    p[0x1000] = 0x01;                             /* imm32 byte 2: 0x1002b */
    VirtualProtect( p + 0x1000, 0x1000, PAGE_EXECUTE_READ, &old );
    if ((r = fn()) != 0x1002b) { printf( "after an RW -> RX flip of the second page: %#x\n", r ); bad = 1; }

#ifndef __i386__
    /* (x86_64 only: Rosetta's i386 Wine does not get past this one, it hangs in its handler) */
    VirtualProtect( p + 0x1000, 0x1000, PAGE_NOACCESS, &old );
    base = p + 0x1000;
    edge_lo = f;
    av = guard = 0;
    r = fn();                                     /* the handler makes the page RWX */
    edge_lo = NULL;
    if (r != 0x1002b || av != 1 || av_info0 != 8)
    {
        printf( "across into a no-access page: result %#x av %ld info %lu %p (expected av 1 info 8 %p)\n",
                r, av, (unsigned long)av_info0, (void *)av_info1, base );
        bad = 1;
    }
    av = guard = 0;
#endif
    VirtualFree( p, 0, MEM_RELEASE );
    return bad;
}

#ifdef __i386__
static int __stdcall atl_target( void )
{
    int ecx;
    __asm__ volatile( "" : "=c"(ecx) );
    return ecx == 0x2a ? 42 : -1;
}
#endif

int main(void)
{
    ULONG flags = 0;
    DWORD old;
    int bad = 0, r;
    NTSTATUS (WINAPI *pNtQueryInformationProcess)(HANDLE, int, void *, ULONG, ULONG *) =
        (void *)GetProcAddress( GetModuleHandleA( "ntdll.dll" ), "NtQueryInformationProcess" );

    pNtQueryInformationProcess( GetCurrentProcess(), 34 /* ProcessExecuteFlags */, &flags, sizeof(flags), NULL );
    if (!(flags & 1)) { printf( "DEP is off (execute flags %#lx)\n", flags ); return 1; }
    AddVectoredExceptionHandler( 1, handler );
    base = VirtualAlloc( NULL, 0x1000, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE );
    memcpy( base, "\xb8\x2a\x00\x00\x00\xc3", 6 ); /* mov eax, 42; ret */

    r = ((fn_t)base)();
    bad |= expect( "rwx", r, 0, 0 );
    VirtualProtect( base, 0x1000, PAGE_READWRITE, &old );
    r = ((fn_t)base)();
    bad |= expect( "rw", r, 1, 0 );                /* the handler made it executable again */
    r = ((fn_t)base)();
    bad |= expect( "rw then rwx", r, 0, 0 );
    VirtualProtect( base, 0x1000, PAGE_READONLY, &old );
    r = ((fn_t)base)();
    bad |= expect( "ro after it ran", r, 1, 0 );
    VirtualProtect( base, 0x1000, PAGE_READWRITE | PAGE_GUARD, &old );
    r = ((fn_t)base)();
    bad |= expect( "rw|guard", r, 1, 1 );
    bad |= page_edges();

#ifdef __i386__
    if (!(flags & 4))   /* ATL thunk emulation allowed */
    {
        /* mov ecx, 0x2a; jmp atl_target */
        VirtualProtect( base, 0x1000, PAGE_EXECUTE_READWRITE, &old );
        base[0] = 0xb9;
        *(DWORD *)(base + 1) = 0x2a;
        base[5] = 0xe9;
        *(DWORD *)(base + 6) = (DWORD)atl_target - (DWORD)(base + 10);
        VirtualProtect( base, 0x1000, PAGE_READWRITE, &old );
        r = ((fn_t)base)();
        bad |= expect( "atl thunk", r, 0, 0 );
    }
#endif
    if (!bad) printf( "nx ok\n" );
    return bad;
}
