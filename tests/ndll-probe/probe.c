/* W4 engine probe: an i686 exe calling w4probe.dll's exports, bound to the slot-1
 * test provider (provider.c) through T1, under ref1-style WoW64 on a lane engine. Checks: a 9-argument
 * stdcall with the stack balanced (pop 36), the trap flag (the native call is one instruction: the trap
 * comes at the return address), a fault that declines (the x86 body runs), TAIL, outputs through
 * copy_out into plain, write-watched and guard pages, and a guard page a read leaves armed.
 * Prints "NDLLPROBE PASS checks=N fails=0". */
#include <windows.h>
#include <stdio.h>

typedef unsigned(__stdcall *F1)(unsigned);
typedef unsigned(__stdcall *FP)(const volatile unsigned *);
typedef unsigned(__stdcall *FO)(volatile unsigned *, unsigned);
typedef unsigned(__stdcall *F9)(unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned,
                                unsigned, unsigned);

static int checks, fails;
#define CHECK(c, ...) do { checks++; if (!(c)) { fails++; printf("FAIL %d: ", __LINE__); printf(__VA_ARGS__); printf("\n"); } } while (0)

static volatile LONG steps, guards;
static volatile DWORD eips[4];

static LONG CALLBACK veh(EXCEPTION_POINTERS *e)
{
    DWORD c = e->ExceptionRecord->ExceptionCode;
    if (c == EXCEPTION_SINGLE_STEP) {
        LONG n = InterlockedIncrement(&steps);
        if (n <= 4) eips[n - 1] = e->ContextRecord->Eip;
        if (n == 1) e->ContextRecord->EFlags |= 0x100;
        else e->ContextRecord->EFlags &= ~0x100u;
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    if (c == STATUS_GUARD_PAGE_VIOLATION) {
        InterlockedIncrement(&guards);
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    return EXCEPTION_CONTINUE_SEARCH;
}

static void *page(DWORD type, DWORD prot)
{
    return VirtualAlloc(NULL, 4096, MEM_RESERVE | MEM_COMMIT | type, prot);
}

int main(void)
{
    const unsigned sum = 285 ^ 0x5eed;
    HMODULE dll = LoadLibraryA("w4probe.dll");
    F9 sum9;
    F1 tail1;
    FP fault1;
    FO out1;
    unsigned r, esp0, esp1, ret, good = 0x55, local = 0;
    volatile unsigned *p;
    void *ww[4];
    ULONG_PTR n = 4;
    ULONG gran;
    LONG g0;

    if (!dll) { printf("NDLLPROBE FAIL LoadLibrary %lu\n", GetLastError()); return 1; }
    sum9 = (F9)GetProcAddress(dll, "Sum9");
    tail1 = (F1)GetProcAddress(dll, "Tail1");
    fault1 = (FP)GetProcAddress(dll, "Fault1");
    out1 = (FO)GetProcAddress(dll, "Out1");
    if (!sum9 || !tail1 || !fault1 || !out1) { printf("NDLLPROBE FAIL exports\n"); return 1; }
    AddVectoredExceptionHandler(1, veh);

    r = sum9(1, 2, 3, 4, 5, 6, 7, 8, 9);
    CHECK(r == sum, "Sum9 %#x, want %#x (0xb0d1: the x86 body ran, not bound)", r, sum);

    __asm__ volatile("movl %%esp, %[e0]\n\t"
                     "pushl $9\n\tpushl $8\n\tpushl $7\n\tpushl $6\n\tpushl $5\n\t"
                     "pushl $4\n\tpushl $3\n\tpushl $2\n\tpushl $1\n\t"
                     "pushfl\n\torl $0x100, (%%esp)\n\tpopfl\n\t"
                     "call *%[f]\n"
                     "1:\n\t"
                     "movl %%esp, %[e1]\n\t"
                     "movl $1b, %[ret]"
                     : "=a"(r), [e0] "=m"(esp0), [e1] "=m"(esp1), [ret] "=m"(ret)
                     : [f] "S"(sum9)
                     : "ecx", "edx", "memory", "cc");
    CHECK(r == sum, "Sum9 under TF %#x", r);
    CHECK(esp0 == esp1, "Sum9 popped %d bytes, want 36", (int)(esp1 - esp0) + 36);
    CHECK(steps == 2, "TF: %ld single-step traps, want 2 (entry, return)", steps);
    CHECK(eips[0] == (DWORD)sum9, "TF: first trap at %#lx, want the entry %#lx", eips[0], (DWORD)sum9);
    CHECK(eips[1] == ret, "TF: second trap at %#lx, want the return address %#x", eips[1], ret);

    r = tail1(0x1234);
    CHECK(r == (0x1234 ^ 0x7a11), "Tail1 %#x (0xb0d2: not bound)", r);

    r = fault1(&good);
    CHECK(r == (0x55 ^ 0xf00d), "Fault1 on a good pointer %#x", r);
    r = fault1((const unsigned *)0x10);
    CHECK(r == 0xb0d3, "Fault1 on 0x10 %#x: want the decline (the x86 body)", r);
    p = page(0, PAGE_READWRITE);
    VirtualFree((void *)p, 0, MEM_RELEASE);
    r = fault1(p);
    CHECK(r == 0xb0d3, "Fault1 on a freed page %#x", r);

    p = page(0, PAGE_READWRITE | PAGE_GUARD);
    g0 = guards;
    r = fault1(p);
    CHECK(r == 0xb0d3 && guards == g0, "Fault1 on a guard page %#x (guards %ld)", r, guards - g0);
    (void)*p;
    CHECK(guards == g0 + 1, "the read left the guard armed: %ld guard faults on the touch, want 1", guards - g0);

    r = out1(&local, 7);
    CHECK(r == 0x0c0c && local == 7, "Out1 to the stack %#x, value %u", r, local);

    p = page(MEM_WRITE_WATCH, PAGE_READWRITE);
    ResetWriteWatch((void *)p, 4096);
    r = out1(p, 9);
    CHECK(r == 0x0c0c && *p == 9, "Out1 to a write-watched page %#x, value %u", r, *p);
    CHECK(GetWriteWatch(0, (void *)p, 4096, ww, &n, &gran) == 0 && n == 1,
          "the write watch saw %lu pages, want 1", (unsigned long)n);

    p = page(0, PAGE_READWRITE | PAGE_GUARD);
    g0 = guards;
    r = out1(p, 11);
    CHECK((r == 0x0c0c || r == 0xb0d4) && *p == 11, "Out1 to a guard page %#x, value %u", r, *p);
    printf("guard-page output: %s, %ld guard fault(s)\n", r == 0x0c0c ? "served" : "declined (x86 body)",
           guards - g0);

    printf("NDLLPROBE %s checks=%d fails=%d\n", fails ? "FAIL" : "PASS", checks, fails);
    return fails != 0;
}
