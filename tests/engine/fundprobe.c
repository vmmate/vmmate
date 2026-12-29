/* fundprobe: what a running Windows process observes at the places where Windows on x86 and
 * macOS on Apple Silicon differ: memory and pages, memory ordering (litmus), cache lines, topology and scheduling,
 * timers and clocks, floating point, CPU identity, faults and SEH, file system. One launch prints everything.
 * Observations: "FV <key> <value>". Checks against the Windows-expected value:
 *   "FVCHK <key> PASS|FAIL|KNOWN got=<..> want=<..> src=<..>"  (KNOWN = a mismatch already filed, not counted)
 * Ends with "FV-DONE fail=<n> known=<n> pass=<n>"; exit 0 when fail=0.
 *   fundprobe.exe [sys|mem|fault|fp|cpu|cache|topo|time|sched|fs|perf|order]... [iters=N]   (no section = all)
 *   fundprobe.exe adc [n]              double-word add/adc and sub/sbb chain timing (carrier A/B)
 *   fundprobe.exe appnap <seconds>     GUI mode: a window that minimises itself, then Sleep(1) jitter (queue only)
 * Built x86_64, i686 and aarch64 with llvm-mingw (scripts/engine-probes.py "fundv"). */
#define _WIN32_WINNT 0x0A00
#include <windows.h>
#include <winternl.h>
#include <mmsystem.h>
#include <intrin.h>
#include <math.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <limits.h>

#if defined(__x86_64__) || defined(__i386__)
#define FV_X86 1
#include <cpuid.h>
#include <immintrin.h>
#else
#define FV_X86 0
#endif
#ifndef CREATE_WAITABLE_TIMER_HIGH_RESOLUTION
#define CREATE_WAITABLE_TIMER_HIGH_RESOLUTION 0x2
#endif

static int n_fail, n_known, n_pass;
static long long iters_opt;

static void fv(const char *key, const char *fmt, ...)
{
    va_list ap;
    printf("FV %s ", key);
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
    printf("\n");
    fflush(stdout);
}

static void chk(const char *key, int ok, int known, const char *got, const char *want, const char *src)
{
    const char *v = ok ? "PASS" : known ? "KNOWN" : "FAIL";
    if (ok) n_pass++; else if (known) n_known++; else n_fail++;
    printf("FVCHK %s %s got=%s want=%s src=%s\n", key, v, got, want, src);
    fflush(stdout);
}

static void chku(const char *key, unsigned long long got, unsigned long long want, int known, const char *src)
{
    char g[32], w[32];
    snprintf(g, sizeof g, "0x%llx", got);
    snprintf(w, sizeof w, "0x%llx", want);
    chk(key, got == want, known, g, w, src);
}

static LARGE_INTEGER qpf;
static double now_ns(void)
{
    LARGE_INTEGER t;
    QueryPerformanceCounter(&t);
    return (double)t.QuadPart * 1e9 / (double)qpf.QuadPart;
}

static int cmpd(const void *a, const void *b)
{
    double x = *(const double *)a, y = *(const double *)b;
    return x < y ? -1 : x > y;
}
static double pct(double *v, int n, double p)
{
    qsort(v, n, sizeof *v, cmpd);
    return v[(int)(p * (n - 1) + 0.5)];
}

static uint64_t bits(double d) { uint64_t u; memcpy(&u, &d, 8); return u; }
static double dbl(uint64_t u) { double d; memcpy(&d, &u, 8); return d; }

static inline void spin_pause(void)
{
#if FV_X86
    _mm_pause();
#else
    __asm__ volatile("yield");
#endif
}

/* fault catching on the x86 targets (and arm64 when built by hand) (llvm-mingw has no __try on i686): RtlCaptureContext saves the state at its
 * return, the vectored handler loads it back */
static CONTEXT try_ctx;
static volatile LONG try_on;
static volatile DWORD try_code;
static volatile ULONG_PTR try_info[3];
static void *volatile try_addr;

#ifdef __i386__
/* i386: the resume point and callee-saved registers are saved by hand (RtlCaptureContext's restored state did not
 * resume cleanly under either runtime) */
static struct { DWORD eip, esp, ebp, ebx, esi, edi; void *fn, *arg; } i386_try;
#endif
static LONG CALLBACK try_veh(EXCEPTION_POINTERS *ep)
{
    if (!try_on || ep->ExceptionRecord->ExceptionCode == 0x406D1388)
        return EXCEPTION_CONTINUE_SEARCH;
    try_on = 0;
    try_code = ep->ExceptionRecord->ExceptionCode;
    try_addr = ep->ExceptionRecord->ExceptionAddress;
    for (int i = 0; i < 3; i++)
        try_info[i] = i < (int)ep->ExceptionRecord->NumberParameters ? ep->ExceptionRecord->ExceptionInformation[i] : 0;
#ifdef __i386__
    ep->ContextRecord->Eip = i386_try.eip;
    ep->ContextRecord->Esp = i386_try.esp;
    ep->ContextRecord->Ebp = i386_try.ebp;
    ep->ContextRecord->Ebx = i386_try.ebx;
    ep->ContextRecord->Esi = i386_try.esi;
    ep->ContextRecord->Edi = i386_try.edi;
#else
    DWORD flags = ep->ContextRecord->ContextFlags;
    *ep->ContextRecord = try_ctx;
    ep->ContextRecord->ContextFlags = flags;
#endif
    return EXCEPTION_CONTINUE_EXECUTION;
}

typedef void (*voidfn)(void *);
static __attribute__((noinline)) DWORD try_call(voidfn fn, void *arg)
{
    volatile int second = 0;
    try_code = 0;
    try_addr = NULL;
    memset((void *)try_info, 0, sizeof try_info);
#ifdef __i386__
    (void)second;
    i386_try.fn = (void *)fn;
    i386_try.arg = arg;
    try_on = 1;
    __asm__ volatile("movl %%ebx, %0\n\tmovl %%esi, %1\n\tmovl %%edi, %2\n\tmovl %%ebp, %3\n\tmovl %%esp, %4\n\tmovl $1f, %5\n\t"
                     "pushl %6\n\tcall *%7\n\taddl $4, %%esp\n"
                     "1:\n\t"
                     : "=m"(i386_try.ebx), "=m"(i386_try.esi), "=m"(i386_try.edi), "=m"(i386_try.ebp), "=m"(i386_try.esp), "=m"(i386_try.eip)
                     : "m"(i386_try.arg), "m"(i386_try.fn)
                     : "eax", "ecx", "edx", "memory", "cc");
    try_on = 0;
    return try_code;
#else
    RtlCaptureContext(&try_ctx);
    if (second)
        return try_code;
    second = 1;
    try_on = 1;
    fn(arg);
    try_on = 0;
    return 0;
#endif
}

/* ================= sys ================= */
static void sec_sys(void)
{
    SYSTEM_INFO si, ni;
    GetSystemInfo(&si);
    GetNativeSystemInfo(&ni);
    fv("sys.arch", "%u native %u", si.wProcessorArchitecture, ni.wProcessorArchitecture);
    fv("sys.page_size", "%lu", si.dwPageSize);
    fv("sys.alloc_granularity", "%lu", si.dwAllocationGranularity);
    fv("sys.app_addr", "min %p max %p", si.lpMinimumApplicationAddress, si.lpMaximumApplicationAddress);
    fv("sys.ncpu", "%lu active %lu mask 0x%llx", si.dwNumberOfProcessors, GetActiveProcessorCount(ALL_PROCESSOR_GROUPS), (unsigned long long)si.dwActiveProcessorMask);
    chku("sys.page_size", si.dwPageSize, 4096, 0, "MS-SYSTEM_INFO");
    chku("sys.alloc_granularity", si.dwAllocationGranularity, 65536, 0, "MS-SYSTEM_INFO");
    chku("sys.min_app_addr", (ULONG_PTR)si.lpMinimumApplicationAddress, 0x10000, 0, "MS-SYSTEM_INFO");
#ifdef _WIN64
    chku("sys.max_app_addr", (ULONG_PTR)si.lpMaximumApplicationAddress, 0x7FFFFFFEFFFFull, 0, "MS-VirtualAddressSpace(x64 128 TB)");
#else
    chku("sys.max_app_addr", (ULONG_PTR)si.lpMaximumApplicationAddress, 0x7FFEFFFF, 0, "MS-VirtualAddressSpace(x86, no LAA)");
#endif
    chku("sys.ncpu_consistent", si.dwNumberOfProcessors, GetActiveProcessorCount(ALL_PROCESSOR_GROUPS), 0, "MS-GetActiveProcessorCount");
}

/* ================= mem ================= */
static void wr4(void *p) { *(volatile int *)p = 1; }
static void rd4(void *p) { (void)*(volatile int *)p; }

