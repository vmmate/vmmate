/* cputopo probe (docs/designs/pecores.md "MC1"): the topology and thread placement a game sees on a
 * hybrid Apple Silicon host with VMMATE_CPU_TOPO=1, and what it saw before.
 *
 *   cputopo.exe on <fast> <slow>   VMMATE_CPU_TOPO=1 (or =trace: ntdll logs each thread's QoS class on stderr):
 *                                  GetLogicalProcessorInformationEx has <fast> cores of EfficiencyClass 1 and <slow> of
 *                                  0, every L2 covers cores of one class (one L2 per cluster), the CPU sets agree core
 *                                  by core; on the x86 sides CPUID says hybrid (7.0:EDX[15]), reports leaf 0x1A, and its
 *                                  core type matches the EfficiencyClass of the CPU it ran on; affinity and EcoQoS set
 *                                  on a worker by the thread that created it (UE5's FRunnableThreadWin) reach the
 *                                  worker: a HIGHEST group given E-core affinity or EcoQoS that way loses to NORMAL
 *                                  threads, and SetProcessAffinityMask / process EcoQoS are accepted
 *   cputopo.exe off <n>            switch off (VMMATE_CPU_TOPO=0): <n> cores all of class 0, CPUID not hybrid, and the
 *                                  same HIGHEST group still out-works NORMAL (the hints set from outside are lost)
 *   cputopo.exe report             prints everything, checks nothing
 *
 * Lines: "topo ..." (what Windows reports), "cpuid ..." (x86 sides), "thread <case>: ..." (work of a group against
 * NORMAL threads, share of GetCurrentProcessorNumber samples on fast cores). Exit 0 = PASSED. */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifndef ThreadPowerThrottling
#define ThreadPowerThrottling 3
#endif
#ifndef ProcessPowerThrottling
#define ProcessPowerThrottling 4
#endif
#ifndef THREAD_POWER_THROTTLING_CURRENT_VERSION
#define THREAD_POWER_THROTTLING_CURRENT_VERSION 1
#define THREAD_POWER_THROTTLING_EXECUTION_SPEED 1
#endif
struct power_state { ULONG Version, ControlMask, StateMask; };
/* own layouts: older mingw-w64 headers lack PROCESSOR_RELATIONSHIP.EfficiencyClass (byte 1) and the CPU set API */
#define CORE_CLASS(x) (((const BYTE *)&(x)->Processor)[1])
struct cpu_set
{
    DWORD Size, Type, Id;
    WORD Group;
    BYTE LogicalProcessorIndex, CoreIndex, LastLevelCacheIndex, NumaNodeIndex, EfficiencyClass, AllFlags;
    DWORD SchedulingClass;
    DWORD64 AllocationTag;
};
typedef BOOL (WINAPI *get_cpu_sets_fn)(void *, ULONG, ULONG *, HANDLE, ULONG);
typedef BOOL (WINAPI *set_thread_info_fn)(HANDLE, int, void *, DWORD);
typedef BOOL (WINAPI *set_process_info_fn)(HANDLE, int, void *, DWORD);

static int failures, check;
#define CHECK(c, ...) do { if (check && !(c)) { printf("FAIL "); printf(__VA_ARGS__); printf("\n"); failures++; } } while (0)

static BYTE cls[64];
static ULONG ncpu;
static ULONGLONG fast_mask, slow_mask;

static void read_topology(void)
{
    BYTE buf[16384], *p;
    DWORD len = sizeof(buf), l2 = 0, line = 0, numa = 0, groups = 0;
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX *x;
    ULONG fast = 0, slow = 0, i;

    if (!GetLogicalProcessorInformationEx(RelationAll, (void *)buf, &len)) { CHECK(0, "GLPI-Ex %lu", GetLastError()); return; }
    for (p = buf; p < buf + len; p += x->Size)
    {
        x = (void *)p;
        if (x->Relationship == RelationProcessorCore)
        {
            KAFFINITY m = x->Processor.GroupMask[0].Mask;
            for (i = 0; i < 8 * sizeof(m); i++) if (m >> i & 1) { cls[i] = CORE_CLASS(x); if (i >= ncpu) ncpu = i + 1; }
            if (CORE_CLASS(x)) { fast++; fast_mask |= m; } else { slow++; slow_mask |= m; }
        }
        else if (x->Relationship == RelationCache)
        {
            printf("topo cache L%u %s %lu KiB line %u mask %#llx\n", x->Cache.Level,
                   x->Cache.Type == CacheUnified ? "unified" : x->Cache.Type == CacheData ? "data" : "instr",
                   x->Cache.CacheSize / 1024, x->Cache.LineSize, (ULONGLONG)x->Cache.GroupMask.Mask);
            line = x->Cache.LineSize;
            if (x->Cache.Level == 2)
            {
                ULONGLONG m = x->Cache.GroupMask.Mask;
                l2++;
                CHECK(!(m & fast_mask) || !(m & slow_mask) || !fast_mask, "an L2 spans both classes: %#llx", m);
            }
        }
        else if (x->Relationship == RelationNumaNode) numa++;
        else if (x->Relationship == RelationGroup) groups = x->Group.ActiveGroupCount;
    }
    printf("topo cores %lu fast (class 1) %lu slow (class 0), fast mask %#llx, %lu L2, line %lu, numa %lu, groups %lu, "
           "active %lu\n", fast, slow, fast_mask, l2, line, numa, groups, GetActiveProcessorCount(ALL_PROCESSOR_GROUPS));
}

