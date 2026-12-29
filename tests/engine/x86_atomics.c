/* x86_atomics.exe (x86_64 and i686): locked read-modify-writes under contention, as the x86
 * emulators translate them to LSE atomics (LOCK CMPXCHG, XADD, ADD/SUB/AND/OR/XOR/INC/DEC
 * and XCHG with a memory operand; misaligned operands, legal split locks on x86, go through the
 * interpreter). Four threads hammer shared counters through each form, plus a critical section
 * and an SRW lock; every total must come out exact. Prints "atomics ok" (also on Rosetta, vmm7).
 *
 * Build: x86_64-w64-mingw32-clang -O1 x86_atomics.c; i686-w64-mingw32-clang -O1 x86_atomics.c
 */
#include <windows.h>
#include <stdio.h>

#define THREADS 4
#define ITERS 200000

static volatile LONG xadd_ctr, cas_ctr, inc_ctr, add_ctr, or_bits, xchg_owner, plain_ctr;
static volatile LONG split_area[4];
static volatile LONG *split_ctr;
static CRITICAL_SECTION cs;
static SRWLOCK srw = SRWLOCK_INIT;
static LONG cs_ctr, srw_ctr;

static DWORD WINAPI worker( void *arg )
{
    LONG id = (LONG)(ULONG_PTR)arg, i, old;
    for (i = 0; i < ITERS; i++)
    {
        InterlockedExchangeAdd( &xadd_ctr, 1 );                                   /* lock xadd */
        do old = cas_ctr; while (InterlockedCompareExchange( &cas_ctr, old + 1, old ) != old);
        __asm__ volatile( "lock incl %0" : "+m"(inc_ctr) );                       /* lock inc */
        __asm__ volatile( "lock addl %1,%0" : "+m"(add_ctr) : "r"(3) );           /* lock add */
        __asm__ volatile( "lock subl %1,%0" : "+m"(add_ctr) : "r"(1) );           /* lock sub */
        __asm__ volatile( "lock orl %1,%0" : "+m"(or_bits) : "r"(1 << id) );      /* lock or */
        /* a spin lock with XCHG (always locked) around a plain increment */
        while (InterlockedExchange( &xchg_owner, 1 )) YieldProcessor();
        plain_ctr++;
        InterlockedExchange( &xchg_owner, 0 );
        if (!(i & 15))
        {
            /* split lock: a misaligned (but in-line) counter, through the interpreter */
            do old = *split_ctr;
            while (InterlockedCompareExchange( split_ctr, old + 1, old ) != old);
            EnterCriticalSection( &cs );
            cs_ctr++;
            LeaveCriticalSection( &cs );
            AcquireSRWLockExclusive( &srw );
            srw_ctr++;
            ReleaseSRWLockExclusive( &srw );
        }
    }
    return 0;
}

int main(void)
{
    HANDLE th[THREADS];
    LONG i, n = THREADS * ITERS, bad = 0;

    split_ctr = (volatile LONG *)((char *)split_area + 1);
    InitializeCriticalSection( &cs );
    for (i = 0; i < THREADS; i++) th[i] = CreateThread( NULL, 0, worker, (void *)(ULONG_PTR)i, 0, NULL );
    WaitForMultipleObjects( THREADS, th, TRUE, INFINITE );
#define CHECK(v, want) if ((v) != (want)) { printf( #v " = %ld, expected %ld\n", (long)(v), (long)(want) ); bad = 1; }
    CHECK( xadd_ctr, n );
    CHECK( cas_ctr, n );
    CHECK( inc_ctr, n );
    CHECK( add_ctr, 2 * n );
    CHECK( or_bits, (1 << THREADS) - 1 );
    CHECK( plain_ctr, n );
    CHECK( *split_ctr, THREADS * ((ITERS + 15) / 16) );
    CHECK( cs_ctr, THREADS * ((ITERS + 15) / 16) );
    CHECK( srw_ctr, THREADS * ((ITERS + 15) / 16) );
    if (!bad) printf( "atomics ok\n" );
    return bad;
}
