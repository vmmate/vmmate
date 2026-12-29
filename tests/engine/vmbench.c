/* vmbench [rounds]: latency of the virtual memory calls (docs/designs/rust-vm.md section 9).
 * Prints one line per call, ns per call (best of 5 runs of `rounds` iterations):
 *   query-walk  NtQueryVirtualMemory(MemoryBasicInformation) stepping over every region of the
 *               address space (free, reserved, committed, images): regions per walk, ns per query
 *   query-hot   the same address queried repeatedly (a committed page inside a 64 KiB reservation)
 *   alloc-free  VirtualAlloc(MEM_RESERVE|MEM_COMMIT, 64 KiB) + VirtualFree(MEM_RELEASE)
 *   protect     VirtualProtect of one 4 KiB page RW -> RO -> RW (two calls)
 *   alloc-top   VirtualAlloc(MEM_TOP_DOWN, 64 KiB) + free (map_view's free-area search, top down)
 *   alloc-2g    NtAllocateVirtualMemory with zero_bits 0x7fffffff (below 2 GB) + free
 *   ww-cycle    a 64 KiB MEM_WRITE_WATCH region: write 4 bytes in each of its 16 pages, then
 *               GetWriteWatch(WRITE_WATCH_FLAG_RESET): checks 16 pages reported (exit 1 otherwise)
 * Run it with VMMATE_RUST_VM=0 and unset (A/B), on the Rosetta and the arm64 engines. */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

static double now_ns(void)
{
    static LARGE_INTEGER f;
    LARGE_INTEGER c;
    if (!f.QuadPart) QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&c);
    return (double)c.QuadPart * 1e9 / (double)f.QuadPart;
}

static int walk(void)
{
    MEMORY_BASIC_INFORMATION mbi;
    char *p = 0;
    int n = 0;
    while (VirtualQuery(p, &mbi, sizeof(mbi)) == sizeof(mbi))
    {
        n++;
        if ((char *)mbi.BaseAddress + mbi.RegionSize <= p) break;
        p = (char *)mbi.BaseAddress + mbi.RegionSize;
    }
    return n;
}

int main(int argc, char **argv)
{
    int rounds = argc > 1 ? atoi(argv[1]) : 2000, r, i, k, regions = 0, bad = 0;
    double best[7] = {1e30, 1e30, 1e30, 1e30, 1e30, 1e30, 1e30}, t;
    LONG (WINAPI *pNtAlloc)(HANDLE, void **, ULONG_PTR, SIZE_T *, ULONG, ULONG) =
        (void *)GetProcAddress(GetModuleHandleA("ntdll.dll"), "NtAllocateVirtualMemory");
    MEMORY_BASIC_INFORMATION mbi;
    char *res = VirtualAlloc(NULL, 0x10000, MEM_RESERVE, PAGE_NOACCESS);
    char *ww = VirtualAlloc(NULL, 0x10000, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE);
    DWORD old;

    VirtualAlloc(res + 0x2000, 0x1000, MEM_COMMIT, PAGE_READWRITE);
    for (k = 0; k < 5; k++)
    {
        int n = 0;
        t = now_ns();
        for (r = 0; r < rounds / 20 + 1; r++) n += regions = walk();
        t = (now_ns() - t) / n;
        if (t < best[0]) best[0] = t;

        t = now_ns();
        for (r = 0; r < rounds; r++) VirtualQuery(res + 0x2000, &mbi, sizeof(mbi));
        t = (now_ns() - t) / rounds;
        if (t < best[1]) best[1] = t;

        t = now_ns();
        for (r = 0; r < rounds; r++)
        {
            void *a = VirtualAlloc(NULL, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
            VirtualFree(a, 0, MEM_RELEASE);
        }
        t = (now_ns() - t) / rounds;
        if (t < best[2]) best[2] = t;

        t = now_ns();
        for (r = 0; r < rounds; r++)
        {
            VirtualProtect(res + 0x2000, 0x1000, PAGE_READONLY, &old);
            VirtualProtect(res + 0x2000, 0x1000, PAGE_READWRITE, &old);
        }
        t = (now_ns() - t) / rounds;
        if (t < best[3]) best[3] = t;

        t = now_ns();
        for (r = 0; r < rounds / 10 + 1; r++)
        {
            void *addrs[16];
            ULONG_PTR count = 16;
            ULONG gran;
            for (i = 0; i < 16; i++) *(volatile DWORD *)(ww + i * 0x1000 + 0x80) = r + i;
            if (GetWriteWatch(WRITE_WATCH_FLAG_RESET, ww, 0x10000, addrs, &count, &gran) || count != 16) bad++;
        }
        t = (now_ns() - t) / (rounds / 10 + 1);
        if (t < best[4]) best[4] = t;

        t = now_ns();
        for (r = 0; r < rounds; r++)
        {
            void *a = VirtualAlloc(NULL, 0x10000, MEM_RESERVE | MEM_COMMIT | MEM_TOP_DOWN, PAGE_READWRITE);
            if (!a) bad++;
            VirtualFree(a, 0, MEM_RELEASE);
        }
        t = (now_ns() - t) / rounds;
        if (t < best[5]) best[5] = t;

        t = now_ns();
        for (r = 0; r < rounds; r++)
        {
            void *a = NULL;
            SIZE_T sz = 0x10000;
            if (pNtAlloc(GetCurrentProcess(), &a, 0x7fffffff, &sz, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) ||
                (ULONG_PTR)a >= 0x80000000) bad++;
            VirtualFree(a, 0, MEM_RELEASE);
        }
        t = (now_ns() - t) / rounds;
        if (t < best[6]) best[6] = t;
    }
    printf("query-walk %d regions %.0f ns/query\n", regions, best[0]);
    printf("query-hot %.0f ns\n", best[1]);
    printf("alloc-free %.0f ns\n", best[2]);
    printf("protect %.0f ns\n", best[3]);
    printf("ww-cycle %.0f ns (16 pages)\n", best[4]);
    printf("alloc-top %.0f ns\n", best[5]);
    printf("alloc-2g %.0f ns%s\n", best[6], bad ? " (FAILURES: wrong write-watch count or allocation)" : "");
    return bad ? 1 : 0;
}
