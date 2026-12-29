/* x87uw (X87-CTX: docs/designs/x86-x87-context.md): exceptions that reach a handler and are
 * continued or unwound keep the thread's x87 control word, and a handler's edit of the context's control
 * word applies. x64 under ARM64EC: the handler's context carries the emulator's x87 environment and a
 * cookie; RtlUnwindEx captures into the handler's own context (a C++ catch: the SEH personality passes
 * DispatcherContext->ContextRecord), so without the cookie clear in RtlCaptureContext a catch would load
 * its 0x27f.
 *
 * Prints PASS/FAIL lines and "X87UW <arch>: N passed, M failed"; exits with the failure count. */

#include <windows.h>
#include <stdio.h>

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
static volatile LONG mode;
static volatile WORD seen_cw;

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

static void set_cw(unsigned short cw)
{
    __asm__ volatile("fnclex\n\tfldcw %0" : : "m"(cw));
}

/* mode 1: continue an access violation past the 2-byte load, context untouched; mode 2: the same, and
 * set the context's control word to 0x037f; mode 3: continue a software exception */
static LONG CALLBACK veh(EXCEPTION_POINTERS *ep)
{
    DWORD code = ep->ExceptionRecord->ExceptionCode;
    if ((mode == 1 || mode == 2) && code == EXCEPTION_ACCESS_VIOLATION) {
        seen_cw = CTX_FPU(ep->ContextRecord)->ControlWord;
        CTX_IP(ep->ContextRecord) += 2;
        if (mode == 2) {
            CTX_FPU(ep->ContextRecord)->ControlWord = 0x037f;
#ifndef __x86_64__
            WORD w = 0x037f;
            memcpy(ep->ContextRecord->ExtendedRegisters, &w, 2);
#endif
        }
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    if (mode == 3 && code == 0xe0000949) {
        seen_cw = CTX_FPU(ep->ContextRecord)->ControlWord;
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    return EXCEPTION_CONTINUE_SEARCH;
}

static __attribute__((noinline)) void thrower(int v)
{
    if (v) throw v;
}

static void null_load(void)
{
    __asm__ volatile(NULL_LOAD : : "a"((uintptr_t)0) : "memory");
}

int main(void)
{
    void *h = AddVectoredExceptionHandler(1, veh);
    int caught = 0;

    setvbuf(stdout, NULL, _IONBF, 0);

    set_cw(0x007f);
    try {
        thrower(1);
    } catch (int) {
        caught = 1;
    }
    chk("C++ catch: caught", caught, caught, 1);
    chk("C++ catch: control word 0x007f kept through the unwind", get_cw() == 0x007f, get_cw(), 0x007f);

    set_cw(0x007f);
    mode = 1;
    null_load();
    mode = 0;
    chk("access violation continued: the handler's control word", seen_cw == 0x007f, seen_cw, 0x007f);
    chk("access violation continued: control word kept", get_cw() == 0x007f, get_cw(), 0x007f);

    set_cw(0x007f);
    mode = 2;
    null_load();
    mode = 0;
    chk("access violation, handler sets 0x037f in the context: control word after", get_cw() == 0x037f, get_cw(),
        0x037f);

    set_cw(0x007f);
    mode = 3;
    RaiseException(0xe0000949, 0, 0, NULL);
    mode = 0;
    chk("RaiseException continued: the handler's control word", seen_cw == 0x007f, seen_cw, 0x007f);
    chk("RaiseException continued: control word kept", get_cw() == 0x007f, get_cw(), 0x007f);

    set_cw(0x027f);
    RemoveVectoredExceptionHandler(h);
    printf("X87UW %s: %d passed, %d failed\n", ARCH, npass, nfail);
    fflush(stdout);
    return nfail;
}
