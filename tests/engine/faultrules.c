/* faultrules [iterations]: the host fault rules (own runtime K6, docs/designs/k6-threads-signals.md;
 * engine patch arm64ec/0014, VMMATE_NT_FAULT). Result lines must be identical whichever rules run (Wine's C,
 * vmmate-nt's Rust, verify); "time <name> <ns>" lines are per-iteration costs (best of 5):
 *   av      a read of a PAGE_NOACCESS page, caught by a vectored handler that steps over it
 *   guard   VirtualProtect(PAGE_GUARD) + a read (STATUS_GUARD_PAGE_VIOLATION, handled, retried)
 *   ww      a write to a MEM_WRITE_WATCH page + GetWriteWatch(WRITE_WATCH_FLAG_RESET)
 *   wxflip  (aarch64) rewrite a function in a PAGE_EXECUTE_READWRITE page and call it: a W^X write
 *           flip and an execute flip of the 16 KiB host page per iteration
 *   brk     (aarch64) __debugbreak caught by a vectored handler
 * Every arch: av read/write kinds and addresses, guard pages, write watches. aarch64 also: execute
 * faults, W^X flips, BRK immediates (0xf000 breakpoint, 0xf001 assertion, 0xf004 divide by zero,
 * another one illegal), mrs CurrentEL emulated as 0, udf (illegal instruction). Every arch (K6 slice 2, the stage
 * order): a fault inside a syscall becomes its status (no exception). */
#include <windows.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <winternl.h>

static volatile DWORD last_code, last_nparams;
static volatile ULONG_PTR last_info0, last_info1;
#if defined(__aarch64__)
static volatile DWORD last_insn;
#endif
static volatile LONG hits;

#if defined(__aarch64__)
#define SKIP(ctx) ((ctx)->Pc += 4)
#define PC(ctx) ((ctx)->Pc)
#elif defined(__x86_64__)
#define SKIP(ctx) ((ctx)->Rip += 2) /* mov eax, [rcx] / mov [rcx], eax */
#define PC(ctx) ((ctx)->Rip)
#else
#define SKIP(ctx) ((ctx)->Eip += 2)
#define PC(ctx) ((ctx)->Eip)
#endif

static LONG CALLBACK handler(EXCEPTION_POINTERS *ep)
{
    EXCEPTION_RECORD *rec = ep->ExceptionRecord;
    CONTEXT *ctx = ep->ContextRecord;

    hits++;
    last_code = rec->ExceptionCode;
    last_nparams = rec->NumberParameters;
    last_info0 = rec->NumberParameters > 0 ? rec->ExceptionInformation[0] : ~0;
    last_info1 = rec->NumberParameters > 1 ? rec->ExceptionInformation[1] : ~0;
#if defined(__aarch64__)
    /* the reported pc: the faulting instruction (a BRK too, as on Windows) */
    last_insn = rec->ExceptionCode == EXCEPTION_ACCESS_VIOLATION ? 0 : *(DWORD *)PC(ctx);
#endif
    switch (rec->ExceptionCode)
    {
    case EXCEPTION_ACCESS_VIOLATION:
#if defined(__aarch64__)
        if (rec->ExceptionInformation[0] == 8) /* execute: return to the caller */
        {
            ctx->Pc = ctx->Lr;
            return EXCEPTION_CONTINUE_EXECUTION;
        }
#endif
        SKIP(ctx);
        return EXCEPTION_CONTINUE_EXECUTION;
    case STATUS_GUARD_PAGE_VIOLATION:
        return EXCEPTION_CONTINUE_EXECUTION; /* the guard is gone: retried */
#if defined(__aarch64__)
    case EXCEPTION_BREAKPOINT:
    case STATUS_ASSERTION_FAILURE:
    case EXCEPTION_INT_DIVIDE_BY_ZERO:
    case EXCEPTION_ILLEGAL_INSTRUCTION:
        SKIP(ctx);
        return EXCEPTION_CONTINUE_EXECUTION;
#endif
    }
    return EXCEPTION_CONTINUE_SEARCH;
}

static int load(void *p)
{
    int v;
#if defined(__aarch64__)
    __asm__ volatile("ldr %w0, [%1]" : "=r"(v) : "r"(p) : "memory");
#elif defined(__x86_64__)
    __asm__ volatile(".byte 0x8b, 0x01" : "=a"(v) : "c"(p) : "memory"); /* mov eax, [rcx] */
#else
    __asm__ volatile(".byte 0x8b, 0x01" : "=a"(v) : "c"(p) : "memory"); /* mov eax, [ecx] */
#endif
    return v;
}

