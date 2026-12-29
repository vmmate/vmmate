/* Suspend/GetThreadContext/SetThreadContext against a thread busy in emulated code (x86-64 and
 * i386 builds): every context must be at an instruction of the spin loop with the loop's
 * invariant intact, an unchanged SetThreadContext must not disturb it, and a SetThreadContext
 * that moves the instruction pointer must redirect the thread (what .NET's GC hijack does).
 * Prints "suspend ok" on success. Build: {x86_64,i686}-w64-mingw32-clang -O1 x86_suspend.c */
#include <windows.h>
#include <stdio.h>

extern char spin_start[], spin_end[];
static volatile LONG redirected;

/* An endless loop whose registers keep an invariant: the counter register c and its double
 * d satisfy d == 2 * c at every instruction boundary (both updated by one instruction each,
 * c first, then d += 2: between them d == 2 * c - 2). */
#ifdef __x86_64__
__asm__( ".text\n.globl spin_start\nspin_start:\n"
         "1: incq %rcx\n"
         "   addq $2, %rdx\n"
         "   jmp 1b\n"
         ".globl spin_end\nspin_end:\n" );
#define PC(c) ((c).Rip)
#define SP(c) ((c).Rsp)
#define REG_C(c) ((c).Rcx)
#define REG_D(c) ((c).Rdx)
#else
__asm__( ".text\n.globl _spin_start\n_spin_start:\n"
         "1: incl %ecx\n"
         "   addl $2, %edx\n"
         "   jmp 1b\n"
         ".globl _spin_end\n_spin_end:\n" );
#define PC(c) ((c).Eip)
#define SP(c) ((c).Esp)
#define REG_C(c) ((c).Ecx)
#define REG_D(c) ((c).Edx)
#endif

static void redirect_target(void)
{
    InterlockedExchange(&redirected, 1);
    for (;;) Sleep(1000);
}

static DWORD WINAPI spin(void *arg)
{
#ifdef __x86_64__
    __asm__ volatile( "xorl %%ecx, %%ecx\n\txorl %%edx, %%edx\n\tjmp spin_start" ::: "rcx", "rdx" );
#else
    __asm__ volatile( "xorl %%ecx, %%ecx\n\txorl %%edx, %%edx\n\tjmp _spin_start" ::: "ecx", "edx" );
#endif
    return 0;
}

int main(void)
{
    HANDLE h = CreateThread(NULL, 0, spin, NULL, 0, NULL);
    int bad_pc = 0, bad_inv = 0, n = 2000, i;
    CONTEXT c;

    Sleep(50);
    for (i = 0; i < n; i++)
    {
        if (SuspendThread(h) == (DWORD)-1) { printf("SuspendThread failed\n"); return 1; }
        memset(&c, 0, sizeof(c));
        c.ContextFlags = CONTEXT_CONTROL | CONTEXT_INTEGER;
        if (!GetThreadContext(h, &c)) { printf("GetThreadContext failed %lu\n", GetLastError()); return 1; }
        if ((char *)PC(c) < spin_start || (char *)PC(c) >= spin_end)
        {
            if (bad_pc++ < 5) printf("pc %p outside spin loop\n", (void *)PC(c));
        }
        else if (REG_D(c) != 2 * REG_C(c) && REG_D(c) != 2 * REG_C(c) - 2)
        {
            if (bad_inv++ < 5) printf("invariant broken: c %lx d %lx\n", (ULONG)REG_C(c), (ULONG)REG_D(c));
        }
        if (i % 7 == 0 && !SetThreadContext(h, &c)) { printf("SetThreadContext failed\n"); return 1; }
        ResumeThread(h);
    }
    /* move the thread somewhere else, as a GC hijack does */
    SuspendThread(h);
    c.ContextFlags = CONTEXT_CONTROL;
    GetThreadContext(h, &c);
    PC(c) = (ULONG_PTR)redirect_target;
    SP(c) = (SP(c) & ~(ULONG_PTR)15) - 64 - sizeof(void *);
    SetThreadContext(h, &c);
    ResumeThread(h);
    for (i = 0; i < 200 && !redirected; i++) Sleep(10);
    printf("%d suspends: %d pcs outside the loop, %d broken invariants, redirect %s\n", n, bad_pc,
           bad_inv, redirected ? "ok" : "FAILED");
    printf(bad_pc || bad_inv || !redirected ? "suspend FAIL\n" : "suspend ok\n");
    return bad_pc || bad_inv || !redirected;
}
