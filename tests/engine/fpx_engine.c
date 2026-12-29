/* fpx_engine.c - engine-level test of unmasked x86 floating-point exceptions
 * (SSE #XM and x87 #MF) as a Windows program sees them.
 * One source for x64 and i386 (mingw-w64).  Written for this test
 * from Wine, mingw-w64 tests or any other project.
 *
 * What it does, like an old Delphi run-time: _controlfp_s unmasks invalid,
 * zero-divide and overflow (x64: the x87 control word is set explicitly too,
 * because _controlfp_s there only writes MXCSR), then raises each class by SSE
 * code and by x87 code, first under a vectored handler, then under a frame-based
 * SEH handler.  The handler records what Windows reports, clears the flags in the
 * CONTEXT (MxCsr, the x87 status word, every copy the CONTEXT carries), skips the
 * faulting SSE instruction by setting the instruction pointer to the label after
 * it (an x87 case resumes at its FWAIT, which completes once the status is clear)
 * and continues.  The checks run afterwards, outside the handler.
 * Output: "PASS name" / "FAIL name got X want Y" / "XDIFF name ..." (a known difference of
 * the host Wine, not counted as a failure), then a summary line; exit 0 only when nothing
 * failed.
 */
#define __USE_MINGW_ANSI_STDIO 1
#include <windows.h>
#include <float.h>
#include <stdio.h>
#include <string.h>
#include <stdint.h>

#ifdef __x86_64__
#define ARCH "x64"
#define LEA(l) "lea " l "(%%rip), %[t]\n\t"
#define CTX_IP(c) ((c)->Rip)
#else
#define ARCH "i386"
#define LEA(l) "lea " l ", %[t]\n\t"
#define CTX_IP(c) ((c)->Eip)
#endif

#ifndef STATUS_FLOAT_MULTIPLE_FAULTS
#define STATUS_FLOAT_MULTIPLE_FAULTS ((DWORD)0xC00002B4)
#endif
#ifndef STATUS_FLOAT_MULTIPLE_TRAPS
#define STATUS_FLOAT_MULTIPLE_TRAPS ((DWORD)0xC00002B5)
#endif

#define FL_IE 0x01
#define FL_DE 0x02
#define FL_ZE 0x04
#define FL_OE 0x08
#define FL_UE 0x10
#define FL_PE 0x20
#define SW_ES 0x0080
#define SW_B 0x8000
#define MX_UNMASKED3 0x1900u /* IM, ZM, OM clear; DM, UM, PM set (Delphi's $1900) */
#define MX_MASKED 0x1F80u
#define CW_UNMASKED3 0x32u   /* x87 mask bits with IM, ZM, OM clear */
#define CW_MASKED 0x3Fu

#define B_INF 0x7FF0000000000000ull
#define B_QNAN_INDEF 0xFFF8000000000000ull
#define B_THIRD 0x3FD5555555555555ull
#define B_MIN_DENORM 0x0000000000000001ull
#define SENTINEL (-7.25)

enum op { SSE_DIV, SSE_MUL, X87_DIV, X87_MUL, X87_STP };

struct tcase {
    const char *name;
    enum op op;
    double a, b;
    unsigned trap_flags;   /* flags in the CONTEXT at the fault when unmasked; 0 = never traps */
    unsigned masked_flags; /* sticky flags with no trap */
    DWORD code_x64, code_i386;
    uint64_t masked_bits;  /* result with no trap */
};

struct cap {
    int hits;
    DWORD code, np, ctxflags;
    uintptr_t addr, ip;
    ULONG_PTR info[EXCEPTION_MAXIMUM_PARAMETERS];
    DWORD mx, mx_copy, sw, sw_copy, cw, fip;
    uint64_t xmm1;
    unsigned char st0[10], st0_copy[10];
};

static struct {
    double a, b, res;
    uintptr_t fault_ip, next_ip, wait_ip;
    unsigned int mx_after;
    unsigned short cw0, sw0, sw_after;
    const struct tcase *cur;
    int cur_trap;
    struct cap cap;
} g;

static int npass, nfail, nxdiff;

/* Wine before 11.16 (fix 209a01f4e7, "ntdll: Fix some SIMD exception codes") reports every
 * i386 #XM as STATUS_FLOAT_MULTIPLE_TRAPS when its own signal handler builds the record, that
 * is on an x86 host.  Under the vmmate engine (an ARM64 host) the record comes from the
 * emulator, so there the Windows value must hold and a difference stays a FAIL. */
