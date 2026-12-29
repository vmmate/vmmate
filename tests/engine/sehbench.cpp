// kernel-diet (complaint #9, docs/perf/perf-cliff.md): what a Windows program pays on the paths behind
// per-title CPU cliffs: SEH dispatch, repeated module, registry and file checks. Each line: ns per call.
// Build: {x86_64,aarch64,i686}-w64-mingw32-clang++ -O1 -static sehbench.cpp -o sehbenchX.exe
// Run: sehbench.exe [millis per case, default 200]
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <initializer_list>

static double freq;
static double now_ns() {
    LARGE_INTEGER c;
    QueryPerformanceCounter(&c);
    return (double)c.QuadPart * freq;
}

static int budget_ms = 200;
static const char *filter;  // argv[2]: only cases whose name contains it

template <typename F> static void run(const char *name, F f) {
    if (filter && !strstr(name, filter)) return;
    long long n = 0;
    double start = now_ns(), end = start + budget_ms * 1e6, t;
    do {
        for (int i = 0; i < 32; i++) f();
        n += 32;
        t = now_ns();
    } while (t < end);
    printf("%-34s %12.0f ns  (%lld)\n", name, (t - start) / n, n);
    fflush(stdout);
}

static volatile long sink;

static LONG CALLBACK veh_continue(EXCEPTION_POINTERS *e) {
    if (e->ExceptionRecord->ExceptionCode == 0xE0000001) return EXCEPTION_CONTINUE_EXECUTION;
    return EXCEPTION_CONTINUE_SEARCH;
}

