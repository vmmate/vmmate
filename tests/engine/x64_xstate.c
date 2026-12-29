/* x64_xstate.exe: YMM state in x64 contexts on the ARM64EC engine (docs/designs/x86-avx.md M2, §7.5;
 * engine patch arm64ec/0046, crates/vmmate-xtajit VMMATE_X86_XSTATE=1).
 *
 * 1. GetEnabledXStateFeatures reports AVX (argument "avx": required; "noavx": must be absent, the
 *    default-off check; no argument: report only).
 * 2. A fault with YMM0-15 set: the vectored handler finds the AVX component in its context
 *    (LocateXStateFeature), with the interrupted upper halves; it runs AVX code of its own (which
 *    clobbers the uppers), writes new uppers for YMM0-7 into the context and continues: the
 *    interrupted code sees the handler's YMM0-7 uppers and its own YMM8-15 uppers.
 * 3. Cross-thread: a thread spinning in a VEX loop is suspended, GetThreadContext(CONTEXT_XSTATE)
 *    shows its YMM1 upper, SetThreadContext changes it, and the thread reports the new value.
 * 4. 64 nested exceptions with XSTATE frames, and InitializeContext/CopyContext with XSTATE.
 * 5. Contexts copied by value (garbage after the CONTEXT where a CONTEXT_EX would be), with
 *    CONTEXT_XSTATE still in their flags: RtlRestoreContext from a handler and SetThreadContext
 *    take them without YMM and without faulting (engine patch 0043 checks the CONTEXT_EX).
 * 6. Get/SetThreadContext(CONTEXT_XSTATE) racing threads that exit: no crash, no corruption
 *    (the YMM area is held through a count, and only suspended live threads are touched).
 * Prints one "xstate: <check> OK/FAIL" line per check and "xstate: PASS" or exits 1.
 *
 * Build: x86_64-w64-mingw32-clang -O2 -mavx2 -o x64_xstate.exe x64_xstate.c
 */
#include <stdio.h>
#include <string.h>
#include <windows.h>

#ifndef XSTATE_MASK_AVX
#define XSTATE_MASK_AVX (1ull << 2)
#endif
#ifndef XSTATE_AVX
#define XSTATE_AVX 2
#endif

static int failures;
static void check( int ok, const char *what )
{
    printf( "xstate: %s %s\n", what, ok ? "OK" : "FAIL" );
    if (!ok) failures++;
}

typedef DWORD64 (WINAPI *GetEnabledXStateFeatures_t)(void);
typedef BOOL (WINAPI *InitializeContext_t)(void *, DWORD, CONTEXT **, DWORD *);
typedef BOOL (WINAPI *SetXStateFeaturesMask_t)(CONTEXT *, DWORD64);
typedef void *(WINAPI *LocateXStateFeature_t)(CONTEXT *, DWORD, DWORD *);
typedef BOOL (WINAPI *CopyContext_t)(CONTEXT *, DWORD, CONTEXT *);
static GetEnabledXStateFeatures_t pGetEnabledXStateFeatures;
static InitializeContext_t pInitializeContext;
static SetXStateFeaturesMask_t pSetXStateFeaturesMask;
static LocateXStateFeature_t pLocateXStateFeature;
static CopyContext_t pCopyContext;

/* the upper half pattern of YMMn: 16 bytes */
static void pattern( int n, unsigned tag, unsigned char out[16] )
{
    for (int i = 0; i < 16; i++) out[i] = (unsigned char)(tag + 17 * n + i);
}

static __attribute__((aligned(32))) unsigned char ymm_in[16][32], ymm_out[16][32];

