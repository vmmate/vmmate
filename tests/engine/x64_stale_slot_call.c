/* x64_stale_slot_call.exe: x86-64 code entering ARM64EC system functions while the slot below the
 * return address ([RSP-8] at the callee's entry) already holds the callee's own address.
 *
 * A RET into ARM64EC code leaves that same picture, and the PE shim's run_loop took it for one:
 * the function was entered without its entry thunk, on a stack misaligned by 8, and its first
 * stack access faulted (0 A.D. in vkGetPhysicalDeviceFormatProperties). Covers a CALL, a tail
 * JMP and PUSH+RET into such a function, and a call site whose inlined x64 callee gives way to an
 * ARM64EC one (VMMATE_X86_IC_CALLINL_DEOPT: the emulator leaves generated code at the callee's
 * entry). Then the real returns into ARM64EC code, which must stay returns: callbacks, nested
 * callbacks, vectored exceptions, longjmp out of a callback, and fibers.
 *
 * Run with and without VMMATE_X86_INLINE_EC=0 (0: every entry goes through run_loop).
 * The part after the stale slot is plain C and also builds for i386.
 *
 * Build: crates/vmmate-xtajit/build.sh tests (x86_64-w64-mingw32-clang -O2)
 */
#include <windows.h>
#include <setjmp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int failures;

static void check( int ok, const char *what )
{
    printf( "%s: %s\n", what, ok ? "ok" : "FAILED" );
    if (!ok) failures++;
}

#ifdef _WIN64
typedef unsigned long long u64;

/* fn(arg) with fn's address in [RSP-8] at its entry, by CALL, tail JMP and PUSH+RET */
u64 stale_call( void *fn, u64 arg );
u64 stale_jmp( void *fn, u64 arg );
u64 stale_ret( void *fn, u64 arg );
/* the same CALL at a site of its own, first used with an x64 leaf */
u64 stale_site( void *fn, u64 arg );
u64 x64_leaf( u64 arg );

#define STALE_CALL( name ) \
    ".globl " name "\n" \
    ".def " name "; .scl 2; .type 32; .endef\n" \
    ".seh_proc " name "\n" \
    name ":\n\t" \
    "pushq %rbx\n\t" \
    ".seh_pushreg %rbx\n\t" \
    "subq $32, %rsp\n\t" \
    ".seh_stackalloc 32\n\t" \
    ".seh_endprologue\n\t" \
    "movq %rcx, %rbx\n\t" \
    "movq %rdx, %rcx\n\t" \
    "movq %rbx, -16(%rsp)\n\t" \
    "callq *%rbx\n\t" \
    "addq $32, %rsp\n\t" \
    "popq %rbx\n\t" \
    "retq\n\t" \
    ".seh_endproc\n"

__asm__(
    ".text\n"
    STALE_CALL( "stale_call" )
    STALE_CALL( "stale_site" )
    ".globl stale_jmp\n"
    "stale_jmp:\n\t"
    "movq %rcx, %rax\n\t"
    "movq %rdx, %rcx\n\t"
    "movq %rax, -8(%rsp)\n\t"
    "jmpq *%rax\n"
    ".globl stale_ret\n"
    "stale_ret:\n\t"
    "movq %rcx, %rax\n\t"
    "movq %rdx, %rcx\n\t"
    "pushq %rax\n\t"
    "retq\n"
    ".globl x64_leaf\n"
    "x64_leaf:\n\t"
    "leaq 1(%rcx), %rax\n\t"
    "retq\n" );

/* The ARM64EC function behind an export: x64 code gets a fast-forward sequence (x64 code whose
 * PUSH RBP / POP RBP overwrites the slot) and reaches the function by its final JMP. Programs get
 * the function itself from calls like vkGetInstanceProcAddr. */
static void *ec_function( void *export )
{
    static const BYTE seq[] = { 0x48, 0x8b, 0xc4, 0x48, 0x89, 0x58, 0x20, 0x55, 0x5d, 0xe9 };
    BOOLEAN (WINAPI *is_ec)( ULONG_PTR ) =
        (void *)GetProcAddress( GetModuleHandleA( "ntdll.dll" ), "RtlIsEcCode" );
    BYTE *p = export;
    int i;

    for (i = 0; i < 4 && !is_ec( (ULONG_PTR)p ); i++)
    {
        if (!memcmp( p, seq, sizeof(seq) )) p += sizeof(seq) + 4 + *(int *)(p + sizeof(seq));
        else if (p[0] == 0xff && p[1] == 0x25) p = *(BYTE **)(p + 6 + *(int *)(p + 2));
        else break;
    }
    return is_ec( (ULONG_PTR)p ) ? p : NULL;
}