#ifndef __x86_64__
static int old_wine_on_x86_host(void)
{
    static int known = -1;
    const char *(CDECL *ver)(void);
    USHORT proc = 0, native = 0;
    BOOL (WINAPI *wow2)(HANDLE, USHORT *, USHORT *);
    HMODULE nt = GetModuleHandleA("ntdll.dll"), k32 = GetModuleHandleA("kernel32.dll");
    int major = 0, minor = 0;

    if (known >= 0) return known;
    known = 0;
    ver = (const char *(CDECL *)(void))(void *)GetProcAddress(nt, "wine_get_version");
    if (!ver || sscanf(ver(), "%d.%d", &major, &minor) < 1) return known;
    wow2 = (BOOL (WINAPI *)(HANDLE, USHORT *, USHORT *))(void *)GetProcAddress(k32, "IsWow64Process2");
    if (wow2 && wow2(GetCurrentProcess(), &proc, &native) && native == IMAGE_FILE_MACHINE_ARM64)
        return known;
    known = major < 11 || (major == 11 && minor < 16);
    return known;
}
#endif

static uint64_t bits(double d) { uint64_t u; memcpy(&u, &d, 8); return u; }
static double from_bits(uint64_t u) { double d; memcpy(&d, &u, 8); return d; }

static void chk(const char *nm, const char *sub, uint64_t got, uint64_t want)
{
    if (got == want) { npass++; printf("PASS %s.%s\n", nm, sub); }
    else { nfail++; printf("FAIL %s.%s got 0x%llx want 0x%llx\n", nm, sub,
                           (unsigned long long)got, (unsigned long long)want); }
}

/* ---- the operations under test ---------------------------------------- */

#define SSE_OP(fname, insn)                                                   \
static __attribute__((noinline)) void fname(void)                            \
{                                                                             \
    uintptr_t t;                                                              \
    __asm__ volatile(                                                         \
        LEA("1f") "mov %[t], %[fa]\n\t"                                       \
        LEA("2f") "mov %[t], %[na]\n\t"                                       \
        "movsd %[a], %%xmm1\n\t"                                              \
        "movsd %[b], %%xmm2\n\t"                                              \
        "1: " insn " %%xmm2, %%xmm1\n\t"                                      \
        "2: movsd %%xmm1, %[r]\n\t"                                           \
        "stmxcsr %[mx]\n\t"                                                   \
        : [t] "=&r"(t), [fa] "=m"(g.fault_ip), [na] "=m"(g.next_ip),          \
          [r] "+m"(g.res), [mx] "=m"(g.mx_after)                              \
        : [a] "m"(g.a), [b] "m"(g.b)                                          \
        : "xmm1", "xmm2", "memory");                                          \
}
SSE_OP(op_sse_div, "divsd")
SSE_OP(op_sse_mul, "mulsd")

/* x87: label 1 is the raising instruction, label 2 the FWAIT where #MF is
 * delivered.  The stack is empty again at the end (FNINIT, then the saved
 * control word comes back), whether the raising instruction popped or not. */
#define X87_OP(fname, pre, insn, post)                                        \
static __attribute__((noinline)) void fname(void)                            \
{                                                                             \
    uintptr_t t;                                                              \
    __asm__ volatile(                                                         \
        "fnstcw %[cw0]\n\t"                                                   \
        "fnstsw %[sw0]\n\t"                                                   \
        LEA("1f") "mov %[t], %[fa]\n\t"                                       \
        LEA("2f") "mov %[t], %[wa]\n\t"                                       \
        "fldl %[a]\n\t"                                                       \
        pre                                                                   \
        "fnclex\n\t"                                                          \
        "1: " insn "\n\t"                                                     \
        "2: fwait\n\t"                                                        \
        "fnstsw %[sw1]\n\t"                                                   \
        post                                                                  \
        "fninit\n\t"                                                          \
        "fldcw %[cw0]\n\t"                                                    \
        : [t] "=&r"(t), [fa] "=m"(g.fault_ip), [wa] "=m"(g.wait_ip),          \
          [r] "+m"(g.res), [cw0] "=m"(g.cw0), [sw0] "=m"(g.sw0),              \
          [sw1] "=m"(g.sw_after)                                              \
        : [a] "m"(g.a), [b] "m"(g.b)                                          \
        : "memory");                                                          \
}
X87_OP(op_x87_div, "", "fdivl %[b]", "fstpl %[r]\n\t")
X87_OP(op_x87_mul, "", "fmull %[b]", "fstpl %[r]\n\t")
X87_OP(op_x87_stp, "fmull %[b]\n\t", "fstpl %[r]", "")

