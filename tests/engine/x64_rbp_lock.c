/* x64_rbp_lock.exe: a spin lock and atomic counters whose register operand is RBP. The JIT
 * keeps guest RBP in x29, and its interpreter-helper stub restored x29 after a helper ran, so a
 * helper-executed instruction that wrote RBP (XCHG/XADD/CMPXCHG with RBP among them) lost its
 * result. VLC 3.0.24 (mingw code uses RBP as an ordinary register) then left a critical section
 * locked with no owner and hung in RtlpWaitForCriticalSection (lane C; fixed by
 * lane B's helper stub change). 4 threads x 20,000 rounds: XCHG-RBP spin lock around a plain
 * increment, LOCK XADD RBP and LOCK CMPXCHG RBP counters. Ends within 30 s (a lost XCHG result
 * spins forever).
 *
 * Build: crates/vmmate-xtajit/build.sh tests (x86_64-w64-mingw32-clang -O2)
 */
#include <windows.h>
#include <stdio.h>

#define THREADS 4
#define ROUNDS 20000

static volatile LONG64 lock_word, plain_count, xadd_count, cas_count;

/* void rbp_round(volatile LONG64 *lock, volatile LONG64 *plain, volatile LONG64 *xadd,
 *                volatile LONG64 *cas): one round of each, with RBP as the register operand */
void rbp_round(volatile LONG64 *lock, volatile LONG64 *plain, volatile LONG64 *xadd, volatile LONG64 *cas);

__asm__(
    ".text\n"
    ".globl rbp_round\n"
    ".def rbp_round; .scl 2; .type 32; .endef\n"
    ".seh_proc rbp_round\n"
    "rbp_round:\n\t"
    "pushq %rbp\n\t"
    ".seh_pushreg %rbp\n\t"
    ".seh_endprologue\n"
    "1:\n\t"
    "movl $1, %ebp\n\t"
    "xchgq %rbp, (%rcx)\n\t"           /* acquire */
    "testq %rbp, %rbp\n\t"
    "jnz 1b\n\t"
    "incq (%rdx)\n\t"                  /* protected plain increment */
    "xorl %ebp, %ebp\n\t"
    "xchgq %rbp, (%rcx)\n\t"           /* release; RBP = 1 (the value we held) */
    "lock xaddq %rbp, (%r8)\n\t"       /* +1 */
    "2:\n\t"
    "movq (%r9), %rax\n\t"
    "leaq 1(%rax), %rbp\n\t"
    "lock cmpxchgq %rbp, (%r9)\n\t"    /* +1 */
    "jnz 2b\n\t"
    "popq %rbp\n\t"
    "retq\n\t"
    ".seh_endproc\n");

static DWORD WINAPI worker( void *arg )
{
    int i;
    for (i = 0; i < ROUNDS; i++) rbp_round( &lock_word, &plain_count, &xadd_count, &cas_count );
    return 0;
}

int main(void)
{
    HANDLE th[THREADS];
    DWORD r;
    int i, ok;

    setvbuf( stdout, NULL, _IONBF, 0 );
    for (i = 0; i < THREADS; i++) th[i] = CreateThread( NULL, 0, worker, NULL, 0, NULL );
    r = WaitForMultipleObjects( THREADS, th, TRUE, 30000 );
    printf( "rbp lock: wait %s, plain %lld xadd %lld cmpxchg %lld (expected %d each)\n",
            r == WAIT_TIMEOUT ? "TIMED OUT" : "done", plain_count, xadd_count, cas_count,
            THREADS * ROUNDS );
    ok = r != WAIT_TIMEOUT && plain_count == THREADS * ROUNDS && xadd_count == THREADS * ROUNDS
         && cas_count == THREADS * ROUNDS;
    printf( "x64 rbp lock: %s\n", ok ? "OK" : "FAILED" );
    fflush( stdout );
    if (!ok) ExitProcess( 1 );   /* threads may still spin */
    return 0;
}
