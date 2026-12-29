/* intoprobe: the exception records Windows makes for INTO (#OF, a trap) and BOUND (#BR, a
 * fault) in 32-bit code: the code, how many parameters, and where ExceptionAddress and the
 * context's Eip point relative to the instruction. For the x86 emulator (vmmate-xtajit's
 * fault_exit and pe/wowcpu.c raise_guest_exception; X86-ABI-AUDIT item D2), which
 * reports INTO as Wine's i386 signal code does. Wine 9.0 on an x86 host (15 Nov 2026):
 *   into_of_set hits=1 code=c0000095 addr=1 eip=1 params=0
 *   into_of_clear hits=0
 *   bound_outside hits=1 code=c000008c addr=0 eip=0 params=0
 *   bound_inside hits=0
 * Whether Windows reports the INTO itself (addr=0) is the question for the real-Windows oracle.
 * Not built by any oracle set yet (docs/designs/win-oracle.md).
 *
 * x86 only (neither instruction exists in 64-bit code). No arguments. One line per case:
 *   <case> hits=<n> code=<8 hex> addr=<offset> eip=<offset> params=<n>
 * with the offsets in bytes from the first byte of the INTO or BOUND (0: the instruction, 1 for
 * INTO or 2 for BOUND: the next one). hits=0: no exception. Ends with "# intoprobe done".
 */
#include <windows.h>
#include <stdio.h>

#if defined(__i386__) || defined(_M_IX86)

static unsigned char *code;
static unsigned at, resume;
static struct
{
    int hits;
    DWORD code, params;
    LONG addr, eip;
} seen;

static LONG CALLBACK handler( EXCEPTION_POINTERS *p )
{
    unsigned char *a = p->ExceptionRecord->ExceptionAddress;

    if (a < code || a >= code + 64) return EXCEPTION_CONTINUE_SEARCH;
    seen.hits++;
    seen.code = p->ExceptionRecord->ExceptionCode;
    seen.params = p->ExceptionRecord->NumberParameters;
    seen.addr = (LONG)(a - (code + at));
    seen.eip = (LONG)(p->ContextRecord->Eip - (DWORD_PTR)(code + at));
    p->ContextRecord->Eip = (DWORD_PTR)(code + resume);
    return EXCEPTION_CONTINUE_EXECUTION;
}

static void run( const char *name, const unsigned char *bytes, unsigned len, unsigned inst, unsigned next,
                 const int *bounds )
{
    void (__cdecl *f)( const int * );

    memset( code, 0xcc, 64 );
    memcpy( code, bytes, len );
    FlushInstructionCache( GetCurrentProcess(), code, 64 );
    at = inst;
    resume = next;
    memset( &seen, 0, sizeof(seen) );
    f = (void (__cdecl *)( const int * ))code;
    f( bounds );
    printf( "%s hits=%d code=%08lx addr=%ld eip=%ld params=%lu\n", name, seen.hits,
            (unsigned long)seen.code, (long)seen.addr, (long)seen.eip, (unsigned long)seen.params );
    fflush( stdout );
}

int main( void )
{
    /* mov eax,0x7fffffff; add eax,1; into; ret */
    static const unsigned char into_set[] = { 0xb8, 0xff, 0xff, 0xff, 0x7f, 0x83, 0xc0, 0x01, 0xce, 0xc3 };
    /* xor eax,eax; into; ret */
    static const unsigned char into_clear[] = { 0x31, 0xc0, 0xce, 0xc3 };
    /* mov ecx,[esp+4]; mov eax,5; bound eax,[ecx]; ret */
    static const unsigned char bound[] = { 0x8b, 0x4c, 0x24, 0x04, 0xb8, 0x05, 0x00, 0x00, 0x00, 0x62, 0x01, 0xc3 };
    static const int outside[2] = { 0, 3 }, inside[2] = { 0, 9 };
    OSVERSIONINFOW v;

    memset( &v, 0, sizeof(v) );
    v.dwOSVersionInfoSize = sizeof(v);
    code = VirtualAlloc( NULL, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE );
    if (!code) return 1;
    GetVersionExW( &v );
    printf( "# intoprobe 1\n# windows %lu.%lu.%lu\n", (unsigned long)v.dwMajorVersion,
            (unsigned long)v.dwMinorVersion, (unsigned long)v.dwBuildNumber );
    AddVectoredExceptionHandler( 1, handler );
    run( "into_of_set", into_set, sizeof(into_set), 8, 9, NULL );
    run( "into_of_clear", into_clear, sizeof(into_clear), 2, 3, NULL );
    run( "bound_outside", bound, sizeof(bound), 9, 11, outside );
    run( "bound_inside", bound, sizeof(bound), 9, 11, inside );
    printf( "# intoprobe done\n" );
    return 0;
}

#else

int main( void )
{
    printf( "# intoprobe 1\n# not applicable: INTO and BOUND exist in 32-bit code only\n# intoprobe done\n" );
    return 0;
}

#endif