static void (*const ops[])(void) = { op_sse_div, op_sse_mul, op_x87_div, op_x87_mul, op_x87_stp };

/* 80-bit image of a (or a*b) as the x87 holds it, computed with all masked */
static void ext_image(double a, double b, int mul, unsigned char out[10])
{
    unsigned short cw, cwm;
    __asm__ volatile("fnstcw %0" : "=m"(cw));
    cwm = cw | CW_MASKED;
    if (mul)
        __asm__ volatile("fldcw %[m]\n\tfldl %[a]\n\tfmull %[b]\n\tfstpt %[o]\n\tfnclex\n\tfldcw %[c]"
                         : [o] "=m"(*(unsigned char (*)[10])out)
                         : [m] "m"(cwm), [a] "m"(a), [b] "m"(b), [c] "m"(cw) : "memory");
    else
        __asm__ volatile("fldcw %[m]\n\tfldl %[a]\n\tfstpt %[o]\n\tfnclex\n\tfldcw %[c]"
                         : [o] "=m"(*(unsigned char (*)[10])out)
                         : [m] "m"(cwm), [a] "m"(a), [c] "m"(cw) : "memory");
}

static void live(unsigned int *mx, unsigned short *sw, unsigned short *cw)
{
    __asm__ volatile("stmxcsr %0\n\tfnstsw %1\n\tfnstcw %2" : "=m"(*mx), "=m"(*sw), "=m"(*cw));
}

/* Delphi-style set-up: _controlfp_s with the three unmasked (or all masked).
 * On x64 _controlfp_s writes only MXCSR, so the x87 control word is set here. */
static void set_cfg(int unmasked)
{
    unsigned int cur, mx;
    unsigned short sw, cw;
    _controlfp_s(&cur, unmasked ? (_EM_DENORMAL | _EM_UNDERFLOW | _EM_INEXACT) : _MCW_EM, _MCW_EM);
#ifdef __x86_64__
    __asm__ volatile("fnstcw %0" : "=m"(cw));
    cw = (cw & ~0x3f) | (unmasked ? CW_UNMASKED3 : CW_MASKED);
    __asm__ volatile("fnclex\n\tfldcw %0" : : "m"(cw));
#endif
    _clearfp();
    live(&mx, &sw, &cw);
    mx &= ~0x3fu;
    __asm__ volatile("fnclex\n\tldmxcsr %0" : : "m"(mx));
}

/* ---- exception handling ----------------------------------------------- */

static int is_fp_code(DWORD c)
{
    return (c >= 0xC000008D && c <= 0xC0000093) || c == STATUS_FLOAT_MULTIPLE_FAULTS ||
           c == STATUS_FLOAT_MULTIPLE_TRAPS;
}

static void capture(const EXCEPTION_RECORD *r, const CONTEXT *c)
{
    struct cap *k = &g.cap;
    DWORD i;
    k->code = r->ExceptionCode;
    k->addr = (uintptr_t)r->ExceptionAddress;
    k->np = r->NumberParameters;
    for (i = 0; i < k->np && i < EXCEPTION_MAXIMUM_PARAMETERS; i++) k->info[i] = r->ExceptionInformation[i];
    k->ip = CTX_IP(c);
    k->ctxflags = c->ContextFlags;
#ifdef __x86_64__
    k->mx = c->MxCsr;
    k->mx_copy = c->FltSave.MxCsr;
    k->sw = c->FltSave.StatusWord;
    k->sw_copy = k->sw;
    k->cw = c->FltSave.ControlWord;
    k->fip = c->FltSave.ErrorOffset;
    memcpy(&k->xmm1, &c->FltSave.XmmRegisters[1], 8);
    memcpy(k->st0, &c->FltSave.FloatRegisters[0], 10);
    memcpy(k->st0_copy, k->st0, 10);
#else
    {
        const BYTE *fx = c->ExtendedRegisters; /* FXSAVE image */
        WORD w;
        memcpy(&k->mx, fx + 24, 4);
        k->mx_copy = k->mx;
        k->sw = c->FloatSave.StatusWord & 0xffff;
        memcpy(&w, fx + 2, 2);
        k->sw_copy = w;
        k->cw = c->FloatSave.ControlWord & 0xffff;
        k->fip = c->FloatSave.ErrorOffset;
        memcpy(&k->xmm1, fx + 160 + 16, 8);
        memcpy(k->st0, c->FloatSave.RegisterArea, 10);
        memcpy(k->st0_copy, fx + 32, 10);
    }
#endif
}

