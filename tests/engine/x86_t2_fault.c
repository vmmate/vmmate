/* x86_t2_fault.exe (x86_64): guest faults inside the x86 emulator's tier-2 profile, which
 * runs a hot loop's iterations in the interpreter, outside generated code.
 * Under Wine such a fault reaches the emulator through Wine's emulator fault hook at its
 * unresolved stage (fault.rs wine_hook stage 1 -> tier2::recover_profile), after Wine's own
 * verdict (virtual_handle_fault) and before handle_syscall_fault.
 *
 * With VMMATE_X86_TIER2=1 (32 iterations) a loop's back edge asks for a tier-up after its
 * first iteration and the profile interprets the next 32, so iteration 10 runs in it. Two
 * loops (two heads: a head is profiled once) load through a table of 64 pointers; iteration
 * 10's entry points at
 *   1. reserved memory: STATUS_ACCESS_VIOLATION, a read, at that address; the handler skips
 *      the load;
 *   2. a PAGE_GUARD page: STATUS_GUARD_PAGE_VIOLATION once (Wine's verdict, passed on by the
 *      hook as the guest's status), then the retried load reads the page.
 * A vectored handler checks the code, the parameters, that Rip is the load's own address and
 * that R8 (the iteration) is 10. Prints "t2fault ok".
 *
 * Run with VMMATE_X86_TIER2=1 VMMATE_X86_STATS=1: stderr's "vmmate-x86: process: tier 2
 * regions N deopts N profile faults 2" shows both faults went through the profile's window.
 * Without VMMATE_X86_TIER2 tier 1 raises the same faults: same stdout, profile faults 0.
 *
 * Build: x86_64-w64-mingw32-gcc -O1 x86_t2_fault.c
 */
#include <windows.h>
#include <stdio.h>

#define LOOP(name)                                                                        \
    extern char name##_at[], name##_end[];                                                \
    static __attribute__((noinline)) unsigned long long name( void **t, long n )          \
    {                                                                                     \
        unsigned long long sum;                                                           \
        __asm__ volatile( "xor %%r8d, %%r8d\n\t"                                          \
                          "xor %%eax, %%eax\n"                                            \
                          "1:\n\t"                                                        \
                          "mov %%r8d, %%edx\n\t"                                          \
                          "mov (%[t],%%rdx,8), %%rsi\n"                                   \
                          ".globl " #name "_at\n" #name "_at:\n\t"                        \
                          "add (%%rsi), %%rax\n"                                          \
                          ".globl " #name "_end\n" #name "_end:\n\t"                      \
                          "inc %%r8d\n\t"                                                 \
                          "dec %[n]\n\t"                                                  \
                          "jnz 1b\n\t"                                                    \
                          : "=a"(sum), [n] "+r"(n)                                        \
                          : [t] "r"(t)                                                    \
                          : "rdx", "rsi", "r8", "cc", "memory" );                        \
        return sum;                                                                       \
    }

LOOP(loop_av)
LOOP(loop_guard)

static void *table[64];
static unsigned long long cell = 1;
static char *expect_at, *expect_end, *expect_addr;
static DWORD expect_code;
static volatile LONG calls, bad;

static LONG WINAPI handler( EXCEPTION_POINTERS *e )
{
    EXCEPTION_RECORD *rec = e->ExceptionRecord;
    CONTEXT *c = e->ContextRecord;

    if ((char *)c->Rip != expect_at) return EXCEPTION_CONTINUE_SEARCH;
    InterlockedIncrement( &calls );
    if (rec->ExceptionCode != expect_code || rec->NumberParameters != 2 || rec->ExceptionInformation[0] != 0 ||
        rec->ExceptionInformation[1] != (ULONG_PTR)expect_addr || (char *)rec->ExceptionAddress != expect_at ||
        c->R8 != 10)
    {
        printf( "bad exception: code %08lx params %lu info %llx %llx at %p r8 %llu\n", rec->ExceptionCode,
                rec->NumberParameters, (unsigned long long)rec->ExceptionInformation[0],
                (unsigned long long)rec->ExceptionInformation[1], rec->ExceptionAddress, (unsigned long long)c->R8 );
        InterlockedIncrement( &bad );
    }
    if (expect_code == STATUS_ACCESS_VIOLATION) c->Rip = (DWORD64)expect_end;
    return EXCEPTION_CONTINUE_EXECUTION;
}

static int run( const char *what, unsigned long long (*loop)( void **, long ), char *at, char *end, char *addr,
                DWORD code, unsigned long long want )
{
    unsigned long long sum;
    int k;

    for (k = 0; k < 64; k++) table[k] = k == 10 ? (void *)addr : (void *)&cell;
    expect_at = at;
    expect_end = end;
    expect_addr = addr;
    expect_code = code;
    calls = bad = 0;
    sum = loop( table, 64 );
    if (calls != 1 || bad || sum != want)
    {
        printf( "%s: %ld exceptions (%ld bad), sum %llu (want %llu)\n", what, calls, bad, sum, want );
        return 1;
    }
    return 0;
}

int main( void )
{
    char *reserved = VirtualAlloc( NULL, 0x10000, MEM_RESERVE, PAGE_NOACCESS );
    unsigned long long *guard = VirtualAlloc( NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE );
    DWORD old;
    int fail = 0;

    if (!reserved || !guard) return 2;
    *guard = 1;
    if (!VirtualProtect( guard, 0x1000, PAGE_READWRITE | PAGE_GUARD, &old )) return 3;
    AddVectoredExceptionHandler( 1, handler );
    /* the faulting iteration adds nothing (skipped) / the guard page's 1 (retried) */
    fail |= run( "access violation", loop_av, loop_av_at, loop_av_end, reserved, STATUS_ACCESS_VIOLATION, 63 );
    fail |= run( "guard page", loop_guard, loop_guard_at, loop_guard_end, (char *)guard, STATUS_GUARD_PAGE_VIOLATION,
                 64 );
    printf( fail ? "t2fault FAILED\n" : "t2fault ok\n" );
    return fail;
}