static void check_cpu_sets(void)
{
    BYTE buf[16384], *p;
    ULONG len = 0;
    struct cpu_set *s;
    int bad = 0;
    get_cpu_sets_fn get = (void *)GetProcAddress(GetModuleHandleA("kernel32.dll"), "GetSystemCpuSetInformation");

    if (!get || !get(buf, sizeof(buf), &len, GetCurrentProcess(), 0)) { CHECK(0, "cpu sets %lu", GetLastError()); return; }
    for (p = buf; p + sizeof(*s) <= buf + len && ((struct cpu_set *)p)->Size; p += s->Size)
    {
        s = (void *)p;
        if (s->LogicalProcessorIndex < 64 && s->EfficiencyClass != cls[s->LogicalProcessorIndex]) bad++;
    }
    printf("topo cpusets %lu bytes, %d disagree with GLPI\n", len, bad);
    CHECK(!bad, "cpu sets disagree with GLPI on %d cpus", bad);
}

#if defined(__x86_64__) || defined(__i386__)
static void cpuid(unsigned leaf, unsigned sub, unsigned r[4])
{
    __asm__ volatile("cpuid" : "=a"(r[0]), "=b"(r[1]), "=c"(r[2]), "=d"(r[3]) : "a"(leaf), "c"(sub));
}

static void check_cpuid(BOOL on)
{
    unsigned r[4], max, hybrid, agree = 0, stable = 0, i;

    cpuid(0, 0, r);
    max = r[0];
    cpuid(7, 0, r);
    hybrid = r[3] >> 15 & 1;
    for (i = 0; i < 4000 && hybrid && max >= 0x1a; i++)
    {
        DWORD p0 = GetCurrentProcessorNumber(), p1;
        cpuid(0x1a, 0, r);
        p1 = GetCurrentProcessorNumber();
        if (p0 != p1 || p0 >= 64) continue;
        stable++;
        agree += (r[0] >> 24 == 0x40) == (cls[p0] != 0);
        if (i % 4 == 3) Sleep(0);
    }
    cpuid(4, 2, r);
    printf("cpuid max %#x hybrid %u, 0x1a agrees with EfficiencyClass in %u of %u samples, L2 here %u KiB shared by %u\n",
           max, hybrid, agree, stable, (((r[1] >> 22) + 1) * ((r[1] & 0xfff) + 1) * (r[2] + 1)) / 1024,
           (r[0] >> 14 & 0xfff) + 1);
    CHECK(hybrid == (unsigned)on, "CPUID hybrid bit %u", hybrid);
    if (on) CHECK(max >= 0x1a && stable && agree * 100 >= stable * 95, "leaf 0x1a: %u of %u", agree, stable);
}
#else
static void check_cpuid(BOOL on) { (void)on; printf("cpuid -: not an x86 side\n"); }
#endif

struct spin { LONG work, on_fast, total; volatile LONG *stop; };

static DWORD WINAPI spin_thread(void *arg)
{
    struct spin *s = arg;
    LONG n = 0;
    while (!*s->stop)
    {
        volatile int k;
        for (k = 0; k < 2000; k++) ;
        n++;
        if (!(n & 255))
        {
            DWORD c = GetCurrentProcessorNumber();
            s->total++;
            if (c < 64 && (fast_mask >> c & 1)) s->on_fast++;
            Sleep(0);  /* a wait: picks up a hint set by another thread meanwhile */
        }
    }
    s->work = n;
    return 0;
}

/* hint: 0 none, 1 E-core affinity, 2 EcoQoS, 3 P-core affinity; set by this (the creating) thread while the
 * workers are suspended, then half-way through again, as engines do */