/* Clear the flags in every copy the CONTEXT carries; force also masks all. */
static void fixup(CONTEXT *c, int force)
{
#ifdef __x86_64__
    c->MxCsr &= ~0x3fu;
    c->FltSave.MxCsr &= ~0x3fu;
    c->FltSave.StatusWord &= ~(SW_B | 0xff);
    if (force) {
        c->MxCsr |= MX_MASKED;
        c->FltSave.MxCsr |= MX_MASKED;
        c->FltSave.ControlWord |= CW_MASKED;
    }
#else
    BYTE *fx = c->ExtendedRegisters;
    DWORD mx;
    WORD w;
    memcpy(&mx, fx + 24, 4);
    mx &= ~0x3fu;
    if (force) mx |= MX_MASKED;
    memcpy(fx + 24, &mx, 4);
    memcpy(&w, fx + 2, 2);
    w &= ~(SW_B | 0xff);
    memcpy(fx + 2, &w, 2);
    c->FloatSave.StatusWord &= ~(SW_B | 0xffu);
    if (force) {
        c->FloatSave.ControlWord |= CW_MASKED;
        memcpy(&w, fx, 2);
        w |= CW_MASKED;
        memcpy(fx, &w, 2);
    }
#endif
}

static int on_fpe(EXCEPTION_RECORD *r, CONTEXT *c)
{
    unsigned short cw = 0x37f;
    unsigned int mx = MX_MASKED;
    int x87;
    if (!g.cur || !is_fp_code(r->ExceptionCode)) return 0;
    /* the live state in the handler may hold the pending flags: clear and mask it */
    __asm__ volatile("fnclex\n\tfldcw %0\n\tldmxcsr %1" : : "m"(cw), "m"(mx));
    x87 = g.cur->op >= X87_DIV;
    if (++g.cap.hits == 1) capture(r, c);
    fixup(c, g.cap.hits > 1 || !g.cur_trap);
    if (!x87 && CTX_IP(c) == g.fault_ip) CTX_IP(c) = g.next_ip;
    return 1;
}

static LONG CALLBACK veh(EXCEPTION_POINTERS *ep)
{
    return on_fpe(ep->ExceptionRecord, ep->ContextRecord) ? EXCEPTION_CONTINUE_EXECUTION
                                                          : EXCEPTION_CONTINUE_SEARCH;
}

EXCEPTION_DISPOSITION NTAPI fpx_frame_handler(struct _EXCEPTION_RECORD *r, PVOID frame,
                                              struct _CONTEXT *c, PVOID dispatch)
    __attribute__((used));
EXCEPTION_DISPOSITION NTAPI fpx_frame_handler(struct _EXCEPTION_RECORD *r, PVOID frame,
                                              struct _CONTEXT *c, PVOID dispatch)
{
    (void)frame; (void)dispatch;
    if (r->ExceptionFlags & (EXCEPTION_UNWINDING | EXCEPTION_EXIT_UNWIND)) return ExceptionContinueSearch;
    return on_fpe(r, c) ? ExceptionContinueExecution : ExceptionContinueSearch;
}

/* Frame-based SEH around one call.  x64: this function's unwind info names
 * fpx_frame_handler as its exception handler (what __try1 does in mingw's
 * excpt.h, written out so it can be used more than once per file).  i386: an
 * EXCEPTION_REGISTRATION_RECORD on the stack, linked at the head of fs:[0]. */
static __attribute__((noinline)) void seh_call(void (*fn)(void))
{
#ifdef __x86_64__
    __asm__ volatile(".seh_handler fpx_frame_handler, @except\n\t");
    fn();
    __asm__ volatile("nop");
#else
    EXCEPTION_REGISTRATION_RECORD reg;
    NT_TIB *tib = (NT_TIB *)NtCurrentTeb();
    reg.Handler = fpx_frame_handler;
    reg.Next = tib->ExceptionList;
    tib->ExceptionList = &reg;
    fn();
    tib->ExceptionList = reg.Next;
#endif
}

static LONG WINAPI last_chance(EXCEPTION_POINTERS *ep)
{
    printf("FAIL unhandled exception 0x%08lx at %p\n", (unsigned long)ep->ExceptionRecord->ExceptionCode,
           ep->ExceptionRecord->ExceptionAddress);
    printf("FPX-ENGINE " ARCH ": %d passed, %d failed\n", npass, nfail + 1);
    fflush(stdout);
    ExitProcess(3);
}

