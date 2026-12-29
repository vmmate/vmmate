/* x86_faults.exe (x86_64 and i686): guest memory faults taken by every kind of emulator path
 * reach the guest's handler at the faulting instruction (FORScan's deliberate probe of an
 * unmapped address faulted inside the emulator's own code, outside generated code, and the
 * thread hung). Each case touches unmapped (reserved) memory, and some a guard page, through:
 * generated code (MOV, LOCK CMPXCHG and LOCK XADD as LSE atomics, MOVUPS, FLD m64), the
 * interpreter helper (a misaligned LOCK CMPXCHG, CMPXCHG8B, FBLD), and a string instruction
 * (REP MOVSB). A vectored handler checks that the exception address and the context's
 * EIP/RIP are the instruction's own address, then resumes after it (or, for a guard page,
 * retries it). Prints "faults ok" (also on Rosetta, vmm7).
 *
 * Build: x86_64-w64-mingw32-clang -O1 x86_faults.c; i686-w64-mingw32-clang -O1 x86_faults.c
 */
#include <windows.h>
#include <stdio.h>
#include <string.h>

#ifdef _WIN64
#define SYM(n) #n
#define IP(c) ((c)->Rip)
#else
#define SYM(n) "_" #n
#define IP(c) ((c)->Eip)
#endif

