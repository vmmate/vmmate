/* x86_guard.exe (x86_64 and i686): guard pages under the x86 emulators. A read and a write that
 * hit a PAGE_GUARD page must raise STATUS_GUARD_PAGE_VIOLATION (0x80000001) with two parameters
 * (read/write flag, address), once: the guard is gone afterwards (kernel32:virtual
 * test_guard_page). The emulators used to raise STATUS_ACCESS_VIOLATION instead (Wine's verdict
 * for the host fault was not passed on).
 *
 * Also (x64): a native ARM64EC callee that catches an exception of its own (IsBadReadPtr on a
 * bad pointer) must return normally. Its handler's RtlRestoreContext zeroes x28, and the
 * entry thunk's return (RetToEntryThunk) once took the emulator thread from x28: kernel32:virtual
 * x64 died silently (exit 5) after its first IsBadReadPtr.
 *
 * Build: x86_64-w64-mingw32-clang -O1 x86_guard.c; i686-w64-mingw32-clang -O1 x86_guard.c
 * Prints "guard ok" on success.
 */
#include <windows.h>
#include <stdio.h>

static volatile LONG calls;
static volatile ULONG_PTR last_info0, last_info1, last_params;
static volatile DWORD last_code;

static LONG WINAPI handler( EXCEPTION_POINTERS *e )
{
    EXCEPTION_RECORD *rec = e->ExceptionRecord;
    if (rec->ExceptionCode == STATUS_GUARD_PAGE_VIOLATION || rec->ExceptionCode == STATUS_ACCESS_VIOLATION)
    {
        last_code = rec->ExceptionCode;
        last_params = rec->NumberParameters;
        last_info0 = rec->ExceptionInformation[0];
        last_info1 = rec->ExceptionInformation[1];
        InterlockedIncrement( &calls );
        if (rec->ExceptionCode == STATUS_GUARD_PAGE_VIOLATION) return EXCEPTION_CONTINUE_EXECUTION;
    }
    return EXCEPTION_CONTINUE_SEARCH;
}

static int check( const char *what, char *addr, ULONG_PTR rw )
{
    if (calls != 1 || last_code != STATUS_GUARD_PAGE_VIOLATION || last_params != 2 ||
        last_info0 != rw || last_info1 != (ULONG_PTR)addr)
    {
        printf( "%s: calls %ld code %08lx params %lu info %lu %p (expected 1 80000001 2 %lu %p)\n", what,
                calls, last_code, (unsigned long)last_params, (unsigned long)last_info0,
                (void *)last_info1, (unsigned long)rw, addr );
        return 1;
    }
    calls = 0;
    return 0;
}

int main(void)
{
    volatile char *p;
    int bad = 0;
    char c;

    AddVectoredExceptionHandler( 1, handler );
    p = VirtualAlloc( NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE | PAGE_GUARD );
    c = p[0x10];
    bad |= check( "read", (char *)p + 0x10, 0 );
    c = p[0x10];                   /* the guard is gone: no second exception */
    if (calls) { printf( "second read raised again\n" ); bad = 1; calls = 0; }

    p = VirtualAlloc( NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE | PAGE_GUARD );
    p[0x20] = 1;
    bad |= check( "write", (char *)p + 0x20, 1 );
    if (p[0x20] != 1) { printf( "write lost\n" ); bad = 1; }
    (void)c;

    calls = 0;
    if (!IsBadReadPtr( (void *)0x10, 4 )) { printf( "IsBadReadPtr(0x10) false\n" ); bad = 1; }
    if (IsBadReadPtr( (void *)p, 4 )) { printf( "IsBadReadPtr(valid) true\n" ); bad = 1; }
    if (!IsBadWritePtr( (void *)0x10, 4 )) { printf( "IsBadWritePtr(0x10) false\n" ); bad = 1; }
    if (!bad) printf( "guard ok\n" );
    return bad;
}