/* ---- cases ------------------------------------------------------------ */

#define DIV0 STATUS_FLOAT_DIVIDE_BY_ZERO
#define INV STATUS_FLOAT_INVALID_OPERATION
#define OVF STATUS_FLOAT_OVERFLOW
static const struct tcase cases[] = {
    /* the three classes Delphi unmasks, by SSE and by x87 */
    { "sse.div0",     SSE_DIV, 1.0,   0.0,   FL_ZE,         FL_ZE,         DIV0, STATUS_FLOAT_MULTIPLE_TRAPS,  B_INF },
    { "sse.invalid",  SSE_DIV, 0.0,   0.0,   FL_IE,         FL_IE,         INV,  STATUS_FLOAT_MULTIPLE_TRAPS,  B_QNAN_INDEF },
    /* i386 overflow: Windows reports MULTIPLE_FAULTS (Wine's exception.c test, Wine fix
     * 209a01f4e7); Wine 9.0 reports MULTIPLE_TRAPS, so this check fails there (README). */
    { "sse.overflow", SSE_MUL, 1e300, 1e300, FL_OE | FL_PE, FL_OE | FL_PE, OVF,  STATUS_FLOAT_MULTIPLE_FAULTS, B_INF },
    { "x87.div0",     X87_DIV, 1.0,   0.0,   FL_ZE,         FL_ZE,         DIV0, DIV0, B_INF },
    { "x87.invalid",  X87_DIV, 0.0,   0.0,   FL_IE,         FL_IE,         INV,  INV,  B_QNAN_INDEF },
    { "x87.overflow", X87_STP, 1e300, 1e300, FL_OE,         FL_OE | FL_PE, OVF,  OVF,  B_INF },
    /* precision and denormal stay masked while the three are unmasked */
    { "sse.precision", SSE_DIV, 1.0, 3.0, 0, FL_PE, 0, 0, B_THIRD },
    { "sse.denormal",  SSE_MUL, 1.0, 0.0, 0, FL_DE, 0, 0, B_MIN_DENORM },
    { "x87.precision", X87_DIV, 1.0, 3.0, 0, FL_PE, 0, 0, B_THIRD },
    { "x87.denormal",  X87_MUL, 1.0, 0.0, 0, FL_DE, 0, 0, B_MIN_DENORM },
};
#define NCASES (sizeof cases / sizeof cases[0])

static double operand_b(const struct tcase *t)
{
    return t->masked_flags == FL_DE ? from_bits(B_MIN_DENORM) : t->b;
}

