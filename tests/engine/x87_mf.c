/* x87mf (Wukong's c000008f at Mono's Math.Sqrt): an inexact "fldl; fsqrt; fstpl" raises
 * nothing under Windows' default control word 0x27f (every exception masked), on a fresh thread, after
 * an exception the thread continued from, and after Get/SetThreadContext from another thread. With the
 * precision mask cleared (0x25f) it raises exactly one STATUS_FLOAT_INEXACT_RESULT, and the handler's
 * FNCLEX + FLDCW lets the FSTP store the root.
 *
 * Prints PASS/FAIL lines and "X87MF <arch>: N passed, M failed"; exits with the failure count. */

#include <windows.h>
#include <stdio.h>
#include <string.h>
#include <stdint.h>

#ifdef __x86_64__
#define ARCH "x64"
#define CTX_IP(c) ((c)->Rip)
#define NULL_LOAD "movl (%%rax), %%eax" /* 8b 00 */
#define CTX_FPU(c) (&(c)->FltSave)
#else
#define ARCH "i386"
#define CTX_IP(c) ((c)->Eip)
#define NULL_LOAD "movl (%%eax), %%eax" /* 8b 00 */
#define CTX_FPU(c) (&(c)->FloatSave)
#endif

static int npass, nfail;
static volatile LONG fp_faults, av_faults;
static volatile DWORD last_fp_code;
static volatile LONG expect_av;
/* the handler clears the exception in the ContextRecord only (no FNCLEX on the thread) */
static volatile LONG ctx_only;
/* the same, and it masks the class in the context's control word instead of loading 0x27f (mask and retry) */
static volatile LONG ctx_mask;
/* the faults the context-only case took: code, address, the context's IP and x87 words */
static struct { DWORD code; ULONG_PTR addr, ip; DWORD cw, sw; } seen[4];

static void chk(const char *what, int ok, unsigned long got, unsigned long want)
{
    if (ok) npass++;
    else nfail++;
    printf("%s  %s: got %#lx want %#lx\n", ok ? "PASS" : "FAIL", what, got, want);
}

static unsigned short get_cw(void)
{
    unsigned short cw;
    __asm__ volatile("fnstcw %0" : "=m"(cw));
    return cw;
}

static __attribute__((noinline)) double x87_sqrt(double x)
{
    double r;
    __asm__ volatile("fldl %1\n\tfsqrt\n\tfstpl %0" : "=m"(r) : "m"(x) : "st");
    return r;
}

static uint64_t bits(double d)
{
    uint64_t u;
    memcpy(&u, &d, 8);
    return u;
}

static int is_fp_code(DWORD c)
{
    return (c >= 0xc000008d && c <= 0xc0000093) || c == 0xc00002b4 || c == 0xc00002b5;
}

