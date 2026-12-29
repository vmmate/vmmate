/* x86_fpctx.exe (i686): the FPU / SSE state in the WoW64 CPU area around system calls.
 * The i386 emulator stores the context into the CPU area at every system call and skips
 * converting the x87 / SSE part when it has not changed since that CONTEXT was last synced.
 * This checks that the skip never shows a stale state:
 * - GetThreadContext on the thread itself sees XMM7 and ST(0) as they are now, also right
 *   after they changed between two system calls;
 * - an exception handler that changes XMM6 and ST(0) in the CONTEXT resumes with them;
 * - values survive many system calls unchanged.
 *
 * Build: i686-w64-mingw32-clang -O1 x86_fpctx.c (no SSE code generation: XMM6/7 stay the test's)
 * Prints "fpctx ok" on success (also on Rosetta, vmm7).
 */
#include <windows.h>
#include <stdio.h>
#include <string.h>

static int bad;

static void set_xmm7( DWORD v )
{
    __asm__ volatile( "movd %0, %%xmm7" :: "r"(v) : "xmm7" );
}

static DWORD get_xmm( int r )
{
    DWORD v;
    if (r == 7) __asm__ volatile( "movd %%xmm7, %0" : "=r"(v) );
    else __asm__ volatile( "movd %%xmm6, %0" : "=r"(v) );
    return v;
}

static DWORD ctx_xmm( CONTEXT *ctx, int r )
{
    DWORD v;
    memcpy( &v, ctx->ExtendedRegisters + 160 + 16 * r, 4 );
    return v;
}

static void check_self( const char *what, DWORD want_xmm7, double want_st0 )
{
    CONTEXT ctx;
    double st0;
    memset( &ctx, 0, sizeof(ctx) );
    ctx.ContextFlags = CONTEXT_FULL | CONTEXT_FLOATING_POINT | CONTEXT_EXTENDED_REGISTERS;
    if (!GetThreadContext( GetCurrentThread(), &ctx )) { printf( "%s: GetThreadContext failed\n", what ); bad = 1; return; }
    if (ctx_xmm( &ctx, 7 ) != want_xmm7)
    {
        printf( "%s: xmm7 %08lx in the context, expected %08lx\n", what, ctx_xmm( &ctx, 7 ), want_xmm7 );
        bad = 1;
    }
    /* ST(0) as 80 bits in FloatSave.RegisterArea[0..9] -> double through the FPU */
    __asm__ volatile( "fldt %1\n\tfstpl %0" : "=m"(st0) : "m"(*(char (*)[10])ctx.FloatSave.RegisterArea) );
    if (st0 != want_st0)
    {
        printf( "%s: st0 %g in the context, expected %g\n", what, st0, want_st0 );
        bad = 1;
    }
}

static LONG WINAPI handler( EXCEPTION_POINTERS *e )
{
    static const unsigned char seven[10] = { 0, 0, 0, 0, 0, 0, 0, 0xe0, 0x01, 0x40 }; /* 7.0 */
    if (e->ExceptionRecord->ExceptionCode != STATUS_ILLEGAL_INSTRUCTION) return EXCEPTION_CONTINUE_SEARCH;
    {
        DWORD v = 0x5eed1234;
        memcpy( e->ContextRecord->ExtendedRegisters + 160 + 16 * 6, &v, 4 );  /* XMM6 */
        memcpy( e->ContextRecord->ExtendedRegisters + 32, seven, 10 );     /* ST(0), FXSAVE */
        memcpy( e->ContextRecord->FloatSave.RegisterArea, seven, 10 );    /* ST(0), FNSAVE */
    }
    e->ContextRecord->Eip += 2; /* ud2 */
    return EXCEPTION_CONTINUE_EXECUTION;
}

int main(void)
{
    double st0;
    int i;

    __asm__ volatile( "fninit\n\tfld1" ); /* ST(0) = 1.0 */
    set_xmm7( 0x11111111 );
    check_self( "first", 0x11111111, 1.0 );
    check_self( "unchanged", 0x11111111, 1.0 );
    set_xmm7( 0x22222222 );
    check_self( "xmm7 changed", 0x22222222, 1.0 );
    __asm__ volatile( "fld1\n\tfaddp" ); /* ST(0) = 2.0 */
    check_self( "st0 changed", 0x22222222, 2.0 );
    for (i = 0; i < 1000; i++) SwitchToThread();
    if (get_xmm( 7 ) != 0x22222222) { printf( "xmm7 lost over system calls: %08lx\n", get_xmm( 7 ) ); bad = 1; }

    AddVectoredExceptionHandler( 1, handler );
    __asm__ volatile( "ud2" ::: "memory" );
    if (get_xmm( 6 ) != 0x5eed1234) { printf( "handler's xmm6 not applied: %08lx\n", get_xmm( 6 ) ); bad = 1; }
    __asm__ volatile( "fstl %0" : "=m"(st0) );
    if (st0 != 7.0) { printf( "handler's st0 not applied: %g\n", st0 ); bad = 1; }
    check_self( "after the handler", 0x22222222, 7.0 );
    if (!bad) printf( "fpctx ok\n" );
    return bad;
}
