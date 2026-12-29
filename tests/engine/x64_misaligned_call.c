/* x64_misaligned_call.exe: x86-64 code calling ARM64EC system functions with a misaligned
 * stack (RSP 16-byte aligned at the callee's entry instead of 8 mod 16). The Win64 ABI forbids
 * it, but x86 does not fault and real programs do it: HeidiSQL's Delphi RTL calls TlsGetValue
 * that way on a worker thread (lane C). ARM64EC entry thunks start with
 * `stp q6, q7, [sp, #-0xb0]!` and macOS checks sp alignment at EL0, so vmmate_x64 must not
 * enter them with sp = RSP after popping the return address. Covers: a 1-argument call
 * (TlsGetValue), a 6-argument call with stack arguments (MultiByteToWideChar), a call whose
 * callee calls back into x64 code (qsort), a stack walk from that callback through the
 * misaligned frame (RtlCaptureStackBackTrace must find the caller), and RSP/callee-saved
 * registers after each call. Run with and without VMMATE_X86_INLINE_EC=0 (the JIT's inline
 * ec_call stub and the PE shim's native_call are separate paths).
 *
 * Build: crates/vmmate-xtajit/build.sh tests (x86_64-w64-mingw32-clang -O2)
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

typedef unsigned long long u64;

/* u64 call_misaligned(fn, a, b, c, d, e, f): calls fn(a..f) with RSP = 0 mod 16 at fn's entry;
 * misaligned_delta = RSP after the call minus RSP before it (0 when the callee returned right). */
u64 call_misaligned(void *fn, u64 a, u64 b, u64 c, u64 d, u64 e, u64 f);
u64 misaligned_delta;
extern char misaligned_ret[];

__asm__(
    ".text\n"
    ".globl call_misaligned\n"
    ".def call_misaligned; .scl 2; .type 32; .endef\n"
    ".seh_proc call_misaligned\n"
    "call_misaligned:\n\t"
    "pushq %rbp\n\t"
    ".seh_pushreg %rbp\n\t"
    "movq %rsp, %rbp\n\t"
    ".seh_setframe %rbp, 0\n\t"
    "pushq %rbx\n\t"
    ".seh_pushreg %rbx\n\t"
    "subq $48, %rsp\n\t"               /* entry 8, push rbp 0, push rbx 8, -48: 8 mod 16 */
    ".seh_stackalloc 48\n\t"
    ".seh_endprologue\n\t"
    "movq %rcx, %rax\n\t"
    "movq 56(%rbp), %r10\n\t"          /* e */
    "movq %r10, 32(%rsp)\n\t"
    "movq 64(%rbp), %r10\n\t"          /* f */
    "movq %r10, 40(%rsp)\n\t"
    "movq %rdx, %rcx\n\t"              /* a */
    "movq %r8, %rdx\n\t"               /* b */
    "movq %r9, %r8\n\t"                /* c */
    "movq 48(%rbp), %r9\n\t"           /* d */
    "movq %rsp, %rbx\n\t"
    "callq *%rax\n"
    ".globl misaligned_ret\n"
    "misaligned_ret:\n\t"
    "movq %rsp, %rcx\n\t"
    "subq %rbx, %rcx\n\t"
    "movq %rcx, misaligned_delta(%rip)\n\t"
    "leaq -8(%rbp), %rsp\n\t"
    "popq %rbx\n\t"
    "popq %rbp\n\t"
    "retq\n\t"
    ".seh_endproc\n");

static int callbacks, backtrace_ok;

static int cmp_int(const void *a, const void *b)
{
    void *frames[32];
    USHORT n, i;
    int x = *(const int *)a, y = *(const int *)b;

    if (!callbacks++)
    {
        n = RtlCaptureStackBackTrace( 0, 32, frames, NULL );
        for (i = 0; i < n; i++) if (frames[i] == (void *)misaligned_ret) backtrace_ok = 1;
        if (!backtrace_ok)
        {
            printf( "backtrace (%u frames) lacks %p:", n, misaligned_ret );
            for (i = 0; i < n; i++) printf( " %p", frames[i] );
            printf( "\n" );
        }
    }
    return (x > y) - (x < y);
}

static int failures;

static void check( int ok, const char *what )
{
    printf( "%s: %s\n", what, ok ? "ok" : "FAILED" );
    if (!ok) failures++;
}

static DWORD WINAPI worker( void *arg )
{
    DWORD idx = TlsAlloc();
    u64 v;

    TlsSetValue( idx, (void *)0x5eed );
    v = call_misaligned( (void *)TlsGetValue, idx, 0, 0, 0, 0, 0 );
    check( v == 0x5eed && !misaligned_delta, "worker TlsGetValue" );
    return 0;
}

int main(void)
{
    int arr[] = { 9, 3, 7, 1, 5 };
    WCHAR buf[16] = { 0 };
    DWORD idx = TlsAlloc();
    HANDLE th;
    u64 v;

    setvbuf( stdout, NULL, _IONBF, 0 );
    TlsSetValue( idx, (void *)0x1234 );
    v = call_misaligned( (void *)TlsGetValue, idx, 0, 0, 0, 0, 0 );
    check( v == 0x1234 && !misaligned_delta, "TlsGetValue" );

    v = call_misaligned( (void *)MultiByteToWideChar, CP_ACP, 0, (u64)"abc", (u64)-1, (u64)buf, 16 );
    check( v == 4 && buf[0] == 'a' && buf[2] == 'c' && !buf[3] && !misaligned_delta,
           "MultiByteToWideChar (stack arguments)" );

    call_misaligned( (void *)qsort, (u64)arr, 5, sizeof(int), (u64)cmp_int, 0, 0 );
    check( arr[0] == 1 && arr[4] == 9 && callbacks && !misaligned_delta, "qsort (x64 callback)" );
    check( backtrace_ok, "stack walk through the misaligned call" );

    th = CreateThread( NULL, 0, worker, NULL, 0, NULL );
    WaitForSingleObject( th, INFINITE );
    CloseHandle( th );

    printf( "x64 misaligned calls: %s\n", failures ? "FAILED" : "OK" );
    return failures;
}