/* load YMM0-15 from ymm_in, fault (ud2), store YMM0-15 to ymm_out */
static void __attribute__((noinline)) fault_with_ymm(void)
{
    __asm__ volatile(
        "lea ymm_in(%%rip),%%rax\n\t"
        "vmovdqu 0x000(%%rax),%%ymm0\n\t vmovdqu 0x020(%%rax),%%ymm1\n\t"
        "vmovdqu 0x040(%%rax),%%ymm2\n\t vmovdqu 0x060(%%rax),%%ymm3\n\t"
        "vmovdqu 0x080(%%rax),%%ymm4\n\t vmovdqu 0x0a0(%%rax),%%ymm5\n\t"
        "vmovdqu 0x0c0(%%rax),%%ymm6\n\t vmovdqu 0x0e0(%%rax),%%ymm7\n\t"
        "vmovdqu 0x100(%%rax),%%ymm8\n\t vmovdqu 0x120(%%rax),%%ymm9\n\t"
        "vmovdqu 0x140(%%rax),%%ymm10\n\t vmovdqu 0x160(%%rax),%%ymm11\n\t"
        "vmovdqu 0x180(%%rax),%%ymm12\n\t vmovdqu 0x1a0(%%rax),%%ymm13\n\t"
        "vmovdqu 0x1c0(%%rax),%%ymm14\n\t vmovdqu 0x1e0(%%rax),%%ymm15\n\t"
        "ud2\n\t"
        "lea ymm_out(%%rip),%%rax\n\t"
        "vmovdqu %%ymm0,0x000(%%rax)\n\t vmovdqu %%ymm1,0x020(%%rax)\n\t"
        "vmovdqu %%ymm2,0x040(%%rax)\n\t vmovdqu %%ymm3,0x060(%%rax)\n\t"
        "vmovdqu %%ymm4,0x080(%%rax)\n\t vmovdqu %%ymm5,0x0a0(%%rax)\n\t"
        "vmovdqu %%ymm6,0x0c0(%%rax)\n\t vmovdqu %%ymm7,0x0e0(%%rax)\n\t"
        "vmovdqu %%ymm8,0x100(%%rax)\n\t vmovdqu %%ymm9,0x120(%%rax)\n\t"
        "vmovdqu %%ymm10,0x140(%%rax)\n\t vmovdqu %%ymm11,0x160(%%rax)\n\t"
        "vmovdqu %%ymm12,0x180(%%rax)\n\t vmovdqu %%ymm13,0x1a0(%%rax)\n\t"
        "vmovdqu %%ymm14,0x1c0(%%rax)\n\t vmovdqu %%ymm15,0x1e0(%%rax)\n\t"
        "vzeroupper"
        ::: "rax", "memory", "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7", "xmm8",
            "xmm9", "xmm10", "xmm11", "xmm12", "xmm13", "xmm14", "xmm15" );
}

static volatile int handler_saw_ok = -1, handler_has_xstate = -1, nest_depth, nest_max, by_value;

typedef void (WINAPI *RtlRestoreContext_t)(CONTEXT *, EXCEPTION_RECORD *);
static RtlRestoreContext_t pRtlRestoreContext;
/* a context copied by value, with what follows it filled with garbage whose offsets would point
 * ~2 GB away if read as a CONTEXT_EX */
static struct { CONTEXT c; BYTE junk[0x400]; } __attribute__((aligned(64))) copied;

