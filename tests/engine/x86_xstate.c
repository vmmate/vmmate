/* x86_xstate.exe: YMM0-7 in i386 contexts of a WoW64 process on the ARM64 engine (docs/designs/x86-avx.md M3, the
 * i386 twin of x64_xstate.c; engine patch arm64ec/0047, crates/vmmate-xtajit pe/wowcpu.c, VMMATE_X86_XSTATE=all).
 *
 * 1. GetEnabledXStateFeatures reports AVX (argument "avx": required; "noavx": must be absent, the default-off check;
 *    no argument: report only).
 * 2. A fault with YMM0-7 set: the vectored handler finds the AVX component in its context (LocateXStateFeature) with
 *    the interrupted upper halves, runs AVX code of its own (clobbering the uppers), writes new uppers for YMM0-3 and
 *    continues: the interrupted code sees the handler's YMM0-3 uppers and its own YMM4-7 uppers.
 * 3. This thread's GetThreadContext(CONTEXT_XSTATE) shows YMM1's upper; RtlCaptureContext-free: the value is set by a
 *    VEX load right before the call (the call itself keeps it: wow64 does not touch YMM).
 * 4. A context copied by value (garbage where a CONTEXT_EX would be) with CONTEXT_XSTATE still set: NtContinue
 *    (RtlRestoreContext's path) takes it without YMM and without faulting.
 * 5. 32 nested exceptions with XSTATE frames.
 * Prints one "xstate32: <check> OK/FAIL" line per check and "xstate32: PASS" or exits 1.
 *
 * Build: i686-w64-mingw32-clang -O2 -mavx2 -o x86_xstate.exe x86_xstate.c
 */
#include <stdio.h>
#include <string.h>
#include <windows.h>

#ifndef XSTATE_AVX
#define XSTATE_AVX 2
#endif
#ifndef CONTEXT_XSTATE
#define CONTEXT_XSTATE (CONTEXT_i386 | 0x40)   /* (mingw's i386 headers lack it) */
#endif
#ifndef XSTATE_MASK_AVX
#define XSTATE_MASK_AVX (1ull << XSTATE_AVX)
#endif

static int failures;
static void check( int ok, const char *what )
{
    printf( "xstate32: %s %s\n", what, ok ? "OK" : "FAIL" );
    if (!ok) failures++;
}

typedef DWORD64 (WINAPI *GetEnabledXStateFeatures_t)(void);
typedef BOOL (WINAPI *InitializeContext_t)(void *, DWORD, CONTEXT **, DWORD *);
typedef BOOL (WINAPI *SetXStateFeaturesMask_t)(CONTEXT *, DWORD64);
typedef void *(WINAPI *LocateXStateFeature_t)(CONTEXT *, DWORD, DWORD *);
typedef NTSTATUS (WINAPI *NtContinue_t)(CONTEXT *, BOOLEAN);
static GetEnabledXStateFeatures_t pGetEnabledXStateFeatures;
static InitializeContext_t pInitializeContext;
static SetXStateFeaturesMask_t pSetXStateFeaturesMask;
static LocateXStateFeature_t pLocateXStateFeature;
static NtContinue_t pNtContinue;

static void pattern( int n, unsigned tag, unsigned char out[16] )
{
    for (int i = 0; i < 16; i++) out[i] = (unsigned char)(tag + 17 * n + i);
}

static __attribute__((aligned(32))) unsigned char ymm_in[8][32], ymm_out[8][32];
/* (memory operands: the handler runs between the loads and the stores, so no register holds them) */
static unsigned char * volatile ymm_in_p = &ymm_in[0][0], * volatile ymm_out_p = &ymm_out[0][0];

