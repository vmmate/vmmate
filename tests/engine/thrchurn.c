/* thrchurn: threads created suspended, named and resumed while other threads run (Godot's
 * winpthreads start pattern; emu-10). Workers call many small functions directly and through a
 * table, and check their sum; long-lived threads keep translating and running meanwhile.
 * Prints "thrchurn ok <threads>" or the first failure; a crash ends the process.
 *   thrchurn.exe [threads] [concurrent] */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

#define F(n) static __attribute__((noinline)) unsigned f##n(unsigned x) { return x * (n + 3) + (n ^ (x >> 3)); }
#define F10(n) F(n##0) F(n##1) F(n##2) F(n##3) F(n##4) F(n##5) F(n##6) F(n##7) F(n##8) F(n##9)
F10(1) F10(2) F10(3) F10(4) F10(5) F10(6) F10(7) F10(8) F10(9)
#define R(n) f##n,
#define R10(n) R(n##0) R(n##1) R(n##2) R(n##3) R(n##4) R(n##5) R(n##6) R(n##7) R(n##8) R(n##9)
static unsigned (*const table[])(unsigned) = { R10(1) R10(2) R10(3) R10(4) R10(5) R10(6) R10(7) R10(8) R10(9) };
#define NF (sizeof(table) / sizeof(table[0]))

typedef HRESULT (WINAPI *SetDesc)(HANDLE, PCWSTR);
static volatile LONG failures, stop;

struct job { unsigned seed, want; };

static unsigned work(unsigned seed)
{
    unsigned s = 0, x = seed;
    for (int i = 0; i < 2000; i++)
    {
        x = x * 1103515245u + 12345u;
        s += table[(x >> 8) % NF](s ^ i);
        if (i % 7 == 0) s += f15(s) + f42(i) + f77(s >> 1);
    }
    return s;
}

static DWORD WINAPI worker(void *p)
{
    struct job *j = p;
    unsigned got = work(j->seed);
    if (got != j->want)
    {
        InterlockedIncrement(&failures);
        printf("thrchurn: worker %u: sum %08x, want %08x\n", j->seed, got, j->want);
    }
    return 0;
}

static DWORD WINAPI spinner(void *p)
{
    unsigned seed = (unsigned)(ULONG_PTR)p, want = work(seed);
    while (!stop)
        if (work(seed) != want)
        {
            InterlockedIncrement(&failures);
            printf("thrchurn: spinner %u: wrong sum\n", seed);
            break;
        }
    return 0;
}

int main(int argc, char **argv)
{
    int total = argc > 1 ? atoi(argv[1]) : 600, conc = argc > 2 ? atoi(argv[2]) : 8;
    SetDesc setdesc = (SetDesc)GetProcAddress(GetModuleHandleA("kernelbase.dll"), "SetThreadDescription");
    struct job *jobs = calloc(total, sizeof(*jobs));
    HANDLE spin[4], *h = calloc(conc, sizeof(HANDLE));
    for (int k = 0; k < 4; k++) spin[k] = CreateThread(NULL, 0, spinner, (void *)(ULONG_PTR)(k + 1), 0, NULL);
    for (int i = 0; i < total; i += conc)
    {
        int n = total - i < conc ? total - i : conc;
        for (int k = 0; k < n; k++)
        {
            struct job *j = &jobs[i + k];
            j->seed = 1000 + i + k;
            j->want = work(j->seed);
            h[k] = CreateThread(NULL, 0, worker, j, CREATE_SUSPENDED, NULL);
            if (!h[k]) { printf("thrchurn: CreateThread failed %lu\n", GetLastError()); return 2; }
            if (setdesc) setdesc(h[k], L"thrchurn worker");
            ResumeThread(h[k]);
        }
        WaitForMultipleObjects(n, h, TRUE, INFINITE);
        for (int k = 0; k < n; k++) CloseHandle(h[k]);
    }
    stop = 1;
    WaitForMultipleObjects(4, spin, TRUE, INFINITE);
    if (failures) { printf("thrchurn: %ld failures\n", failures); return 1; }
    printf("thrchurn ok %d\n", total);
    return 0;
}