#if defined(__x86_64__)
static LONG CALLBACK veh_fault(EXCEPTION_POINTERS *e) {
    if (e->ExceptionRecord->ExceptionCode == EXCEPTION_ACCESS_VIOLATION) {
        e->ContextRecord->Rip += 2;  // mov (%rax),%eax
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    return EXCEPTION_CONTINUE_SEARCH;
}
static void fault_once() {
    __asm__ volatile("xor %%eax,%%eax\n mov (%%rax),%%eax" : : : "rax", "memory");
}
#elif defined(__aarch64__)
static LONG CALLBACK veh_fault(EXCEPTION_POINTERS *e) {
    if (e->ExceptionRecord->ExceptionCode == EXCEPTION_ACCESS_VIOLATION) {
        e->ContextRecord->Pc += 4;
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    return EXCEPTION_CONTINUE_SEARCH;
}
static void fault_once() {
    __asm__ volatile("mov x9, xzr\n ldr x9, [x9]" : : : "x9", "memory");
}
#else
static LONG CALLBACK veh_fault(EXCEPTION_POINTERS *e) {
    if (e->ExceptionRecord->ExceptionCode == EXCEPTION_ACCESS_VIOLATION) {
        e->ContextRecord->Eip += 2;
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    return EXCEPTION_CONTINUE_SEARCH;
}
static void fault_once() {
    __asm__ volatile("xor %%eax,%%eax\n mov (%%eax),%%eax" : : : "eax", "memory");
}
#endif

__attribute__((noinline)) static void thrower(int depth) {
    if (depth == 0) throw 42;
    thrower(depth - 1);
    sink++;
}

int main(int argc, char **argv) {
    LARGE_INTEGER f;
    QueryPerformanceFrequency(&f);
    freq = 1e9 / (double)f.QuadPart;
    if (argc > 1) budget_ms = atoi(argv[1]);
    if (argc > 2) filter = argv[2];
    HMODULE k32 = GetModuleHandleA("kernel32.dll");

    void *h = AddVectoredExceptionHandler(1, veh_continue);
    run("RaiseException+VEH continue", [] { RaiseException(0xE0000001, 0, 0, NULL); });
    RemoveVectoredExceptionHandler(h);
    h = AddVectoredExceptionHandler(1, veh_fault);
    run("access violation+VEH continue", [] { fault_once(); });
    RemoveVectoredExceptionHandler(h);
    for (int depth : {0, 8, 32}) {
        char name[40];
        snprintf(name, sizeof(name), "C++ throw/catch depth %d", depth);
        run(name, [depth] {
            try {
                thrower(depth);
            } catch (int) {
                sink++;
            }
        });
    }
#if !defined(__i386__)
    DWORD64 base;
    void *pc = (void *)&main;
    run("RtlLookupFunctionEntry exe", [&] { sink += !!RtlLookupFunctionEntry((DWORD64)pc, &base, NULL); });
    pc = (void *)GetProcAddress(k32, "Sleep");
    run("RtlLookupFunctionEntry k32", [&] { sink += !!RtlLookupFunctionEntry((DWORD64)pc, &base, NULL); });
#endif
    run("GetModuleHandle hit", [] { sink += !!GetModuleHandleA("kernel32.dll"); });
    run("GetModuleHandle hit (full ext)", [] { sink += !!GetModuleHandleW(L"user32"); });
    run("GetModuleHandle miss", [] { sink += !!GetModuleHandleA("notloaded-xyz.dll"); });
    run("GetProcAddress hit", [k32] { sink += !!GetProcAddress(k32, "Sleep"); });
    run("GetProcAddress miss", [k32] { sink += !!GetProcAddress(k32, "NoSuchExportX"); });
    run("LoadLibrary loaded+FreeLibrary", [] {
        HMODULE m = LoadLibraryA("kernel32.dll");
        if (m) FreeLibrary(m);
    });
    run("LoadLibraryEx miss", [] { sink += !!LoadLibraryExA("notthere-xyz.dll", NULL, 0); });
    run("GetModuleFileName", [k32] {
        char b[300];
        sink += GetModuleFileNameA(k32, b, sizeof(b));
    });
    run("RegOpenKey+query+close HKLM", [] {
        HKEY k;
        char b[64];
        DWORD n = sizeof(b);
        if (!RegOpenKeyExA(HKEY_LOCAL_MACHINE, "Software\\Microsoft\\Windows NT\\CurrentVersion", 0, KEY_READ, &k)) {
            RegQueryValueExA(k, "ProductName", NULL, NULL, (BYTE *)b, &n);
            RegCloseKey(k);
        }
    });
    {
        static HKEY open_key;
        RegOpenKeyExA(HKEY_LOCAL_MACHINE, "Software\\Microsoft\\Windows NT\\CurrentVersion", 0, KEY_READ, &open_key);
        run("RegQueryValueEx open key", [] {
            char b[64];
            DWORD n = sizeof(b);
            RegQueryValueExA(open_key, "ProductName", NULL, NULL, (BYTE *)b, &n);
        });
        run("RegQueryValueExW open key", [] {
            WCHAR b[64];
            DWORD n = sizeof(b);
            RegQueryValueExW(open_key, L"ProductName", NULL, NULL, (BYTE *)b, &n);
        });
        RegCloseKey(open_key);
    }
    run("RegOpenKey+close HKLM", [] {
        HKEY k;
        if (!RegOpenKeyExA(HKEY_LOCAL_MACHINE, "Software\\Microsoft\\Windows NT\\CurrentVersion", 0, KEY_READ, &k))
            RegCloseKey(k);
    });
    run("RegOpenKey miss", [] {
        HKEY k;
        if (!RegOpenKeyExA(HKEY_CURRENT_USER, "Software\\NoSuchVendorX\\NoSuchAppX", 0, KEY_READ, &k)) RegCloseKey(k);
    });
    run("GetFileAttributes hit", [] { sink += GetFileAttributesA("C:\\windows\\system32\\kernel32.dll"); });
    run("GetFileAttributes miss", [] { sink += GetFileAttributesA("C:\\windows\\system32\\nothere-xyz.dll"); });
    run("SearchPath miss", [] {
        char b[300];
        sink += SearchPathA(NULL, "nothere-xyz.dll", NULL, sizeof(b), b, NULL);
    });
    run("TlsGetValue+GetLastError", [] { sink += (long)(size_t)TlsGetValue(1) + GetLastError(); });
    HANDLE self = GetCurrentThread();
    run("GetThreadPriority self", [self] { sink += GetThreadPriority(self); });
    run("SetThreadPriority self same", [self] { sink += SetThreadPriority(self, THREAD_PRIORITY_NORMAL); });
    run("SetEvent/Reset unnamed", [] {
        static HANDLE e = CreateEventA(NULL, TRUE, FALSE, NULL);
        SetEvent(e);
        ResetEvent(e);
    });
    printf("DONE\n");
    return 0;
}
