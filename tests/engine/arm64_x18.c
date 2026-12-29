/* arm64_x18.exe: does a foreign Windows ARM64 binary see its TEB in x18 on native arm64 Wine for
 * macOS (docs/designs/arm64-wine.md, blocker "x18")? MSVC-built ARM64 code reads the TEB, the
 * last error, TLS and the PEB through x18 (NtCurrentTeb() == __getReg(18)). XNU zeroes x18 on
 * every return to user mode unless the process's main binary was linked for an SDK <= 11.0. This
 * probe compares x18 with the TEB ntdll reports (NtQueryInformationThread ThreadBasicInformation)
 * across sleeps and in a new thread.
 * Build like arm64_hello.c (engine/build-arm64.sh hello). */
#include <windows.h>

static HANDLE out;

static void put(const char *s)
{
    DWORD n, len = 0;
    while (s[len]) len++;
    WriteFile(out, s, len, &n, NULL);
}

static ULONG_PTR read_x18(void)
{
    ULONG_PTR v;
    __asm__ volatile("mov %0, x18" : "=r"(v));
    return v;
}

static int check(const char *what)
{
    typedef LONG (WINAPI *query_fn)(HANDLE, int, void *, ULONG, ULONG *);
    struct { LONG status; void *teb; ULONG_PTR pid, tid, affinity; LONG prio, base; } tbi;  /* THREAD_BASIC_INFORMATION */
    query_fn query = (query_fn)GetProcAddress(GetModuleHandleA("ntdll.dll"), "NtQueryInformationThread");
    ULONG_PTR teb, x18;
    int i, ok = 1;
    if (!query || query(GetCurrentThread(), 0 /* ThreadBasicInformation */, &tbi, sizeof(tbi), NULL))
    {
        put(what);
        put(": NtQueryInformationThread failed\n");
        return 0;
    }
    teb = (ULONG_PTR)tbi.teb;
    for (i = 0; i < 50; i++)
    {
        Sleep(1);
        x18 = read_x18();
        if (x18 != teb) ok = 0;
    }
    put(what);
    put(ok ? ": x18 == TEB\n" : ": x18 != TEB\n");
    return ok;
}

static DWORD WINAPI thread_proc(void *arg)
{
    return check("new thread");
}

void __cdecl entry(void)
{
    HANDLE t;
    DWORD code = 0;
    int ok;

    out = GetStdHandle(STD_OUTPUT_HANDLE);
    ok = check("main thread");
    t = CreateThread(NULL, 0, thread_proc, NULL, 0, NULL);
    WaitForSingleObject(t, INFINITE);
    GetExitCodeThread(t, &code);
    put(ok && code ? "arm64 x18: OK\n" : "arm64 x18: FAIL\n");
    ExitProcess(ok && code ? 0 : 1);
}