static int run_case(const char *name, int hint, int prio)
{
    static struct spin s[128];
    HANDLE h[128];
    volatile LONG stop = 0;
    ULONG n = ncpu ? ncpu : 1, i;
    LONGLONG a = 0, b = 0, fa = 0, ta = 0;
    set_thread_info_fn set_info = (void *)GetProcAddress(GetModuleHandleA("kernel32.dll"), "SetThreadInformation");
    struct power_state eco = { THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
                               THREAD_POWER_THROTTLING_EXECUTION_SPEED };

    if (n > 64) n = 64;
    memset(s, 0, sizeof(s));
    for (i = 0; i < 2 * n; i++)
    {
        s[i].stop = &stop;
        h[i] = CreateThread(NULL, 0, spin_thread, &s[i], CREATE_SUSPENDED, NULL);
        if (i >= n) continue;  /* the second half: NORMAL, no hint */
        SetThreadPriority(h[i], prio);
        if (hint == 1 && slow_mask) SetThreadAffinityMask(h[i], slow_mask);
        if (hint == 3 && fast_mask) SetThreadAffinityMask(h[i], fast_mask);
        if (hint == 2 && set_info) set_info(h[i], ThreadPowerThrottling, &eco, sizeof(eco));
    }
    for (i = 0; i < 2 * n; i++) ResumeThread(h[i]);
    Sleep(1500);
    stop = 1;
    WaitForMultipleObjects(2 * n > 64 ? 64 : 2 * n, h, TRUE, 5000);
    if (2 * n > 64) WaitForMultipleObjects(2 * n - 64, h + 64, TRUE, 5000);
    for (i = 0; i < n; i++) { a += s[i].work; fa += s[i].on_fast; ta += s[i].total; b += s[n + i].work; }
    for (i = 0; i < 2 * n; i++) CloseHandle(h[i]);
    printf("thread %s: %lu threads, work %lld%% of NORMAL, %lld%% of samples on fast cores\n", name, n,
           b ? a * 100 / b : 0, ta ? fa * 100 / ta : 0);
    return b ? (int)(a * 100 / b) : 0;
}

int main(int argc, char **argv)
{
    BOOL on = argc > 1 && !strcmp(argv[1], "on");
    ULONG want_fast = argc > 2 ? strtoul(argv[2], NULL, 0) : 0, want_slow = argc > 3 ? strtoul(argv[3], NULL, 0) : 0;
    set_process_info_fn set_pinfo = (void *)GetProcAddress(GetModuleHandleA("kernel32.dll"), "SetProcessInformation");
    struct power_state off_state = { 1, THREAD_POWER_THROTTLING_EXECUTION_SPEED, 0 };
    DWORD_PTR pm, sm;
    int r;

    check = argc > 1 && strcmp(argv[1], "report");
    setvbuf(stdout, NULL, _IONBF, 0);
    read_topology();
    if (on)
    {
        ULONG f = 0, sl = 0, i;
        for (i = 0; i < ncpu; i++) { if (cls[i]) f++; else sl++; }
        CHECK(f == want_fast && sl == want_slow, "classes: %lu fast %lu slow, expected %lu %lu", f, sl, want_fast, want_slow);
    }
    else if (check)
    {
        ULONG i, any = 0;
        for (i = 0; i < ncpu; i++) any |= cls[i];
        CHECK(!any, "off: a core of class 1");
        if (want_fast) CHECK(ncpu == want_fast, "off: %lu cpus, expected %lu", ncpu, want_fast);
    }
    check_cpu_sets();
    check_cpuid(on);
    run_case("NORMAL", 0, THREAD_PRIORITY_NORMAL);
    r = run_case("HIGHEST", 0, THREAD_PRIORITY_HIGHEST);
    CHECK(r > 150, "HIGHEST %d%% of NORMAL", r);
    r = run_case("HIGHEST + E-core affinity set by the creator", 1, THREAD_PRIORITY_HIGHEST);
    CHECK(on ? r < 100 : r > 150, "E-core affinity from the creator: %d%%", r);
    r = run_case("HIGHEST + EcoQoS set by the creator", 2, THREAD_PRIORITY_HIGHEST);
    CHECK(on ? r < 100 : r > 150, "EcoQoS from the creator: %d%%", r);
    run_case("NORMAL + P-core affinity set by the creator", 3, THREAD_PRIORITY_NORMAL);
    /* process-wide hints: accepted (never an error), then undone */
    GetProcessAffinityMask(GetCurrentProcess(), &pm, &sm);
    CHECK(SetProcessAffinityMask(GetCurrentProcess(), slow_mask ? slow_mask : sm), "SetProcessAffinityMask %lu", GetLastError());
    CHECK(SetProcessAffinityMask(GetCurrentProcess(), sm), "SetProcessAffinityMask back %lu", GetLastError());
    if (set_pinfo) CHECK(set_pinfo(GetCurrentProcess(), ProcessPowerThrottling, &off_state, sizeof(off_state)),
                         "SetProcessInformation(ProcessPowerThrottling) %lu", GetLastError());
    printf(failures ? "FAILED\n" : "PASSED\n");
    return failures != 0;
}