static void run(const char *pass, const struct tcase *t, int unmasked, int seh)
{
    char nm[96];
    int x87 = t->op >= X87_DIV, trap = unmasked && t->trap_flags;
    unsigned char img[10];
    struct cap *k = &g.cap;
    unsigned top_loaded;

    snprintf(nm, sizeof nm, "%s.%s", pass, t->name);
    memset(k, 0, sizeof *k);
    g.a = t->a;
    g.b = operand_b(t);
    g.res = SENTINEL;
    ext_image(g.a, g.b, t->op == X87_STP, img);
    set_cfg(unmasked);
    g.cur = t;
    g.cur_trap = trap;
    if (seh) seh_call(ops[t->op]); else ops[t->op]();
    g.cur = NULL;
    set_cfg(0);
    top_loaded = ((g.sw0 >> 11) + 7) & 7;

    if (!trap) {
        chk(nm, "no_trap", k->hits, 0);
        chk(nm, "result", bits(g.res), t->masked_bits);
        if (!x87) {
            chk(nm, "mxcsr_sticky_flags", g.mx_after & 0x3f, t->masked_flags);
            chk(nm, "mxcsr_masks_kept", g.mx_after & ~0x3fu, unmasked ? MX_UNMASKED3 : MX_MASKED);
        } else {
            chk(nm, "x87_sticky_flags_no_es", g.sw_after & (SW_B | 0xff), t->masked_flags);
        }
        return;
    }

    chk(nm, "trapped_once", k->hits, 1);
#ifdef __x86_64__
    chk(nm, "code", k->code, t->code_x64);
#else
    if (k->code == STATUS_FLOAT_MULTIPLE_TRAPS && t->code_i386 == STATUS_FLOAT_MULTIPLE_FAULTS &&
        old_wine_on_x86_host()) {
        nxdiff++;
        printf("XDIFF %s.code got 0x%lx want 0x%lx (expected to differ: Wine before 11.16 on an x86 host, fix 209a01f4e7)\n",
               nm, (unsigned long)k->code, (unsigned long)t->code_i386);
    } else
        chk(nm, "code", k->code, t->code_i386);
#endif
    if (!x87) {
        chk(nm, "address_is_sse_insn", k->addr, g.fault_ip);
        chk(nm, "nparams", k->np, 2);
        if (k->np >= 1) chk(nm, "info0", k->info[0], 0);
        if (k->np >= 2) chk(nm, "info1_is_ctx_mxcsr", k->info[1], k->mx);
        chk(nm, "ctx_ip_is_sse_insn", k->ip, g.fault_ip);
        chk(nm, "ctx_mxcsr", k->mx, MX_UNMASKED3 | t->trap_flags);
        chk(nm, "ctx_mxcsr_copies_agree", k->mx_copy, k->mx);
        chk(nm, "ctx_xmm1_dest_unchanged", k->xmm1, bits(t->a));
        chk(nm, "after.dest_unchanged", bits(g.res), bits(t->a));
        chk(nm, "after.mxcsr_flags_cleared", g.mx_after, MX_UNMASKED3);
    } else {
#ifdef __x86_64__
        chk(nm, "address_is_fwait", k->addr, g.wait_ip);
#else
        chk(nm, "address_is_x87_insn", k->addr, g.fault_ip);
#endif
        chk(nm, "nparams", k->np, 0);
        chk(nm, "ctx_ip_is_fwait", k->ip, g.wait_ip);
        chk(nm, "ctx_fip_is_x87_insn", k->fip, (DWORD)g.fault_ip);
        chk(nm, "ctx_sw_flags_es_b", k->sw & (SW_B | 0xff), SW_B | SW_ES | t->trap_flags);
        chk(nm, "ctx_sw_copies_agree", k->sw_copy, k->sw);
        chk(nm, "ctx_sw_top_no_pop", (k->sw >> 11) & 7, top_loaded);
        chk(nm, "ctx_cw_masks", k->cw & 0x3f, CW_UNMASKED3);
        chk(nm, "ctx_st0_unchanged", memcmp(k->st0, img, 10) == 0, 1);
        chk(nm, "ctx_st0_copies_agree", memcmp(k->st0_copy, k->st0, 10) == 0, 1);
        if (t->op == X87_STP) {
            chk(nm, "after.memory_not_stored", bits(g.res), bits(SENTINEL));
            chk(nm, "after.top_no_pop", (g.sw_after >> 11) & 7, top_loaded);
        } else {
            chk(nm, "after.st0_unchanged", bits(g.res), bits(t->a));
        }
        chk(nm, "after.sw_cleared", g.sw_after & (SW_B | 0xff), 0);
    }
}

int main(void)
{
    unsigned int mx;
    unsigned short sw, cw;
    void *h;
    size_t i;

    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    SetUnhandledExceptionFilter(last_chance);
    setvbuf(stdout, NULL, _IONBF, 0);

    set_cfg(1);
    live(&mx, &sw, &cw);
    chk("setup.unmasked3", "mxcsr", mx, MX_UNMASKED3);
    chk("setup.unmasked3", "x87_cw_masks", cw & 0x3f, CW_UNMASKED3);
    set_cfg(0);
    live(&mx, &sw, &cw);
    chk("setup.masked", "mxcsr", mx, MX_MASKED);
    chk("setup.masked", "x87_cw_masks", cw & 0x3f, CW_MASKED);

    h = AddVectoredExceptionHandler(1, veh);
    for (i = 0; i < NCASES; i++)
        if (cases[i].trap_flags) run("veh", &cases[i], 1, 0);
    RemoveVectoredExceptionHandler(h);

    for (i = 0; i < NCASES; i++)
        if (cases[i].trap_flags) run("seh", &cases[i], 1, 1);

    h = AddVectoredExceptionHandler(1, veh); /* a trap here is a failure, but must not kill the run */
    for (i = 0; i < NCASES; i++)
        if (cases[i].trap_flags) run("masked", &cases[i], 0, 0);
    for (i = 0; i < NCASES; i++)
        if (!cases[i].trap_flags) run("unmasked3", &cases[i], 1, 0);
    RemoveVectoredExceptionHandler(h);

    printf("FPX-ENGINE " ARCH ": %d passed, %d failed, %d expected to differ\n", npass, nfail, nxdiff);
    return nfail ? 1 : 0;
}
