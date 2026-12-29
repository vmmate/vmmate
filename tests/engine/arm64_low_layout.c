/* arm64_low_layout.exe: the low layout (patches-arm64/0006, arm64-wine.md section 10) seen from a
 * native ARM64 program. With the engine's loader signed with the cross-architecture entitlement,
 * KUSER_SHARED_DATA is readable at its real address 0x7ffe0000 (the same page as the moved copy
 * at 0x7f7ffe0000) and VirtualAlloc can place memory below 4 GB. Without the entitlement the
 * program says so and exits 2 (both are correct engine states; the probe reports which).
 * Built like arm64_hello (no CRT, kernel32 only; engine/build-arm64.sh hello).
 */
#include <windows.h>

static HANDLE out;

static void put(const char *s)
{
    DWORD n, len = 0;
    while (s[len]) len++;
    WriteFile(out, s, len, &n, NULL);
}

static void put_hex(const char *what, ULONG_PTR v)
{
    char buf[19] = "0x";
    int i;
    for (i = 0; i < 16; i++) buf[2 + i] = "0123456789abcdef"[(v >> (60 - 4 * i)) & 15];
    buf[18] = 0;
    put(what); put(buf); put("\n");
}

void entry(void)
{
    MEMORY_BASIC_INFORMATION mbi;
    void *low;

    out = GetStdHandle(STD_OUTPUT_HANDLE);
    if (!VirtualQuery((void *)0x7ffe0000, &mbi, sizeof(mbi)) || mbi.State != MEM_COMMIT)
    {
        put("low layout: off (KUSER_SHARED_DATA only at 0x7f7ffe0000: loader not entitled)\n");
        ExitProcess(2);
    }
    put_hex("tick at 0x7ffe0320:   ", *(volatile ULONG *)0x7ffe0320);
    put_hex("tick at 0x7f7ffe0320: ", *(volatile ULONG *)0x7f7ffe0320);
    /* the same page twice: the 64-bit tick count fields must agree */
    if (*(volatile ULONG64 *)0x7ffe0320 != *(volatile ULONG64 *)0x7f7ffe0320 &&
        *(volatile ULONG64 *)0x7ffe0320 + 1 != *(volatile ULONG64 *)0x7f7ffe0320)
    {
        put("low layout: the two KUSER_SHARED_DATA views differ\n");
        ExitProcess(1);
    }
    low = VirtualAlloc((void *)0x10000000, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    put_hex("VirtualAlloc at 0x10000000: ", (ULONG_PTR)low);
    if (low != (void *)0x10000000)
    {
        put("low layout: no memory below 4 GB\n");
        ExitProcess(1);
    }
    *(volatile int *)low = 42;
    put_hex("teb: ", (ULONG_PTR)NtCurrentTeb());
    put("low layout: OK\n");
    ExitProcess(0);
}