/* load YMM0-7 from ymm_in, fault (ud2), store YMM0-7 to ymm_out */
static void __attribute__((noinline)) fault_with_ymm(void)
{
    __asm__ volatile(
        "movl %0,%%eax\n\t"
        "vmovdqu 0x000(%%eax),%%ymm0\n\t vmovdqu 0x020(%%eax),%%ymm1\n\t"
        "vmovdqu 0x040(%%eax),%%ymm2\n\t vmovdqu 0x060(%%eax),%%ymm3\n\t"
        "vmovdqu 0x080(%%eax),%%ymm4\n\t vmovdqu 0x0a0(%%eax),%%ymm5\n\t"
        "vmovdqu 0x0c0(%%eax),%%ymm6\n\t vmovdqu 0x0e0(%%eax),%%ymm7\n\t"
        "ud2\n\t"
        "movl %1,%%eax\n\t"
        "vmovdqu %%ymm0,0x000(%%eax)\n\t vmovdqu %%ymm1,0x020(%%eax)\n\t"
        "vmovdqu %%ymm2,0x040(%%eax)\n\t vmovdqu %%ymm3,0x060(%%eax)\n\t"
        "vmovdqu %%ymm4,0x080(%%eax)\n\t vmovdqu %%ymm5,0x0a0(%%eax)\n\t"
        "vmovdqu %%ymm6,0x0c0(%%eax)\n\t vmovdqu %%ymm7,0x0e0(%%eax)\n\t"
        "vzeroupper"
        :: "m"(ymm_in_p), "m"(ymm_out_p)
        : "eax", "memory", "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7" );
}

static volatile int handler_saw_ok = -1, handler_has_xstate = -1, nest_depth, nest_max, by_value;
static struct { CONTEXT c; BYTE junk[0x400]; } __attribute__((aligned(64))) copied;