static void stale_slots(void)
{
    void *get_value = ec_function( (void *)TlsGetValue );
    DWORD idx = TlsAlloc();
    int i, n;

    check( get_value != NULL, "ARM64EC function found" );
    if (!get_value) return;

    TlsSetValue( idx, (void *)0x5eed );
    for (i = n = 0; i < 1000; i++) n += stale_call( get_value, idx ) == 0x5eed;
    check( n == 1000, "call with a stale slot" );
    for (i = n = 0; i < 1000; i++) n += stale_jmp( get_value, idx ) == 0x5eed;
    check( n == 1000, "tail jump with a stale slot" );
    for (i = n = 0; i < 1000; i++) n += stale_ret( get_value, idx ) == 0x5eed;
    check( n == 1000, "push and ret into a function" );

    for (i = n = 0; i < 2000000; i++) n += stale_site( (void *)x64_leaf, i ) == (u64)i + 1;
    check( n == 2000000, "hot call site, x64 callee" );
    for (i = n = 0; i < 100000; i++) n += stale_site( get_value, idx ) == 0x5eed;
    check( n == 100000, "the same call site, ARM64EC callee" );
    TlsFree( idx );
}
#endif

static int depth;

static int __cdecl cmp_int( const void *a, const void *b )
{
    int x = *(const int *)a, y = *(const int *)b;

    if (depth < 3)
    {
        int arr[] = { 3, 1, 2 };
        depth++;
        qsort( arr, 3, sizeof(*arr), cmp_int );
        depth--;
        if (arr[0] != 1 || arr[2] != 3) failures++;
    }
    return (x > y) - (x < y);
}

static jmp_buf jump;

static int __cdecl cmp_jump( const void *a, const void *b )
{
    longjmp( jump, 7 );
    return 0;
}

static volatile LONG handled;

static LONG CALLBACK veh( EXCEPTION_POINTERS *ptrs )
{
    if (ptrs->ExceptionRecord->ExceptionCode != 0xe0001234) return EXCEPTION_CONTINUE_SEARCH;
    handled++;
    return EXCEPTION_CONTINUE_EXECUTION;
}

static void *main_fiber, *fibers[2];
static volatile LONG switches;

static void CALLBACK fiber_proc( void *arg )
{
    int self = (int)(INT_PTR)arg;

    for (;;)
    {
        switches++;
        SwitchToFiber( self ? main_fiber : fibers[1] );
    }
}

static void returns(void)
{
    void *cookie;
    int i, n;

    for (i = n = 0; i < 2000; i++)
    {
        int arr[] = { 9, 3, 7, 1, 5 };
        qsort( arr, 5, sizeof(*arr), cmp_int );
        n += arr[0] == 1 && arr[4] == 9;
    }
    check( n == 2000, "nested callbacks" );

    for (i = n = 0; i < 2000; i++)
    {
        volatile int count = n;
        int arr[] = { 2, 1 };
        if (setjmp( jump ) == 7) { n = count + 1; continue; }
        qsort( arr, 2, sizeof(*arr), cmp_jump );
    }
    check( n == 2000, "longjmp out of a callback" );

    cookie = AddVectoredExceptionHandler( 1, veh );
    for (i = 0; i < 2000; i++) RaiseException( 0xe0001234, 0, 0, NULL );
    RemoveVectoredExceptionHandler( cookie );
    check( handled == 2000, "vectored exceptions" );

    main_fiber = ConvertThreadToFiber( NULL );
    for (i = 0; i < 2; i++) fibers[i] = CreateFiber( 0, fiber_proc, (void *)(INT_PTR)i );
    for (i = 0; i < 10000; i++) SwitchToFiber( fibers[0] );
    for (i = 0; i < 2; i++) DeleteFiber( fibers[i] );
    ConvertFiberToThread();
    check( switches == 20000, "fibers" );
}

static DWORD WINAPI worker( void *arg )
{
#ifdef _WIN64
    stale_slots();
#endif
    returns();
    return 0;
}

int main(void)
{
    HANDLE thread;

    setvbuf( stdout, NULL, _IONBF, 0 );
#ifdef _WIN64
    stale_slots();
#endif
    returns();
    handled = switches = 0;
    thread = CreateThread( NULL, 0, worker, NULL, 0, NULL );
    WaitForSingleObject( thread, INFINITE );
    CloseHandle( thread );
    printf( "stale slot calls: %s\n", failures ? "FAILED" : "OK" );
    return failures;
}
