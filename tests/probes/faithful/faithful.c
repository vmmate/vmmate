/* faithful.exe (x86_64 and i686): the x86 faithfulness kit (docs/designs/x86-avx.md §9, milestone M5).
 *
 * Label-and-correctness only.
 * These probes check that the x86 runtime behaves like a Windows 11 machine on bare-metal
 * Intel hardware in cases that are easy to get wrong (privileged instructions,
 * code-page reads, self-modifying code, the trap flag, debug registers, RDTSC, CPUID versus the OS's
 * feature reports, execute faults, and waits under concurrent code-page reads).
 *
 * The oracle is Windows, not Rosetta: Wine's ntdll:exception tables (which run on real Windows in
 * WineHQ's CI), the Intel SDM, and Windows' documented behaviour. Each result line is
 *   PASS <id> <detail>   behaves as Windows does
 *   FAIL <id> <detail>   differs from Windows (the runner keeps a list of known-open ids)
 *   INFO <id> <detail>   recorded, no single Windows answer (UMIP, RDPMC, unadvertised ISA, timings)
 * and the last line is "faithful: <p> pass, <f> fail, <i> info". Exit 0 when no FAIL, else 1, 2 on a
 * detected deadlock (the stress watchdog prints every worker's IP first).
 *
 * Usage: faithful.exe [stress-seconds (default 3)] [only-section]
 * Build: x86_64-w64-mingw32-gcc -O1 faithful.c -o faithful_x64.exe
 *        i686-w64-mingw32-gcc   -O1 faithful.c -o faithful_x86.exe
 */
#define _WIN32_WINNT 0x0a00
#include <windows.h>
#include <winternl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <string.h>
#include <cpuid.h>
#include <x86intrin.h>

#ifdef _WIN64
#define IP(c) ((c)->Rip)
#define SP(c) ((c)->Rsp)
#define AX(c) ((c)->Rax)
#define ARCH "x64"
#else
#define IP(c) ((c)->Eip)
#define SP(c) ((c)->Esp)
#define AX(c) ((c)->Eax)
#define ARCH "x86"
#endif

#ifndef STATUS_ASSERTION_FAILURE
#define STATUS_ASSERTION_FAILURE ((DWORD)0xC0000420)
#endif
#define ST_OK 0u
#define ST_AV ((DWORD)0xC0000005)
#define ST_PRIV ((DWORD)0xC0000096)
#define ST_ILL ((DWORD)0xC000001D)
#define ST_BP ((DWORD)0x80000003)
#define ST_SS ((DWORD)0x80000004)
#define ST_GUARD ((DWORD)0x80000001)
#define SENTINEL ((ULONG_PTR)0x5e5e5e5e)

static int n_pass, n_fail, n_info;
static const char *only;

static void line( const char *tag, const char *id, const char *fmt, ... )
{
    va_list ap;
    printf( "%s %s ", tag, id );
    va_start( ap, fmt );
    vprintf( fmt, ap );
    va_end( ap );
    printf( "\n" );
    fflush( stdout );
}
#define PASS(id, ...) (n_pass++, line( "PASS", id, __VA_ARGS__ ))
#define FAIL(id, ...) (n_fail++, line( "FAIL", id, __VA_ARGS__ ))
#define INFO(id, ...) (n_info++, line( "INFO", id, __VA_ARGS__ ))
#define CHECK(ok, id, ...) ((ok) ? PASS( id, __VA_ARGS__ ) : FAIL( id, __VA_ARGS__ ))

static int section( const char *name )
{
    return !only || !strcmp( only, name );
}

/* ---------------------------------------------------------------------------------------------- */
/* CPUID helpers                                                                                   */

static void cpuid( unsigned leaf, unsigned sub, unsigned r[4] )
{
    __cpuid_count( leaf, sub, r[0], r[1], r[2], r[3] );
}

static unsigned max_basic, max_ext;
static unsigned l1[4], l7[4], l81[4];
static unsigned long long xcr0;

static void cpuid_init(void)
{
    unsigned r[4];
    cpuid( 0, 0, r ); max_basic = r[0];
    cpuid( 1, 0, l1 );
    if (max_basic >= 7) cpuid( 7, 0, l7 );
    cpuid( 0x80000000, 0, r ); max_ext = r[0];
    if (max_ext >= 0x80000001) cpuid( 0x80000001, 0, l81 );
    if (l1[2] & (1u << 27)) /* OSXSAVE */
    {
        unsigned lo, hi;
        __asm__ volatile( "xgetbv" : "=a"(lo), "=d"(hi) : "c"(0) );
        xcr0 = ((unsigned long long)hi << 32) | lo;
    }
}

#define ECX1(b) ((l1[2] >> (b)) & 1)
#define EDX1(b) ((l1[3] >> (b)) & 1)
#define EBX7(b) ((l7[1] >> (b)) & 1)
#define ECX7(b) ((l7[2] >> (b)) & 1)
#define EDX81(b) ((l81[3] >> (b)) & 1)
#define ECX81(b) ((l81[2] >> (b)) & 1)
#define OS_AVX (ECX1(27) && (xcr0 & 6) == 6)

/* ---------------------------------------------------------------------------------------------- */
/* The code-buffer runner: one snippet in its own 64 KiB allocation, called as a function, with a   */
/* vectored handler that records the first exception and resumes where the case says.              */

static unsigned char *buf;           /* 64 KiB, one allocation */
static struct
{
    volatile int active;
    int resume_off;                  /* >= 0: resume at buf + off; < 0: emulate the snippet's ret */
    DWORD restore_prot;              /* != 0: VirtualProtect(buf) to it in the handler */
    int count;
    DWORD code;
    void *addr;
    ULONG_PTR ip;
    ULONG n;
    ULONG_PTR info[3];
} rb;

/* debug-register / trap-flag tests */
static volatile int tf_active, dr_active;
static ULONG_PTR tf_ips[32];
static volatile int tf_n;
static ULONG_PTR tf_stop;
static struct { int count; DWORD code; void *addr; ULONG_PTR dr6; } dr;

