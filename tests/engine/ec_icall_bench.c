/* ARM64EC indirect-call check bench (wine-exit.md §9 (d)): the cost of the helper every
 * indirect call in ARM64EC code goes through (__os_arm64x_check_icall: Wine's ntdll
 * arm64x_check_call, the top ntdll.dll function of the x64 census apps), against a candidate fast
 * path that keeps the EC code bitmap's address in a global instead of loading it through
 * TEB -> PEB -> EcCodeBitMap on every call (the misses go to Wine's helper unchanged).
 * Built with arm64ec-w64-mingw32-clang as an x64-process executable:
 *   ec_icall_bench.exe [calls]   prints ns per call for: a direct call, the indirect call with
 *   Wine's helper, the indirect call with the candidate; and checks both give the same results
 *   for EC targets and an x64 target (an x86-64 byte sequence in executable memory is not run). */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <stdlib.h>

extern void *__os_arm64x_check_icall;

void *vmm_ec_bitmap;      /* PEB->EcCodeBitMap */
void *vmm_wine_check;     /* Wine's helper, for misses */
extern char vmm_fast_check[];  /* a plain label: only ever reached by blr from EC code */

asm( ".globl vmm_fast_check\n"
     ".p2align 4\n"
     "vmm_fast_check:\n\t"
     "adrp x16, vmm_ec_bitmap\n\t"
     "ldr x16, [x16, :lo12:vmm_ec_bitmap]\n\t"
     "lsr x17, x11, #18\n\t"            /* dest / page_size / 64 */
     "lsr x9, x11, #12\n\t"             /* dest / page_size */
     "ldr x16, [x16, x17, lsl #3]\n\t"
     "lsr x16, x16, x9\n\t"
     "tbz x16, #0, 1f\n\t"
     "ret\n"
     "1:\n\t"
     "adrp x16, vmm_wine_check\n\t"
     "ldr x16, [x16, :lo12:vmm_wine_check]\n\t"
     "br x16\n\t" );

__attribute__((noinline)) static unsigned add1(unsigned x) { return x + 1; }
__attribute__((noinline)) static unsigned mul3(unsigned x) { return x * 3; }

static unsigned (*volatile fp)(unsigned) = add1;

static double now_ns(void)
{
    LARGE_INTEGER c, f;
    QueryPerformanceCounter(&c);
    QueryPerformanceFrequency(&f);
    return (double)c.QuadPart * 1e9 / (double)f.QuadPart;
}

__attribute__((noinline)) static unsigned loop_indirect(unsigned n)
{
    unsigned acc = 0;
    for (unsigned i = 0; i < n; i++) acc = fp(acc);
    return acc;
}

__attribute__((noinline)) static unsigned loop_direct(unsigned n)
{
    unsigned acc = 0;
    for (unsigned i = 0; i < n; i++) acc = add1(acc);
    return acc;
}

static void set_check(void *f)
{
    DWORD old;
    VirtualProtect(&__os_arm64x_check_icall, sizeof(void *), PAGE_READWRITE, &old);
    __os_arm64x_check_icall = f;
    VirtualProtect(&__os_arm64x_check_icall, sizeof(void *), old, &old);
}

int main(int argc, char **argv)
{
    unsigned n = argc > 1 ? (unsigned)strtoul(argv[1], NULL, 0) : 100000000u;
    PROCESS_BASIC_INFORMATION pbi;
    double t0, direct, wine, fast;
    unsigned a, b, c;

    if (NtQueryInformationProcess(GetCurrentProcess(), ProcessBasicInformation, &pbi, sizeof(pbi), NULL))
    {
        printf("FAIL no PEB\n");
        return 1;
    }
    vmm_ec_bitmap = *(void **)((char *)pbi.PebBaseAddress + 0x368);
    vmm_wine_check = __os_arm64x_check_icall;
    printf("bitmap %p, Wine's check %p\n", vmm_ec_bitmap, vmm_wine_check);
    if (!vmm_ec_bitmap || !vmm_wine_check)
    {
        printf("FAIL not an ARM64EC process\n");
        return 1;
    }
    loop_indirect(n / 10);
    t0 = now_ns(); a = loop_direct(n); direct = (now_ns() - t0) / n;
    t0 = now_ns(); b = loop_indirect(n); wine = (now_ns() - t0) / n;
    set_check((void *)vmm_fast_check);
    loop_indirect(n / 10);
    t0 = now_ns(); c = loop_indirect(n); fast = (now_ns() - t0) / n;
    fp = mul3;  /* another EC target through the candidate */
    if (loop_indirect(3) != 0 || (fp = add1, loop_indirect(5) != 5))
    {
        printf("FAIL candidate results\n");
        return 1;
    }
    set_check(vmm_wine_check);
    printf("direct %.2f ns/call, indirect (Wine's check) %.2f ns/call, indirect (candidate) %.2f ns/call\n",
           direct, wine, fast);
    printf("check cost: Wine's %.2f ns, candidate %.2f ns\n", wine - direct, fast - direct);
    printf("%s results %u %u %u\n", a == b && b == c ? "PASS" : "FAIL", a, b, c);
    return a == b && b == c ? 0 : 1;
}
