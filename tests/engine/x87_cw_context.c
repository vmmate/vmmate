/* Engine probe (x86 emulator lane, x86-emulator.md 10.18): the x87 control word of a running
 * thread, as GetThreadContext reports it from another thread. The spinner sets the control word
 * with FLDCW (0x37f, then 0x7f with rounding toward zero and 24-bit precision: 0xc7f) and spins;
 * the main thread suspends it, reads CONTEXT_FLOATING_POINT and compares FltSave.ControlWord
 * (x64) or FloatSave.ControlWord (i386). On an ARM64EC engine the x64 value comes from the
 * emulator's per-thread word (engine lane patch: running-thread x87 control word).
 *
 * Exit 0 when every read matched the word the spinner set (built for each PE side by
 * scripts/engine-probes.py as x87cw; the native arm64 side has no x87 and only says so). */
#include <windows.h>
#include <stdio.h>

#if !defined(__x86_64__) && !defined(__i386__)
int main(void)
{
    printf("x87_cw_context: no x87 on this architecture\n");
    return 0;
}
#else
static volatile LONG want, ready;

static DWORD WINAPI spinner(void *arg)
{
    for (;;)
    {
        WORD cw = (WORD)want;
        if (cw)
        {
            __asm__ volatile("fldcw %0" : : "m"(cw) : "memory");
            ready = cw;
        }
        while ((WORD)want == cw) YieldProcessor();
    }
    return 0;
}

static WORD control_word(HANDLE h)
{
    CONTEXT ctx = { 0 };
#ifdef __x86_64__
    ctx.ContextFlags = CONTEXT_FLOATING_POINT;
    if (!GetThreadContext(h, &ctx)) return 0xdead;
    return ctx.FltSave.ControlWord;
#else
    ctx.ContextFlags = CONTEXT_FLOATING_POINT;
    if (!GetThreadContext(h, &ctx)) return 0xdead;
    return (WORD)ctx.FloatSave.ControlWord;
#endif
}

int main(void)
{
    static const WORD words[] = { 0x37f, 0xc7f, 0x27f };
    HANDLE h = CreateThread(NULL, 0, spinner, NULL, 0, NULL);
    int fails = 0;

    for (int round = 0; round < 50; round++)
    {
        WORD w = words[round % 3];
        want = w;
        while ((WORD)ready != w) Sleep(0);
        SuspendThread(h);
        WORD got = control_word(h);
        ResumeThread(h);
        if (got != w)
        {
            if (fails < 5) printf("round %d: control word %#x, expected %#x\n", round, got, w);
            fails++;
        }
    }
    printf("x87_cw_context: %d of 50 reads wrong\n", fails);
    return fails ? 1 : 0;
}
#endif