static LONG WINAPI veh( EXCEPTION_POINTERS *e )
{
    EXCEPTION_RECORD *rec = e->ExceptionRecord;
    CONTEXT *c = e->ContextRecord;

    if (tf_active && rec->ExceptionCode == ST_SS)
    {
        if (tf_n < 32) tf_ips[tf_n] = IP( c );
        tf_n++;
        if (IP( c ) == tf_stop || tf_n >= 32) c->EFlags &= ~0x100u;
        else c->EFlags |= 0x100u;
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    if (dr_active && rec->ExceptionCode == ST_SS)
    {
        if (!dr.count++) { dr.code = rec->ExceptionCode; dr.addr = rec->ExceptionAddress; dr.dr6 = c->Dr6; }
        c->Dr7 = 0;
        c->EFlags |= 0x10000u; /* RF: an instruction breakpoint does not fire again on resume */
        if (dr.count > 4) { IP( c ) = *(ULONG_PTR *)SP( c ); SP( c ) += sizeof(void *); AX( c ) = SENTINEL; }
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    if (!rb.active) return EXCEPTION_CONTINUE_SEARCH;
    if (!rb.count++)
    {
        rb.code = rec->ExceptionCode;
        rb.addr = rec->ExceptionAddress;
        rb.ip = IP( c );
        rb.n = rec->NumberParameters;
        for (int i = 0; i < 3; i++) rb.info[i] = i < (int)rec->NumberParameters ? rec->ExceptionInformation[i] : 0;
    }
    if (rb.restore_prot)
    {
        DWORD old;
        VirtualProtect( buf, 0x1000, rb.restore_prot, &old );
        rb.restore_prot = 0;
    }
    if (rb.resume_off >= 0 && rb.count <= 2) IP( c ) = (ULONG_PTR)buf + rb.resume_off;
    else
    {
        /* the snippet faulted at its top level (nothing pushed): return to the caller with a sentinel */
        IP( c ) = *(ULONG_PTR *)SP( c );
        SP( c ) += sizeof(void *);
        AX( c ) = SENTINEL;
    }
    return EXCEPTION_CONTINUE_EXECUTION;
}

static void flush_buf( size_t len )
{
    FlushInstructionCache( GetCurrentProcess(), buf, len );
}

/* run `code` from buf with protection `prot`; `restore` is set in the handler before resuming */
static ULONG_PTR run_snippet( const unsigned char *code, size_t len, DWORD prot, DWORD restore, int resume_off )
{
    DWORD old;
    ULONG_PTR ret;
    VirtualProtect( buf, 0x1000, PAGE_EXECUTE_READWRITE, &old );
    memset( buf, 0xc3, 0x100 );
    memcpy( buf, code, len );
    flush_buf( 0x100 );
    if (prot != PAGE_EXECUTE_READWRITE) VirtualProtect( buf, 0x1000, prot, &old );
    memset( (void *)&rb, 0, sizeof(rb) );
    rb.resume_off = resume_off;
    rb.restore_prot = restore;
    rb.active = 1;
    ret = ((ULONG_PTR (*)(void))buf)();
    rb.active = 0;
    VirtualProtect( buf, 0x1000, PAGE_EXECUTE_READWRITE, &old );
    return ret;
}

/* ---------------------------------------------------------------------------------------------- */
/* 1. Exception codes of privileged and odd instructions (Wine's ntdll:exception tables, run on    */
/*    Windows by WineHQ, plus the Intel SDM for the ones Wine's table lacks).                       */

enum { BOTH, ONLY64, ONLY32 };
enum { HARD, SOFT };                 /* SOFT: no single Windows answer, mismatch is INFO */
enum { P_NONE, P_BUF, P_VAL };       /* how ExceptionInformation[1] is checked */

struct xcase
{
    const char *id;
    int bits, soft;
    unsigned char code[24];
    int len, off, ilen;
    DWORD status;
    int nparams;                     /* < 0: not checked */
    ULONG_PTR p0;
    int p1kind;
    ULONG_PTR p1;
    int ctx_at;                      /* the context's IP must be the exception address */
    DWORD prot, restore;
};

#define NEG4 ((ULONG_PTR)-4)
static const struct xcase xcases[] =
{
    /* privileged instructions: #GP at CPL 3, STATUS_PRIVILEGED_INSTRUCTION (Wine table 0-13, 18-27) */
    { "priv.sti",       BOTH, HARD, { 0xfb, 0xc3 }, 2, 0, 1, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.cli",       BOTH, HARD, { 0xfa, 0xc3 }, 2, 0, 1, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.hlt",       BOTH, HARD, { 0xf4, 0xc3 }, 2, 0, 1, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.insb",      BOTH, HARD, { 0x6c, 0xc3 }, 2, 0, 1, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.outsb",     BOTH, HARD, { 0x6e, 0xc3 }, 2, 0, 1, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.in_imm",    BOTH, HARD, { 0xe4, 0x11, 0xc3 }, 3, 0, 2, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.out_imm",   BOTH, HARD, { 0xe7, 0x11, 0xc3 }, 3, 0, 2, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.in_dx",     BOTH, HARD, { 0xed, 0xc3 }, 2, 0, 1, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.out_dx",    BOTH, HARD, { 0xee, 0xc3 }, 2, 0, 1, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.mov_r_cr0", BOTH, HARD, { 0x0f, 0x20, 0xc0, 0xc3 }, 4, 0, 3, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    /* `mov rbx, cr3`: Rosetta raises #UD, Windows STATUS_PRIVILEGED_INSTRUCTION */
    { "priv.mov_r_cr3", BOTH, HARD, { 0x0f, 0x20, 0xdb, 0xc3 }, 4, 0, 3, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.mov_cr3_r", BOTH, HARD, { 0x0f, 0x22, 0xd8, 0xc3 }, 4, 0, 3, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.mov_r_cr4", BOTH, HARD, { 0x0f, 0x20, 0xe0, 0xc3 }, 4, 0, 3, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.mov_r_cr8", ONLY64, HARD, { 0x44, 0x0f, 0x20, 0xc0, 0xc3 }, 5, 0, 4, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.mov_r_dr0", BOTH, HARD, { 0x0f, 0x21, 0xc0, 0xc3 }, 4, 0, 3, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.mov_r_dr7", BOTH, HARD, { 0x0f, 0x21, 0xf8, 0xc3 }, 4, 0, 3, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.mov_dr7_r", BOTH, HARD, { 0x0f, 0x23, 0xf8, 0xc3 }, 4, 0, 3, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    /* SDM: CPL != 0 -> #GP(0) */
    { "priv.rdmsr",     BOTH, HARD, { 0x0f, 0x32, 0xc3 }, 3, 0, 2, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.wrmsr",     BOTH, HARD, { 0x0f, 0x30, 0xc3 }, 3, 0, 2, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.invd",      BOTH, HARD, { 0x0f, 0x08, 0xc3 }, 3, 0, 2, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.wbinvd",    BOTH, HARD, { 0x0f, 0x09, 0xc3 }, 3, 0, 2, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.clts",      BOTH, HARD, { 0x0f, 0x06, 0xc3 }, 3, 0, 2, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    { "priv.swapgs",    ONLY64, HARD, { 0x0f, 0x01, 0xf8, 0xc3 }, 4, 0, 3, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    /* RDPMC: #GP unless CR4.PCE; Windows' setting is not documented */
    { "priv.rdpmc",     BOTH, SOFT, { 0x31, 0xc9, 0x0f, 0x33, 0xc3 }, 5, 2, 2, ST_PRIV, 0, 0, P_NONE, 0, 1 },
    /* UMIP-class reads: values on parts without UMIP, #GP with UMIP enabled (soft) */
    { "umip.smsw",      BOTH, SOFT, { 0x0f, 0x01, 0xe0, 0xc3 }, 4, 0, 3, ST_OK, -1 },
    { "umip.str",       BOTH, SOFT, { 0x0f, 0x00, 0xc8, 0xc3 }, 4, 0, 3, ST_OK, -1 },
    { "umip.sldt",      BOTH, SOFT, { 0x0f, 0x00, 0xc0, 0xc3 }, 4, 0, 3, ST_OK, -1 },

    /* breakpoints and traps */
    { "bp.int3",        BOTH, HARD, { 0xcc, 0xc3 }, 2, 0, 1, ST_BP, -1, 0, P_NONE, 0, 1 },
    /* the long form: Windows' trap handler backs the IP up one byte, so the address is the 03 byte
     * (P. Ferrie, "The Ultimate Anti-Debugging Reference", 2011, INT 3 long form) */
    { "bp.int_3_long",  BOTH, HARD, { 0xcd, 0x03, 0xc3 }, 3, 1, 1, ST_BP, -1, 0, P_NONE, 0, 0 },
    { "bp.icebp",       BOTH, HARD, { 0xf1, 0x90, 0xc3 }, 3, 1, 1, ST_SS, -1, 0, P_NONE, 0, 0 },
    { "bp.int2c",       BOTH, HARD, { 0xcd, 0x2c, 0xc3 }, 3, 0, 2, STATUS_ASSERTION_FAILURE, 0, 0, P_NONE, 0, 1 },
    { "bp.int2d",       ONLY64, HARD, { 0xb8, 0xb8, 0xb8, 0xb8, 0xb8, 0xcd, 0x2d, 0xfa, 0xc3 }, 9, 7, 1, ST_BP, 1, 0xb8b8b8b8 },
    { "bp.int2d_print", ONLY64, HARD, { 0xb8, 0x01, 0x00, 0x00, 0x00, 0xcd, 0x2d, 0xfa, 0xc3 }, 9, 8, 0, ST_OK, -1 },
    { "ill.ud2",        BOTH, HARD, { 0x0f, 0x0b, 0xc3 }, 3, 0, 2, ST_ILL, 0, 0, P_NONE, 0, 1 },
    /* an interrupt gate the user may not use: #GP(vector) -> access violation reading -1 */
    { "av.int_ff",      BOTH, HARD, { 0xcd, 0xff, 0xc3 }, 3, 0, 2, ST_AV, 2, 0, P_VAL, (ULONG_PTR)-1, 1 },
    /* reads and writes of the top of the address space */
#ifdef _WIN64
    { "av.read_top",    ONLY64, HARD, { 0xa1, 0xfc, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xc3 }, 10, 0, 9, ST_AV, 2, 0, P_VAL, NEG4, 1 },
    { "av.write_top",   ONLY64, HARD, { 0xa3, 0xfc, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xc3 }, 10, 0, 9, ST_AV, 2, 1, P_VAL, NEG4, 1 },
#else
    { "av.read_top",    ONLY32, HARD, { 0xa1, 0xfc, 0xff, 0xff, 0xff, 0xc3 }, 6, 0, 5, ST_AV, 2, 0, P_VAL, NEG4, 1 },
    { "av.write_top",   ONLY32, HARD, { 0xa3, 0xfc, 0xff, 0xff, 0xff, 0xc3 }, 6, 0, 5, ST_AV, 2, 1, P_VAL, NEG4, 1 },
#endif

    /* execute faults. nx.gs_readonly is the CrossOver 26.1 Wine-side Blizzard fix's own test
     * (ntdll:exception, x86_64 table entry 43): `mov rax, gs:[0x30]; ret` in a PAGE_READONLY page must
     * raise an access violation with ExceptionInformation = { EXCEPTION_EXECUTE_FAULT (8), address },
     * not be "fixed up" as a bad %gs and retried forever. The handler makes the page executable and
     * resumes at the same instruction, which then returns the TEB. */
    { "nx.gs_readonly", ONLY64, HARD, { 0x65, 0x48, 0x8b, 0x04, 0x25, 0x30, 0x00, 0x00, 0x00, 0xc3 }, 10, 0, 0,
      ST_AV, 2, 8, P_BUF, 0, 1, PAGE_READONLY, PAGE_EXECUTE_READ },
    { "nx.gs_readwrite", ONLY64, HARD, { 0x65, 0x48, 0x8b, 0x04, 0x25, 0x30, 0x00, 0x00, 0x00, 0xc3 }, 10, 0, 0,
      ST_AV, 2, 8, P_BUF, 0, 1, PAGE_READWRITE, PAGE_EXECUTE_READ },
    { "nx.gs_noaccess", ONLY64, HARD, { 0x65, 0x48, 0x8b, 0x04, 0x25, 0x30, 0x00, 0x00, 0x00, 0xc3 }, 10, 0, 0,
      ST_AV, 2, 8, P_BUF, 0, 1, PAGE_NOACCESS, PAGE_EXECUTE_READ },
    /* a guard page executed: STATUS_GUARD_PAGE_VIOLATION { 8, address }, the guard bit cleared, retried */
    { "nx.guard_exec",  ONLY64, HARD, { 0x65, 0x48, 0x8b, 0x04, 0x25, 0x30, 0x00, 0x00, 0x00, 0xc3 }, 10, 0, 0,
      ST_GUARD, 2, 8, P_BUF, 0, 1, PAGE_EXECUTE_READ | PAGE_GUARD, 0 },
    /* i386: `mov eax, fs:[0x18]; ret` (the TEB); the expected fault needs DEP on (checked at run time) */
    { "nx.fs_readonly", ONLY32, HARD, { 0x64, 0xa1, 0x18, 0x00, 0x00, 0x00, 0xc3 }, 7, 0, 0,
      ST_AV, 2, 8, P_BUF, 0, 1, PAGE_READONLY, PAGE_EXECUTE_READ },
    { "nx.guard_exec",  ONLY32, HARD, { 0x64, 0xa1, 0x18, 0x00, 0x00, 0x00, 0xc3 }, 7, 0, 0,
      ST_GUARD, 2, 8, P_BUF, 0, 1, PAGE_EXECUTE_READ | PAGE_GUARD, 0 },
};

static const char *stname( DWORD s )
{
    switch (s)
    {
    case ST_OK: return "none";
    case ST_AV: return "ACCESS_VIOLATION";
    case ST_PRIV: return "PRIVILEGED_INSTRUCTION";
    case ST_ILL: return "ILLEGAL_INSTRUCTION";
    case ST_BP: return "BREAKPOINT";
    case ST_SS: return "SINGLE_STEP";
    case ST_GUARD: return "GUARD_PAGE_VIOLATION";
    case STATUS_ASSERTION_FAILURE: return "ASSERTION_FAILURE";
    default: return "other";
    }
}

static int dep_on(void)
{
#ifdef _WIN64
    return 1; /* always on for 64-bit processes */
#else
    /* GetProcessDEPPolicy( process, flags, permanent ): stdcall with three parameters. A two-parameter
     * prototype here once made kernel32 write *permanent through a stale stack slot (the probe's own
     * .rdata) and return with ESP 4 bytes off, which looked like an emulator crash at nx.fs_readonly */
    BOOL (WINAPI *get)(HANDLE, DWORD *, BOOL *) = (void *)GetProcAddress( GetModuleHandleA( "kernel32.dll" ), "GetProcessDEPPolicy" );
    DWORD flags = 0;
    BOOL perm = FALSE;
    return get && get( GetCurrentProcess(), &flags, &perm ) && (flags & 1);
#endif
}

static void test_xcases(void)
{
    char d[256];
    for (size_t i = 0; i < sizeof(xcases) / sizeof(xcases[0]); i++)
    {
        const struct xcase *x = &xcases[i];
        DWORD prot = x->prot ? x->prot : PAGE_EXECUTE_READWRITE;
        ULONG_PTR ret;
        int ok = 1, nx = !strncmp( x->id, "nx.", 3 );
#ifdef _WIN64
        if (x->bits == ONLY32) continue;
#else
        if (x->bits == ONLY64) continue;
#endif
        ret = run_snippet( x->code, x->len, prot, x->restore, x->status == ST_OK ? -1 : x->off + x->ilen );
        if (x->status == ST_OK)
        {
            if (rb.count) ok = 0;
            if (rb.count) snprintf( d, sizeof(d), "%s %08lx at +%ld (expected none)", stname( rb.code ), rb.code,
                                    (long)((unsigned char *)rb.addr - buf) );
            else snprintf( d, sizeof(d), "no exception, eax %#lx", (unsigned long)ret );
        }
        else
        {
            ULONG_PTR want_addr = (ULONG_PTR)buf + x->off;
            if (rb.count != 1 || rb.code != x->status || (ULONG_PTR)rb.addr != want_addr) ok = 0;
            if (x->ctx_at && rb.ip != (ULONG_PTR)rb.addr) ok = 0;
            if (x->nparams >= 0 && (int)rb.n != x->nparams) ok = 0;
            if (x->nparams >= 1 && rb.info[0] != x->p0) ok = 0;
            if (x->p1kind == P_BUF && rb.info[1] != (ULONG_PTR)buf) ok = 0;
            if (x->p1kind == P_VAL && rb.info[1] != x->p1) ok = 0;
            if (rb.count)
                snprintf( d, sizeof(d), "%s %08lx at +%ld ip +%ld params %lu {%#lx, %#lx} x%d (expected %s at +%d%s)",
                          stname( rb.code ), rb.code, (long)((unsigned char *)rb.addr - buf),
                          (long)((unsigned char *)rb.ip - buf), rb.n, (unsigned long)rb.info[0],
                          (unsigned long)rb.info[1], rb.count, stname( x->status ), x->off,
                          x->ctx_at ? ", ip there" : "" );
            else
                snprintf( d, sizeof(d), "no exception, returned %#lx (expected %s at +%d)", (unsigned long)ret,
                          stname( x->status ), x->off );
            /* after an execute fault the handler made the page executable: the retry returns the TEB */
            if (nx && rb.count && ret != (ULONG_PTR)NtCurrentTeb())
            {
                ok = 0;
                strncat( d, ", retry did not return the TEB", sizeof(d) - strlen( d ) - 1 );
            }
        }
        if (nx && !dep_on()) INFO( x->id, "DEP off for this process: %s", d );
        else if (x->soft) INFO( x->id, "%s", d );
        else CHECK( ok, x->id, "%s", d );
    }
}

/* ---------------------------------------------------------------------------------------------- */
/* 2. Advertised ISA executes (CPUID bit set => no #UD). Unadvertised forms: recorded only.         */

struct isa { const char *id; int bit; unsigned char code[16]; int len; };

static int isa_bit( const char *id )
{
    if (!strcmp( id, "isa.popcnt" )) return ECX1( 23 );
    if (!strcmp( id, "isa.aesni" )) return ECX1( 25 );
    if (!strcmp( id, "isa.pclmulqdq" )) return ECX1( 1 );
    if (!strcmp( id, "isa.movbe" )) return ECX1( 22 );
    if (!strcmp( id, "isa.rdrand" )) return ECX1( 30 );
    if (!strcmp( id, "isa.rdseed" )) return EBX7( 18 );
    if (!strcmp( id, "isa.adx" )) return EBX7( 19 );
    if (!strcmp( id, "isa.rdtscp" )) return EDX81( 27 );
    if (!strcmp( id, "isa.rdpid" )) return ECX7( 22 );
    if (!strcmp( id, "isa.avx" )) return ECX1( 28 ) && OS_AVX;
    if (!strcmp( id, "isa.avx2" )) return EBX7( 5 ) && OS_AVX;
    if (!strcmp( id, "isa.fma" )) return ECX1( 12 ) && OS_AVX;
    if (!strcmp( id, "isa.f16c" )) return ECX1( 29 ) && OS_AVX;
    if (!strcmp( id, "isa.bmi1" )) return EBX7( 3 );
    if (!strcmp( id, "isa.bmi2" )) return EBX7( 8 );
    if (!strcmp( id, "isa.sha" )) return EBX7( 29 );
    if (!strcmp( id, "isa.vaes" )) return ECX7( 9 ) && OS_AVX;
    if (!strcmp( id, "isa.vpclmulqdq" )) return ECX7( 10 ) && OS_AVX;
    return 0;
}

static const struct isa isas[] =
{
    { "isa.popcnt",     0, { 0xf3, 0x0f, 0xb8, 0xc0, 0xc3 }, 5 },
    { "isa.aesni",      0, { 0x66, 0x0f, 0x38, 0xdc, 0xc0, 0xc3 }, 6 },                 /* aesenc xmm0, xmm0 */
    { "isa.pclmulqdq",  0, { 0x66, 0x0f, 0x3a, 0x44, 0xc0, 0x00, 0xc3 }, 7 },
    { "isa.movbe",      0, { 0x0f, 0x38, 0xf0, 0x04, 0x24, 0xc3 }, 6 },                 /* movbe eax, [esp/rsp] */
    { "isa.rdrand",     0, { 0x0f, 0xc7, 0xf0, 0xc3 }, 4 },
    { "isa.rdseed",     0, { 0x0f, 0xc7, 0xf8, 0xc3 }, 4 },
    { "isa.adx",        0, { 0x66, 0x0f, 0x38, 0xf6, 0xc0, 0xc3 }, 6 },                 /* adcx eax, eax */
    { "isa.rdtscp",     0, { 0x0f, 0x01, 0xf9, 0xc3 }, 4 },                             /* rdtscp (ecx is volatile) */
    { "isa.rdpid",      0, { 0xf3, 0x0f, 0xc7, 0xf8, 0xc3 }, 5 },
    { "isa.avx",        0, { 0xc5, 0xfc, 0x58, 0xc0, 0xc5, 0xf8, 0x77, 0xc3 }, 8 },     /* vaddps ymm0; vzeroupper */
    { "isa.avx2",       0, { 0xc5, 0xfd, 0xfe, 0xc0, 0xc5, 0xf8, 0x77, 0xc3 }, 8 },     /* vpaddd ymm0 */
    { "isa.fma",        0, { 0xc4, 0xe2, 0x79, 0xa8, 0xc0, 0xc3 }, 6 },                 /* vfmadd213ps xmm0 */
    { "isa.f16c",       0, { 0xc4, 0xe2, 0x79, 0x13, 0xc0, 0xc3 }, 6 },                 /* vcvtph2ps xmm0, xmm0 */
    { "isa.bmi1",       0, { 0xc4, 0xe2, 0x78, 0xf2, 0xc0, 0xc3 }, 6 },                 /* andn eax, eax, eax */
    { "isa.bmi2",       0, { 0xc4, 0xe2, 0x7b, 0xf6, 0xc0, 0xc3 }, 6 },                 /* mulx eax, eax, eax */
    { "isa.sha",        0, { 0x0f, 0x38, 0xc8, 0xc0, 0xc3 }, 5 },                       /* sha1nexte xmm0, xmm0 */
    { "isa.vaes",       0, { 0xc4, 0xe2, 0x7d, 0xdc, 0xc0, 0xc5, 0xf8, 0x77, 0xc3 }, 9 }, /* vaesenc ymm0 */
    { "isa.vpclmulqdq", 0, { 0xc4, 0xe3, 0x7d, 0x44, 0xc0, 0x00, 0xc5, 0xf8, 0x77, 0xc3 }, 10 },
};

static void test_isa(void)
{
    for (size_t i = 0; i < sizeof(isas) / sizeof(isas[0]); i++)
    {
        int adv = isa_bit( isas[i].id );
        run_snippet( isas[i].code, isas[i].len, PAGE_EXECUTE_READWRITE, 0, -1 );
        if (adv)
            CHECK( !rb.count, isas[i].id, "advertised, %s", rb.count ? stname( rb.code ) : "executes" );
        else
            INFO( isas[i].id, "not advertised, %s", rb.count ? stname( rb.code ) : "executes anyway" );
    }
}

/* ---------------------------------------------------------------------------------------------- */
/* 3. CPUID, IsProcessorFeaturePresent, KUSER_SHARED_DATA and XState agree.                        */

#define KUSER ((const volatile unsigned char *)0x7ffe0000)

static void test_cpuid(void)
{
    unsigned r[4], m[4];
    char brand[49] = { 0 };
    int printable = 1;

    INFO( "cpuid.summary", "max basic %#x ext %#x leaf1 eax %08x ecx %08x edx %08x leaf7 ebx %08x ecx %08x xcr0 %#llx",
          max_basic, max_ext, l1[0], l1[2], l1[3], l7[1], l7[2], xcr0 );
    CHECK( !ECX1( 31 ), "cpuid.hypervisor_bit", "CPUID.1:ECX[31] = %u (bare metal: 0)", ECX1( 31 ) );
    /* Intel: a basic leaf above the maximum returns the maximum basic leaf's data */
    cpuid( 0x40000000, 0, r );
    cpuid( max_basic, 0, m );
    CHECK( !memcmp( r, m, sizeof(r) ), "cpuid.leaf_40000000",
           "Intel profile: %08x %08x %08x %08x (leaf %#x: %08x %08x %08x %08x)", r[0], r[1], r[2], r[3], max_basic, m[0], m[1], m[2], m[3] );
    if (max_ext >= 0x80000004)
    {
        for (unsigned l = 0; l < 3; l++) cpuid( 0x80000002 + l, 0, (unsigned *)(brand + 16 * l) );
        for (int i = 0; brand[i]; i++) if (brand[i] < 0x20 || brand[i] > 0x7e) printable = 0;
    }
    CHECK( max_ext >= 0x80000004 && brand[0] && printable, "cpuid.brand_string", "max ext %#x \"%s\"", max_ext,
           printable ? brand : "(unprintable)" );

    /* XSAVE area size (leaf 0xD.0 EBX) matches the features XCR0 enables */
    if (ECX1( 27 ) && max_basic >= 0xd)
    {
        unsigned d0[4], need = 576;
        cpuid( 0xd, 0, d0 );
        for (unsigned b = 2; b < 32; b++)
            if (xcr0 & (1ull << b))
            {
                unsigned s[4];
                cpuid( 0xd, b, s );
                if (s[1] + s[0] > need) need = s[1] + s[0];
            }
        CHECK( d0[1] == need, "cpuid.xsave_size", "leaf 0xD EBX %u, XCR0 %#llx needs %u (ECX max %u)", d0[1], xcr0, need, d0[2] );
    }

    /* IsProcessorFeaturePresent == the CPUID facts Windows derives it from */
    {
        static const struct { int pf; const char *name; } pfs[] =
        {
            { 1, "FLOATING_POINT_EMULATED" }, { 2, "COMPARE_EXCHANGE_DOUBLE" }, { 3, "MMX" }, { 6, "XMMI" },
            { 7, "3DNOW" }, { 8, "RDTSC" }, { 10, "XMMI64" }, { 12, "NX_ENABLED" }, { 13, "SSE3" },
            { 14, "COMPARE_EXCHANGE128" }, { 17, "XSAVE_ENABLED" }, { 28, "RDRAND" }, { 32, "RDTSCP" },
            { 33, "RDPID" }, { 36, "SSSE3" }, { 37, "SSE4_1" }, { 38, "SSE4_2" }, { 39, "AVX" }, { 40, "AVX2" },
            { 41, "AVX512F" }, { 42, "ERMS" },
        };
        char bad[512] = "", ident[64];
        for (size_t i = 0; i < sizeof(pfs) / sizeof(pfs[0]); i++)
        {
            int want, got = !!IsProcessorFeaturePresent( pfs[i].pf );
            switch (pfs[i].pf)
            {
            case 1: want = 0; break;
            case 2: want = EDX1( 8 ); break;
            case 3: want = EDX1( 23 ); break;
            case 6: want = EDX1( 25 ); break;
            case 7: want = 0; break;
            case 8: want = EDX1( 4 ); break;
            case 10: want = EDX1( 26 ); break;
            case 12: want = EDX81( 20 ); break;
            case 13: want = ECX1( 0 ); break;
#ifdef _WIN64
            case 14: want = ECX1( 13 ); break;
#else
            case 14: want = got; break; /* not reported to 32-bit code on every Windows version */
#endif
            case 17: want = ECX1( 26 ) && ECX1( 27 ); break;
            case 28: want = ECX1( 30 ); break;
            case 32: want = EDX81( 27 ); break;
            case 33: want = ECX7( 22 ); break;
            case 36: want = ECX1( 9 ); break;
            case 37: want = ECX1( 19 ); break;
            case 38: want = ECX1( 20 ); break;
            case 39: want = ECX1( 28 ) && OS_AVX; break;
            case 40: want = EBX7( 5 ) && OS_AVX; break;
            case 41: want = EBX7( 16 ) && (xcr0 & 0xe6) == 0xe6; break;
            case 42: want = EBX7( 9 ); break;
            default: want = got;
            }
            snprintf( ident, sizeof(ident), "pf.%s", pfs[i].name );
            CHECK( want == got, ident, "IsProcessorFeaturePresent(%d) = %d, CPUID/XCR0 say %d", pfs[i].pf, got, want );
            if (want != got) { strncat( bad, pfs[i].name, sizeof(bad) - strlen( bad ) - 2 ); strcat( bad, " " ); }
        }
    }

    /* KUSER_SHARED_DATA.ProcessorFeatures (0x274) == IsProcessorFeaturePresent: anti-cheats read both */
    {
        int diff = 0;
        char ids[256] = "";
        for (int i = 0; i < 64; i++)
            if (!!KUSER[0x274 + i] != !!IsProcessorFeaturePresent( i ))
            {
                char t[16];
                snprintf( t, sizeof(t), " %d:%d/%d", i, KUSER[0x274 + i], !!IsProcessorFeaturePresent( i ) );
                if (strlen( ids ) + strlen( t ) < sizeof(ids)) strcat( ids, t );
                diff++;
            }
        CHECK( !diff, "pf.kuser_agree", "%d of 64 differ (id:kuser/api)%s", diff, ids );
    }

    /* XState: XCR0, GetEnabledXStateFeatures and KUSER_SHARED_DATA.XState.EnabledFeatures (0x3d8) agree */
    {
        DWORD64 (WINAPI *get)(void) = (void *)GetProcAddress( GetModuleHandleA( "kernel32.dll" ), "GetEnabledXStateFeatures" );
        unsigned long long os = get ? get() : 0, kuser = *(const volatile unsigned long long *)(KUSER + 0x3d8);
        unsigned long long user = xcr0 & 0xff; /* user state components */
        CHECK( (os & 0xff) == user, "xstate.os_vs_xcr0", "GetEnabledXStateFeatures %#llx, XCR0 %#llx", os, xcr0 );
        CHECK( (kuser & 0xff) == user, "xstate.kuser_vs_xcr0", "KUSER XState.EnabledFeatures %#llx, XCR0 %#llx", kuser, xcr0 );
        CHECK( !!IsProcessorFeaturePresent( 39 ) == !!(os & 4), "xstate.pf_avx_vs_os",
               "PF_AVX %d, OS AVX state %d", !!IsProcessorFeaturePresent( 39 ), !!(os & 4) );
    }

    /* topology: CPUID's logical processor count is not below the OS's */
    {
        DWORD n = GetActiveProcessorCount( ALL_PROCESSOR_GROUPS );
        unsigned lvl[4] = { 0 }, maxlog = 0;
        if (max_basic >= 0xb)
            for (unsigned s = 0; s < 4; s++)
            {
                cpuid( 0xb, s, lvl );
                if (!(lvl[2] & 0xff00)) break;
                if ((lvl[1] & 0xffff) > maxlog) maxlog = lvl[1] & 0xffff;
            }
        if (maxlog) CHECK( maxlog >= n, "cpuid.topology", "leaf 0xB logical %u, OS processors %lu", maxlog, n );
        else INFO( "cpuid.topology", "no leaf 0xB, OS processors %lu, leaf1 count %u", n, (l1[1] >> 16) & 0xff );
    }
}

/* ---------------------------------------------------------------------------------------------- */
/* 4. Segments and selectors (x64: CS 0x33, SS/DS/ES/GS 0x2b, FS 0x53; WoW64: CS 0x23, FS 0x53).    */

static void test_segments(void)
{
    static const struct { const char *id; unsigned char code[8]; int len; unsigned want64, want32; } regs[] =
    {
        { "seg.cs", { 0x8c, 0xc8, 0xc3 }, 3, 0x33, 0x23 },
        { "seg.ss", { 0x8c, 0xd0, 0xc3 }, 3, 0x2b, 0x2b },
        { "seg.ds", { 0x8c, 0xd8, 0xc3 }, 3, 0x2b, 0x2b },
        { "seg.es", { 0x8c, 0xc0, 0xc3 }, 3, 0x2b, 0x2b },
        { "seg.fs", { 0x8c, 0xe0, 0xc3 }, 3, 0x53, 0x53 },
        { "seg.gs", { 0x8c, 0xe8, 0xc3 }, 3, 0x2b, 0x2b },
    };
#ifdef _WIN64
    const int w64 = 1;
#else
    const int w64 = 0;
#endif
    for (size_t i = 0; i < sizeof(regs) / sizeof(regs[0]); i++)
    {
        static const unsigned char clear[] = { 0x31, 0xc0 };
        unsigned char code[16];
        unsigned want = w64 ? regs[i].want64 : regs[i].want32;
        ULONG_PTR v;
        memcpy( code, clear, 2 );
        memcpy( code + 2, regs[i].code, regs[i].len );
        v = run_snippet( code, 2 + regs[i].len, PAGE_EXECUTE_READWRITE, 0, -1 ) & 0xffff;
        CHECK( !rb.count && v == want, regs[i].id, "%#lx (Windows %#x)%s", (unsigned long)v, want, rb.count ? ", faulted" : "" );
    }
    {
#ifdef _WIN64
        /* mov rax, gs:[0x30]; ret */
        static const unsigned char teb[] = { 0x65, 0x48, 0x8b, 0x04, 0x25, 0x30, 0x00, 0x00, 0x00, 0xc3 };
#else
        static const unsigned char teb[] = { 0x64, 0xa1, 0x18, 0x00, 0x00, 0x00, 0xc3 };
#endif
        ULONG_PTR v = run_snippet( teb, sizeof(teb), PAGE_EXECUTE_READWRITE, 0, -1 );
        CHECK( v == (ULONG_PTR)NtCurrentTeb(), "seg.teb_self", "%#lx (TEB %p)", (unsigned long)v, NtCurrentTeb() );
    }
    {
        /* lsl eax, [selector 0x2b]: flat, limit 0xffffffff, ZF=1 */
        static const unsigned char lsl[] = { 0xb9, 0x2b, 0x00, 0x00, 0x00, 0x31, 0xc0, 0x0f, 0x03, 0xc1, 0xc3 };
        /* lar eax, [CS]: present, DPL 3, code segment */
        static const unsigned char lar[] = { 0x8c, 0xc9, 0x31, 0xc0, 0x0f, 0x02, 0xc1, 0xc3 };
        /* verr [0x2b] -> sete al */
        static const unsigned char verr[] = { 0xb9, 0x2b, 0x00, 0x00, 0x00, 0x31, 0xc0, 0x0f, 0x00, 0xe1, 0x0f, 0x94, 0xc0, 0xc3 };
        ULONG_PTR v = run_snippet( lsl, sizeof(lsl), PAGE_EXECUTE_READWRITE, 0, -1 ) & 0xffffffff;
        CHECK( !rb.count && v == 0xffffffff, "seg.lsl_2b", "%#lx%s%s (Windows 0xffffffff)", (unsigned long)v,
               rb.count ? " faulted " : "", rb.count ? stname( rb.code ) : "" );
        v = run_snippet( lar, sizeof(lar), PAGE_EXECUTE_READWRITE, 0, -1 ) & 0xffffffff;
        CHECK( !rb.count && (v & 0xf800) == 0xf800, "seg.lar_cs", "%#lx%s%s (Windows: P=1 DPL=3 S=1 code, 0xf800 set)",
               (unsigned long)v, rb.count ? " faulted " : "", rb.count ? stname( rb.code ) : "" );
        v = run_snippet( verr, sizeof(verr), PAGE_EXECUTE_READWRITE, 0, -1 ) & 0xff;
        CHECK( !rb.count && v == 1, "seg.verr_2b", "ZF %lu%s%s (Windows 1)", (unsigned long)v,
               rb.count ? " faulted " : "", rb.count ? stname( rb.code ) : "" );
    }
}

/* ---------------------------------------------------------------------------------------------- */
/* 5. Code pages: reads return the image's bytes, VirtualQuery shows the guest's protections.      */

static unsigned char *self_base;
static IMAGE_SECTION_HEADER *text_sec;
static unsigned char *text_file;     /* the .text bytes as the loader should have them (file + relocations) */
static DWORD text_len;

static unsigned long long fnv( const volatile unsigned char *p, size_t n )
{
    unsigned long long h = 1469598103934665603ull;
    for (size_t i = 0; i < n; i++) h = (h ^ p[i]) * 1099511628211ull;
    return h;
}

static int load_text_expect(void)
{
    char path[MAX_PATH];
    HANDLE f;
    DWORD size, got;
    unsigned char *file;
    IMAGE_NT_HEADERS *nt, *fnt;
    ULONG_PTR delta;

    self_base = (unsigned char *)GetModuleHandleA( NULL );
    nt = (IMAGE_NT_HEADERS *)(self_base + ((IMAGE_DOS_HEADER *)self_base)->e_lfanew);
    {
        IMAGE_SECTION_HEADER *s = IMAGE_FIRST_SECTION( nt );
        text_sec = NULL;
        for (int i = 0; i < nt->FileHeader.NumberOfSections; i++, s++)
            if (!memcmp( s->Name, ".text", 6 )) { text_sec = s; break; }
        if (!text_sec) return 0;
    }
    GetModuleFileNameA( NULL, path, sizeof(path) );
    f = CreateFileA( path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_DELETE, NULL, OPEN_EXISTING, 0, NULL );
    if (f == INVALID_HANDLE_VALUE) return 0;
    size = GetFileSize( f, NULL );
    file = malloc( size );
    if (!ReadFile( f, file, size, &got, NULL ) || got != size) { CloseHandle( f ); return 0; }
    CloseHandle( f );
    fnt = (IMAGE_NT_HEADERS *)(file + ((IMAGE_DOS_HEADER *)file)->e_lfanew);
    text_len = min( text_sec->Misc.VirtualSize, text_sec->SizeOfRawData );
    text_file = malloc( text_len );
    memcpy( text_file, file + text_sec->PointerToRawData, text_len );
    delta = (ULONG_PTR)self_base - (ULONG_PTR)fnt->OptionalHeader.ImageBase;
    if (delta)
    {
        IMAGE_DATA_DIRECTORY *dir = &nt->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_BASERELOC];
        unsigned char *p = self_base + dir->VirtualAddress, *end = p + dir->Size;
        while (dir->Size && p < end)
        {
            IMAGE_BASE_RELOCATION *b = (IMAGE_BASE_RELOCATION *)p;
            WORD *e = (WORD *)(b + 1);
            if (!b->SizeOfBlock) break;
            for (DWORD k = 0; k < (b->SizeOfBlock - sizeof(*b)) / 2; k++)
            {
                DWORD rva = b->VirtualAddress + (e[k] & 0xfff);
                int type = e[k] >> 12;
                if (rva < text_sec->VirtualAddress || rva >= text_sec->VirtualAddress + text_len) continue;
                unsigned char *t = text_file + (rva - text_sec->VirtualAddress);
                if (type == IMAGE_REL_BASED_DIR64) *(ULONG64 *)t += delta;
                else if (type == IMAGE_REL_BASED_HIGHLOW) *(DWORD *)t += (DWORD)delta;
            }
            p += b->SizeOfBlock;
        }
    }
    free( file );
    return 1;
}

/* hot code in .text, cold code in its own section (its own guest page) */
__attribute__((noinline)) static unsigned hot_fn( unsigned x )
{
    for (int i = 0; i < 64; i++) x = x * 1664525u + 1013904223u;
    return x;
}
__attribute__((noinline, section(".coldtx"))) int cold_fn(void)
{
    return 7;
}
static int (*volatile cold_ptr)(void) = cold_fn;
static unsigned (*volatile hot_ptr)(unsigned) = hot_fn;

static void test_codepages(void)
{
    MEMORY_BASIC_INFORMATION mbi;
    unsigned long long h;
    int ok = load_text_expect();

    if (!ok) { FAIL( "code.read_text", "cannot read the image file" ); return; }
    hot_ptr( 1 ); cold_ptr();
    h = fnv( self_base + text_sec->VirtualAddress, text_len );
    CHECK( h == fnv( text_file, text_len ), "code.read_text", "%lu bytes of executed .text %s the file's (relocated)",
           (unsigned long)text_len, h == fnv( text_file, text_len ) ? "equal" : "DIFFER from" );
    VirtualQuery( (void *)hot_fn, &mbi, sizeof(mbi) );
    CHECK( mbi.Protect == PAGE_EXECUTE_READ && mbi.Type == MEM_IMAGE, "code.vq_text", "protect %#lx type %#lx (Windows 0x20 MEM_IMAGE)",
           mbi.Protect, mbi.Type );
    /* a private RWX page, after it ran and after a write to it, stays PAGE_EXECUTE_READWRITE */
    {
        static const unsigned char ret7[] = { 0xb8, 0x07, 0x00, 0x00, 0x00, 0xc3 };
        DWORD p1, p2;
        run_snippet( ret7, sizeof(ret7), PAGE_EXECUTE_READWRITE, 0, -1 );
        VirtualQuery( buf, &mbi, sizeof(mbi) ); p1 = mbi.Protect;
        buf[1] = 8; ((ULONG_PTR (*)(void))buf)();
        VirtualQuery( buf, &mbi, sizeof(mbi) ); p2 = mbi.Protect;
        CHECK( p1 == PAGE_EXECUTE_READWRITE && p2 == PAGE_EXECUTE_READWRITE, "code.vq_rwx",
               "after run %#lx, after write+run %#lx (Windows 0x40)", p1, p2 );
    }
    /* QueryWorkingSetEx: valid, protection matches */
    {
        BOOL (WINAPI *q)(HANDLE, void *, DWORD) = (void *)GetProcAddress( GetModuleHandleA( "kernel32.dll" ), "K32QueryWorkingSetEx" );
        struct { void *va; ULONG_PTR attr; } ws[2] = { { (void *)hot_fn, 0 }, { buf, 0 } };
        if (q && q( GetCurrentProcess(), ws, sizeof(ws) ))
        {
            /* PSAPI_WORKING_SET_EX_BLOCK: Valid bit 0, ShareCount bits 1-3, Win32Protection bits 4-14 */
            unsigned p0 = (ws[0].attr >> 4) & 0x7ff, p1 = (ws[1].attr >> 4) & 0x7ff;
            CHECK( (ws[0].attr & 1) && p0 == PAGE_EXECUTE_READ && (ws[1].attr & 1) && p1 == PAGE_EXECUTE_READWRITE,
                   "code.wsex", "text valid %lu prot %#x, rwx valid %lu prot %#x", (unsigned long)(ws[0].attr & 1), p0,
                   (unsigned long)(ws[1].attr & 1), p1 );
        }
        else FAIL( "code.wsex", "QueryWorkingSetEx failed %lu", GetLastError() );
    }
}

/* ---------------------------------------------------------------------------------------------- */
/* 6. Self-modifying code: rewrites are seen at once (private RWX, hot-patched .text-class pages).  */

static void test_smc(void)
{
    unsigned char code[] = { 0xb8, 0, 0, 0, 0, 0xc3 };
    int bad = 0;
    DWORD old;
    ULONG_PTR (*f)(void) = (void *)buf;
    MEMORY_BASIC_INFORMATION mbi;

    VirtualProtect( buf, 0x1000, PAGE_EXECUTE_READWRITE, &old );
    memcpy( buf, code, sizeof(code) );
    for (DWORD i = 1; i <= 2000; i++)
    {
        memcpy( buf + 1, &i, 4 ); /* no FlushInstructionCache: x86 needs none for a store */
        if ((DWORD)f() != i) bad++;
    }
    CHECK( !bad, "smc.rewrite_imm", "%d of 2000 calls ran stale code", bad );

    /* hot patch of an image page: VirtualProtect RWX, write `mov eax, 42; ret`, run, restore */
    {
        unsigned char save[6], hook[] = { 0xb8, 42, 0, 0, 0, 0xc3 };
        int a, b, c;
        DWORD during;
        unsigned char *cf = (unsigned char *)cold_fn;
        a = cold_ptr();
        VirtualProtect( cf, 6, PAGE_EXECUTE_READWRITE, &old );
        memcpy( save, cf, 6 );
        memcpy( cf, hook, 6 );
        b = cold_ptr();
        memcpy( cf, save, 6 );
        VirtualProtect( cf, 6, old, &during );
        c = cold_ptr();
        VirtualQuery( cf, &mbi, sizeof(mbi) );
        /* an image page made RWX is copy-on-write until written: RWX after the write (EXECUTE_WRITECOPY accepted) */
        CHECK( a == 7 && b == 42 && c == 7 && (during == PAGE_EXECUTE_READWRITE || during == PAGE_EXECUTE_WRITECOPY) &&
               mbi.Protect == PAGE_EXECUTE_READ, "smc.hotpatch_image",
               "before %d hooked %d restored %d, protect while hooked %#lx, after %#lx (want 7 42 7 0x40|0x80 0x20)",
               a, b, c, during, mbi.Protect );
    }
}

/* ---------------------------------------------------------------------------------------------- */
/* 7. Direct system calls with numbers parsed from ntdll's x64 export stubs (4C 8B D1 B8 imm32).    */

typedef NTSTATUS (WINAPI *qip_fn)(HANDLE, ULONG, void *, ULONG, ULONG *);
typedef NTSTATUS (WINAPI *qvm_fn)(HANDLE, void *, ULONG, void *, SIZE_T, SIZE_T *);
typedef NTSTATUS (WINAPI *pvm_fn)(HANDLE, void **, SIZE_T *, ULONG, ULONG *);

static int ssn_of( const unsigned char *p, unsigned *ssn )
{
#ifdef _WIN64
    if (p[0] == 0x4c && p[1] == 0x8b && p[2] == 0xd1 && p[3] == 0xb8) { memcpy( ssn, p + 4, 4 ); return 1; }
#else
    if (p[0] == 0xb8) { memcpy( ssn, p + 1, 4 ); return 1; }
#endif
    return 0;
}

static void test_syscalls(void)
{
    HMODULE nt = GetModuleHandleA( "ntdll.dll" );
    const unsigned char *s_qip = (void *)GetProcAddress( nt, "NtQueryInformationProcess" );
    const unsigned char *s_qvm = (void *)GetProcAddress( nt, "NtQueryVirtualMemory" );
    const unsigned char *s_pvm = (void *)GetProcAddress( nt, "NtProtectVirtualMemory" );
    unsigned n_qip, n_qvm, n_pvm;
    char hex[64];
    int ok = ssn_of( s_qip, &n_qip ) && ssn_of( s_qvm, &n_qvm ) && ssn_of( s_pvm, &n_pvm );

    for (int i = 0; i < 16; i++) sprintf( hex + 3 * i, "%02x ", s_qip[i] );
    CHECK( ok, "sys.stub_ssn", "NtQueryInformationProcess stub %s", hex );
    if (!ok) return;
    INFO( "sys.ssn", "NtQueryInformationProcess %#x NtQueryVirtualMemory %#x NtProtectVirtualMemory %#x", n_qip, n_qvm, n_pvm );
#ifdef _WIN64
    for (int gate = 0; gate < 2; gate++)
    {
        /* mov r10, rcx; mov eax, ssn; syscall | int 2e; ret, each in its own slot of buf */
        DWORD old;
        unsigned char *slot[3];
        unsigned ssns[3] = { n_qip, n_qvm, n_pvm };
        const char *gname = gate ? "int2e" : "syscall";
        char id[48];
        VirtualProtect( buf, 0x1000, PAGE_EXECUTE_READWRITE, &old );
        for (int k = 0; k < 3; k++)
        {
            unsigned char *q = slot[k] = buf + 0x200 + 0x40 * k;
            q[0] = 0x4c; q[1] = 0x8b; q[2] = 0xd1; q[3] = 0xb8; memcpy( q + 4, &ssns[k], 4 );
            if (gate) { q[8] = 0xcd; q[9] = 0x2e; } else { q[8] = 0x0f; q[9] = 0x05; }
            q[10] = 0xc3;
        }
        flush_buf( 0x400 );
        memset( (void *)&rb, 0, sizeof(rb) ); rb.resume_off = -1; rb.active = 1;
        {
            PROCESS_BASIC_INFORMATION a = { 0 }, b = { 0 };
            ULONG la = 0, lb = 0;
            NTSTATUS sa = ((qip_fn)(ULONG_PTR)s_qip)( GetCurrentProcess(), ProcessBasicInformation, &a, sizeof(a), &la );
            NTSTATUS sb = ((qip_fn)(ULONG_PTR)slot[0])( GetCurrentProcess(), ProcessBasicInformation, &b, sizeof(b), &lb );
            snprintf( id, sizeof(id), "sys.%s.qip", gname );
            CHECK( !rb.count && sa == sb && !sb && b.PebBaseAddress == a.PebBaseAddress && la == lb, id,
                   "status %#lx/%#lx peb %p/%p%s", sa, sb, a.PebBaseAddress, b.PebBaseAddress, rb.count ? " (faulted)" : "" );
        }
        {
            MEMORY_BASIC_INFORMATION a = { 0 }, b = { 0 };
            SIZE_T lb = 0;
            VirtualQuery( (void *)hot_fn, &a, sizeof(a) );
            NTSTATUS sb = ((qvm_fn)(ULONG_PTR)slot[1])( GetCurrentProcess(), (void *)hot_fn, 0, &b, sizeof(b), &lb );
            snprintf( id, sizeof(id), "sys.%s.qvm", gname );
            CHECK( !rb.count && !sb && !memcmp( &a, &b, sizeof(a) ), id, "status %#lx base %p/%p protect %#lx/%#lx",
                   sb, a.BaseAddress, b.BaseAddress, a.Protect, b.Protect );
        }
        {
            void *p = VirtualAlloc( NULL, 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE ), *base = p;
            SIZE_T size = 0x1000;
            ULONG o = 0;
            MEMORY_BASIC_INFORMATION m;
            NTSTATUS sb = ((pvm_fn)(ULONG_PTR)slot[2])( GetCurrentProcess(), &base, &size, PAGE_READONLY, &o );
            VirtualQuery( p, &m, sizeof(m) );
            snprintf( id, sizeof(id), "sys.%s.pvm", gname );
            CHECK( !rb.count && !sb && o == PAGE_READWRITE && m.Protect == PAGE_READONLY, id,
                   "status %#lx old %#lx now %#lx", sb, o, m.Protect );
            VirtualFree( p, 0, MEM_RELEASE );
        }
        rb.active = 0;
    }
#else
    /* WoW64: system calls go through the 64-bit side (Wow64Transition); only the stub shape is recorded */
    INFO( "sys.wow64", "direct 32-bit system calls are not probed (Wow64Transition path)" );
#endif
}

/* ---------------------------------------------------------------------------------------------- */
/* 8. The trap flag: single-step through a NOP, a VEX instruction and a 3-iteration REP MOVSB.      */
/*    SDM: the trap follows each instruction that began with TF set (not POPF itself), and each     */
/*    iteration of a REP string instruction.                                                        */

extern char tf_l2[], tf_l3[], tf_end[];

__attribute__((noinline)) static void tf_seq( void *dst, const void *src )
{
    ULONG_PTR cnt = 3;
#ifdef _WIN64
#define TFSYM(n) #n
#define TFSP "rsp"
#else
#define TFSYM(n) "_" #n
#define TFSP "esp"
#endif
    __asm__ volatile(
        "pushf\n\t"
        "orl $0x100, (%%" TFSP ")\n\t"
        "popf\n\t"
        "nop\n"
        ".globl " TFSYM(tf_l2) "\n" TFSYM(tf_l2) ":\n\t"
        "vpaddd %%xmm1, %%xmm2, %%xmm0\n"
        ".globl " TFSYM(tf_l3) "\n" TFSYM(tf_l3) ":\n\t"
        "rep movsb\n"
        ".globl " TFSYM(tf_end) "\n" TFSYM(tf_end) ":\n\t"
        "nop\n"
        : "+D"(dst), "+S"(src), "+c"(cnt) :: "memory", "cc"
#ifdef __SSE__
          , "xmm0"
#endif
        );
}

static void test_trapflag(void)
{
    char src[4] = "abc", dst[4] = { 0 };
    ULONG_PTR want[5] = { (ULONG_PTR)tf_l2, (ULONG_PTR)tf_l3, (ULONG_PTR)tf_l3, (ULONG_PTR)tf_l3, (ULONG_PTR)tf_end };
    char got[256] = "";
    int ok;

    if (!(ECX1( 28 ) && OS_AVX)) { INFO( "tf.single_step", "no AVX: skipped" ); return; }
    tf_n = 0;
    tf_stop = (ULONG_PTR)tf_end;
    tf_active = 1;
    tf_seq( dst, src );
    tf_active = 0;
    ok = tf_n == 5 && !memcmp( dst, "abc", 3 );
    for (int i = 0; i < tf_n && i < 8; i++)
    {
        char t[24];
        ULONG_PTR ip = tf_ips[i];
        snprintf( t, sizeof(t), "%s%s", i ? "," : "",
                  ip == (ULONG_PTR)tf_l2 ? "L2" : ip == (ULONG_PTR)tf_l3 ? "L3" : ip == (ULONG_PTR)tf_end ? "END" : "?" );
        strcat( got, t );
        if (i < 5 && ip != want[i]) ok = 0;
    }
    CHECK( ok, "tf.single_step", "%d traps [%s] (Windows: 5 [L2,L3,L3,L3,END]), copy %s", tf_n, got,
           memcmp( dst, "abc", 3 ) ? "wrong" : "ok" );
}

/* ---------------------------------------------------------------------------------------------- */
/* 9. Debug registers through Get/SetThreadContext: readback, an instruction breakpoint, a write    */
/*    breakpoint (Windows: STATUS_SINGLE_STEP with DR6 B0/B1 set).                                  */

__attribute__((noinline)) static int dr_target( int x ) { return x + 1; }
static int (*volatile dr_ptr)(int) = dr_target;
static volatile LONG dr_var, dr_dummy[4];

static void test_debugregs(void)
{
    CONTEXT c;
    HANDLE self = GetCurrentThread();
    int r;

    memset( &c, 0, sizeof(c) );
    c.ContextFlags = CONTEXT_DEBUG_REGISTERS;
    c.Dr0 = (ULONG_PTR)&dr_dummy[0]; c.Dr1 = (ULONG_PTR)&dr_dummy[1];
    c.Dr2 = (ULONG_PTR)&dr_dummy[2]; c.Dr3 = (ULONG_PTR)&dr_dummy[3];
    c.Dr7 = 0x55 | (0xdddd << 16);   /* L0-L3, write, 4 bytes, on variables nothing writes */
    {
        BOOL s = SetThreadContext( self, &c );
        CONTEXT g;
        memset( &g, 0, sizeof(g) );
        g.ContextFlags = CONTEXT_DEBUG_REGISTERS;
        GetThreadContext( self, &g );
        CHECK( s && g.Dr0 == c.Dr0 && g.Dr1 == c.Dr1 && g.Dr2 == c.Dr2 && g.Dr3 == c.Dr3 && (g.Dr7 & 0xffff00ff) == c.Dr7,
               "dr.readback", "set %d, read Dr0 %s Dr3 %s Dr7 %#lx (wrote %#lx)", s, g.Dr0 == c.Dr0 ? "ok" : "lost",
               g.Dr3 == c.Dr3 ? "ok" : "lost", (unsigned long)g.Dr7, (unsigned long)c.Dr7 );
    }
    /* instruction breakpoint on dr_target */
    memset( &dr, 0, sizeof(dr) );
    c.Dr0 = (ULONG_PTR)dr_target; c.Dr1 = c.Dr2 = c.Dr3 = 0; c.Dr7 = 1;
    dr_active = 1;
    SetThreadContext( self, &c );
    r = dr_ptr( 5 );
    dr_active = 0;
    c.Dr7 = 0; SetThreadContext( self, &c );
    CHECK( dr.count == 1 && dr.addr == (void *)dr_target && (dr.dr6 & 1) && r == 6, "dr.exec_bp",
           "%d traps at %p (target %p) dr6 %#lx result %d (Windows: 1 trap at the target, DR6.B0)",
           dr.count, dr.addr, (void *)dr_target, (unsigned long)dr.dr6, r );
    /* data write breakpoint: trap after the store */
    memset( &dr, 0, sizeof(dr) );
    c.Dr1 = (ULONG_PTR)&dr_var; c.Dr0 = 0; c.Dr7 = 0x4 | (1u << 20) | (3u << 22);
    dr_active = 1;
    SetThreadContext( self, &c );
    dr_var = 5;
    dr_active = 0;
    c.Dr7 = 0; SetThreadContext( self, &c );
    CHECK( dr.count == 1 && (dr.dr6 & 2) && dr_var == 5, "dr.write_bp", "%d traps dr6 %#lx (Windows: 1 trap, DR6.B1)",
           dr.count, (unsigned long)dr.dr6 );
}

/* ---------------------------------------------------------------------------------------------- */
/* 10. RDTSC: monotonic in a thread and across threads, rate and CPUID timing of a bare-metal part.  */

static volatile unsigned long long tsc_pub;
static volatile LONG tsc_stop, tsc_back;

static unsigned long long ordered_tsc(void)
{
    __asm__ volatile( "lfence" ::: "memory" );
    return __rdtsc();
}

static DWORD WINAPI tsc_writer( void *arg )
{
    (void)arg;
    while (!tsc_stop) tsc_pub = ordered_tsc();
    return 0;
}

static void test_tsc(void)
{
    unsigned long long prev = __rdtsc(), back = 0, t0, t1, best = ~0ull, sum = 0;
    LARGE_INTEGER q0, q1, qf;
    HANDLE th;
    double hz;
    unsigned r[4];

    for (int i = 0; i < 1000000; i++)
    {
        unsigned long long t = __rdtsc();
        if (t < prev) back++;
        prev = t;
    }
    CHECK( !back, "tsc.monotonic", "%llu backward steps in 1e6 reads", back );

    tsc_stop = 0;
    th = CreateThread( NULL, 0, tsc_writer, NULL, 0, NULL );
    {
        unsigned long long backs = 0, n = 0, end = GetTickCount64() + 200;
        while (GetTickCount64() < end)
        {
            unsigned long long seen = tsc_pub, now = ordered_tsc();
            if (seen && now < seen) backs++;
            n++;
        }
        tsc_stop = 1;
        WaitForSingleObject( th, 5000 );
        CloseHandle( th );
        CHECK( !backs, "tsc.cross_thread", "%llu of %llu reads below another thread's published value", backs, n );
    }

    QueryPerformanceFrequency( &qf );
    QueryPerformanceCounter( &q0 ); t0 = __rdtsc();
    Sleep( 200 );
    QueryPerformanceCounter( &q1 ); t1 = __rdtsc();
    hz = (double)(t1 - t0) * qf.QuadPart / (double)(q1.QuadPart - q0.QuadPart);
    CHECK( hz >= 1e9 && hz <= 6e9, "tsc.rate", "%.1f MHz (bare-metal x86 parts: 1000-6000 MHz)", hz / 1e6 );
    INFO( "tsc.qpf", "QueryPerformanceFrequency %lld Hz (Windows 10+: 10000000)", qf.QuadPart );

    for (int i = 0; i < 2000; i++)
    {
        unsigned long long a, b;
        a = ordered_tsc();
        cpuid( 0, 0, r );
        b = ordered_tsc();
        sum += b - a;
        if (b - a < best) best = b - a;
    }
    CHECK( sum / 2000 >= 20 && sum / 2000 <= 1000, "tsc.cpuid_delta",
           "RDTSC;CPUID;RDTSC min %llu avg %llu ticks (bare metal ~100-300; under a VM exit >1000; 0 = a slow counter)",
           best, sum / 2000 );

    if (max_basic >= 0x15)
    {
        cpuid( 0x15, 0, r );
        if (r[0] && r[1] && r[2])
        {
            double leaf = (double)r[2] * r[1] / r[0];
            CHECK( leaf > hz * 0.9 && leaf < hz * 1.1, "tsc.leaf15", "crystal %u Hz x %u/%u = %.1f MHz, measured %.1f MHz",
                   r[2], r[1], r[0], leaf / 1e6, hz / 1e6 );
        }
        else INFO( "tsc.leaf15", "leaf 0x15 %08x %08x %08x (no full ratio)", r[0], r[1], r[2] );
    }
    else INFO( "tsc.leaf15", "max basic leaf %#x < 0x15", max_basic );
    if (max_basic >= 0x16)
    {
        cpuid( 0x16, 0, r );
        INFO( "tsc.leaf16", "base %u MHz max %u MHz bus %u MHz, measured TSC %.0f MHz", r[0], r[1], r[2], hz / 1e6 );
    }
}

/* ---------------------------------------------------------------------------------------------- */
/* 11. Stress: the D4 deadlock pattern. Reader threads hash executed .text and ntdll's export stubs  */
/*     while executor threads run that code, an SMC writer rewrites a hot RWX page, two threads      */
/*     ping-pong WaitOnAddress/WakeByAddressSingle on a word inside that executed code page, and a   */
/*     hook thread VirtualProtects/patches/restores an image code page. Every worker must keep       */
/*     making progress (a watchdog reports the longest stall; > 2 s = deadlock), reads must equal    */
/*     the image, and the RWX executor must see each rewrite.                                        */

enum { W_EXEC1, W_EXEC2, W_RWX, W_SMC, W_WAIT, W_WAKE, W_READ1, W_READ2, W_HOOK, NW };
static const char *wname[NW] = { "exec1", "exec2", "rwx-exec", "smc-writer", "waiter", "waker", "reader1", "reader2", "hooker" };
static volatile LONG64 wcount[NW];
static volatile LONG stop, read_bad, rwx_bad, hook_bad, stub_bad;
static unsigned char *rwx;                   /* code at +0, the futex word at +0x800 */
static unsigned long long text_hash, stub_hash;
static const unsigned char *stubs;
static BOOL (WINAPI *pWaitOnAddress)(volatile void *, void *, SIZE_T, DWORD);
static void (WINAPI *pWakeByAddressSingle)(void *);
static HANDLE wthread[NW];

static DWORD WINAPI worker( void *arg )
{
    int w = (int)(ULONG_PTR)arg;
    unsigned x = w, lastv = 0;
    volatile LONG *word = (volatile LONG *)(rwx + 0x800);
    while (!stop)
    {
        switch (w)
        {
        case W_EXEC1: case W_EXEC2:
            x = hot_ptr( x );
            break;
        case W_RWX:
        {
            unsigned v = (unsigned)((ULONG_PTR (*)(void))rwx)();
            if (v < lastv) InterlockedIncrement( &rwx_bad );
            lastv = v;
            break;
        }
        case W_SMC:
        {
            InterlockedExchange( (volatile LONG *)(rwx + 4), (LONG)(wcount[W_SMC] + 1) );
            Sleep( 0 );
            break;
        }
        case W_WAIT:
        {
            LONG seen = *word;
            pWaitOnAddress( word, &seen, sizeof(LONG), 50 );
            break;
        }
        case W_WAKE:
            InterlockedIncrement( word );
            pWakeByAddressSingle( (void *)word );
            Sleep( 0 );
            break;
        case W_READ1: case W_READ2:
            if (fnv( self_base + text_sec->VirtualAddress, text_len ) != text_hash) InterlockedIncrement( &read_bad );
            if (fnv( stubs, 64 ) != stub_hash) InterlockedIncrement( &stub_bad );
            break;
        case W_HOOK:
        {
            unsigned char save[6], hook[] = { 0xb8, 42, 0, 0, 0, 0xc3 };
            unsigned char *cf = (unsigned char *)cold_fn;
            DWORD old;
            VirtualProtect( cf, 6, PAGE_EXECUTE_READWRITE, &old );
            memcpy( save, cf, 6 );
            memcpy( cf, hook, 6 );
            if (cold_ptr() != 42) InterlockedIncrement( &hook_bad );
            memcpy( cf, save, 6 );
            VirtualProtect( cf, 6, PAGE_EXECUTE_READ, &old );
            if (cold_ptr() != 7) InterlockedIncrement( &hook_bad );
            break;
        }
        }
        InterlockedIncrement64( &wcount[w] );
    }
    return x;
}

static void dump_worker( int w )
{
    CONTEXT c;
    memset( &c, 0, sizeof(c) );
    c.ContextFlags = CONTEXT_CONTROL;
    if (SuspendThread( wthread[w] ) != (DWORD)-1)
    {
        GetThreadContext( wthread[w], &c );
        ResumeThread( wthread[w] );
    }
    printf( "  worker %s: %lld iterations, ip %p sp %p\n", wname[w], (long long)wcount[w], (void *)IP( &c ), (void *)SP( &c ) );
}

static int test_stress( int secs )
{
    LARGE_INTEGER f, now, last[NW];
    LONG64 prev[NW];
    double maxstall[NW] = { 0 }, worst = 0;
    int worst_w = 0, dead = -1;
    HMODULE kb = GetModuleHandleA( "kernelbase.dll" );
    static const unsigned char code[] = { 0x90, 0x90, 0x90, 0xb8, 0, 0, 0, 0, 0xc3 };

    pWaitOnAddress = (void *)GetProcAddress( kb, "WaitOnAddress" );
    pWakeByAddressSingle = (void *)GetProcAddress( kb, "WakeByAddressSingle" );
    if (!pWaitOnAddress || !pWakeByAddressSingle) { FAIL( "stress.d4", "no WaitOnAddress in kernelbase" ); return 0; }
    if (!text_file && !load_text_expect()) { FAIL( "stress.d4", "cannot read the image file" ); return 0; }
    stubs = (const unsigned char *)GetProcAddress( GetModuleHandleA( "ntdll.dll" ), "NtQueryInformationProcess" );
    text_hash = fnv( text_file, text_len );
    stub_hash = fnv( stubs, 64 );
    rwx = VirtualAlloc( NULL, 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE );
    memcpy( rwx, code, sizeof(code) );
    QueryPerformanceFrequency( &f );
    stop = 0;
    for (int w = 0; w < NW; w++)
    {
        prev[w] = 0;
        QueryPerformanceCounter( &last[w] );
        wthread[w] = CreateThread( NULL, 0, worker, (void *)(ULONG_PTR)w, 0, NULL );
    }
    {
        ULONGLONG end = GetTickCount64() + secs * 1000ull;
        while (GetTickCount64() < end && dead < 0)
        {
            Sleep( 1 );
            QueryPerformanceCounter( &now );
            for (int w = 0; w < NW; w++)
            {
                LONG64 c = wcount[w];
                double st = (double)(now.QuadPart - last[w].QuadPart) / f.QuadPart;
                if (c != prev[w]) { prev[w] = c; last[w] = now; continue; }
                if (st > maxstall[w]) maxstall[w] = st;
                if (st > 2.0) dead = w;
            }
        }
    }
    if (dead >= 0)
    {
        FAIL( "stress.d4", "worker %s made no progress for > 2 s (deadlock); every worker:", wname[dead] );
        for (int w = 0; w < NW; w++) dump_worker( w );
        fflush( stdout );
        stop = 1;
        WaitForMultipleObjects( NW, wthread, TRUE, 2000 );
        return 2;
    }
    stop = 1;
    InterlockedIncrement( (volatile LONG *)(rwx + 0x800) );
    pWakeByAddressSingle( rwx + 0x800 );
    if (WaitForMultipleObjects( NW, wthread, TRUE, 5000 ) != WAIT_OBJECT_0)
    {
        FAIL( "stress.d4", "workers did not stop within 5 s" );
        for (int w = 0; w < NW; w++) dump_worker( w );
        return 2;
    }
    for (int w = 0; w < NW; w++)
    {
        CloseHandle( wthread[w] );
        if (maxstall[w] > worst) { worst = maxstall[w]; worst_w = w; }
    }
    {
        unsigned final = (unsigned)wcount[W_SMC] + 77;
        InterlockedExchange( (volatile LONG *)(rwx + 4), (LONG)final );
        CHECK( (unsigned)((ULONG_PTR (*)(void))rwx)() == final, "stress.smc_final", "the last rewrite runs" );
    }
    CHECK( !read_bad && !stub_bad, "stress.reads", "%ld .text and %ld ntdll stub reads differed (%lld + %lld passes)",
           read_bad, stub_bad, (long long)wcount[W_READ1], (long long)wcount[W_READ2] );
    CHECK( !rwx_bad, "stress.rwx_order", "%ld backward values over %lld calls, %lld rewrites", rwx_bad,
           (long long)wcount[W_RWX], (long long)wcount[W_SMC] );
    CHECK( !hook_bad, "stress.hook", "%ld wrong results over %lld hook/restore cycles", hook_bad, (long long)wcount[W_HOOK] );
    CHECK( 1, "stress.d4", "no deadlock in %d s; waits %lld wakes %lld; longest stall %.1f ms (%s)%s", secs,
           (long long)wcount[W_WAIT], (long long)wcount[W_WAKE], worst * 1e3, wname[worst_w],
           worst > 0.010 ? " [> 10 ms plan target]" : "" );
    VirtualFree( rwx, 0, MEM_RELEASE );
    return 0;
}

/* ---------------------------------------------------------------------------------------------- */

int main( int argc, char **argv )
{
    int secs = argc > 1 ? atoi( argv[1] ) : 3, rc = 0;
    only = argc > 2 ? argv[2] : NULL;
    if (secs <= 0) secs = 3;
    setvbuf( stdout, NULL, _IONBF, 0 );
    buf = VirtualAlloc( NULL, 0x10000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE );
    AddVectoredExceptionHandler( 1, veh );
    cpuid_init();
    printf( "faithful %s: pid %lu\n", ARCH, GetCurrentProcessId() );
    if (section( "cpuid" )) test_cpuid();
    if (section( "seg" )) test_segments();
    if (section( "priv" )) test_xcases();
    if (section( "isa" )) test_isa();
    if (section( "code" )) test_codepages();
    if (section( "smc" )) test_smc();
    if (section( "sys" )) test_syscalls();
    if (section( "tf" )) test_trapflag();
    if (section( "dr" )) test_debugregs();
    if (section( "tsc" )) test_tsc();
    if (section( "stress" )) rc = test_stress( secs );
    printf( "faithful: %d pass, %d fail, %d info\n", n_pass, n_fail, n_info );
    fflush( stdout );
    if (rc == 2) ExitProcess( 2 );
    return n_fail ? 1 : 0;
}
