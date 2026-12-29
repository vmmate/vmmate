/* vmstress [seconds] [writers] [readers]: lock-free NtQueryVirtualMemory under concurrent map changes (patch 0275,
 * docs/designs/opt-launch-vm-seqlock.md). Writer threads loop VirtualAlloc / VirtualProtect /
 * VirtualFree on their own 64 KiB regions; reader threads loop VirtualQuery over a stable committed RW region (every
 * answer must be exactly its base, size, MEM_COMMIT, PAGE_READWRITE) and over the writers' regions (answers must be
 * self-consistent: the queried page inside [BaseAddress, BaseAddress + RegionSize), MEM_FREE with no allocation and
 * PAGE_NOACCESS, MEM_RESERVE with Protect 0, MEM_COMMIT of the writer's own allocation RW or RO). Prints one line
 * "vmstress: queries N writes N wrong N" and exits 1 on any wrong answer. Run with VMMATE_RUST_VM_STATS=1 to see the
 * nolock and seq-underflows counters, and with VMMATE_RUST_VM=verify for Wine's answer compared to Rust's. */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

#define MAXW 8
static volatile LONG stop;
static volatile LONG64 queries, writes, wrong;
static char *stable;
static SIZE_T stable_size = 256 * 1024;
static char *volatile slot[MAXW];

static DWORD WINAPI writer(void *p)
{
    int i = (int)(INT_PTR)p;
    DWORD old;
    while (!stop) {
        char *r = VirtualAlloc(NULL, 65536, MEM_RESERVE, PAGE_NOACCESS);
        if (!r) continue;
        slot[i] = r;
        VirtualAlloc(r, 16384, MEM_COMMIT, PAGE_READWRITE);
        r[0] = 1;
        VirtualProtect(r, 4096, PAGE_READONLY, &old);
        VirtualAlloc(r + 32768, 8192, MEM_COMMIT, PAGE_READWRITE);
        VirtualFree(r + 32768, 8192, MEM_DECOMMIT);
        slot[i] = NULL;
        VirtualFree(r, 0, MEM_RELEASE);
        InterlockedIncrement64(&writes);
    }
    return 0;
}

static DWORD WINAPI reader(void *p)
{
    MEMORY_BASIC_INFORMATION m;
    unsigned k = 0;
    (void)p;
    while (!stop) {
        SIZE_T off = (SIZE_T)(k++ % 64) * 4096;
        if (VirtualQuery(stable + off, &m, sizeof(m)) != sizeof(m) || m.BaseAddress != stable + off
            || m.AllocationBase != stable || m.RegionSize != stable_size - off || m.State != MEM_COMMIT
            || m.Protect != PAGE_READWRITE)
            InterlockedIncrement64(&wrong);
        char *r = slot[k % MAXW];
        char *q = r ? r + (k % 16) * 4096 : NULL;
        if (q && VirtualQuery(q, &m, sizeof(m)) == sizeof(m)) {
            char *b = m.BaseAddress;
            int bad = m.RegionSize == 0 || b > q || q >= b + m.RegionSize;
            if (m.State == MEM_FREE)
                bad |= m.AllocationBase != NULL || m.Protect != PAGE_NOACCESS;
            else if (m.State == MEM_RESERVE)
                bad |= m.Protect != 0;
            else if (m.State == MEM_COMMIT)
                bad |= m.AllocationBase == r && m.Protect != PAGE_READWRITE && m.Protect != PAGE_READONLY;
            else
                bad = 1;
            if (bad) InterlockedIncrement64(&wrong);
        }
        InterlockedIncrement64(&queries);
    }
    return 0;
}

int main(int argc, char **argv)
{
    int secs = argc > 1 ? atoi(argv[1]) : 10, nw = argc > 2 ? atoi(argv[2]) : 2, nr = argc > 3 ? atoi(argv[3]) : 2;
    HANDLE t[2 * MAXW];
    int n = 0, i;
    if (nw < 1 || nw > MAXW || nr < 1 || nr > MAXW || secs < 1) return 2;
    stable = VirtualAlloc(NULL, stable_size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    if (!stable) return 3;
    for (i = 0; i < nw; i++) t[n++] = CreateThread(NULL, 0, writer, (void *)(INT_PTR)i, 0, NULL);
    for (i = 0; i < nr; i++) t[n++] = CreateThread(NULL, 0, reader, NULL, 0, NULL);
    Sleep(secs * 1000);
    stop = 1;
    WaitForMultipleObjects(n, t, TRUE, 30000);
    printf("vmstress: queries %lld writes %lld wrong %lld\n", (long long)queries, (long long)writes, (long long)wrong);
    return wrong || !queries || !writes;
}
