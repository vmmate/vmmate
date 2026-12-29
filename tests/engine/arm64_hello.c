/* arm64_hello.exe: the first native arm64 Windows program on native arm64 Wine for macOS
 * (lane A, docs/designs/arm64-wine.md). Built for aarch64-windows with clang + lld-link and no
 * C runtime (kernel32 only), so it is an ordinary Windows ARM64 binary: it never reads x18
 * itself. Prints what the process sees: the machine, a tick count (KUSER_SHARED_DATA), the
 * TEB (through kernel32/ntdll, which on macOS take it from TSD slot 6), a heap allocation and
 * a thread round trip.
 *
 * Build (engine/build-arm64.sh hello <work-dir> does this):
 *   clang --target=aarch64-windows -O2 -nostdlib -fuse-ld=lld -Wl,-entry:entry \
 *     -Wl,-subsystem:console -o arm64_hello.exe arm64_hello.c <build>/dlls/kernel32/libkernel32.a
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

static DWORD WINAPI thread_proc(void *arg)
{
    *(DWORD *)arg = GetCurrentThreadId();
    return 42;
}

void __cdecl entry(void)
{
    SYSTEM_INFO si;
    DWORD tid = 0, code = 0;
    HANDLE thread;
    void *p;

    out = GetStdHandle(STD_OUTPUT_HANDLE);
    put("hello from a native arm64 Windows program\n");
    GetNativeSystemInfo(&si);
    put_hex("processor architecture: ", si.wProcessorArchitecture);   /* 12 = ARM64 */
    put_hex("page size: ", si.dwPageSize);
    put_hex("allocation granularity: ", si.dwAllocationGranularity);
    put_hex("tick count: ", GetTickCount());
    put_hex("pid: ", GetCurrentProcessId());
    p = HeapAlloc(GetProcessHeap(), 0, 100);
    put_hex("heap block: ", (ULONG_PTR)p);
    HeapFree(GetProcessHeap(), 0, p);
    thread = CreateThread(NULL, 0, thread_proc, &tid, 0, NULL);
    WaitForSingleObject(thread, INFINITE);
    GetExitCodeThread(thread, &code);
    put_hex("thread id: ", tid);
    put_hex("thread exit code: ", code);
    put(code == 42 && tid ? "arm64 hello: OK\n" : "arm64 hello: FAIL\n");
    ExitProcess(code == 42 && tid ? 0 : 1);
}