static LONG CALLBACK veh( EXCEPTION_POINTERS *ep )
{
    CONTEXT *ctx = ep->ContextRecord;
    DWORD len = 0;
    unsigned char *ymm;
    unsigned char want[16];

    if (ep->ExceptionRecord->ExceptionCode == 0xe0000002)
    {
        /* nested: raise again from inside the handler until 64 deep */
        if (++nest_depth > nest_max) nest_max = nest_depth;
        if (nest_depth < 64) RaiseException( 0xe0000002, 0, 0, NULL );
        nest_depth--;
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    if (ep->ExceptionRecord->ExceptionCode != STATUS_ILLEGAL_INSTRUCTION) return EXCEPTION_CONTINUE_SEARCH;
    if (by_value)
    {
        memset( copied.junk, 0x80, sizeof(copied.junk) );
        copied.c = *ctx;
        copied.c.ContextFlags |= CONTEXT_XSTATE;
        copied.c.Rip += 2;
        pRtlRestoreContext( &copied.c, NULL );
        return EXCEPTION_CONTINUE_SEARCH;  /* (not reached) */
    }
    ymm = pLocateXStateFeature ? pLocateXStateFeature( ctx, XSTATE_AVX, &len ) : NULL;
    handler_has_xstate = ymm && len >= 256;
    if (handler_has_xstate)
    {
        int ok = 1;
        for (int n = 0; n < 16; n++)
        {
            pattern( n, 0x40, want );
            if (memcmp( ymm + 16 * n, want, 16 )) ok = 0;
        }
        handler_saw_ok = ok;
        /* clobber the live uppers with AVX code of the handler's own */
        __asm__ volatile( "vpcmpeqd %%ymm0,%%ymm0,%%ymm0\n\t vmovdqa %%ymm0,%%ymm8\n\t vmovdqa %%ymm0,%%ymm15"
                          ::: "xmm0", "xmm8", "xmm15" );
        /* new uppers for YMM0-7 */
        for (int n = 0; n < 8; n++) pattern( n, 0x90, ymm + 16 * n );
    }
    ctx->Rip += 2;  /* past the ud2 */
    return EXCEPTION_CONTINUE_EXECUTION;
}

static void test_fault_frame(void)
{
    unsigned char want[16];
    int ok = 1;

    for (int n = 0; n < 16; n++)
    {
        memset( ymm_in[n], 0x11 * n, 16 );
        pattern( n, 0x40, ymm_in[n] + 16 );
    }
    fault_with_ymm();
    check( handler_has_xstate == 1, "exception context has the AVX component" );
    check( handler_saw_ok == 1, "handler sees the interrupted upper halves" );
    for (int n = 0; n < 16; n++)
    {
        pattern( n, n < 8 ? 0x90 : 0x40, want );
        if (memcmp( ymm_out[n] + 16, want, 16 ) || memcmp( ymm_out[n], ymm_in[n], 16 )) ok = 0;
    }
    check( ok, "continue: handler's YMM0-7 uppers, own YMM8-15 uppers (handler's AVX code did not leak)" );
}

/* thread spinning with YMM1 = (0x5a.. low, upper from `upper`), until `stop`; then it stores YMM1 */
static volatile LONG spin_stop, spin_ready;
static __attribute__((aligned(32))) unsigned char spin_in[32], spin_out[32];

static DWORD WINAPI spinner( void *arg )
{
    __asm__ volatile(
        "vmovdqu spin_in(%%rip),%%ymm1\n\t"
        "lock incl spin_ready(%%rip)\n"
        "1:\n\t vpaddd %%ymm2,%%ymm2,%%ymm2\n\t vpxor %%ymm3,%%ymm3,%%ymm3\n\t"
        "cmpl $0,spin_stop(%%rip)\n\t je 1b\n\t"
        "vmovdqu %%ymm1,spin_out(%%rip)\n\t vzeroupper"
        ::: "memory", "xmm1", "xmm2", "xmm3" );
    return 0;
}

static void test_cross_thread(void)
{
    DWORD len = 0, flags = CONTEXT_ALL | CONTEXT_XSTATE;
    CONTEXT *ctx = NULL;
    void *buf;
    unsigned char *ymm, want[16];
    HANDLE th;

    memset( spin_in, 0x5a, 16 );
    pattern( 1, 0x20, spin_in + 16 );
    th = CreateThread( NULL, 0, spinner, NULL, 0, NULL );
    while (!spin_ready) Sleep( 1 );
    Sleep( 20 );
    SuspendThread( th );
    pInitializeContext( NULL, flags, NULL, &len );
    buf = malloc( len );
    if (!pInitializeContext( buf, flags, &ctx, &len ))
    {
        check( 0, "InitializeContext(CONTEXT_XSTATE)" );
        ResumeThread( th );
        spin_stop = 1;
        WaitForSingleObject( th, INFINITE );
        return;
    }
    pSetXStateFeaturesMask( ctx, XSTATE_MASK_AVX );
    check( GetThreadContext( th, ctx ), "GetThreadContext(CONTEXT_XSTATE)" );
    ymm = pLocateXStateFeature( ctx, XSTATE_AVX, &len );
    pattern( 1, 0x20, want );
    check( ymm && !memcmp( ymm + 16, want, 16 ), "suspended thread's YMM1 upper" );
    if (ymm)
    {
        pattern( 1, 0xc0, ymm + 16 );
        check( SetThreadContext( th, ctx ), "SetThreadContext(CONTEXT_XSTATE)" );
    }
    ResumeThread( th );
    spin_stop = 1;
    WaitForSingleObject( th, INFINITE );
    pattern( 1, 0xc0, want );
    check( !memcmp( spin_out + 16, want, 16 ) && !memcmp( spin_out, spin_in, 16 ),
           "thread resumes with the YMM1 upper that was set" );
    CloseHandle( th );
    free( buf );
}

static void test_copy_and_nesting(void)
{
    DWORD len = 0, flags = CONTEXT_ALL | CONTEXT_XSTATE, l2 = 0;
    CONTEXT *a = NULL, *b = NULL;
    void *ba, *bb;
    unsigned char *ya, *yb;

    pInitializeContext( NULL, flags, NULL, &len );
    ba = malloc( len );
    bb = malloc( len );
    if (pInitializeContext( ba, flags, &a, &len ) && pInitializeContext( bb, flags, &b, &len ))
    {
        pSetXStateFeaturesMask( a, XSTATE_MASK_AVX );
        ya = pLocateXStateFeature( a, XSTATE_AVX, &l2 );
        if (ya) memset( ya, 0x77, 256 );
        check( pCopyContext( b, flags, a ), "CopyContext(CONTEXT_XSTATE)" );
        yb = pLocateXStateFeature( b, XSTATE_AVX, &l2 );
        check( ya && yb && !memcmp( ya, yb, 256 ), "CopyContext copies the YMM component" );
    }
    else check( 0, "InitializeContext for CopyContext" );
    free( ba );
    free( bb );
    RaiseException( 0xe0000002, 0, 0, NULL );
    check( nest_max == 64 && nest_depth == 0, "64 nested exceptions with XSTATE frames" );
}

static void test_by_value(void)
{
    int ok = 1;

    for (int n = 0; n < 16; n++)
    {
        memset( ymm_in[n], 0x21 * n + 3, 16 );
        pattern( n, 0x50, ymm_in[n] + 16 );
    }
    memset( ymm_out, 0, sizeof(ymm_out) );
    by_value = 1;
    fault_with_ymm();
    by_value = 0;
    for (int n = 0; n < 16; n++) if (memcmp( ymm_out[n], ymm_in[n], 16 )) ok = 0;
    check( ok, "RtlRestoreContext of a by-value copy (CONTEXT_XSTATE, garbage CONTEXT_EX) resumes" );
}

/* SetThreadContext with a by-value copy of a suspended thread's XSTATE context: accepted, and
 * the thread's YMM1 upper stays as it was */
static void test_set_by_value(void)
{
    DWORD len = 0, flags = CONTEXT_ALL | CONTEXT_XSTATE;
    CONTEXT *ctx = NULL;
    unsigned char want[16];
    void *buf;
    HANDLE th;

    spin_stop = spin_ready = 0;
    memset( spin_in, 0x6b, 16 );
    pattern( 1, 0x30, spin_in + 16 );
    th = CreateThread( NULL, 0, spinner, NULL, 0, NULL );
    while (!spin_ready) Sleep( 1 );
    SuspendThread( th );
    pInitializeContext( NULL, flags, NULL, &len );
    buf = malloc( len );
    if (pInitializeContext( buf, flags, &ctx, &len ))
    {
        pSetXStateFeaturesMask( ctx, XSTATE_MASK_AVX );
        GetThreadContext( th, ctx );
        memset( copied.junk, 0x80, sizeof(copied.junk) );
        copied.c = *ctx;
        check( SetThreadContext( th, &copied.c ), "SetThreadContext of a by-value copy" );
    }
    ResumeThread( th );
    spin_stop = 1;
    WaitForSingleObject( th, INFINITE );
    pattern( 1, 0x30, want );
    check( !memcmp( spin_out + 16, want, 16 ) && !memcmp( spin_out, spin_in, 16 ),
           "by-value Set leaves the thread's YMM as it was" );
    CloseHandle( th );
    free( buf );
}

/* threads that run VEX code and exit at once, while this thread suspends, gets, sets (with
 * XSTATE) and resumes them, and also gets them unsuspended */
static DWORD WINAPI short_lived( void *arg )
{
    __asm__ volatile( "vpcmpeqd %%ymm4,%%ymm4,%%ymm4\n\t vpaddd %%ymm4,%%ymm4,%%ymm5\n\t vzeroupper"
                      ::: "xmm4", "xmm5" );
    return 0;
}

static void test_exit_race(void)
{
    DWORD len = 0, flags = CONTEXT_ALL | CONTEXT_XSTATE;
    CONTEXT *ctx = NULL;
    void *buf;
    int rounds = 0;

    pInitializeContext( NULL, flags, NULL, &len );
    buf = malloc( len );
    if (!pInitializeContext( buf, flags, &ctx, &len ))
    {
        check( 0, "InitializeContext for the exit race" );
        return;
    }
    for (int i = 0; i < 400; i++)
    {
        HANDLE th = CreateThread( NULL, 0, short_lived, NULL, 0, NULL );
        for (int k = 0; k < 8; k++)
        {
            pSetXStateFeaturesMask( ctx, XSTATE_MASK_AVX );
            ctx->ContextFlags = flags;
            if (k & 1)
            {
                GetThreadContext( th, ctx );  /* running or gone: no YMM, no crash */
                continue;
            }
            if (SuspendThread( th ) == (DWORD)-1) break;
            if (GetThreadContext( th, ctx )) SetThreadContext( th, ctx );
            ResumeThread( th );
            rounds++;
        }
        WaitForSingleObject( th, INFINITE );
        /* and once more after it exited */
        ctx->ContextFlags = flags;
        GetThreadContext( th, ctx );
        SetThreadContext( th, ctx );
        CloseHandle( th );
    }
    printf( "xstate: exit race: %d suspended get/set rounds\n", rounds );
    check( 1, "Get/SetThreadContext racing thread exit (survived)" );
    free( buf );
}

int main( int argc, char **argv )
{
    HMODULE k32 = GetModuleHandleA( "kernel32.dll" );
    DWORD64 feats = 0;

    setvbuf( stdout, NULL, _IONBF, 0 );
    pGetEnabledXStateFeatures = (void *)GetProcAddress( k32, "GetEnabledXStateFeatures" );
    pInitializeContext = (void *)GetProcAddress( k32, "InitializeContext" );
    pSetXStateFeaturesMask = (void *)GetProcAddress( k32, "SetXStateFeaturesMask" );
    pLocateXStateFeature = (void *)GetProcAddress( k32, "LocateXStateFeature" );
    pCopyContext = (void *)GetProcAddress( k32, "CopyContext" );
    if (pGetEnabledXStateFeatures) feats = pGetEnabledXStateFeatures();
    printf( "xstate: GetEnabledXStateFeatures %#llx, PF_AVX %d PF_AVX2 %d\n", (unsigned long long)feats,
            IsProcessorFeaturePresent( PF_AVX_INSTRUCTIONS_AVAILABLE ),
            IsProcessorFeaturePresent( PF_AVX2_INSTRUCTIONS_AVAILABLE ) );
    if (argc > 1 && !strcmp( argv[1], "noavx" ))
    {
        check( !(feats & XSTATE_MASK_AVX), "AVX not reported (VMMATE_X86_XSTATE off)" );
        return failures ? 1 : (printf( "xstate: PASS\n" ), 0);
    }
    if (!(feats & XSTATE_MASK_AVX))
    {
        check( !(argc > 1 && !strcmp( argv[1], "avx" )), "AVX reported" );
        return failures ? 1 : (printf( "xstate: PASS (no AVX state: nothing else to check)\n" ), 0);
    }
    AddVectoredExceptionHandler( 1, veh );
    test_fault_frame();
    test_cross_thread();
    test_copy_and_nesting();
    pRtlRestoreContext = (void *)GetProcAddress( GetModuleHandleA( "ntdll.dll" ), "RtlRestoreContext" );
    if (pRtlRestoreContext) test_by_value();
    test_set_by_value();
    test_exit_race();
    if (failures) return 1;
    printf( "xstate: PASS\n" );
    return 0;
}