static LONG CALLBACK veh( EXCEPTION_POINTERS *ep )
{
    CONTEXT *ctx = ep->ContextRecord;
    DWORD len = 0;
    unsigned char *ymm;
    unsigned char want[16];

    if (ep->ExceptionRecord->ExceptionCode == 0xe0000002)
    {
        if (++nest_depth > nest_max) nest_max = nest_depth;
        if (nest_depth < 32) RaiseException( 0xe0000002, 0, 0, NULL );
        nest_depth--;
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    if (ep->ExceptionRecord->ExceptionCode != STATUS_ILLEGAL_INSTRUCTION) return EXCEPTION_CONTINUE_SEARCH;
    if (by_value)
    {
        memset( copied.junk, 0x80, sizeof(copied.junk) );
        copied.c = *ctx;
        copied.c.ContextFlags |= CONTEXT_XSTATE;
        copied.c.Eip += 2;
        pNtContinue( &copied.c, FALSE );
        return EXCEPTION_CONTINUE_SEARCH;  /* (not reached) */
    }
    ymm = pLocateXStateFeature ? pLocateXStateFeature( ctx, XSTATE_AVX, &len ) : NULL;
    handler_has_xstate = ymm && len >= 128;
    if (handler_has_xstate)
    {
        int ok = 1;
        for (int n = 0; n < 8; n++)
        {
            pattern( n, 0x40, want );
            if (memcmp( ymm + 16 * n, want, 16 )) ok = 0;
        }
        handler_saw_ok = ok;
        __asm__ volatile( "vpcmpeqd %%ymm0,%%ymm0,%%ymm0\n\t vmovdqa %%ymm0,%%ymm4\n\t vmovdqa %%ymm0,%%ymm7"
                          ::: "xmm0", "xmm4", "xmm7" );
        for (int n = 0; n < 4; n++) pattern( n, 0x90, ymm + 16 * n );
    }
    ctx->Eip += 2;  /* past the ud2 */
    return EXCEPTION_CONTINUE_EXECUTION;
}

static void fill_in(void)
{
    for (int n = 0; n < 8; n++)
    {
        memset( ymm_in[n], 0x11 * n, 16 );
        pattern( n, 0x40, ymm_in[n] + 16 );
    }
    memset( ymm_out, 0, sizeof(ymm_out) );
}

static void test_fault_frame(void)
{
    unsigned char want[16];
    int ok = 1;

    fill_in();
    fault_with_ymm();
    check( handler_has_xstate == 1, "handler context has the AVX component" );
    check( handler_saw_ok == 1, "handler sees the interrupted YMM0-7 uppers" );
    for (int n = 0; n < 8; n++)
    {
        pattern( n, n < 4 ? 0x90 : 0x40, want );
        if (memcmp( ymm_out[n] + 16, want, 16 )) ok = 0;
    }
    check( ok, "continue loads the handler's YMM0-3 uppers and keeps YMM4-7" );
}

static void test_own_context(void)
{
    static __attribute__((aligned(32))) unsigned char v[32];
    BYTE buf[2048];
    CONTEXT *ctx;
    DWORD len = sizeof(buf), ylen = 0;
    unsigned char *ymm, want[16];

    if (!pInitializeContext || !pInitializeContext( buf, CONTEXT_FULL | CONTEXT_XSTATE, &ctx, &len ) ||
        !pSetXStateFeaturesMask( ctx, XSTATE_MASK_AVX ))
    {
        check( 0, "InitializeContext with CONTEXT_XSTATE" );
        return;
    }
    memset( v, 0, 16 );
    pattern( 1, 0x60, v + 16 );
    __asm__ volatile( "vmovdqu %0,%%ymm1" :: "m"(v) : "xmm1" );
    check( GetThreadContext( GetCurrentThread(), ctx ), "GetThreadContext(self, XSTATE)" );
    ymm = pLocateXStateFeature( ctx, XSTATE_AVX, &ylen );
    pattern( 1, 0x60, want );
    check( ymm && ylen >= 128 && !memcmp( ymm + 16, want, 16 ), "own context shows YMM1's upper" );
    if (!(ymm && ylen >= 128 && !memcmp( ymm + 16, want, 16 )))
    {
        LONG *ex = (LONG *)(ctx + 1);  /* CONTEXT_EX: All, Legacy, XState (Offset, Length) */
        BYTE *xs = (BYTE *)ex + ex[4];
        printf( "xstate32: ctx %p flags %#lx ex all %ld/%lu legacy %ld/%lu xstate %ld/%lu mask %#llx comp %#llx ymm %p len %lu\n",
                (void *)ctx, ctx->ContextFlags, ex[0], (ULONG)ex[1], ex[2], (ULONG)ex[3], ex[4], (ULONG)ex[5],
                *(unsigned long long *)xs, *(unsigned long long *)(xs + 8), (void *)ymm, ylen );
    }
    __asm__ volatile( "vzeroupper" );
}

static void test_by_value(void)
{
    fill_in();
    by_value = 1;
    fault_with_ymm();
    by_value = 0;
    check( 1, "context copied by value continues (no fault)" );
}

static void test_nested(void)
{
    nest_depth = nest_max = 0;
    RaiseException( 0xe0000002, 0, 0, NULL );
    check( nest_max == 32, "32 nested exceptions with XSTATE frames" );
}

int main( int argc, char **argv )
{
    HMODULE k32 = GetModuleHandleA( "kernel32.dll" ), nt = GetModuleHandleA( "ntdll.dll" );
    DWORD64 features;
    const char *mode = argc > 1 ? argv[1] : "";

    pGetEnabledXStateFeatures = (void *)GetProcAddress( k32, "GetEnabledXStateFeatures" );
    pInitializeContext = (void *)GetProcAddress( k32, "InitializeContext" );
    pSetXStateFeaturesMask = (void *)GetProcAddress( k32, "SetXStateFeaturesMask" );
    pLocateXStateFeature = (void *)GetProcAddress( k32, "LocateXStateFeature" );
    pNtContinue = (void *)GetProcAddress( nt, "NtContinue" );
    features = pGetEnabledXStateFeatures ? pGetEnabledXStateFeatures() : 0;
    printf( "xstate32: enabled features %#llx\n", (unsigned long long)features );
    if (!strcmp( mode, "noavx" ))
    {
        check( !(features & XSTATE_MASK_AVX), "AVX absent by default" );
        goto done;
    }
    if (!(features & XSTATE_MASK_AVX))
    {
        check( strcmp( mode, "avx" ) != 0, "AVX enabled" );
        goto done;
    }
    AddVectoredExceptionHandler( 1, veh );
    test_fault_frame();
    test_own_context();
    test_by_value();
    test_nested();
done:
    printf( "xstate32: %s\n", failures ? "FAIL" : "PASS" );
    return failures ? 1 : 0;
}