static void sec_mem(void)
{
    MEMORY_BASIC_INFORMATION mbi;
    char *a = VirtualAlloc(NULL, 1, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    VirtualQuery(a, &mbi, sizeof mbi);
    chku("mem.alloc1_aligned64k", (ULONG_PTR)a & 0xFFFF, 0, 0, "MS-VirtualAlloc");
    chku("mem.alloc1_region", mbi.RegionSize, 4096, 0, "MS-VirtualAlloc(rounds to a page)");
    VirtualFree(a, 0, MEM_RELEASE);

    char *r = VirtualAlloc(NULL, 1 << 20, MEM_RESERVE, PAGE_NOACCESS);
    char *c = VirtualAlloc(r + 4096, 4096, MEM_COMMIT, PAGE_READWRITE);
    chku("mem.commit_4k_in_reserve", (ULONG_PTR)c, (ULONG_PTR)(r + 4096), 0, "MS-VirtualAlloc");
    VirtualQuery(r, &mbi, sizeof mbi);
    chku("mem.query_first_reserved", mbi.RegionSize, 4096, 0, "MS-VirtualQuery");
    chku("mem.query_first_state", mbi.State, MEM_RESERVE, 0, "MS-VirtualQuery");
    VirtualQuery(r + 4096, &mbi, sizeof mbi);
    chku("mem.query_commit_region", mbi.RegionSize, 4096, 0, "MS-VirtualQuery");
    chku("mem.query_commit_alloc_base", (ULONG_PTR)mbi.AllocationBase, (ULONG_PTR)r, 0, "MS-VirtualQuery");
    VirtualQuery(r + 8192, &mbi, sizeof mbi);
    chku("mem.query_tail_region", mbi.RegionSize, (1 << 20) - 8192, 0, "MS-VirtualQuery");
    char *p = VirtualAlloc(r + 65536, 4 * 4096, MEM_COMMIT, PAGE_READWRITE);
    DWORD old;
    BOOL ok = VirtualProtect(p + 2 * 4096, 4096, PAGE_READONLY, &old);
    VirtualQuery(p, &mbi, sizeof mbi);
    chku("mem.protect4k_ok", ok != 0, 1, 0, "MS-VirtualProtect");
    chku("mem.protect4k_left_region", mbi.RegionSize, 2 * 4096, 0, "MS-VirtualProtect(4K granularity)");
    DWORD code = try_call(wr4, p + 2 * 4096);
    chku("mem.protect4k_write_faults", code, 0xC0000005, 0, "MS-VirtualProtect");
    chku("mem.av_write_info0", try_info[0], 1, 0, "MS-EXCEPTION_RECORD(info0=1 write)");
    chku("mem.av_write_info1", try_info[1], (ULONG_PTR)(p + 2 * 4096), 0, "MS-EXCEPTION_RECORD(info1=address)");
    chku("mem.protect4k_left_writable", try_call(wr4, p + 4096), 0, 0, "MS-VirtualProtect");
    chku("mem.protect4k_right_writable", try_call(wr4, p + 3 * 4096), 0, 0, "MS-VirtualProtect");
    VirtualFree(p + 4096, 4096, MEM_DECOMMIT);
    VirtualQuery(p + 4096, &mbi, sizeof mbi);
    chku("mem.decommit4k_state", mbi.State, MEM_RESERVE, 0, "MS-VirtualFree");
    chku("mem.decommit4k_read_faults", try_call(rd4, p + 4096), 0xC0000005, 0, "MS-VirtualFree");
    chku("mem.decommit4k_left_readable", try_call(rd4, p), 0, 0, "MS-VirtualFree");
    VirtualFree(r, 0, MEM_RELEASE);

    char *m = VirtualAlloc(NULL, 1 << 20, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    memset(m, 0x5a, 1 << 20);
    void *rr = VirtualAlloc(m, 1 << 20, MEM_RESET, PAGE_NOACCESS);
    chku("mem.reset_returns_addr", (ULONG_PTR)rr, (ULONG_PTR)m, 0, "MS-VirtualAlloc(MEM_RESET)");
    VirtualQuery(m, &mbi, sizeof mbi);
    chku("mem.reset_keeps_commit", mbi.State, MEM_COMMIT, 0, "MS-VirtualAlloc(MEM_RESET)");
    chku("mem.reset_keeps_protect", mbi.Protect, PAGE_READWRITE, 0, "MS-VirtualAlloc(MEM_RESET ignores flProtect)");
    SetLastError(0);
    void *ru = VirtualAlloc(m, 1 << 20, 0x1000000 /* MEM_RESET_UNDO */, PAGE_READWRITE);
    fv("mem.reset_undo", "%p err %lu", ru, GetLastError());
    chk("mem.reset_undo_supported", ru == m, 1, ru ? "addr" : "NULL", "addr", "MS-VirtualAlloc(MEM_RESET_UNDO, Win8+)");
    VirtualFree(m, 0, MEM_RELEASE);

    SIZE_T lpm = GetLargePageMinimum();
    fv("mem.large_page_min", "%llu", (unsigned long long)lpm);
    SetLastError(0);
    void *lp = VirtualAlloc(NULL, lpm ? lpm : 2 << 20, MEM_RESERVE | MEM_COMMIT | MEM_LARGE_PAGES, PAGE_READWRITE);
    DWORD lerr = GetLastError();
    fv("mem.large_page_alloc", "%p err %lu", lp, lerr);
    chk("mem.large_page_refused", lp == NULL, 0, lp ? "allocated" : "NULL", "NULL", "MS-LargePageSupport(needs SeLockMemoryPrivilege)");
    chku("mem.large_page_err", lerr, 1314, 1, "MS-LargePageSupport(ERROR_PRIVILEGE_NOT_HELD); MISMATCH-OS settled list");
    if (lp) VirtualFree(lp, 0, MEM_RELEASE);

    MEMORYSTATUSEX ms0 = { sizeof ms0 }, ms1 = { sizeof ms1 };
    GlobalMemoryStatusEx(&ms0);
    fv("mem.status", "load %lu total_phys %llu avail_phys %llu total_pf %llu avail_pf %llu total_virt %llu avail_virt %llu",
       ms0.dwMemoryLoad, ms0.ullTotalPhys, ms0.ullAvailPhys, ms0.ullTotalPageFile, ms0.ullAvailPageFile,
       ms0.ullTotalVirtual, ms0.ullAvailVirtual);
    SIZE_T big = 256u << 20;
    char *cc = VirtualAlloc(NULL, big, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    GlobalMemoryStatusEx(&ms1);
    long long drop = (long long)ms0.ullAvailPageFile - (long long)ms1.ullAvailPageFile;
    char g[48];
    snprintf(g, sizeof g, "%lld", drop);
    fv("mem.commit_charge_drop", "%lld for %llu", drop, (unsigned long long)big);
    chk("mem.commit_charge_counts", drop > (long long)big / 2, 1, g, ">=128MiB", "MS-MEMORYSTATUSEX(ullAvailPageFile = commit limit - charge)");
    chk("mem.pagefile_ge_phys", ms0.ullTotalPageFile >= ms0.ullTotalPhys, 0, "", "TotalPageFile>=TotalPhys", "MS-MEMORYSTATUSEX");
    VirtualFree(cc, 0, MEM_RELEASE);

    char *ww = VirtualAlloc(NULL, 16 * 4096, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE);
    if (ww) {
        ResetWriteWatch(ww, 16 * 4096);
        ww[1 * 4096 + 7] = 1;
        ww[5 * 4096 + 9] = 1;
        void *addrs[16];
        ULONG_PTR n = 16;
        ULONG gran = 0;
        UINT wrc = GetWriteWatch(0, ww, 16 * 4096, addrs, &n, &gran);
        fv("mem.write_watch", "rc %u n %llu gran %lu", wrc, (unsigned long long)n, gran);
        chku("mem.write_watch_n", n, 2, 0, "MS-GetWriteWatch");
        chku("mem.write_watch_gran", gran, 4096, 0, "MS-GetWriteWatch");
        if (n == 2) chku("mem.write_watch_addr", (ULONG_PTR)addrs[1], (ULONG_PTR)(ww + 5 * 4096), 0, "MS-GetWriteWatch");
        VirtualFree(ww, 0, MEM_RELEASE);
    } else
        chk("mem.write_watch_alloc", 0, 0, "NULL", "addr", "MS-GetWriteWatch");

    char *gp = VirtualAlloc(NULL, 2 * 4096, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    VirtualProtect(gp, 4096, PAGE_READWRITE | PAGE_GUARD, &old);
    DWORD c1 = try_call(rd4, gp), c2 = try_call(rd4, gp);
    VirtualQuery(gp, &mbi, sizeof mbi);
    chku("mem.guard_first_touch", c1, 0x80000001, 0, "MS-CreatingGuardPages");
    chku("mem.guard_second_touch", c2, 0, 0, "MS-CreatingGuardPages(one-shot)");
    chku("mem.guard_cleared_protect", mbi.Protect, PAGE_READWRITE, 0, "MS-CreatingGuardPages");
    VirtualFree(gp, 0, MEM_RELEASE);
}

static __attribute__((noinline)) int deep_frame(int n)
{
    volatile char buf[256 * 1024];
    buf[0] = (char)n;
    buf[sizeof buf - 1] = (char)n;
    return buf[0] + buf[sizeof buf - 1];
}
static __attribute__((noinline)) int recurse(int n)
{
    volatile char pad[512];
    pad[0] = (char)n;
    return recurse(n + 1) + pad[0];
}
static void recurse_start(void *a) { (void)a; recurse(0); }
static DWORD WINAPI so_thread(void *arg) { (void)arg; return try_call(recurse_start, NULL); }

static void sec_stack(void)
{
    NT_TIB *tib = (NT_TIB *)NtCurrentTeb();
    char *base = tib->StackBase, *limit = tib->StackLimit;
    MEMORY_BASIC_INFORMATION mbi;
    VirtualQuery(limit - 1, &mbi, sizeof mbi);
    fv("stack.main", "base %p limit %p committed %llu below_limit_protect 0x%lx state 0x%lx reserve %llu",
       base, limit, (unsigned long long)(base - limit), mbi.Protect, mbi.State, (unsigned long long)(base - (char *)mbi.AllocationBase));
    deep_frame(1);
    char *limit2 = ((NT_TIB *)NtCurrentTeb())->StackLimit;
    fv("stack.after_256k_frame", "limit %p moved %lld", limit2, (long long)(limit - limit2));
    VirtualQuery(limit2 - 1, &mbi, sizeof mbi);
    fv("stack.below_limit_after", "protect 0x%lx state 0x%lx", mbi.Protect, mbi.State);
    chk("stack.probe_reaches", 1, 0, "", "", "MS-__chkstk (256 KiB frame ran)");
    chk("stack.guard_below_limit", (mbi.Protect & PAGE_GUARD) != 0, 1, "", "PAGE_GUARD below StackLimit", "MS-ThreadStackSize; MISMATCH-OS settled (stacks fully mapped, one guard)");
    HANDLE h = CreateThread(NULL, 256 * 1024, so_thread, NULL, STACK_SIZE_PARAM_IS_A_RESERVATION, NULL);
    WaitForSingleObject(h, 10000);
    DWORD ec = 0;
    GetExitCodeThread(h, &ec);
    CloseHandle(h);
    chku("stack.overflow_code", ec, 0xC00000FD, 0, "MS-EXCEPTION_STACK_OVERFLOW");
}

/* ================= order (litmus) ================= */
typedef struct { volatile LONG v; char pad[124]; } line_t;
static __attribute__((aligned(128))) line_t lx, ly;
static volatile LONG bar_count, bar_sense;
static volatile LONG lit_r[4];
static long long lit_n;
static volatile LONG lit_test;
static long long lit_hits[8];

static void barrier(int n, LONG *sense)
{
    *sense = !*sense;
    if (InterlockedIncrement(&bar_count) == n) {
        bar_count = 0;
        InterlockedExchange(&bar_sense, *sense);
    } else
        while (bar_sense != *sense)
            spin_pause();
}
static int lit_threads(int t) { return t == 3 ? 4 : 2; }

static DWORD WINAPI lit_worker(void *arg)
{
    int id = (int)(INT_PTR)arg;
    LONG sense = 0;
    unsigned rnd = 12345u * (id + 1);
    int t = lit_test, nt = lit_threads(t);
    for (long long i = 0; i < lit_n; i++) {
        barrier(nt, &sense);
        if (id == 0) { lx.v = 0; ly.v = 0; lit_r[0] = lit_r[1] = lit_r[2] = lit_r[3] = 0; }
        barrier(nt, &sense);
        rnd = rnd * 1103515245u + 12345u;
        for (volatile unsigned k = (rnd >> 16) & 7; k; k--) {}
        LONG a, b;
        switch (t) {
        case 0: if (id == 0) { lx.v = 1; a = ly.v; lit_r[0] = a; } else { ly.v = 1; b = lx.v; lit_r[1] = b; } break;
        case 1: if (id == 0) { lx.v = 1; ly.v = 1; } else { a = ly.v; b = lx.v; lit_r[0] = a; lit_r[1] = b; } break;
        case 2: if (id == 0) { a = lx.v; ly.v = 1; lit_r[0] = a; } else { b = ly.v; lx.v = 1; lit_r[1] = b; } break;
        case 3:
            if (id == 0) lx.v = 1;
            else if (id == 1) ly.v = 1;
            else if (id == 2) { a = lx.v; b = ly.v; lit_r[0] = a; lit_r[1] = b; }
            else { a = ly.v; b = lx.v; lit_r[2] = a; lit_r[3] = b; }
            break;
        case 4: if (id == 0) { lx.v = 1; MemoryBarrier(); a = ly.v; lit_r[0] = a; } else { ly.v = 1; MemoryBarrier(); b = lx.v; lit_r[1] = b; } break;
        }
        barrier(nt, &sense);
        if (id == 0) {
            int hit = 0;
            switch (t) {
            case 0: case 4: hit = lit_r[0] == 0 && lit_r[1] == 0; break;
            case 1: hit = lit_r[0] == 1 && lit_r[1] == 0; break;
            case 2: hit = lit_r[0] == 1 && lit_r[1] == 1; break;
            case 3: hit = lit_r[0] == 1 && lit_r[1] == 0 && lit_r[2] == 1 && lit_r[3] == 0; break;
            }
            lit_hits[t] += hit;
        }
    }
    return 0;
}

static void sec_order(void)
{
    static const char *names[] = { "SB", "MP", "LB", "IRIW", "SBfence" };
    static const char *src[] = { "", "SDM-8.2.3.2 (loads not reordered with loads, stores with stores)", "SDM-8.2.3.3 (stores not reordered with older loads)", "SDM-8.2.3.7 (stores seen in a consistent order)", "SDM-8.2.3.9 (MFENCE)" };
    long long n = iters_opt ? iters_opt : 1000000;
    for (int t = 0; t < 5; t++) {
        lit_test = t;
        lit_n = t == 3 ? n / 4 : n;
        lit_hits[t] = 0;
        bar_count = 0;
        bar_sense = 0;
        int nt = lit_threads(t);
        HANDLE h[4];
        double t0 = now_ns();
        for (int i = 0; i < nt; i++) h[i] = CreateThread(NULL, 0, lit_worker, (void *)(INT_PTR)i, 0, NULL);
        WaitForMultipleObjects(nt, h, TRUE, INFINITE);
        double dt = now_ns() - t0;
        for (int i = 0; i < nt; i++) CloseHandle(h[i]);
        char key[64], g[32];
        snprintf(key, sizeof key, "order.%s", names[t]);
        fv(key, "hits %lld of %lld (%.0f ns/iter)", lit_hits[t], lit_n, dt / lit_n);
        if (t == 0) continue; /* SB (0,0) is allowed under x86-TSO: its count shows the store buffer is exercised */
        snprintf(g, sizeof g, "%lld", lit_hits[t]);
        snprintf(key, sizeof key, "order.%s_forbidden", names[t]);
#if FV_X86
        chk(key, lit_hits[t] == 0, 0, g, "0", src[t]);
#else
        if (t == 4) chk(key, lit_hits[t] == 0, 0, g, "0", "ARMARM-B2.3 (DMB ISH)");
        (void)src;
#endif
    }
}

#if FV_X86
static volatile LONG sl_go;
static DWORD WINAPI sl_worker(void *arg)
{
    volatile LONG *c = arg;
    while (!sl_go) spin_pause();
    for (int i = 0; i < 1000000; i++) __asm__ volatile("lock addl $1, %0" : "+m"(*c));
    return 0;
}
static void sec_splitlock(void)
{
    static __attribute__((aligned(64))) char ua[256];
    static const int offs[] = { 0, 14, 62 };
    for (int i = 0; i < 3; i++) {
        volatile LONG *c = (volatile LONG *)(ua + 64 + offs[i]);
        *c = 0;
        sl_go = 0;
        HANDLE h[2] = { CreateThread(NULL, 0, sl_worker, (void *)c, 0, NULL), CreateThread(NULL, 0, sl_worker, (void *)c, 0, NULL) };
        sl_go = 1;
        WaitForMultipleObjects(2, h, TRUE, INFINITE);
        CloseHandle(h[0]);
        CloseHandle(h[1]);
        char k[48];
        snprintf(k, sizeof k, "order.lock_add_atomic_off%d", offs[i]);
        chku(k, (unsigned)*c, 2000000, 0, "SDM-8.1.2.2 (LOCK atomic at any alignment, split locks included)");
    }
}
#endif

/* ================= cache lines ================= */
static volatile LONG fs_go;
static char *fs_base;
static long long fs_n;
static DWORD WINAPI fs_worker(void *arg)
{
    volatile long long *c = (volatile long long *)(fs_base + (INT_PTR)arg);
    while (!fs_go) spin_pause();
    for (long long i = 0; i < fs_n; i++) (*c)++;
    return 0;
}
static void sec_cache(void)
{
    unsigned glpi_line = 0;
    DWORD len = 0;
    GetLogicalProcessorInformation(NULL, &len);
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION *gl = malloc(len);
    if (GetLogicalProcessorInformation(gl, &len)) {
        for (DWORD i = 0; i < len / sizeof *gl; i++)
            if (gl[i].Relationship == RelationCache) {
                CACHE_DESCRIPTOR *cd = &gl[i].Cache;
                char k[40];
                snprintf(k, sizeof k, "cache.glpi_L%u_t%u", cd->Level, cd->Type);
                fv(k, "size %lu line %u assoc %u mask 0x%llx", cd->Size, cd->LineSize, cd->Associativity, (unsigned long long)gl[i].ProcessorMask);
                if (cd->Level == 1) glpi_line = cd->LineSize;
            }
    }
    free(gl);
#if FV_X86
    unsigned a, b, c, d;
    __cpuid_count(1, 0, a, b, c, d);
    unsigned clf = ((b >> 8) & 0xff) * 8, l4line = 0;
    fv("cache.cpuid1_clflush_line", "%u", clf);
    for (unsigned i = 0; i < 8; i++) {
        __cpuid_count(4, i, a, b, c, d);
        if ((a & 31) == 0) break;
        unsigned line = (b & 0xfff) + 1, parts = ((b >> 12) & 0x3ff) + 1, ways = ((b >> 22) & 0x3ff) + 1;
        char k[40];
        snprintf(k, sizeof k, "cache.cpuid4_%u", i);
        fv(k, "type %u level %u line %u size %u", a & 31, (a >> 5) & 7, line, line * parts * ways * (c + 1));
        if (i == 0) l4line = line;
    }
    chku("cache.cpuid1_clflush_64", clf, 64, 0, "SDM-CPUID.01H:EBX[15:8]: 64 on every x86 part; HotSpot guarantee(clflush_size == 8), JAVA-REGRESS");
    chku("cache.cpuid4_matches_glpi", l4line, glpi_line, 1, "SDM-CPUID.04H vs GLPI LineSize; MISMATCH-CPU 13");
#endif
    fs_base = VirtualAlloc(NULL, 65536, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    fs_n = iters_opt ? iters_opt * 10 : 20000000;
    static const int dist[] = { 8, 64, 128, 256 };
    double ns[4];
    for (int i = 0; i < 4; i++) {
        fs_go = 0;
        HANDLE hh[2] = { CreateThread(NULL, 0, fs_worker, (void *)(INT_PTR)0, 0, NULL), CreateThread(NULL, 0, fs_worker, (void *)(INT_PTR)dist[i], 0, NULL) };
        Sleep(5);
        double t0 = now_ns();
        fs_go = 1;
        WaitForMultipleObjects(2, hh, TRUE, INFINITE);
        ns[i] = (now_ns() - t0) / fs_n;
        CloseHandle(hh[0]);
        CloseHandle(hh[1]);
        char k[40];
        snprintf(k, sizeof k, "cache.false_share_d%d", dist[i]);
        fv(k, "%.2f ns/inc", ns[i]);
    }
    fv("cache.false_share_ratio", "d64/d256 %.2f d128/d256 %.2f", ns[1] / ns[3], ns[2] / ns[3]);
    VirtualFree(fs_base, 0, MEM_RELEASE);
}

/* ================= topology ================= */
static volatile double sink;
static double spin_work(long n)
{
    double t0 = now_ns(), x = 1.0;
    for (long i = 0; i < n; i++) x = x * 1.0000001 + 1e-9;
    sink = x;
    return now_ns() - t0;
}
static void sec_topo(void)
{
    DWORD len = 0;
    GetLogicalProcessorInformationEx(RelationProcessorCore, NULL, &len);
    char *buf = malloc(len);
    int cores = 0, eff_hi = 0, eff_lo = 99;
    if (GetLogicalProcessorInformationEx(RelationProcessorCore, (void *)buf, &len)) {
        for (DWORD off = 0; off < len;) {
            SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX *e = (void *)(buf + off);
            char k[40];
            snprintf(k, sizeof k, "topo.core%d", cores);
            fv(k, "eff %u mask 0x%llx", e->Processor.EfficiencyClass, (unsigned long long)e->Processor.GroupMask[0].Mask);
            if (e->Processor.EfficiencyClass > eff_hi) eff_hi = e->Processor.EfficiencyClass;
            if (e->Processor.EfficiencyClass < eff_lo) eff_lo = e->Processor.EfficiencyClass;
            cores++;
            off += e->Size;
        }
    }
    free(buf);
    fv("topo.cores", "%d efficiency_classes %d..%d", cores, eff_lo, eff_hi);
    DWORD_PTR all = SetThreadAffinityMask(GetCurrentThread(), 1);
    int off0 = 0;
    for (int i = 0; i < 200; i++) {
        spin_work(20000);
        if (GetCurrentProcessorNumber() != 0) off0++;
    }
    char g[48];
    snprintf(g, sizeof g, "%d/200", off0);
    fv("topo.mask1_processor_not0", "%d of 200", off0);
    chk("topo.mask1_hard", off0 == 0, 1, g, "0/200", "MS-SetThreadAffinityMask (hard); macOS has no hard affinity");
    if (!all) all = 1;
    int hi = (int)(sizeof(DWORD_PTR) * 8 - 1);
    while (hi > 0 && !(all & ((DWORD_PTR)1 << hi))) hi--;
    double m1[5], m0[5], mh[5];
    long work = iters_opt ? (long)iters_opt : 20000000;
    for (int r = 0; r < 5; r++) {
        SetThreadAffinityMask(GetCurrentThread(), 1); m1[r] = spin_work(work);
        SetThreadAffinityMask(GetCurrentThread(), all); m0[r] = spin_work(work);
        SetThreadAffinityMask(GetCurrentThread(), (DWORD_PTR)1 << hi); mh[r] = spin_work(work);
    }
    SetThreadAffinityMask(GetCurrentThread(), all);
    double a1 = pct(m1, 5, 0.5), a0 = pct(m0, 5, 0.5), ah = pct(mh, 5, 0.5);
    fv("topo.affinity_work_ms", "mask1 %.1f none %.1f mask_cpu%d %.1f ratio_mask1 %.3f ratio_hi %.3f (n=5 interleaved, medians)", a1 / 1e6, a0 / 1e6, hi, ah / 1e6, a1 / a0, ah / a0);
    snprintf(g, sizeof g, "%.3f", a1 / a0);
    chk("topo.mask1_no_slowdown", a1 / a0 < 1.15, 1, g, "<1.15", "mask 1 = an E core on Apple numbering");
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
    chku("topo.prio_time_critical", GetThreadPriority(GetCurrentThread()), THREAD_PRIORITY_TIME_CRITICAL, 0, "MS-SetThreadPriority");
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
    DWORD sz = sizeof(DWORD), v = 0;
    RegGetValueA(HKEY_LOCAL_MACHINE, "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", "~MHz", RRF_RT_REG_DWORD, NULL, &v, &sz);
    char name[128] = "";
    DWORD nsz = sizeof name;
    RegGetValueA(HKEY_LOCAL_MACHINE, "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", "ProcessorNameString", RRF_RT_REG_SZ, NULL, name, &nsz);
    fv("topo.reg", "mhz %lu name %s", v, name);
}

/* ================= scheduling and timers ================= */
typedef LONG (NTAPI *qtr_t)(ULONG *, ULONG *, ULONG *);
static double ts_v[400], ts_prev;
static volatile LONG ts_n;
static void CALLBACK ts_cb(UINT id, UINT msg, DWORD_PTR user, DWORD_PTR r1, DWORD_PTR r2)
{
    (void)id; (void)msg; (void)user; (void)r1; (void)r2;
    double t = now_ns();
    if (ts_n < 400 && ts_prev) ts_v[ts_n++] = (t - ts_prev) / 1e6;
    ts_prev = t;
}
static double dist_ms(const char *key, double *v, int n)
{
    double p50 = pct(v, n, 0.5), p90 = pct(v, n, 0.9), p99 = pct(v, n, 0.99), mx = pct(v, n, 1.0);
    fv(key, "n %d p50 %.3f p90 %.3f p99 %.3f max %.3f ms", n, p50, p90, p99, mx);
    return p90;
}
static void sec_sched(void)
{
    static double v[2000];
    for (int i = 0; i < 2000; i++) { double t0 = now_ns(); SwitchToThread(); v[i] = now_ns() - t0; }
    fv("sched.switchtothread_ns", "p50 %.0f p99 %.0f", pct(v, 2000, 0.5), pct(v, 2000, 0.99));
    for (int i = 0; i < 2000; i++) { double t0 = now_ns(); Sleep(0); v[i] = now_ns() - t0; }
    fv("sched.sleep0_ns", "p50 %.0f p99 %.0f", pct(v, 2000, 0.5), pct(v, 2000, 0.99));
    qtr_t qtr = (qtr_t)GetProcAddress(GetModuleHandleA("ntdll"), "NtQueryTimerResolution");
    ULONG mn = 0, mx = 0, cur = 0;
    if (qtr) qtr(&mn, &mx, &cur);
    fv("sched.timer_res_100ns", "coarsest %lu finest %lu current %lu", mn, mx, cur);
    for (int i = 0; i < 60; i++) { double t0 = now_ns(); Sleep(1); v[i] = (now_ns() - t0) / 1e6; }
    dist_ms("sched.sleep1_default", v, 60);
    timeBeginPeriod(1);
    if (qtr) qtr(&mn, &mx, &cur);
    fv("sched.timer_res_after_tbp1", "current %lu", cur);
    for (int i = 0; i < 200; i++) { double t0 = now_ns(); Sleep(1); v[i] = (now_ns() - t0) / 1e6; }
    double s1 = dist_ms("sched.sleep1_tbp1", v, 200);
    char g[32];
    snprintf(g, sizeof g, "%.3f", s1);
    chk("sched.sleep1_tbp1_p90", s1 < 2.5, 0, g, "<2.5ms", "MS-timeBeginPeriod (1 ms resolution)");
    for (int i = 0; i < 30; i++) { double t0 = now_ns(); Sleep(16); v[i] = (now_ns() - t0) / 1e6; }
    dist_ms("sched.sleep16_tbp1", v, 30);
    HANDLE ev = CreateEventA(NULL, FALSE, FALSE, NULL);
    for (int i = 0; i < 200; i++) { double t0 = now_ns(); WaitForSingleObject(ev, 1); v[i] = (now_ns() - t0) / 1e6; }
    double w1 = dist_ms("sched.wait1_tbp1", v, 200);
    snprintf(g, sizeof g, "%.3f", w1);
    chk("sched.wait1_tbp1_p90", w1 < 2.5, 1, g, "<2.5ms", "MS-timeBeginPeriod; MISMATCH-OS M2/R02");
    for (int i = 0; i < 200; i++) { double t0 = now_ns(); MsgWaitForMultipleObjects(1, &ev, FALSE, 1, QS_ALLINPUT); v[i] = (now_ns() - t0) / 1e6; }
    w1 = dist_ms("sched.msgwait1_tbp1", v, 200);
    snprintf(g, sizeof g, "%.3f", w1);
    chk("sched.msgwait1_tbp1_p90", w1 < 2.5, 1, g, "<2.5ms", "MS-timeBeginPeriod; MISMATCH-OS M2 (TID-mode waits)");
    HANDLE wt = CreateWaitableTimerExW(NULL, NULL, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS);
    if (wt) {
        LARGE_INTEGER due;
        for (int i = 0; i < 200; i++) {
            due.QuadPart = -5000;
            double t0 = now_ns();
            SetWaitableTimer(wt, &due, 0, NULL, NULL, FALSE);
            WaitForSingleObject(wt, INFINITE);
            v[i] = (now_ns() - t0) / 1e6;
        }
        dist_ms("sched.hrtimer_0p5ms", v, 200);
        CloseHandle(wt);
    }
    ts_n = 0;
    ts_prev = 0;
    UINT id = timeSetEvent(1, 0, ts_cb, 0, TIME_PERIODIC | TIME_CALLBACK_FUNCTION);
    Sleep(400);
    timeKillEvent(id);
    Sleep(20);
    if (ts_n > 10) {
        double p90 = dist_ms("sched.timesetevent_1ms", ts_v, ts_n);
        snprintf(g, sizeof g, "%.3f", p90);
        chk("sched.timesetevent_1ms_p90", p90 < 2.0, 1, g, "<2ms", "MS-timeSetEvent; MISMATCH-OS M2 (winmm timer thread on os_sync)");
    }
    timeEndPeriod(1);
    CloseHandle(ev);
}

/* ================= time ================= */
static volatile LONG tm_flag;
static volatile LONGLONG tm_pub;
static long long tm_back;
static DWORD WINAPI tm_reader(void *arg)
{
    (void)arg;
    for (int i = 0; i < 100000; i++) {
        while (tm_flag != 2 * i + 1) spin_pause();
        LARGE_INTEGER t;
        QueryPerformanceCounter(&t);
        if (t.QuadPart < tm_pub) tm_back++;
        InterlockedExchange(&tm_flag, 2 * i + 2);
    }
    return 0;
}
#if FV_X86
static inline unsigned long long rdtsc_(void) { return __rdtsc(); }
#else
static inline unsigned long long rdtsc_(void) { unsigned long long v; __asm__ volatile("isb\n\tmrs %0, cntvct_el0" : "=r"(v)); return v; }
#endif
static void sec_time(void)
{
    LARGE_INTEGER a, b;
    long long zero = 0, minnz = 1LL << 62;
    double t0 = now_ns();
    for (int i = 0; i < 100000; i++) {
        QueryPerformanceCounter(&a);
        QueryPerformanceCounter(&b);
        long long d = b.QuadPart - a.QuadPart;
        if (d == 0) zero++;
        else if (d < minnz) minnz = d;
    }
    fv("time.qpc", "qpf %lld cost %.1f ns zero_deltas %lld of 100000 min_nonzero_ticks %lld", qpf.QuadPart, (now_ns() - t0) / 200000, zero, minnz);
    chku("time.qpf_10mhz", qpf.QuadPart, 10000000, 0, "MS-AcquiringHighResolutionTimeStamps (10 MHz on Win10 1607+)");
    tm_back = 0;
    tm_flag = 0;
    HANDLE h = CreateThread(NULL, 0, tm_reader, NULL, 0, NULL);
    for (int i = 0; i < 100000; i++) {
        LARGE_INTEGER t;
        QueryPerformanceCounter(&t);
        tm_pub = t.QuadPart;
        InterlockedExchange(&tm_flag, 2 * i + 1);
        while (tm_flag != 2 * i + 2) spin_pause();
    }
    WaitForSingleObject(h, INFINITE);
    CloseHandle(h);
    char g[48];
    snprintf(g, sizeof g, "%lld", tm_back);
    chk("time.qpc_cross_thread_monotonic", tm_back == 0, 0, g, "0", "MS-AcquiringHighResolutionTimeStamps (monotonic across processors)");
    long long rz = 0, rmin = 1LL << 62;
    for (int i = 0; i < 100000; i++) {
        unsigned long long x = rdtsc_(), y = rdtsc_();
        if (y == x) rz++;
        else if ((long long)(y - x) < rmin) rmin = (long long)(y - x);
    }
    double q0 = now_ns();
    unsigned long long r0 = rdtsc_();
    Sleep(200);
    unsigned long long r1 = rdtsc_();
    double hz = (double)(r1 - r0) / ((now_ns() - q0) / 1e9);
    fv("time.tsc", "hz %.0f zero_deltas %lld of 100000 min_nonzero %lld", hz, rz, rmin);
#if FV_X86
    snprintf(g, sizeof g, "%.0f", hz);
    chk("time.tsc_ghz_class", hz > 5e8, 1, g, ">500MHz", "SDM-17.17 (TSC at the nominal frequency); MISMATCH-CPU 9/T20");
    snprintf(g, sizeof g, "%lld", rz);
    chk("time.tsc_backtoback_nonzero", rz == 0, 1, g, "0", "SDM-17.17 (back-to-back RDTSC differ); MISMATCH-CPU risk 4");
    unsigned ea, eb, ec, ed, inv = 0;
    __cpuid_count(0x80000000, 0, ea, eb, ec, ed);
    if (ea >= 0x80000007) { __cpuid_count(0x80000007, 0, ea, eb, ec, ed); inv = (ed >> 8) & 1; }
    chku("time.cpuid_invariant_tsc", inv, 1, 1, "SDM-CPUID.80000007H:EDX[8]");
    __cpuid_count(0, 0, ea, eb, ec, ed);
    unsigned maxl = ea, l15a = 0, l15b = 0, l15c = 0, l16 = 0;
    if (maxl >= 0x15) __cpuid_count(0x15, 0, l15a, l15b, l15c, ed);
    if (maxl >= 0x16) __cpuid_count(0x16, 0, l16, eb, ec, ed);
    fv("time.cpuid15_16", "max_leaf 0x%x leaf15 %u/%u crystal %u leaf16 base %u MHz", maxl, l15a, l15b, l15c, l16);
    DWORD sz = sizeof(DWORD), v = 0;
    RegGetValueA(HKEY_LOCAL_MACHINE, "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", "~MHz", RRF_RT_REG_DWORD, NULL, &v, &sz);
    double ratio = v ? hz / (v * 1e6) : 0;
    snprintf(g, sizeof g, "%.4f", ratio);
    chk("time.tsc_matches_reg_mhz", ratio > 0.8 && ratio < 1.2, 1, g, "~1", "MISMATCH-CPU 9 (~MHz vs the TSC rate)");
#else
    unsigned long long frq;
    __asm__ volatile("mrs %0, cntfrq_el0" : "=r"(frq));
    fv("time.cntfrq", "%llu", frq);
#endif
    DWORD t = GetTickCount(), t2, steps = 0, minstep = 1000;
    double w0 = now_ns();
    while (now_ns() - w0 < 200e6) {
        t2 = GetTickCount();
        if (t2 != t) { if (t2 - t < minstep) minstep = t2 - t; steps++; t = t2; }
    }
    fv("time.gettickcount_step_ms", "min %lu steps_in_200ms %lu", minstep, steps);
    FILETIME f1, f2;
    unsigned long long st_min = ~0ull;
    GetSystemTimeAsFileTime(&f1);
    w0 = now_ns();
    while (now_ns() - w0 < 100e6) {
        GetSystemTimeAsFileTime(&f2);
        unsigned long long x = (((unsigned long long)f2.dwHighDateTime << 32) | f2.dwLowDateTime) - (((unsigned long long)f1.dwHighDateTime << 32) | f1.dwLowDateTime);
        if (x && x < st_min) st_min = x;
        f1 = f2;
    }
    fv("time.systemtime_step_100ns", "%llu", st_min);
    st_min = ~0ull;
    GetSystemTimePreciseAsFileTime(&f1);
    for (int i = 0; i < 100000; i++) {
        GetSystemTimePreciseAsFileTime(&f2);
        unsigned long long x = (((unsigned long long)f2.dwHighDateTime << 32) | f2.dwLowDateTime) - (((unsigned long long)f1.dwHighDateTime << 32) | f1.dwLowDateTime);
        if (x && x < st_min) st_min = x;
        f1 = f2;
    }
    fv("time.precise_step_100ns", "%llu", st_min);
}

/* ================= floating point ================= */
#if FV_X86
static unsigned short get_fcw(void) { unsigned short w; __asm__ volatile("fnstcw %0" : "=m"(w)); return w; }
static void set_fcw(unsigned short w) { __asm__ volatile("fldcw %0" : : "m"(w)); }
static double x87_eps(int k)
{
    long double one = 1.0L, e = ldexpl(1.0L, -k), r;
    __asm__ volatile("fldt %2\n\tfldt %1\n\tfaddp\n\tfldt %1\n\tfsubrp\n\tfstpt %0" : "=m"(r) : "m"(one), "m"(e) : "st", "st(1)");
    return fabs((double)r);
}
static double x87_un(int op, double x)
{
    double r;
    switch (op) {
    case 0: __asm__ volatile("fldl %1\n\tfsin\n\tfstpl %0" : "=m"(r) : "m"(x)); break;
    case 1: __asm__ volatile("fldl %1\n\tfcos\n\tfstpl %0" : "=m"(r) : "m"(x)); break;
    case 2: __asm__ volatile("fldl %1\n\tfptan\n\tfstp %%st(0)\n\tfstpl %0" : "=m"(r) : "m"(x)); break;
    case 3: __asm__ volatile("fldl %1\n\tf2xm1\n\tfstpl %0" : "=m"(r) : "m"(x)); break;
    case 4: __asm__ volatile("fld1\n\tfldl %1\n\tfyl2x\n\tfstpl %0" : "=m"(r) : "m"(x)); break;
    default: __asm__ volatile("fldl %1\n\tfsqrt\n\tfstpl %0" : "=m"(r) : "m"(x)); break;
    }
    return r;
}
static volatile double vd_denorm = 1e-310, vd_minnorm = 2.2250738585072019e-308 /* min normal + 1 ulp: halving it is inexact */, vd_big = 1152921504606846976.0, vd_half = 0.5;
static const unsigned csr_default = 0x1F80;
/* one SSE op under an explicit MXCSR, in asm so the compiler cannot move it across the ldmxcsr; returns the sticky flags */
static unsigned sse_mul_under(unsigned csr, double a, double b, double *r)
{
    unsigned out;
    __asm__ volatile("ldmxcsr %3\n\tmovsd %1, %%xmm0\n\tmulsd %2, %%xmm0\n\tmovsd %%xmm0, %0\n\tstmxcsr %4\n\tldmxcsr %5"
                     : "=m"(*r) : "m"(a), "m"(b), "m"(csr), "m"(out), "m"(csr_default) : "xmm0", "memory");
    return out & 0x3F;
}
static int sse_cvt_under(unsigned csr, double a)
{
    int r;
    __asm__ volatile("ldmxcsr %2\n\tcvtsd2si %1, %0\n\tldmxcsr %3" : "=r"(r) : "m"(a), "m"(csr), "m"(csr_default) : "memory");
    return r;
}
static double sse_sqrt(double a) { double r; __asm__ volatile("sqrtsd %1, %%xmm0\n\tmovsd %%xmm0, %0" : "=m"(r) : "m"(a) : "xmm0"); return r; }
static double sse_add(double a, double b) { double r; __asm__ volatile("movsd %1, %%xmm0\n\taddsd %2, %%xmm0\n\tmovsd %%xmm0, %0" : "=m"(r) : "m"(a), "m"(b) : "xmm0"); return r; }
static double sse_div(double a, double b) { double r; __asm__ volatile("movsd %1, %%xmm0\n\tdivsd %2, %%xmm0\n\tmovsd %%xmm0, %0" : "=m"(r) : "m"(a), "m"(b) : "xmm0"); return r; }
#endif
static volatile double vd_a = 1.0 + 9.313225746154785e-10, vd_b = 1.0 - 9.313225746154785e-10, vd_c = -1.0;
static volatile double vd_zero = 0.0, vd_one = 1.0, vd_neg1 = -1.0;

static void sec_fp(void)
{
#if FV_X86
    unsigned short fcw = get_fcw();
    unsigned int mx = _mm_getcsr();
    fv("fp.entry", "fcw 0x%04x mxcsr 0x%08x", fcw, mx);
    chku("fp.entry_fcw", fcw, 0x027F, 0, "MS-x64 calling convention FPCSR 0x027F; Wine ntdll/tests/exception.c:2533");
    chku("fp.entry_mxcsr", mx & 0xFFC0, 0x1F80, 0, "MS-x64 calling convention MXCSR 0x1F80; Wine exception.c:2574");
    set_fcw(0x037F); double e64 = x87_eps(60);
    set_fcw(0x027F); double e53 = x87_eps(60);
    set_fcw(0x007F); double e24a = x87_eps(30), e24b = x87_eps(20);
    set_fcw(0x027F);
    fv("fp.x87_pc", "pc64(2^-60) %a pc53(2^-60) %a pc24(2^-30) %a pc24(2^-20) %a", e64, e53, e24a, e24b);
    chku("fp.x87_pc64_keeps_2^-60", bits(e64), bits(ldexp(1, -60)), 0, "SDM-8.1.5.2 (precision control)");
    chku("fp.x87_pc53_drops_2^-60", bits(e53), 0, 0, "SDM-8.1.5.2");
    chku("fp.x87_pc24_drops_2^-30", bits(e24a), 0, 0, "SDM-8.1.5.2");
    chku("fp.x87_pc24_keeps_2^-20", bits(e24b), bits(ldexp(1, -20)), 0, "SDM-8.1.5.2");
    set_fcw(0x037F);
    double s_pi = x87_un(0, 3.141592653589793), c1 = x87_un(1, 1.0), t1 = x87_un(2, 0.5), f2 = x87_un(3, 0.5), l3 = x87_un(4, 3.0), q2 = x87_un(5, 2.0);
    set_fcw(0x027F);
    fv("fp.x87_trans", "fsin(pi) %.17g fcos(1) %a fptan(.5) %a f2xm1(.5) %a fyl2x(3) %a fsqrt(2) %a", s_pi, c1, t1, f2, l3, q2);
    chku("fp.x87_fsin_pi_66bit", bits(s_pi), bits(1.2246063538223773e-16), 1, "Intel x87 FSIN uses a 66-bit pi (SDM 8.3.10; Dawson 2014); exact emulators differ");
    chku("fp.x87_fsqrt2", bits(q2), bits(1.4142135623730951), 0, "IEEE-754 correctly rounded");
    chku("fp.x87_fyl2x3", bits(l3), bits(1.584962500721156), 0, "log2(3) rounded to double");
    chku("fp.x87_fcos1", bits(c1), bits(0.5403023058681398), 0, "cos(1) rounded to double");
    static const unsigned rcs[4] = { 0x0000, 0x2000, 0x4000, 0x6000 };
    static const int want_p[4] = { 2, 2, 3, 2 }, want_n[4] = { -2, -3, -2, -2 };
    for (int i = 0; i < 4; i++) {
        int gp = sse_cvt_under(0x1F80 | rcs[i], 2.5), gn = sse_cvt_under(0x1F80 | rcs[i], -2.5);
        char k[40], g[32], w[32];
        snprintf(k, sizeof k, "fp.mxcsr_rc%d_cvtsd2si", i);
        snprintf(g, sizeof g, "%d,%d", gp, gn);
        snprintf(w, sizeof w, "%d,%d", want_p[i], want_n[i]);
        chk(k, gp == want_p[i] && gn == want_n[i], 0, g, w, "SDM-4.8.4 (rounding control)");
    }
    static const unsigned modes[4] = { 0x1F80, 0x1FC0, 0x9F80, 0x9FC0 };
    static const char *mn[4] = { "default", "daz", "ftz", "daz_ftz" };
    for (int i = 0; i < 4; i++) {
        double in_den, out_den;
        unsigned fl1 = sse_mul_under(modes[i], vd_denorm, vd_big, &in_den);
        unsigned fl2 = sse_mul_under(modes[i], vd_minnorm, vd_half, &out_den);
        char k[48], g[80], w[64];
        snprintf(k, sizeof k, "fp.mxcsr_%s", mn[i]);
        fv(k, "denorm_in %a (flags 0x%x) denorm_out %a (flags 0x%x)", in_den, fl1, out_den, fl2);
        int daz = i & 1, ftz = i >> 1;
        int ok_in = daz ? in_den == 0.0 : in_den != 0.0, ok_out = ftz ? out_den == 0.0 : out_den != 0.0;
        snprintf(k, sizeof k, "fp.mxcsr_%s_values", mn[i]);
        snprintf(g, sizeof g, "%a,%a", in_den, out_den);
        snprintf(w, sizeof w, "%s,%s", daz ? "0" : "nonzero", ftz ? "0" : "denormal");
        chk(k, ok_in && ok_out, 0, g, w, "SDM-10.2.3.3/10.2.3.4 (FTZ, DAZ)");
        if (!daz) {
            snprintf(k, sizeof k, "fp.mxcsr_%s_de_flag", mn[i]);
            snprintf(g, sizeof g, "0x%x", fl1);
            chk(k, (fl1 & 2) != 0, 1, g, "DE(0x2) set", "SDM-11.5.2.3 (denormal-operand flag); MISMATCH-CPU risk 5");
        }
        snprintf(k, sizeof k, "fp.mxcsr_%s_ue_flag", mn[i]);
        snprintf(g, sizeof g, "0x%x", fl2);
        chk(k, (fl2 & 0x10) != 0, 0, g, "UE(0x10) set", "SDM-11.5.2.5 (underflow flag, also under FTZ)");
    }
    volatile double qa = dbl(0x7FF8000000000001ull), qb = dbl(0x7FF8000000000002ull), sb = dbl(0x7FF0000000000002ull);
    double r_qq = sse_add(qa, qb), r_qs = sse_add(qa, sb), r_00 = sse_div(vd_zero, vd_zero), r_sq = sse_sqrt(vd_neg1);
    chku("fp.nan_qq_first", bits(r_qq), 0x7FF8000000000001ull, 0, "SDM-Table 4-7 (first source QNaN)");
    chku("fp.nan_q_s_first", bits(r_qs), 0x7FF8000000000001ull, 0, "SDM-Table 4-7 (first source, even with an SNaN second)");
    chku("fp.nan_default_0div0", bits(r_00), 0xFFF8000000000000ull, 0, "SDM-4.8.3.7 (QNaN floating-point indefinite)");
    chku("fp.nan_default_sqrt_neg", bits(r_sq), 0xFFF8000000000000ull, 0, "SDM-4.8.3.7");
    __m128d mn1 = _mm_min_sd(_mm_set_sd(qa), _mm_set_sd(1.0)), mn2 = _mm_min_sd(_mm_set_sd(1.0), _mm_set_sd(qa));
    __m128d mz1 = _mm_min_sd(_mm_set_sd(0.0), _mm_set_sd(-0.0)), mz2 = _mm_min_sd(_mm_set_sd(-0.0), _mm_set_sd(0.0));
    chku("fp.minsd_nan_a", bits(_mm_cvtsd_f64(mn1)), bits(1.0), 0, "SDM-MINSD (second operand when either is NaN)");
    chku("fp.minsd_nan_b", bits(_mm_cvtsd_f64(mn2)), 0x7FF8000000000001ull, 0, "SDM-MINSD");
    chku("fp.minsd_zero_a", bits(_mm_cvtsd_f64(mz1)), bits(-0.0), 0, "SDM-MINSD (second operand on +-0)");
    chku("fp.minsd_zero_b", bits(_mm_cvtsd_f64(mz2)), bits(0.0), 0, "SDM-MINSD");
    chku("fp.cvttsd2si_nan", (unsigned)_mm_cvttsd_si32(_mm_set_sd(qa)), 0x80000000u, 0, "SDM-CVTTSD2SI (integer indefinite)");
    chku("fp.cvttsd2si_big", (unsigned)_mm_cvttsd_si32(_mm_set_sd(1e20)), 0x80000000u, 0, "SDM-CVTTSD2SI");
    double xi;
    __asm__ volatile("fldz\n\tfldz\n\tfdivrp\n\tfstpl %0" : "=m"(xi));
    chku("fp.x87_indefinite", bits(xi), 0xFFF8000000000000ull, 0, "SDM-8.2.2 (real indefinite)");
#else
    unsigned long long fpcr;
    __asm__ volatile("mrs %0, fpcr" : "=r"(fpcr));
    fv("fp.entry", "fpcr 0x%llx", fpcr);
    chku("fp.entry_fpcr", fpcr, 0, 0, "MS-ARM64 ABI conventions (FPCR 0 at entry)");
    double r_00 = vd_zero / vd_zero;
    fv("fp.arm_default_nan", "0x%llx", (unsigned long long)bits(r_00));
    (void)vd_one; (void)vd_neg1;
#endif
    double prod = vd_a * vd_b;
    double unf = prod + vd_c;
    chku("fp.no_fma_contraction", bits(unf), 0, 0, "IEEE-754 (separate mul and add round twice; x86 has no implicit FMA)");
    struct { const char *n; double got, want; } crt[] = {
        { "sin1e22", sin(1e22), -0.8522008497671888 }, { "exp1", exp(1.0), 2.718281828459045 },
        { "log10", log(10.0), 2.302585092994046 }, { "pow2_05", pow(2.0, 0.5), 1.4142135623730951 },
        { "cos1", cos(1.0), 0.5403023058681398 }, { "tan1", tan(1.0), 1.5574077246549023 },
    };
    for (unsigned i = 0; i < sizeof crt / sizeof *crt; i++) {
        char k[48];
        snprintf(k, sizeof k, "fp.crt_%s_ulp", crt[i].n);
        fv(k, "%lld (%.17g)", (long long)(bits(crt[i].got) - bits(crt[i].want)), crt[i].got);
    }
}

/* ================= CPU identity and ISA ================= */
#if FV_X86
static volatile int isa_ok;
static volatile unsigned long long isa_got;
__attribute__((target("popcnt"))) static void t_popcnt(void *a) { (void)a; isa_got = (unsigned)_mm_popcnt_u32(0xF0F0F0F1u); isa_ok = isa_got == 17; }
__attribute__((target("lzcnt"))) static void t_lzcnt(void *a) { (void)a; isa_got = __lzcnt32(0x00010000u); isa_ok = isa_got == 15; }
__attribute__((target("bmi"))) static void t_bmi1(void *a) { (void)a; isa_got = _andn_u32(0x0F0Fu, 0xFFFFu) + _tzcnt_u32(0x100u); isa_ok = isa_got == 0xF0F0u + 8; }
__attribute__((target("bmi2"))) static void t_bmi2(void *a) { (void)a; unsigned p = _pdep_u32(0x5u, 0xF0u), q = _pext_u32(0xABu, 0xF0u); isa_got = p << 8 | q; isa_ok = p == 0x50u && q == 0xAu; }
__attribute__((target("movbe"))) static void t_movbe(void *a) { (void)a; unsigned x = 0x11223344u, y; __asm__ volatile("movbe %1, %0" : "=r"(y) : "m"(x)); isa_got = y; isa_ok = y == 0x44332211u; }
static unsigned crc32c_ref(unsigned crc, unsigned char b)
{
    crc ^= b;
    for (int k = 0; k < 8; k++) crc = (crc >> 1) ^ (0x82F63B78u & (0u - (crc & 1)));
    return crc;
}
__attribute__((target("sse4.2"))) static void t_crc32(void *a) { (void)a; isa_got = _mm_crc32_u8(0x12345678u, 'a'); isa_ok = isa_got == crc32c_ref(0x12345678u, 'a'); }
__attribute__((target("aes"))) static void t_aes(void *a) { (void)a; __m128i v = _mm_aesenc_si128(_mm_setzero_si128(), _mm_setzero_si128()); isa_got = (unsigned)_mm_cvtsi128_si32(v); isa_ok = isa_got == 0x63636363u; }
__attribute__((target("pclmul"))) static void t_pclmul(void *a) { (void)a; __m128i v = _mm_clmulepi64_si128(_mm_cvtsi32_si128(3), _mm_cvtsi32_si128(3), 0); isa_got = (unsigned)_mm_cvtsi128_si32(v); isa_ok = isa_got == 5; }
__attribute__((target("rdrnd"))) static void t_rdrand(void *a) { (void)a; unsigned v = 0; isa_ok = _rdrand32_step(&v) == 1; isa_got = v; }
__attribute__((target("adx"))) static void t_adx(void *a) { (void)a; unsigned o; unsigned char c = _addcarryx_u32(1, 0xFFFFFFFFu, 0, &o); isa_got = o; isa_ok = c == 1 && o == 0; }
__attribute__((target("avx"))) static void t_avx(void *a) { (void)a; float f[8]; _mm256_storeu_ps(f, _mm256_add_ps(_mm256_set1_ps(1.5f), _mm256_set1_ps(2.0f))); isa_got = (unsigned long long)f[7]; isa_ok = f[7] == 3.5f; }
__attribute__((target("avx2"))) static void t_avx2(void *a) { (void)a; int f[8]; _mm256_storeu_si256((__m256i *)f, _mm256_add_epi32(_mm256_set1_epi32(40), _mm256_set1_epi32(2))); isa_got = f[7]; isa_ok = f[7] == 42; }
__attribute__((target("fma"))) static void t_fma(void *a) { (void)a; double r = _mm_cvtsd_f64(_mm_fmadd_sd(_mm_set_sd(vd_a), _mm_set_sd(vd_b), _mm_set_sd(vd_c))); isa_got = bits(r); isa_ok = r == -ldexp(1, -60); }
__attribute__((target("f16c"))) static void t_f16c(void *a) { (void)a; float r = _mm_cvtss_f32(_mm_cvtph_ps(_mm_cvtsi32_si128(0x3C00))); isa_got = (unsigned long long)r; isa_ok = r == 1.0f; }
__attribute__((target("sha"))) static void t_sha(void *a) { (void)a; __m128i v = _mm_sha1nexte_epu32(_mm_setzero_si128(), _mm_setzero_si128()); isa_got = (unsigned)_mm_cvtsi128_si32(v); isa_ok = 1; }
__attribute__((target("avx512f"))) static void t_avx512(void *a) { (void)a; isa_got = (unsigned)_mm512_reduce_add_epi32(_mm512_set1_epi32(1)); isa_ok = isa_got == 16; }
static void t_erms(void *a)
{
    (void)a;
    static char s[4096], d[4096];
    memset(s, 7, sizeof s);
    size_t n = sizeof s;
    char *dp = d, *sp = s;
    __asm__ volatile("rep movsb" : "+D"(dp), "+S"(sp), "+c"(n) : : "memory");
    isa_ok = d[4095] == 7 && n == 0;
    isa_got = n;
}
static unsigned long long xgetbv0(void) { unsigned lo, hi; __asm__ volatile("xgetbv" : "=a"(lo), "=d"(hi) : "c"(0)); return ((unsigned long long)hi << 32) | lo; }
#endif

static void sec_cpu(void)
{
    typedef DWORD64 (WINAPI *gexf_t)(void);
    gexf_t gexf = (gexf_t)GetProcAddress(GetModuleHandleA("kernel32"), "GetEnabledXStateFeatures");
    unsigned long long xs = gexf ? gexf() : 0;
    fv("cpu.xstate_features", "0x%llx", xs);
    static const struct { int pf; const char *n; } pfs[] = {
        { 3, "MMX" }, { 6, "XMMI" }, { 10, "XMMI64" }, { 12, "NX" }, { 13, "SSE3" }, { 14, "CMPXCHG16B" }, { 17, "XSAVE" },
        { 22, "RDWRFSGSBASE" }, { 23, "FASTFAIL" }, { 29, "ARM_V8" }, { 30, "ARM_V8_CRYPTO" }, { 31, "ARM_V8_CRC32" },
        { 34, "ARM_V81_ATOMIC" }, { 36, "SSSE3" }, { 37, "SSE4_1" }, { 38, "SSE4_2" }, { 39, "AVX" }, { 40, "AVX2" },
        { 41, "AVX512F" }, { 43, "ARM_V82_DP" }, { 44, "ARM_V83_JSCVT" }, { 45, "ARM_V83_LRCPC" },
    };
    char line[512] = "";
    for (unsigned i = 0; i < sizeof pfs / sizeof *pfs; i++) {
        char b[48];
        snprintf(b, sizeof b, " %s=%d", pfs[i].n, IsProcessorFeaturePresent(pfs[i].pf) ? 1 : 0);
        strcat(line, b);
    }
    fv("cpu.ipfp", "%s", line + 1);
#if FV_X86
    unsigned a, b, c, d, b7 = 0, c7 = 0, d7 = 0, c81 = 0, d81 = 0;
    char vend[13] = { 0 }, brand[49] = { 0 };
    __cpuid_count(0, 0, a, b, c, d);
    unsigned maxl = a;
    memcpy(vend, &b, 4); memcpy(vend + 4, &d, 4); memcpy(vend + 8, &c, 4);
    __cpuid_count(1, 0, a, b, c, d);
    unsigned c1 = c, d1 = d;
    if (maxl >= 7) __cpuid_count(7, 0, a, b7, c7, d7);
    __cpuid_count(0x80000000, 0, a, b, c, d);
    if (a >= 0x80000001) __cpuid_count(0x80000001, 0, a, b, c81, d81);
    if (a >= 0x80000004)
        for (unsigned i = 0; i < 3; i++) {
            unsigned r[4];
            __cpuid_count(0x80000002 + i, 0, r[0], r[1], r[2], r[3]);
            memcpy(brand + 16 * i, r, 16);
        }
    fv("cpu.vendor", "%s max_leaf 0x%x brand %s", vend, maxl, brand);
    fv("cpu.leaves", "1.ecx 0x%08x 1.edx 0x%08x 7.ebx 0x%08x 7.ecx 0x%08x 7.edx 0x%08x 80000001.ecx 0x%08x 80000001.edx 0x%08x", c1, d1, b7, c7, d7, c81, d81);
    unsigned long long xcr0 = (c1 & (1u << 27)) ? xgetbv0() : 0;
    fv("cpu.xcr0", "0x%llx", xcr0);
    int avx_os = ((c1 >> 28) & 1) && (xcr0 & 6) == 6;
    chk("cpu.xstate_matches_xgetbv", !avx_os || (xs & 4), 1, avx_os ? (xs & 4 ? "AVX in both" : "AVX in XGETBV, not in GetEnabledXStateFeatures") : "no AVX", "consistent", "MS-GetEnabledXStateFeatures; MISMATCH-CPU risk 3/T09");
    chku("cpu.ipfp_avx_matches_cpuid", IsProcessorFeaturePresent(39) != 0, avx_os, 0, "MS-IsProcessorFeaturePresent(PF_AVX_INSTRUCTIONS_AVAILABLE)");
    chku("cpu.ipfp_avx2_matches_cpuid", IsProcessorFeaturePresent(40) != 0, avx_os && ((b7 >> 5) & 1), 0, "MS-IsProcessorFeaturePresent(PF_AVX2_INSTRUCTIONS_AVAILABLE)");
    chku("cpu.ipfp_sse42_matches_cpuid", IsProcessorFeaturePresent(38) != 0, (c1 >> 20) & 1, 0, "MS-IsProcessorFeaturePresent");
    struct { const char *n; int adv; voidfn fn; } isa[] = {
        { "popcnt", (c1 >> 23) & 1, t_popcnt }, { "lzcnt", (c81 >> 5) & 1, t_lzcnt }, { "bmi1", (b7 >> 3) & 1, t_bmi1 },
        { "bmi2", (b7 >> 8) & 1, t_bmi2 }, { "movbe", (c1 >> 22) & 1, t_movbe }, { "crc32", (c1 >> 20) & 1, t_crc32 },
        { "aes", (c1 >> 25) & 1, t_aes }, { "pclmul", (c1 >> 1) & 1, t_pclmul }, { "rdrand", (c1 >> 30) & 1, t_rdrand },
        { "adx", (b7 >> 19) & 1, t_adx }, { "avx", avx_os, t_avx }, { "avx2", avx_os && ((b7 >> 5) & 1), t_avx2 },
        { "fma", avx_os && ((c1 >> 12) & 1), t_fma }, { "f16c", avx_os && ((c1 >> 29) & 1), t_f16c }, { "sha", (b7 >> 29) & 1, t_sha },
        { "avx512f", (b7 >> 16) & 1, t_avx512 }, { "rep_movsb", 1, t_erms },
    };
    char adv[256] = "";
    for (unsigned i = 0; i < sizeof isa / sizeof *isa; i++) {
        if (!isa[i].adv) continue;
        isa_ok = 0;
        isa_got = 0;
        DWORD code = try_call(isa[i].fn, NULL);
        char k[48], g[64];
        snprintf(k, sizeof k, "cpu.isa_%s", isa[i].n);
        snprintf(g, sizeof g, "exc=0x%lx,ok=%d,got=0x%llx", code, isa_ok, isa_got);
        chk(k, code == 0 && isa_ok, 0, g, "exc=0,ok=1", "SDM (an advertised feature executes correctly)");
        strcat(adv, " ");
        strcat(adv, isa[i].n);
    }
    fv("cpu.advertised", "%s erms %u fsrm %u", adv[0] ? adv + 1 : "-", (b7 >> 9) & 1, (d7 >> 4) & 1);
#endif
}

/* ================= faults and SEH ================= */
static __attribute__((noinline)) int divi(int a, int b) { return a / b; }
static volatile int dv_a = 7, dv_b = 0, dv_min = INT_MIN, dv_m1 = -1;
static void t_div0(void *a) { (void)a; sink = divi(dv_a, dv_b); }
static void t_null(void *a) { (void)a; sink = *(volatile int *)(INT_PTR)dv_b; }
static void t_nx(void *a) { ((void (*)(void))a)(); }
static void t_brk(void *a) { (void)a; __debugbreak(); }
#if FV_X86
static void t_divov(void *a) { (void)a; sink = divi(dv_min, dv_m1); }
static void t_ud2(void *a) { (void)a; __asm__ volatile("ud2"); }
static void t_movaps(void *a) { __asm__ volatile("movaps (%0), %%xmm0" : : "r"(a) : "xmm0"); }
static void t_x87_zm(void *a) { (void)a; unsigned short w = 0x027B; double r; __asm__ volatile("fninit\n\tfldcw %1\n\tfldz\n\tfld1\n\tfdiv %%st(1), %%st\n\tfstpl %0\n\tfwait" : "=m"(r) : "m"(w)); }
static void t_sse_zm(void *a) { (void)a; _mm_setcsr(0x1F80 & ~0x200u); sink = vd_one / vd_zero; _mm_setcsr(0x1F80); }
#else
static void t_ud2(void *a) { (void)a; __asm__ volatile(".inst 0x00000000"); }
#endif
static __attribute__((noinline)) unsigned long long misaligned_load(char *p) { unsigned long long v; memcpy(&v, p, 8); return v; }

#if !defined(__i386__)
static volatile int fin_count;
static __attribute__((noinline)) void unwind_inner(void) { __try { RaiseException(0xE0000001, 0, 0, NULL); } __finally { fin_count++; } }
static __attribute__((noinline)) void unwind_mid(void) { __try { unwind_inner(); } __finally { fin_count += 10; } }
static __attribute__((noinline)) void av_inner(volatile int *p) { __try { wr4((void *)p); } __finally { fin_count += 100; } }
#endif

static void sec_fault(void)
{
    DWORD code = try_call(t_div0, NULL);
#if FV_X86
    chku("fault.int_div0", code, 0xC0000094, 0, "MS-EXCEPTION_INT_DIVIDE_BY_ZERO");
    chk("fault.int_div0_addr", (char *)try_addr >= (char *)divi && (char *)try_addr < (char *)divi + 64, 0, "", "ExceptionAddress inside divi", "MS-EXCEPTION_RECORD (precise fault address)");
    code = try_call(t_divov, NULL);
    chku("fault.int_div_overflow", code, 0xC0000095, 1, "AMBIGUOUS: MS-EXCEPTION_INT_OVERFLOW exists; whether Windows x64 reports it for INT_MIN/-1 is unverified without a Windows box");
#else
    fv("fault.int_div0", "0x%lx", code);
#endif
    code = try_call(t_null, NULL);
    chku("fault.av_null_read", code, 0xC0000005, 0, "MS-EXCEPTION_ACCESS_VIOLATION");
    chku("fault.av_null_read_info0", try_info[0], 0, 0, "MS-EXCEPTION_RECORD(info0=0 read)");
    chku("fault.av_null_read_info1", try_info[1], 0, 0, "MS-EXCEPTION_RECORD(info1=address)");
    unsigned char *nx = VirtualAlloc(NULL, 4096, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
#if FV_X86
    nx[0] = 0xC3;
#else
    memcpy(nx, "\xc0\x03\x5f\xd6", 4);
#endif
    code = try_call(t_nx, nx);
    chku("fault.nx_exec", code, 0xC0000005, 0, "MS-DataExecutionPrevention");
    chku("fault.nx_exec_info0", try_info[0], 8, 0, "MS-EXCEPTION_RECORD(info0=8 DEP)");
    VirtualFree(nx, 0, MEM_RELEASE);
    chku("fault.breakpoint", try_call(t_brk, NULL), 0x80000003, 0, "MS-EXCEPTION_BREAKPOINT");
    chku("fault.illegal", try_call(t_ud2, NULL), 0xC000001D, 0, "MS-EXCEPTION_ILLEGAL_INSTRUCTION");
    char *pg = VirtualAlloc(NULL, 2 * 4096, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    for (int i = 0; i < 8; i++) pg[4096 - 4 + i] = (char)(i + 1);
    pg[13] = 1;
    chku("fault.misaligned_cross_page", misaligned_load(pg + 4096 - 4), 0x0807060504030201ull, 0, "SDM-4.1.1 (no alignment fault with AC=0)");
    chku("fault.misaligned_cross_16b", misaligned_load(pg + 13) & 0xFF, 1, 0, "SDM-4.1.1");
#if FV_X86
    code = try_call(t_movaps, pg + 8);
    chku("fault.movaps_misaligned", code, 0xC0000005, 0, "SDM-MOVAPS #GP(0); Wine signal_x86_64.c:2594-2605 (#GP that is not a privileged instruction -> ACCESS_VIOLATION, info1=-1)");
    code = try_call(t_x87_zm, NULL);
    __asm__ volatile("fninit");
    set_fcw(0x027F);
    chku("fault.x87_zerodivide_unmasked", code, 0xC000008E, 0, "MS-EXCEPTION_FLT_DIVIDE_BY_ZERO");
    code = try_call(t_sse_zm, NULL);
    _mm_setcsr(0x1F80);
    #ifdef __i386__
    chku("fault.sse_zerodivide_unmasked", code, 0xC00002B5, 0, "Wine ntdll/tests/exception.c:1572 (i386 #XM -> STATUS_FLOAT_MULTIPLE_TRAPS; the test passes on Windows)");
#else
    chku("fault.sse_zerodivide_unmasked", code, 0xC00002B5, 1, "AMBIGUOUS on x64: i386 Windows reports #XM as STATUS_FLOAT_MULTIPLE_TRAPS (Wine exception.c:1572); Wine x86_64 maps by si_code");
#endif
#endif
    VirtualFree(pg, 0, MEM_RELEASE);
#if !defined(__i386__)
    fin_count = 0;
    DWORD seen = 0;
    __try { unwind_mid(); } __except (seen = GetExceptionCode(), EXCEPTION_EXECUTE_HANDLER) {}
    chku("fault.seh_unwind_code", seen, 0xE0000001, 0, "MS-RaiseException/__except");
    chku("fault.seh_unwind_finally", fin_count, 11, 0, "MS-__finally (RtlUnwindEx runs every termination handler)");
    fin_count = 0;
    seen = 0;
    __try { av_inner((volatile int *)(INT_PTR)dv_b); } __except (seen = GetExceptionCode(), EXCEPTION_EXECUTE_HANDLER) {}
    chku("fault.seh_hw_fault_code", seen, 0xC0000005, 0, "MS-__except on a hardware fault");
    chku("fault.seh_hw_fault_finally", fin_count, 100, 0, "MS-__finally");
#endif
}

/* ================= file system ================= */
static void sec_fs(void)
{
    char dir[MAX_PATH], p1[MAX_PATH], p2[MAX_PATH];
    GetTempPathA(MAX_PATH, dir);
    snprintf(dir + strlen(dir), MAX_PATH - strlen(dir), "fvprobe%lu", GetCurrentProcessId());
    CreateDirectoryA(dir, NULL);
    snprintf(p1, sizeof p1, "%s\\MiXed.TxT", dir);
    snprintf(p2, sizeof p2, "%s\\mixed.txt", dir);
    DWORD wr, e;
    HANDLE h = CreateFileA(p1, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    WriteFile(h, "hello", 5, &wr, NULL);
    CloseHandle(h);
    h = CreateFileA(p2, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    chk("fs.case_insensitive_open", h != INVALID_HANDLE_VALUE, 0, h != INVALID_HANDLE_VALUE ? "opened" : "failed", "opened", "MS-NamingFiles (case-insensitive)");
    if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
    WIN32_FIND_DATAA fd;
    HANDLE fh = FindFirstFileA(p2, &fd);
    chk("fs.case_preserved_find", fh != INVALID_HANDLE_VALUE && !strcmp(fd.cFileName, "MiXed.TxT"), 0, fh != INVALID_HANDLE_VALUE ? fd.cFileName : "none", "MiXed.TxT", "MS-NamingFiles (case-preserving)");
    if (fh != INVALID_HANDLE_VALUE) FindClose(fh);
    snprintf(p2, sizeof p2, "%s\\MiXed.TxT.", dir);
    h = CreateFileA(p2, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    chk("fs.trailing_dot_stripped", h != INVALID_HANDLE_VALUE, 0, h != INVALID_HANDLE_VALUE ? "opened" : "failed", "opened", "MS-NamingFiles (trailing period dropped)");
    if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
    snprintf(p2, sizeof p2, "%s\\.dotfile", dir);
    h = CreateFileA(p2, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
    CloseHandle(h);
    DWORD at = GetFileAttributesA(p2);
    chk("fs.dotfile_not_hidden", !(at & FILE_ATTRIBUTE_HIDDEN), 1, at & FILE_ATTRIBUTE_HIDDEN ? "HIDDEN" : "visible", "visible", "MS-FileAttributeConstants (Wine hides Unix dot files)");
    HANDLE r1 = CreateFileA(p1, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    HANDLE w2 = CreateFileA(p1, GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL);
    e = GetLastError();
    chk("fs.share_violation", w2 == INVALID_HANDLE_VALUE && e == 32, 0, w2 == INVALID_HANDLE_VALUE ? "denied" : "opened", "ERROR_SHARING_VIOLATION", "MS-CreatingAndOpeningFiles");
    if (w2 != INVALID_HANDLE_VALUE) CloseHandle(w2);
    BOOL del = DeleteFileA(p1);
    e = GetLastError();
    chk("fs.delete_needs_share_delete", !del && e == 32, 0, del ? "deleted" : "denied", "ERROR_SHARING_VIOLATION", "MS-DeleteFile");
    CloseHandle(r1);
    HANDLE l1 = CreateFileA(p1, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL);
    HANDLE l2 = CreateFileA(p1, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL);
    OVERLAPPED ov = { 0 };
    BOOL lk = LockFileEx(l1, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, 100, 0, &ov);
    char buf[16];
    DWORD got = 0;
    BOOL rr = ReadFile(l2, buf, 5, &got, NULL);
    e = GetLastError();
    chk("fs.lock_blocks_read", lk && !rr && e == 33, 0, rr ? "read ok" : "denied", "ERROR_LOCK_VIOLATION", "MS-LockFileEx (mandatory byte-range locks)");
    memset(&ov, 0, sizeof ov);
    BOOL lk2 = LockFileEx(l2, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, &ov);
    e = GetLastError();
    chk("fs.lock_conflict", !lk2 && e == 33, 0, lk2 ? "locked" : "denied", "ERROR_LOCK_VIOLATION", "MS-LockFileEx");
    CloseHandle(l1);
    CloseHandle(l2);
    static char nbuf[3 * 4096];
    char *al = (char *)(((ULONG_PTR)nbuf + 4095) & ~(ULONG_PTR)4095);
    HANDLE nb = CreateFileA(p1, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, FILE_FLAG_NO_BUFFERING, NULL);
    BOOL nr1 = ReadFile(nb, al + 1, 100, &got, NULL);
    DWORD ne1 = GetLastError();
    SetFilePointer(nb, 0, NULL, FILE_BEGIN);
    BOOL nr2 = ReadFile(nb, al, 4096, &got, NULL);
    CloseHandle(nb);
    fv("fs.no_buffering", "unaligned rc %d err %lu aligned rc %d got %lu", nr1, ne1, nr2, got);
    chk("fs.no_buffering_unaligned_rejected", !nr1 && ne1 == 87, 1, nr1 ? "accepted" : "rejected", "ERROR_INVALID_PARAMETER", "MS-FileBuffering (alignment requirements)");
    chk("fs.no_buffering_aligned_ok", nr2 && got == 5, 0, nr2 ? "ok" : "failed", "ok,5", "MS-FileBuffering");
    snprintf(p2, sizeof p2, "%s\\ov.bin", dir);
    h = CreateFileA(p2, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    static char blk[1 << 20];
    for (int i = 0; i < (1 << 20); i++) blk[i] = (char)(i * 7);
    WriteFile(h, blk, sizeof blk, &wr, NULL);
    CloseHandle(h);
    HANDLE oh = CreateFileA(p2, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, NULL);
    static char rb[65536];
    memset(&ov, 0, sizeof ov);
    ov.Offset = 4096;
    ov.hEvent = CreateEventA(NULL, TRUE, FALSE, NULL);
    BOOL orr = ReadFile(oh, rb, sizeof rb, NULL, &ov);
    DWORD oe = GetLastError(), ogot = 0;
    BOOL ores = GetOverlappedResult(oh, &ov, &ogot, TRUE);
    fv("fs.overlapped", "immediate %d err %lu result %d got %lu", orr, orr ? 0 : oe, ores, ogot);
    chk("fs.overlapped_data", ores && ogot == sizeof rb && !memcmp(rb, blk + 4096, sizeof rb), 0, ores ? "ok" : "failed", "64K from offset 4096", "MS-ReadFile(OVERLAPPED)");
    CloseHandle(ov.hEvent);
    CloseHandle(oh);
    HANDLE sh = CreateFileA(p2, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    memset(&ov, 0, sizeof ov);
    ov.Offset = 8192;
    ReadFile(sh, rb, 100, &got, &ov);
    chku("fs.sync_overlapped_moves_pointer", SetFilePointer(sh, 0, NULL, FILE_CURRENT), 8292, 0, "MS-ReadFile (synchronous handle with lpOverlapped)");
    CloseHandle(sh);
    h = CreateFileA(p2, GENERIC_WRITE | FILE_WRITE_ATTRIBUTES, 0, NULL, OPEN_EXISTING, 0, NULL);
    FILETIME ft = { 0x12345677, 0x01DB0000 }, ft2;
    SetFileTime(h, NULL, NULL, &ft);
    CloseHandle(h);
    h = CreateFileA(p2, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    GetFileTime(h, NULL, NULL, &ft2);
    CloseHandle(h);
    chku("fs.mtime_100ns_roundtrip", ((unsigned long long)ft2.dwHighDateTime << 32) | ft2.dwLowDateTime, ((unsigned long long)ft.dwHighDateTime << 32) | ft.dwLowDateTime, 0, "MS-FileTimes (NTFS 100 ns)");
    char lp[400];
    snprintf(lp, sizeof lp, "%s\\", dir);
    while (strlen(lp) < 270) strcat(lp, "abcdefghij");
    h = CreateFileA(lp, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    e = GetLastError();
    fv("fs.long_path_270", "rc %s err %lu", h == INVALID_HANDLE_VALUE ? "fail" : "ok", e);
    chk("fs.long_path_270_refused", h == INVALID_HANDLE_VALUE, 1, h == INVALID_HANDLE_VALUE ? "refused" : "created", "refused", "MS-MaximumPathLengthLimitation (MAX_PATH without longPathAware)");
    if (h != INVALID_HANDLE_VALUE) { CloseHandle(h); DeleteFileA(lp); }
    static double v[400];
    for (int i = 0; i < 400; i++) { double t0 = now_ns(); HANDLE x = CreateFileA(p1, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL); CloseHandle(x); v[i] = now_ns() - t0; }
    fv("fs.open_close_us", "p50 %.1f p90 %.1f", pct(v, 400, 0.5) / 1e3, pct(v, 400, 0.9) / 1e3);
    for (int i = 0; i < 400; i++) { double t0 = now_ns(); GetFileAttributesA(p1); v[i] = now_ns() - t0; }
    fv("fs.getattr_us", "p50 %.1f p90 %.1f", pct(v, 400, 0.5) / 1e3, pct(v, 400, 0.9) / 1e3);
    snprintf(p2, sizeof p2, "%s\\MIXED.TXT", dir);
    for (int i = 0; i < 400; i++) { double t0 = now_ns(); GetFileAttributesA(p2); v[i] = now_ns() - t0; }
    fv("fs.getattr_casemiss_us", "p50 %.1f p90 %.1f", pct(v, 400, 0.5) / 1e3, pct(v, 400, 0.9) / 1e3);
    DeleteFileA(p1);
    snprintf(p2, sizeof p2, "%s\\ov.bin", dir); DeleteFileA(p2);
    snprintf(p2, sizeof p2, "%s\\.dotfile", dir); DeleteFileA(p2);
    RemoveDirectoryA(dir);
}

/* ================= perf: costs that depend on the memory-order and page modes ================= */
static volatile long long pf_arr[4096];
static void sec_perf(void)
{
    long long n = iters_opt ? iters_opt : 20000000;
    double t0 = now_ns();
    for (long long i = 0; i < n; i++) pf_arr[i & 4095] = pf_arr[(i + 1) & 4095] + 1;
    fv("perf.load_store_ns", "%.3f", (now_ns() - t0) / n);
    volatile LONG cnt = 0;
    long long m = n / 10;
    t0 = now_ns();
    for (long long i = 0; i < m; i++) InterlockedIncrement(&cnt);
    fv("perf.lock_inc_ns", "%.3f", (now_ns() - t0) / m);
#if FV_X86
    static __attribute__((aligned(64))) char ua[256];
    volatile LONG *mis16 = (volatile LONG *)(ua + 14), *mis64 = (volatile LONG *)(ua + 62);
    t0 = now_ns();
    for (long long i = 0; i < m; i++) __asm__ volatile("lock addl $1, %0" : "+m"(*mis16));
    fv("perf.lock_add_cross16_ns", "%.3f", (now_ns() - t0) / m);
    t0 = now_ns();
    for (long long i = 0; i < m; i++) __asm__ volatile("lock addl $1, %0" : "+m"(*mis64));
    fv("perf.lock_add_splitline_ns", "%.3f", (now_ns() - t0) / m);
    volatile LONG bt = 0;
    t0 = now_ns();
    for (long long i = 0; i < m; i++) _interlockedbittestandset(&bt, (LONG)(i & 31));
    fv("perf.lock_bts_ns", "%.3f", (now_ns() - t0) / m);
    t0 = now_ns(); for (long long i = 0; i < m; i++) _mm_mfence(); fv("perf.mfence_ns", "%.3f", (now_ns() - t0) / m);
    t0 = now_ns(); for (long long i = 0; i < m; i++) _mm_lfence(); fv("perf.lfence_ns", "%.3f", (now_ns() - t0) / m);
    t0 = now_ns(); for (long long i = 0; i < m; i++) _mm_sfence(); fv("perf.sfence_ns", "%.3f", (now_ns() - t0) / m);
    t0 = now_ns(); for (long long i = 0; i < m; i++) _mm_pause(); fv("perf.pause_ns", "%.3f", (now_ns() - t0) / m);
#endif
    size_t sz = 64u << 20;
    char *mem = VirtualAlloc(NULL, sz, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    t0 = now_ns();
    for (size_t o = 0; o < sz; o += 4096) mem[o] = 1;
    double per4k = (now_ns() - t0) / (sz / 4096);
    VirtualFree(mem, 0, MEM_RELEASE);
    mem = VirtualAlloc(NULL, sz, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    t0 = now_ns();
    for (size_t o = 0; o < sz; o += 16384) mem[o] = 1;
    double per16k = (now_ns() - t0) / (sz / 16384);
    t0 = now_ns();
    for (size_t o = 0; o < sz; o += 4096) mem[o] = 2;
    double retouch = (now_ns() - t0) / (sz / 4096);
    VirtualFree(mem, 0, MEM_RELEASE);
    fv("perf.first_touch_ns", "per_4k_page %.0f per_16k_stride %.0f then_4k_retouch %.0f", per4k, per16k, retouch);
}

/* ================= appnap (GUI, queue only) ================= */
static void appnap(int secs)
{
    WNDCLASSA wc = { 0 };
    wc.lpfnWndProc = DefWindowProcA;
    wc.hInstance = GetModuleHandleA(NULL);
    wc.lpszClassName = "fvappnap";
    RegisterClassA(&wc);
    HWND w = CreateWindowA("fvappnap", "fundprobe appnap", WS_OVERLAPPEDWINDOW | WS_VISIBLE, 50, 50, 320, 200, NULL, NULL, wc.hInstance, NULL);
    MSG msg;
    double end = now_ns() + 2e9;
    while (now_ns() < end) { while (PeekMessageA(&msg, NULL, 0, 0, PM_REMOVE)) DispatchMessageA(&msg); Sleep(10); }
    timeBeginPeriod(1);
    static double v[20000];
    for (int phase = 0; phase < 2; phase++) {
        if (phase == 1) ShowWindow(w, SW_MINIMIZE);
        int n = 0;
        end = now_ns() + secs * 1e9 / 2;
        while (now_ns() < end && n < 20000) {
            double t0 = now_ns();
            Sleep(1);
            v[n++] = (now_ns() - t0) / 1e6;
            while (PeekMessageA(&msg, NULL, 0, 0, PM_REMOVE)) DispatchMessageA(&msg);
        }
        int s = n * 2 / 3;
        dist_ms(phase ? "appnap.minimised_sleep1_last_third" : "appnap.visible_sleep1_last_third", v + s, n - s);
    }
    timeEndPeriod(1);
    DestroyWindow(w);
}

/* adc mode (carrier A/B): a dependent chain of double-word adds then subs (i386: unsigned long long =
   add/adc and sub/sbb; x64: unsigned __int128 = add/adc and sub/sbb). Loop control is an int counter, so it holds no
   ADC/SBB. Two forms: memory operands (adc.add_ns / adc.sub_ns: the carry-in path) and register operands
   (adc.reg_add_ns / adc.reg_sub_ns: each value pinned to a register first, so the add/adc pair is register-only).
   Checks: the add phase against a carry-free 32-bit-limb sum (adc.add_exact) and adds then subs ending at the seed
   (adc.roundtrip). */
#if defined(__x86_64__)
typedef unsigned __int128 fv_dw;
#else
typedef unsigned long long fv_dw;
#endif
#define FV_LIMBS ((int)(sizeof(fv_dw) / 4))
static volatile fv_dw adc_src[256];
static __attribute__((noinline)) fv_dw adc_chain(fv_dw acc, int n, int mode)
{
    switch (mode) {
    case 0:
#pragma clang loop vectorize(disable) interleave(disable) unroll(disable)
        for (int i = 0; i < n; i++) acc += adc_src[i & 255];
        break;
    case 1:
#pragma clang loop vectorize(disable) interleave(disable) unroll(disable)
        for (int i = 0; i < n; i++) acc -= adc_src[i & 255];
        break;
    case 2:
#pragma clang loop vectorize(disable) interleave(disable) unroll(disable)
        for (int i = 0; i < n; i++) { fv_dw v = adc_src[i & 255]; __asm__ volatile("" : "+r"(v)); acc += v; }
        break;
    default:
#pragma clang loop vectorize(disable) interleave(disable) unroll(disable)
        for (int i = 0; i < n; i++) { fv_dw v = adc_src[i & 255]; __asm__ volatile("" : "+r"(v)); acc -= v; }
        break;
    }
    return acc;
}
/* seed + sum of the first n table entries with 32-bit limbs and carries from comparisons only */
static void adc_ref(const fv_dw *seed, int n, unsigned *out)
{
    for (int k = 0; k < FV_LIMBS; k++) out[k] = (unsigned)(*seed >> (32 * k));
    for (int i = 0; i < n; i++) {
        fv_dw v = adc_src[i & 255];
        unsigned c = 0;
        for (int k = 0; k < FV_LIMBS; k++) {
            unsigned a = out[k], b = (unsigned)(v >> (32 * k)), s = a + b, s2 = s + c;
            c = (s < a) | (s2 < s);
            out[k] = s2;
        }
    }
}
static void adcmode(long long nl)
{
    if (nl < 1 || nl > INT_MAX) {
        chk("adc.n", 0, 0, "out of range", "1..INT_MAX", "fundprobe adc [n]");
        return;
    }
    int n = (int)nl;
    unsigned long long x = 0x9e3779b97f4a7c15ull;
    for (int i = 0; i < 256; i++) {
        x = x * 6364136223846793005ull + 1442695040888963407ull;
        adc_src[i] = ((fv_dw)x << 32) ^ (fv_dw)(x * 0xff51afd7ed558ccdull) ^ ((fv_dw)x << (sizeof(fv_dw) * 8 - 8));
    }
    fv_dw seed = ((fv_dw)0x0123456789abcdefull << (sizeof(fv_dw) * 4)) | 0xfedcba9876543210ull, acc = seed;
    int nr = n < 65536 ? n : 65536, exact = 1;
    unsigned ref[4];
    adc_ref(&seed, nr, ref);
    fv_dw got = adc_chain(seed, nr, 0), got2 = adc_chain(seed, nr, 2);
    for (int k = 0; k < FV_LIMBS; k++)
        exact &= (unsigned)(got >> (32 * k)) == ref[k] && (unsigned)(got2 >> (32 * k)) == ref[k];
    chku("adc.add_exact", exact, 1, 0, "memory and register add chains equal a carry-free 32-bit-limb sum (SDM ADC)");
    double best[4] = { 1e30, 1e30, 1e30, 1e30 };
    for (int r = 0; r < 5; r++)
        for (int m = 0; m < 4; m++) {
            double t0 = now_ns();
            acc = adc_chain(acc, n, m);
            double dt = (now_ns() - t0) / n;
            if (dt < best[m]) best[m] = dt;
        }
    int bits = (int)sizeof(fv_dw) * 8;
    fv("adc.add_ns", "%.3f per %d-bit add, memory operand (n=%d, best of 5)", best[0], bits, n);
    fv("adc.sub_ns", "%.3f per %d-bit sub, memory operand (n=%d, best of 5)", best[1], bits, n);
    fv("adc.reg_add_ns", "%.3f per %d-bit add, register operand (n=%d, best of 5)", best[2], bits, n);
    fv("adc.reg_sub_ns", "%.3f per %d-bit sub, register operand (n=%d, best of 5)", best[3], bits, n);
    chku("adc.roundtrip", acc == seed, 1, 0, "chains of adds then subs end at their seed (SDM ADC/SBB carry)");
}

int main(int argc, char **argv)
{
    QueryPerformanceFrequency(&qpf);
    AddVectoredExceptionHandler(1, try_veh);
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
#if FV_X86
    if (argc >= 3 && !strcmp(argv[1], "fpmode")) {
        /* one MXCSR value, fresh process: fpmode <hex>[,<hex>...] runs each in order */
        char *s = argv[2];
        while (*s) {
            unsigned csr = (unsigned)strtoul(s, &s, 16);
            double in_den, out_den;
            unsigned f1 = sse_mul_under(csr, vd_denorm, vd_big, &in_den);
            unsigned f2 = sse_mul_under(csr, vd_minnorm, vd_half, &out_den);
            int daz = (csr >> 6) & 1, ftz = (csr >> 15) & 1;
            char k[48], g[80], w[64];
            snprintf(k, sizeof k, "fp.fpmode_%04x", csr);
            snprintf(g, sizeof g, "%a,%a,flags=0x%x/0x%x", in_den, out_den, f1, f2);
            snprintf(w, sizeof w, "%s,%s", daz ? "0" : "nonzero", ftz ? "0" : "denormal");
            chk(k, (daz ? in_den == 0.0 : in_den != 0.0) && (ftz ? out_den == 0.0 : out_den != 0.0), 0, g, w, "SDM-10.2.3.3/10.2.3.4 (FTZ, DAZ)");
            if (*s == ',') s++;
        }
        printf("FV-DONE fail=%d known=%d pass=%d\n", n_fail, n_known, n_pass);
        return n_fail ? 1 : 0;
    }
#endif
    if (argc >= 2 && !strcmp(argv[1], "adc")) {
        adcmode(argc >= 3 ? atoll(argv[2]) : 20000000);
        printf("FV-DONE fail=%d known=%d pass=%d\n", n_fail, n_known, n_pass);
        fflush(stdout);
        return n_fail ? 1 : 0;
    }
    if (argc >= 2 && !strcmp(argv[1], "appnap")) {
        appnap(argc >= 3 ? atoi(argv[2]) : 30);
        printf("FV-DONE fail=0 known=0 pass=0\n");
        return 0;
    }
    int all = 1;
    for (int i = 1; i < argc; i++) {
        if (!strncmp(argv[i], "iters=", 6)) iters_opt = atoll(argv[i] + 6);
        else if (strcmp(argv[i], "all")) all = 0;
    }
#if defined(__x86_64__)
    fv("probe.build", "x86_64");
#elif defined(__i386__)
    fv("probe.build", "i386");
#else
    fv("probe.build", "aarch64");
#endif
    struct { const char *n; void (*f)(void); } secs[] = {
        { "sys", sec_sys }, { "mem", sec_mem }, { "mem", sec_stack }, { "fault", sec_fault }, { "fp", sec_fp },
        { "cpu", sec_cpu }, { "cache", sec_cache }, { "topo", sec_topo }, { "time", sec_time }, { "sched", sec_sched },
        { "fs", sec_fs }, { "perf", sec_perf },
#if FV_X86
        { "order", sec_splitlock },
#endif
        { "order", sec_order },
    };
    for (unsigned s = 0; s < sizeof secs / sizeof *secs; s++) {
        int want = all;
        for (int i = 1; i < argc && !want; i++) want = !strcmp(argv[i], secs[s].n);
        if (want) secs[s].f();
    }
    printf("FV-DONE fail=%d known=%d pass=%d\n", n_fail, n_known, n_pass);
    fflush(stdout);
    return n_fail ? 1 : 0;
}