static void store(void *p, int v)
{
#if defined(__aarch64__)
    __asm__ volatile("str %w0, [%1]" : : "r"(v), "r"(p) : "memory");
#else
    __asm__ volatile(".byte 0x89, 0x01" : : "a"(v), "c"(p) : "memory"); /* mov [rcx], eax */
#endif
}

static double now_ns(void)
{
    static LARGE_INTEGER f;
    LARGE_INTEGER c;
    if (!f.QuadPart) QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&c);
    return (double)c.QuadPart * 1e9 / (double)f.QuadPart;
}

static FILE *out;
static int failures;

static void result(const char *name, int ok, const char *fmt, ...)
{
    va_list ap;
    fprintf(out, "%s %s", ok ? "ok" : "FAIL", name);
    va_start(ap, fmt);
    vfprintf(out, fmt, ap);
    va_end(ap);
    fputc('\n', out);
    failures += !ok;
}

static void av_kinds(void)
{
    char *na = VirtualAlloc(NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_NOACCESS);
    char *ro = VirtualAlloc(NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READONLY);
    LONG h = hits;

    load(na + 0x10);
    result("av-read", last_code == EXCEPTION_ACCESS_VIOLATION && last_nparams == 2 && last_info0 == 0 &&
           last_info1 == (ULONG_PTR)(na + 0x10) && hits == h + 1, " code %lx kind %lu", last_code,
           (unsigned long)last_info0);
    store(ro + 0x2010, 5);
    result("av-write", last_code == EXCEPTION_ACCESS_VIOLATION && last_info0 == 1 &&
           last_info1 == (ULONG_PTR)(ro + 0x2010) && ro[0x2010] == 0, " code %lx kind %lu", last_code,
           (unsigned long)last_info0);
#if defined(__aarch64__)
    {
        char *rw = VirtualAlloc(NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
        int (*fn)(void) = (void *)rw;
        *(DWORD *)rw = 0xd65f03c0; /* ret */
        fn();
        result("av-exec", last_code == EXCEPTION_ACCESS_VIOLATION && last_info0 == 8 &&
               last_info1 == (ULONG_PTR)rw, " code %lx kind %lu", last_code, (unsigned long)last_info0);
        VirtualFree(rw, 0, MEM_RELEASE);
    }
#endif
    VirtualFree(na, 0, MEM_RELEASE);
    VirtualFree(ro, 0, MEM_RELEASE);
}

static void guard(void)
{
    char *p = VirtualAlloc(NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    DWORD old;
    LONG h;
    int v;

    p[0x5000] = 7;
    VirtualProtect(p + 0x4000, 0x1000, PAGE_READWRITE | PAGE_GUARD, &old);
    h = hits;
    v = load(p + 0x5000); /* another 4 KiB page: no guard (Rust VM per 4 KiB; 16 KiB hosts) */
    result("guard-neighbour", hits == h && v == 7, " hits %ld", hits - h);
    v = load(p + 0x4008);
    result("guard-first", last_code == STATUS_GUARD_PAGE_VIOLATION && last_info1 == (ULONG_PTR)(p + 0x4008) &&
           hits == h + 1 && v == 0, " code %lx hits %ld", last_code, hits - h);
    v = load(p + 0x4008);
    result("guard-once", hits == h + 1, " hits %ld", hits - h);
    VirtualFree(p, 0, MEM_RELEASE);
}

/* a fault in the unix side of a syscall: the syscall returns STATUS_ACCESS_VIOLATION, no exception */
static void syscall_fault(void)
{
    char *na = VirtualAlloc(NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_NOACCESS);
    LONG h = hits;
    NTSTATUS st = NtQuerySystemTime((LARGE_INTEGER *)(na + 8));

    result("syscall-fault", st == STATUS_ACCESS_VIOLATION && hits == h, " status %lx hits %ld",
           (unsigned long)st, hits - h);
    VirtualFree(na, 0, MEM_RELEASE);
}

static void watch(void)
{
    char *p = VirtualAlloc(NULL, 0x10000, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE);
    void *pages[16];
    ULONG_PTR n = 16;
    DWORD gran;

    GetWriteWatch(WRITE_WATCH_FLAG_RESET, p, 0x10000, pages, &n, &gran);
    p[0x1000] = 1;
    p[0x9000] = 1;
    p[0x9800] = 1;
    n = 16;
    GetWriteWatch(WRITE_WATCH_FLAG_RESET, p, 0x10000, pages, &n, &gran);
    result("write-watch", n == 2 && pages[0] == p + 0x1000 && pages[1] == p + 0x9000, " pages %lu",
           (unsigned long)n);
    n = 16;
    GetWriteWatch(0, p, 0x10000, pages, &n, &gran);
    result("write-watch-reset", n == 0, " pages %lu", (unsigned long)n);
    VirtualFree(p, 0, MEM_RELEASE);
}

#if defined(__aarch64__)
/* mov w0, #imm; ret */
static void emit(DWORD *code, unsigned int imm)
{
    code[0] = 0x52800000 | (imm & 0xffff) << 5;
    code[1] = 0xd65f03c0;
}

static void wx(void)
{
    DWORD *code = VirtualAlloc(NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE);
    int (*fn)(void) = (void *)code;
    int i, bad = 0;

    for (i = 0; i < 1000; i++)
    {
        emit(code, i);
        FlushInstructionCache(GetCurrentProcess(), code, 8);
        if (fn() != i) bad++;
        code[0x100] = i; /* data on the same page */
    }
    result("wx-rewrite", !bad, " bad %d", bad);
    VirtualFree(code, 0, MEM_RELEASE);
}

#define BRK(imm) (0xd4200000 | (imm) << 5)
static void brk(void)
{
    LONG h = hits;
    unsigned long long el = 1;

    __asm__ volatile("brk #0xf000" ::: "memory");
    result("brk-f000", last_code == EXCEPTION_BREAKPOINT && last_insn == BRK(0xf000) && hits == h + 1,
           " code %lx insn %lx", last_code, last_insn);
    __asm__ volatile("brk #0xf001" ::: "memory");
    result("brk-f001", last_code == STATUS_ASSERTION_FAILURE && last_insn == BRK(0xf001), " code %lx insn %lx",
           last_code, last_insn);
    __asm__ volatile("brk #0xf004" ::: "memory");
    result("brk-f004", last_code == EXCEPTION_INT_DIVIDE_BY_ZERO && last_insn == BRK(0xf004),
           " code %lx insn %lx", last_code, last_insn);
    __asm__ volatile("brk #0x1234" ::: "memory");
    result("brk-other", last_code == EXCEPTION_ILLEGAL_INSTRUCTION && last_insn == BRK(0x1234),
           " code %lx insn %lx", last_code, last_insn);
    h = hits;
    __asm__ volatile("mrs %0, CurrentEL" : "=r"(el));
    result("mrs-currentel", el == 0 && hits == h, " el %llu hits %ld", el, hits - h);
    h = hits;
    __asm__ volatile("udf #0x42" ::: "memory");
    result("udf", last_code == EXCEPTION_ILLEGAL_INSTRUCTION && last_insn == 0x42 && hits == h + 1,
           " code %lx insn %lx", last_code, last_insn);
}
#endif

typedef void (*bench_fn)(void *ctx, int n);

static void bench(const char *name, bench_fn fn, void *ctx, int n)
{
    double best = 1e30;
    int r;
    for (r = 0; r < 5; r++)
    {
        double t0 = now_ns(), t;
        fn(ctx, n);
        t = (now_ns() - t0) / n;
        if (t < best) best = t;
    }
    printf("time %s %.0f\n", name, best);
}

static void b_av(void *p, int n)
{
    while (n--) load(p);
}

static void b_guard(void *p, int n)
{
    DWORD old;
    while (n--)
    {
        VirtualProtect(p, 0x1000, PAGE_READWRITE | PAGE_GUARD, &old);
        load(p);
    }
}

static void b_ww(void *p, int n)
{
    void *pages[4];
    ULONG_PTR c;
    DWORD gran;
    while (n--)
    {
        store(p, n);
        c = 4;
        GetWriteWatch(WRITE_WATCH_FLAG_RESET, p, 0x1000, pages, &c, &gran);
    }
}

#if defined(__aarch64__)
static void b_wx(void *p, int n)
{
    int (*fn)(void) = p;
    while (n--)
    {
        emit(p, n);
        FlushInstructionCache(GetCurrentProcess(), p, 8);
        fn();
    }
}

static void b_brk(void *p, int n)
{
    while (n--) __debugbreak();
}
#endif

int main(int argc, char **argv)
{
    int n = argc > 2 ? atoi(argv[2]) : 2000;
    void *na, *g, *w;

    out = argc > 1 ? fopen(argv[1], "w") : stdout;
    if (!out) return 2;
    AddVectoredExceptionHandler(1, handler);
    av_kinds();
    guard();
    watch();
    syscall_fault();
#if defined(__aarch64__)
    wx();
    brk();
#endif
    fclose(out);

    na = VirtualAlloc(NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_NOACCESS);
    g = VirtualAlloc(NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    w = VirtualAlloc(NULL, 0x10000, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE);
    bench("av", b_av, na, n);
    bench("guard", b_guard, g, n);
    bench("ww", b_ww, w, n);
#if defined(__aarch64__)
    {
        void *x = VirtualAlloc(NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE);
        bench("wxflip", b_wx, x, n);
        bench("brk", b_brk, NULL, n);
    }
#endif
    return failures ? 1 : 0;
}