/* each case: a global label at the instruction and one after it */
#define CASE(name, insn, ...) \
    __asm__ volatile( ".globl " SYM(name##_at) "\n" SYM(name##_at) ":\n\t" insn "\n.globl " SYM(name##_end) "\n" SYM(name##_end) ":" \
                      __VA_ARGS__ )

#define DECL(name) extern char name##_at[], name##_end[];
DECL(c_mov) DECL(c_cas) DECL(c_xadd) DECL(c_cas_mis) DECL(c_cas8b) DECL(c_movups) DECL(c_fld) DECL(c_fbld)
DECL(c_movs) DECL(c_gxadd) DECL(c_gfbld) DECL(c_seh) DECL(c_wrapneg) DECL(c_wrap67)

static char *expect_at, *expect_end, *call_target;
#ifndef _WIN64
/* the target of the wrapping displacements below (a link-time address) */
__asm__( ".data\n.globl _table_wrap\n_table_wrap: .long 0x5a5a1234\n.text" );
#endif
static DWORD expect_code;
static ULONG_PTR expect_addr; /* the fault address the record must report (0: not checked) */
static volatile LONG hits, bad;

static volatile int seh_only;

static LONG WINAPI handler( EXCEPTION_POINTERS *e )
{
    EXCEPTION_RECORD *rec = e->ExceptionRecord;
    if (seh_only) return EXCEPTION_CONTINUE_SEARCH;
    if (rec->ExceptionCode != STATUS_ACCESS_VIOLATION && rec->ExceptionCode != STATUS_GUARD_PAGE_VIOLATION)
        return EXCEPTION_CONTINUE_SEARCH;
    if (!expect_at)
    {
        /* no fault expected here: report it and exit (no debugger) */
        printf( "unexpected fault %08lx at %p (address %p)\n", rec->ExceptionCode, rec->ExceptionAddress,
                (void *)(rec->NumberParameters >= 2 ? rec->ExceptionInformation[1] : 0) );
        fflush( stdout );
        ExitProcess( 3 );
    }
    hits++;
    if (rec->ExceptionCode != expect_code || rec->ExceptionAddress != expect_at || IP( e->ContextRecord ) != (ULONG_PTR)expect_at)
    {
        printf( "fault %08lx at %p ip %p, expected %08lx at %p\n", rec->ExceptionCode, rec->ExceptionAddress,
                (void *)IP( e->ContextRecord ), expect_code, expect_at );
        bad = 1;
    }
    if (expect_addr && (rec->NumberParameters < 2 || rec->ExceptionInformation[1] != expect_addr))
    {
        printf( "fault address %p, expected %p\n", (void *)rec->ExceptionInformation[1], (void *)expect_addr );
        bad = 1;
    }
    /* an access violation resumes after the instruction (a call to unmapped memory: returns to
     * the caller); a guard page retries it */
    if (rec->ExceptionCode == STATUS_ACCESS_VIOLATION && expect_end)
        IP( e->ContextRecord ) = (ULONG_PTR)expect_end;
    else if (rec->ExceptionCode == STATUS_ACCESS_VIOLATION)
    {
#ifdef _WIN64
        e->ContextRecord->Rip = *(ULONG_PTR *)e->ContextRecord->Rsp;
        e->ContextRecord->Rsp += 8;
#else
        e->ContextRecord->Eip = *(ULONG_PTR *)e->ContextRecord->Esp;
        e->ContextRecord->Esp += 4;
#endif
    }
    return EXCEPTION_CONTINUE_EXECUTION;
}

#ifndef _WIN64
static EXCEPTION_DISPOSITION WINAPI seh_handler( EXCEPTION_RECORD *rec, void *frame, CONTEXT *ctx, void *dispatch )
{
    EXCEPTION_POINTERS ep = { rec, ctx };
    (void)frame; (void)dispatch;
    seh_only = 0;
    handler( &ep );
    seh_only = 1;
    return ExceptionContinueExecution;
}
#endif

static void expect( const char *what, char *at, char *end, DWORD code, LONG want_hits )
{
    (void)end;
    if (hits != want_hits) { printf( "%s: %ld exceptions, expected %ld\n", what, hits, want_hits ); bad = 1; }
    hits = 0;
    (void)at;
    (void)code;
}

#define ARM(name, code) (expect_at = name##_at, expect_end = name##_end, expect_code = (code), hits = 0)

int main(void)
{
    char *res = VirtualAlloc( NULL, 0x10000, MEM_RESERVE, PAGE_NOACCESS );  /* unmapped */
    char *gp = VirtualAlloc( NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE | PAGE_GUARD );
    char *gp2 = VirtualAlloc( NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE | PAGE_GUARD );
    char good[64] = { 0 };
    char *p = res + 0x100;
    long v = 1, a = 0;
    unsigned long d = 0;

    AddVectoredExceptionHandler( 1, handler );

    ARM( c_mov, STATUS_ACCESS_VIOLATION );
    CASE( c_mov, "movl (%0), %%eax", :: "r"(p) : "eax", "memory" );
    expect( "mov", 0, 0, 0, 1 );

    ARM( c_cas, STATUS_ACCESS_VIOLATION );
    CASE( c_cas, "lock cmpxchgl %1, (%0)", :: "r"(p), "r"(v), "a"(a) : "memory", "cc" );
    expect( "lock cmpxchg", 0, 0, 0, 1 );

    ARM( c_xadd, STATUS_ACCESS_VIOLATION );
    CASE( c_xadd, "lock xaddl %1, (%0)", :: "r"(p), "r"(v) : "memory", "cc" );
    expect( "lock xadd", 0, 0, 0, 1 );

    ARM( c_cas_mis, STATUS_ACCESS_VIOLATION );
    CASE( c_cas_mis, "lock cmpxchgl %1, 1(%0)", :: "r"(p), "r"(v), "a"(a) : "memory", "cc" );
    expect( "misaligned lock cmpxchg (interpreter)", 0, 0, 0, 1 );

    ARM( c_cas8b, STATUS_ACCESS_VIOLATION );
    CASE( c_cas8b, "cmpxchg8b (%0)", :: "S"(p), "a"(0), "d"(0), "b"(0), "c"(0) : "memory", "cc" );
    expect( "cmpxchg8b", 0, 0, 0, 1 );

    ARM( c_movups, STATUS_ACCESS_VIOLATION );
    CASE( c_movups, "movups (%0), %%xmm0", :: "r"(p) : "memory" ); /* faults: xmm0 is untouched */
    expect( "movups", 0, 0, 0, 1 );

    ARM( c_fld, STATUS_ACCESS_VIOLATION );
    CASE( c_fld, "fldl (%0)", :: "r"(p) : "memory" );
    expect( "fld m64", 0, 0, 0, 1 );
    __asm__ volatile( "fninit" );

    ARM( c_fbld, STATUS_ACCESS_VIOLATION );
    CASE( c_fbld, "fbld (%0)", :: "r"(p) : "memory" );
    expect( "fbld (interpreter)", 0, 0, 0, 1 );
    __asm__ volatile( "fninit" );

    ARM( c_movs, STATUS_ACCESS_VIOLATION );
    CASE( c_movs, "rep movsb", :: "S"(p), "D"(good), "c"(16) : "memory" );
    expect( "rep movsb", 0, 0, 0, 1 );

    /* guard pages: one STATUS_GUARD_PAGE_VIOLATION, then the retried instruction succeeds */
    ARM( c_gxadd, STATUS_GUARD_PAGE_VIOLATION );
    CASE( c_gxadd, "lock xaddl %1, (%0)", :: "r"(gp + 0x10), "r"(v) : "memory", "cc" );
    expect( "lock xadd on a guard page", 0, 0, 0, 1 );
    if (*(volatile long *)(gp + 0x10) != 1) { printf( "lock xadd after the guard page: %ld\n", *(long *)(gp + 0x10) ); bad = 1; }

    ARM( c_gfbld, STATUS_GUARD_PAGE_VIOLATION );
    CASE( c_gfbld, "fbld (%0)\n\tfstp %%st(0)", :: "r"(gp2 + 0x20) : "memory" );
    expect( "fbld on a guard page", 0, 0, 0, 1 );

    /* code next to an unmapped page (FORScan): a conditional jump to unmapped memory that is
     * not taken (the translator used to read the target), then a call there: an execute
     * fault at the target, whose handler returns to the caller */
    {
        unsigned char *code = VirtualAlloc( NULL, 0x1000, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE );
        char *target = res + 0x2345;
        int r;
        LONG rel = (LONG)(target - (char *)(code + 10));
        /* xor %eax,%eax; test %eax,%eax; jnz target (never taken); mov $42,%eax; ret */
        code[0] = 0x31; code[1] = 0xc0; code[2] = 0x85; code[3] = 0xc0; code[4] = 0x0f; code[5] = 0x85;
        memcpy( code + 6, &rel, 4 );
        code[10] = 0xb8; code[11] = 42; code[12] = code[13] = code[14] = 0; code[15] = 0xc3;
        if ((ULONG_PTR)(target - (char *)code) + 0x80000000ull < 0x100000000ull)
        {
            r = ((int (*)(void))code)();
            if (r != 42) { printf( "jump not taken: %d\n", r ); bad = 1; }
        }
        expect_at = target; expect_end = NULL; expect_code = STATUS_ACCESS_VIOLATION; hits = 0;
        call_target = target;
        ((void (*)(void))target)();
        expect( "call to unmapped memory", 0, 0, 0, 1 );
    }

#ifndef _WIN64
    /* i386: 32-bit address arithmetic wraps at 4 GB. Generated code computes addresses with
     * W operations, or (small negative displacements, ESP plus a small one) lets the access's
     * own offset carry the displacement; an address below 0 must still fault as the wrapped
     * one. */
    {
        static unsigned int table[8] = { 11, 22, 33, 44, 55, 66, 77, 88 };
        unsigned int r1, r2, r3, r4, r5;
        unsigned char r6;
        __asm__ volatile( "movl (%1,%2,4), %0" : "=r"(r1) : "r"(&table[3]), "r"(-1) : "memory" );
        __asm__ volatile( "movl -4(%1,%2,4), %0" : "=r"(r2) : "r"(&table[3]), "r"(-1) : "memory" );
        __asm__ volatile( "movl _table_wrap+0x100(%1), %0" : "=r"(r3) : "r"(-0x100) : "memory" );
        __asm__ volatile( "movl 8(,%1,4), %0" : "=r"(r4) : "r"(((unsigned int)&table[2] - 8) / 4 + 0x40000000u) : "memory" );
        __asm__ volatile( "movl -16(%1), %0" : "=r"(r5) : "r"(&table[6]) : "memory" );
        __asm__ volatile( "movb _table_wrap+0x1003(%1), %0" : "=q"(r6) : "r"(-0x1000) : "memory" );
        if (r1 != 33 || r2 != 22 || r3 != 0x5a5a1234 || r4 != 33 || r5 != 33 || r6 != 0x5a)
        {
            printf( "32-bit address wrap: %u %u %#x %u %u %#x\n", r1, r2, r3, r4, r5, r6 );
            bad = 1;
        }
        /* [eax-8] with eax = 4: the guest address 0xfffffffc, never mapped */
        ARM( c_wrapneg, STATUS_ACCESS_VIOLATION );
        expect_addr = 0xfffffffc;
        CASE( c_wrapneg, "movl -8(%0), %%eax", :: "r"(4) : "eax", "memory" );
        expect_addr = 0;
        expect( "[reg-8] below 0", 0, 0, 0, 1 );
    }

    /* i386: the same through a frame-based (SEH) handler, after the vectored one passes */
    {
        struct frame { struct frame *prev; void *handler; } frame;
        seh_only = 1;
        frame.handler = (void *)seh_handler;
        __asm__ volatile( "movl %%fs:0, %0" : "=r"(frame.prev) );
        __asm__ volatile( "movl %0, %%fs:0" :: "r"(&frame) : "memory" );
        ARM( c_seh, STATUS_ACCESS_VIOLATION );
        CASE( c_seh, "lock cmpxchgl %1, 1(%0)", :: "r"(p), "r"(v), "a"(a) : "memory", "cc" );
        __asm__ volatile( "movl %0, %%fs:0" :: "r"(frame.prev) : "memory" );
        seh_only = 0;
        expect( "SEH: misaligned lock cmpxchg", 0, 0, 0, 1 );
    }
#endif

#ifdef _WIN64
    /* x86-64 with an address-size prefix (0x67): the address is the register's low 32 bits
     * plus the displacement, modulo 4 GB, whatever the register's upper half holds (the i386
     * shortcuts that use the full register must not apply here) */
    {
        unsigned int *low = NULL;
        ULONG_PTR at;
        for (at = 0x10000000; !low && at < 0xf0000000; at += 0x1000000)
            low = VirtualAlloc( (void *)at, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE );
        expect_at = expect_end = NULL;
        if (!low || (ULONG_PTR)low >> 32)
        {
            printf( "no memory below 4 GB\n" );
            bad = 1;
        }
        else
        {
            const ULONG_PTR junk = 0xdead000000000000ull;
            unsigned int r1, r2, r3, r4, r5;
            int k;
            for (k = 0; k < 0x4000; k++) low[k] = 0x1000 + k;
            __asm__ volatile( "addr32 movl -8(%%ebx), %0" : "=r"(r1) : "b"(junk | (ULONG_PTR)&low[4]) : "memory" );
            __asm__ volatile( "addr32 movl 0x400(%%esi), %0" : "=r"(r2) : "S"(junk | (ULONG_PTR)&low[0]) : "memory" );
            __asm__ volatile( "addr32 movl -4(%%esi,%%ecx,4), %0" : "=r"(r3) : "S"(junk | (ULONG_PTR)&low[0]), "c"(junk | 3) : "memory" );
            /* ESP with junk in RSP's upper half: plus a small displacement, and a large one */
            __asm__ volatile( "mov %%rsp, %%r11\n\tmov %2, %%rsp\n\t"
                              "addr32 movl 0x10(%%esp), %0\n\taddr32 movl 0x400(%%esp), %1\n\tmov %%r11, %%rsp"
                              : "=&r"(r4), "=&r"(r5) : "r"(junk | (ULONG_PTR)&low[0x100]) : "r11", "memory" );
            if (r1 != 0x1002 || r2 != 0x1100 || r3 != 0x1002 || r4 != 0x1104 || r5 != 0x1200)
            {
                printf( "x86-64 addr32: %#x %#x %#x %#x %#x\n", r1, r2, r3, r4, r5 );
                bad = 1;
            }
            VirtualFree( low, 0, MEM_RELEASE );
        }
        /* [ebx-8] with ebx = 4 and junk above: the guest address 0xfffffffc */
        ARM( c_wrap67, STATUS_ACCESS_VIOLATION );
        expect_addr = 0xfffffffc;
        CASE( c_wrap67, "addr32 movl -8(%%ebx), %%eax", :: "b"(0xdead000000000004ull) : "eax", "memory" );
        expect_addr = 0;
        expect( "x86-64 addr32 [reg-8] below 0", 0, 0, 0, 1 );
    }
#endif

    (void)d;
    if (!bad) printf( "faults ok\n" );
    return bad;
}