static LONG CALLBACK veh(EXCEPTION_POINTERS *ep)
{
    DWORD code = ep->ExceptionRecord->ExceptionCode;
    if (is_fp_code(code)) {
        unsigned short cw = 0x27f;
        WORD ncw = ctx_mask ? (CTX_FPU(ep->ContextRecord)->ControlWord | 0x20) : 0x27f;
        LONG n = InterlockedIncrement(&fp_faults);
        last_fp_code = code;
        if (ctx_only && ctx_only <= 4) {
            seen[ctx_only - 1].code = code;
            seen[ctx_only - 1].addr = (ULONG_PTR)ep->ExceptionRecord->ExceptionAddress;
            seen[ctx_only - 1].ip = CTX_IP(ep->ContextRecord);
            seen[ctx_only - 1].cw = CTX_FPU(ep->ContextRecord)->ControlWord;
            seen[ctx_only - 1].sw = CTX_FPU(ep->ContextRecord)->StatusWord;
            ctx_only++;
        }
        (void)n;
        /* clear the exception where Windows takes it from, the context (flags, SF, ES and B), and
         * on this thread too (fpx_engine.c's handler does both) */
        CTX_FPU(ep->ContextRecord)->StatusWord &= ~0x80ff;
        CTX_FPU(ep->ContextRecord)->ControlWord = ncw;
#ifndef __x86_64__
        {
            /* the FXSAVE image, which wow64 resumes from when it is there */
            WORD w;
            BYTE *fx = ep->ContextRecord->ExtendedRegisters;
            memcpy(&w, fx + 2, 2);
            w &= ~0x80ff;
            memcpy(fx + 2, &w, 2);
            memcpy(fx, &ncw, 2);
        }
#endif
        if (!ctx_only && !ctx_mask) __asm__ volatile("fnclex\n\tfldcw %0" : : "m"(cw));
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    if (code == EXCEPTION_ACCESS_VIOLATION && expect_av) {
        InterlockedIncrement(&av_faults);
        expect_av = 0;
        CTX_IP(ep->ContextRecord) += 2;
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    return EXCEPTION_CONTINUE_SEARCH;
}

/* the masked case: no fault, the root stored, the control word unchanged */
static void masked(const char *where)
{
    char nm[128];
    LONG before = fp_faults;
    double r = x87_sqrt(2.0);
    unsigned short cw = get_cw();
    snprintf(nm, sizeof(nm), "%s: control word", where);
    chk(nm, cw == 0x27f, cw, 0x27f);
    snprintf(nm, sizeof(nm), "%s: no fault at fsqrt/fstpl", where);
    chk(nm, fp_faults == before, (unsigned long)(fp_faults - before), 0);
    snprintf(nm, sizeof(nm), "%s: sqrt(2) bits (low 32)", where);
    chk(nm, bits(r) == bits(1.4142135623730951), (unsigned long)bits(r), (unsigned long)bits(1.4142135623730951));
}

static void after_av(const char *where)
{
    char nm[128];
    LONG before = av_faults;
    expect_av = 1;
    __asm__ volatile(NULL_LOAD : : "a"((uintptr_t)0) : "memory");
    snprintf(nm, sizeof(nm), "%s: access violation continued", where);
    chk(nm, av_faults == before + 1, (unsigned long)(av_faults - before), 1);
    masked(where);
}

static DWORD WINAPI fresh_thread(void *arg)
{
    printf("fresh thread: control word %#x at start\n", get_cw());
    masked("fresh thread");
    after_av("fresh thread after an exception");
    return 0;
}

static volatile LONG spin_go, spin_ready;

static DWORD WINAPI spin_thread(void *arg)
{
    InterlockedExchange(&spin_ready, 1);
    while (!spin_go) __asm__ volatile("pause");
    masked("after Get/SetThreadContext");
    return 0;
}

static void unmasked(void)
{
    unsigned short cw = 0x25f;
    LONG before = fp_faults;
    double r;
    __asm__ volatile("fldcw %0" : : "m"(cw));
    r = x87_sqrt(2.0);
    chk("PM unmasked: one fault", fp_faults == before + 1, (unsigned long)(fp_faults - before), 1);
    chk("PM unmasked: STATUS_FLOAT_INEXACT_RESULT", last_fp_code == 0xc000008f, last_fp_code, 0xc000008f);
    chk("PM unmasked: sqrt(2) stored after the handler (low 32)", bits(r) == bits(1.4142135623730951),
        (unsigned long)bits(r), (unsigned long)bits(1.4142135623730951));
    chk("PM unmasked: control word after the handler", get_cw() == 0x27f, get_cw(), 0x27f);
}

/* PM unmasked with a handler that edits only the ContextRecord, from clear flags (else FLDCW sets ES
 * for a sticky PE and FLDL faults first). FSQRT raises, FSTP takes the #MF. The handler sees the
 * thread's control word 0x25f and PE and ES in the status word, and the thread resumes with the
 * context's 0x27f (x64: X87-CTX, docs/designs/x86-x87-context.md; before it Wine's ARM64EC
 * conversion zeroed the handler's view and dropped its edits). FNSTCW and FNCLEX right after do not
 * wait, so FSTP's own inexact store raises nothing more here. */
static void unmasked_ctx_only(void)
{
    unsigned short cw = 0x25f, after, def = 0x27f;
    LONG before = fp_faults;
    double r, x = 2.0;
    ctx_only = 1;
    __asm__ volatile("fnclex\n\tfldcw %3\n\tfldl %2\n\tfsqrt\n\tfstpl %0\n\tfnstcw %1\n\tfnclex\n\tfldcw %4"
                     : "=m"(r), "=m"(after) : "m"(x), "m"(cw), "m"(def) : "st");
    for (int k = 0; k < ctx_only - 1 && k < 4; k++)
        printf("INFO  context-only fault %d: code %#lx at %p ip %p cw %#lx sw %#lx\n", k + 1, seen[k].code,
               (void *)seen[k].addr, (void *)seen[k].ip, seen[k].cw, seen[k].sw);
    ctx_only = 0;
    chk("PM unmasked, context-only handler: one fault", fp_faults == before + 1, (unsigned long)(fp_faults - before), 1);
    chk("PM unmasked, context-only handler: sqrt(2) stored (low 32)", bits(r) == bits(1.4142135623730951),
        (unsigned long)bits(r), (unsigned long)bits(1.4142135623730951));
    chk("PM unmasked, context-only handler: the handler's control word", seen[0].cw == 0x25f, seen[0].cw, 0x25f);
    chk("PM unmasked, context-only handler: PE and ES in the handler's status word", (seen[0].sw & 0xa0) == 0xa0,
        seen[0].sw & 0xa0, 0xa0);
    chk("PM unmasked, context-only handler: the context's control word after the handler", after == 0x27f, after,
        0x27f);
}

/* Mask and retry: the handler sets PM in the context's control word only and clears the flags there;
 * the thread resumes with 0x27f, so the second inexact square root raises nothing. */
static void mask_and_retry(void)
{
    unsigned short cw = 0x25f, def = 0x27f, after;
    LONG before = fp_faults;
    double r1, r2;
    __asm__ volatile("fnclex\n\tfldcw %0" : : "m"(cw));
    ctx_mask = 1;
    r1 = x87_sqrt(2.0);
    r2 = x87_sqrt(3.0);
    after = get_cw();
    ctx_mask = 0;
    __asm__ volatile("fnclex\n\tfldcw %0" : : "m"(def));
    chk("mask and retry: one fault for two inexact roots", fp_faults == before + 1, (unsigned long)(fp_faults - before), 1);
    chk("mask and retry: control word after", after == 0x27f, after, 0x27f);
    chk("mask and retry: sqrt(2) stored (low 32)", bits(r1) == bits(1.4142135623730951), (unsigned long)bits(r1),
        (unsigned long)bits(1.4142135623730951));
    chk("mask and retry: sqrt(3) stored (low 32)", bits(r2) == bits(1.7320508075688772), (unsigned long)bits(r2),
        (unsigned long)bits(1.7320508075688772));
}

int main(void)
{
    HANDLE th;
    int i, ok = 1;
    void *h = AddVectoredExceptionHandler(1, veh);
    unsigned short cw0 = 0x27f;

    setvbuf(stdout, NULL, _IONBF, 0);
    /* Windows' default (mingw's start-up code ran FNINIT, 0x37f) */
    __asm__ volatile("fldcw %0" : : "m"(cw0));
    masked("main thread");
    th = CreateThread(NULL, 0, fresh_thread, NULL, 0, NULL);
    WaitForSingleObject(th, INFINITE);
    CloseHandle(th);

    th = CreateThread(NULL, 0, spin_thread, NULL, 0, NULL);
    while (!spin_ready) Sleep(1);
    for (i = 0; i < 20; i++) {
        CONTEXT c;
        if (SuspendThread(th) == (DWORD)-1) ok = 0;
        memset(&c, 0, sizeof(c));
        c.ContextFlags = CONTEXT_FULL | CONTEXT_FLOATING_POINT;
        if (!GetThreadContext(th, &c) || !SetThreadContext(th, &c)) ok = 0;
        ResumeThread(th);
        Sleep(1);
    }
    chk("Get/SetThreadContext x20", ok, ok, 1);
    InterlockedExchange(&spin_go, 1);
    WaitForSingleObject(th, INFINITE);
    CloseHandle(th);

    after_av("main thread after an exception");
    unmasked();
    masked("main thread after the unmasked case");
    unmasked_ctx_only();
    masked("main thread after the context-only case");
    mask_and_retry();
    masked("main thread after mask and retry");

    RemoveVectoredExceptionHandler(h);
    printf("X87MF %s: %d passed, %d failed\n", ARCH, npass, nfail);
    fflush(stdout);
    return nfail;
}
