/* Engine probe (engine patch 0156, x64-start lane; docs/compat/games-steam.md finding 1): Steam's way of starting a game.
 * The parent creates a child process suspended (CREATE_SUSPENDED), reads its main thread's context
 * (GetThreadContext), writes it back (SetThreadContext) and resumes it; the child must run and exit 0.
 * On the native WoW64 engine an x64 game started this way died at its first instruction: the thread
 * resumed in x64 mode at RtlUserThreadStart's fast-forward sequence with RSP == StackBase, which writes
 * the home space above the stack.
 *
 * Modes, per child:
 *   plain   resume only (the control)
 *   rt      GetThreadContext + SetThreadContext of the parent's own CONTEXT, unchanged
 *   wow     Wow64GetThreadContext + Wow64SetThreadContext (i386 children)
 *   hijack  (x64 parent, x64 and ARM64EC children) as an injector does it: RIP moves to a stub in the child
 *           (`jmp [rip]` to the reported RIP), every other register stays, so the thread enters
 *           RtlUserThreadStart's x64 view in x64 mode on the stack it was reported with
 * The x64 parent also checks the shape of an x64 thread's reported start state: RSP is below StackBase
 * with room for the return address and the home space (RSP + 0x28 <= StackBase), RSP = 8 mod 16 (an x64
 * function entry), RIP = RtlUserThreadStart as GetProcAddress gives it. The same checks run on a
 * suspended thread of the parent's own process (selfthread), which must also start after a round trip
 * and a hijack.
 *
 * Usage: suspstart<side>.exe            the matrix for this parent's architecture
 *        suspstart<side>.exe child      a child: returns 0
 * Children are the sibling builds in the same directory: suspstart.exe (native arm64 on an arm64 engine),
 * suspstartx64.exe (x64), suspstartec.exe (ARM64EC; only ever a child), suspstart32.exe (i386, WoW64); a
 * missing one is skipped. Exit 0 when every case passed. Built for each PE side by scripts/engine-probes.py as suspstart. */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <stdarg.h>
#include <string.h>

#if defined(__x86_64__) && !defined(__arm64ec__)
#define PARENT "x64"
#elif defined(__aarch64__) && !defined(__arm64ec__)
#define PARENT "arm64"
#elif defined(__i386__)
#define PARENT "x86"
#else
#define PARENT "ec"
#endif

typedef NTSTATUS (WINAPI *NtQIT)(HANDLE, THREADINFOCLASS, void *, ULONG, ULONG *);

static int failures;
static const char *known;  /* set: a case with a known-open reason, reported but not counted */
static char dir[MAX_PATH];

static void report(int ok, const char *child, const char *mode, const char *fmt, ...)
{
    char buf[512];
    va_list ap;

    va_start(ap, fmt);
    vsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    if (known)
    {
        printf("%s parent=%s child=%s mode=%s: %s [known-open: %s]\n", ok ? "XPASS" : "XFAIL", PARENT, child, mode,
               buf, known);
        fflush(stdout);
        return;
    }
    failures += !ok;
    printf("%s  parent=%s child=%s mode=%s: %s\n", ok ? "PASS" : "FAIL", PARENT, child, mode, buf);
    fflush(stdout);
}

#ifdef _WIN64
/* The thread's TEB StackBase (the 64-bit TEB; 0 when it cannot be read). */
static ULONG64 stack_base(HANDLE process, HANDLE thread)
{
    struct { NTSTATUS ExitStatus; void *TebBaseAddress; CLIENT_ID ClientId; ULONG_PTR AffinityMask;
             LONG Priority, BasePriority; } tbi;
    NtQIT query = (NtQIT)GetProcAddress(GetModuleHandleA("ntdll.dll"), "NtQueryInformationThread");
    ULONG64 base = 0;
    SIZE_T got = 0;

    if (!query || query(thread, 0 /* ThreadBasicInformation */, &tbi, sizeof(tbi), NULL)) return 0;
    if (!ReadProcessMemory(process, (char *)tbi.TebBaseAddress + 8, &base, sizeof(base), &got)) return 0;
    return base;
}
#endif

#if defined(__x86_64__) && !defined(__arm64ec__)
/* The start state x64 code must see: below StackBase with the return address and home space, an x64
 * function entry, RtlUserThreadStart's x64 view. */
static int x64_shape_ok(const CONTEXT *c, ULONG64 base, char *why, size_t n)
{
    ULONG_PTR start = (ULONG_PTR)GetProcAddress(GetModuleHandleA("ntdll.dll"), "RtlUserThreadStart");

    if (c->Rip != start) { snprintf(why, n, "rip %llx is not RtlUserThreadStart %llx", c->Rip, (ULONG64)start); return 0; }
    if (!base) { snprintf(why, n, "no StackBase"); return 0; }
    if (c->Rsp + 0x28 > base) { snprintf(why, n, "rsp %llx leaves no home space below StackBase %llx", c->Rsp, base); return 0; }
    if ((c->Rsp & 15) != 8) { snprintf(why, n, "rsp %llx is not 8 mod 16", c->Rsp); return 0; }
    snprintf(why, n, "rip %llx rsp %llx (StackBase - %#llx) rcx %llx rdx %llx", c->Rip, c->Rsp, base - c->Rsp,
             c->Rcx, c->Rdx);
    return 1;
}

/* `jmp [rip+0]` to target, in the child's memory (an injector's trampoline). */
static ULONG_PTR make_stub(HANDLE process, ULONG64 target)
{
    unsigned char code[14] = { 0xff, 0x25, 0, 0, 0, 0 };
    void *p = VirtualAllocEx(process, NULL, 4096, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE);
    SIZE_T got = 0;

    if (!p) return 0;
    memcpy(code + 6, &target, 8);
    if (!WriteProcessMemory(process, p, code, sizeof(code), &got) || got != sizeof(code)) return 0;
    FlushInstructionCache(process, p, sizeof(code));
    return (ULONG_PTR)p;
}
#endif

/* Start one child the given way; returns its exit code (or a negative step that failed). */
static long run_child(const char *child, const char *mode, char *info, size_t n)
{
    char exe[MAX_PATH + 64], cmd[MAX_PATH * 2 + 64];
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    DWORD code = 0;
    long ret = 0;
    int shape_bad = 0;

    info[0] = 0;
    snprintf(exe, sizeof(exe), "%s\\%s", dir, child);
    snprintf(cmd, sizeof(cmd), "\"%s\" child", exe);
    if (!CreateProcessA(exe, cmd, NULL, NULL, FALSE, CREATE_SUSPENDED, NULL, NULL, &si, &pi))
    {
        snprintf(info, n, "CreateProcess error %lu", GetLastError());
        return -1;
    }
    if (!strcmp(mode, "rt") || !strcmp(mode, "hijack"))
    {
        CONTEXT c;
        memset(&c, 0, sizeof(c));
        c.ContextFlags = CONTEXT_FULL;
        if (!GetThreadContext(pi.hThread, &c)) { snprintf(info, n, "GetThreadContext error %lu", GetLastError()); ret = -2; goto done; }
#if defined(__x86_64__) && !defined(__arm64ec__)
        if (!strcmp(child, "suspstartx64.exe") || !strcmp(child, "suspstartec.exe"))
        {
            char why[200];
            shape_bad = !x64_shape_ok(&c, stack_base(pi.hProcess, pi.hThread), why, sizeof(why));
            snprintf(info, n, "%s%s; ", shape_bad ? "bad start state: " : "", why);
        }
        else snprintf(info, n, "rip %llx rsp %llx; ", c.Rip, c.Rsp);
        if (!strcmp(mode, "hijack"))
        {
            ULONG_PTR stub = make_stub(pi.hProcess, c.Rip);
            if (!stub) { snprintf(info + strlen(info), n - strlen(info), "stub error %lu", GetLastError()); ret = -3; goto done; }
            c.Rip = stub;
        }
#elif defined(__aarch64__)
        snprintf(info, n, "pc %llx sp %llx (StackBase - %#llx); ", c.Pc, c.Sp,
                 stack_base(pi.hProcess, pi.hThread) - c.Sp);
#elif defined(__i386__)
        snprintf(info, n, "eip %lx esp %lx; ", c.Eip, c.Esp);
#endif
        if (!SetThreadContext(pi.hThread, &c)) { snprintf(info + strlen(info), n - strlen(info), "SetThreadContext error %lu", GetLastError()); ret = -4; goto done; }
    }
#ifdef _WIN64
    else if (!strcmp(mode, "wow"))
    {
        WOW64_CONTEXT w;
        memset(&w, 0, sizeof(w));
        w.ContextFlags = WOW64_CONTEXT_FULL;
        if (!Wow64GetThreadContext(pi.hThread, &w)) { snprintf(info, n, "Wow64GetThreadContext error %lu", GetLastError()); ret = -2; goto done; }
        snprintf(info, n, "eip %lx esp %lx; ", w.Eip, w.Esp);
        if (!Wow64SetThreadContext(pi.hThread, &w)) { snprintf(info + strlen(info), n - strlen(info), "Wow64SetThreadContext error %lu", GetLastError()); ret = -4; goto done; }
    }
#endif
    ResumeThread(pi.hThread);
    if (WaitForSingleObject(pi.hProcess, 60000))
    {
        snprintf(info + strlen(info), n - strlen(info), "child did not exit in 60 s");
        ret = -5;
        goto done;
    }
    GetExitCodeProcess(pi.hProcess, &code);
    snprintf(info + strlen(info), n - strlen(info), "exit %#lx", code);
    ret = shape_bad ? -6 : (long)code;
done:
    if (ret < 0 && ret != -6) TerminateProcess(pi.hProcess, 99);
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    return ret;
}

static void child_case(const char *child, const char *mode)
{
    char exe[MAX_PATH + 64], info[600];
    long r;

    snprintf(exe, sizeof(exe), "%s\\%s", dir, child);
    if (GetFileAttributesA(exe) == INVALID_FILE_ATTRIBUTES)
    {
        printf("SKIP  parent=%s child=%s mode=%s: not built\n", PARENT, child, mode);
        return;
    }
    r = run_child(child, mode, info, sizeof(info));
    report(r == 0, child, mode, "%s", info);
}

#if defined(__x86_64__) && !defined(__arm64ec__)
static volatile LONG self_ran;

static DWORD WINAPI self_thread(void *arg)
{
    InterlockedIncrement(&self_ran);
    return 0;
}

/* A suspended thread of this process: the same start state, round trip and hijack. */
static void self_case(int hijack)
{
    const char *mode = hijack ? "selfthread-hijack" : "selfthread-rt";
    HANDLE t = CreateThread(NULL, 0, self_thread, NULL, CREATE_SUSPENDED, NULL);
    LONG before = self_ran;
    char why[200] = "";
    DWORD code = 99;
    CONTEXT c;
    int ok;

    if (!t) { report(0, "self", mode, "CreateThread error %lu", GetLastError()); return; }
    memset(&c, 0, sizeof(c));
    c.ContextFlags = CONTEXT_FULL;
    ok = GetThreadContext(t, &c) && x64_shape_ok(&c, stack_base(GetCurrentProcess(), t), why, sizeof(why));
    ULONG_PTR stub = 0;
    if (hijack && ok)
    {
        stub = make_stub(GetCurrentProcess(), c.Rip);
        if (stub) c.Rip = stub;
        else ok = 0;
    }
    if (!SetThreadContext(t, &c)) ok = 0;
    ResumeThread(t);
    if (WaitForSingleObject(t, 30000)) { TerminateThread(t, 99); ok = 0; stub = 0; /* may still run: keep its page */ }
    GetExitCodeThread(t, &code);
    CloseHandle(t);
    if (stub) VirtualFree((void *)stub, 0, MEM_RELEASE);
    ok = ok && code == 0 && self_ran == before + 1;
    report(ok, "self", mode, "%s; thread exit %lu", why, code);
}
#endif

int main(int argc, char **argv)
{
    char *slash;

    if (argc > 1 && !strcmp(argv[1], "child")) return 0;
    GetModuleFileNameA(NULL, dir, sizeof(dir));
    if ((slash = strrchr(dir, '\\'))) *slash = 0;

#if defined(__x86_64__) && !defined(__arm64ec__)
    static const char *const kids[] = { "suspstartx64.exe", "suspstartec.exe", "suspstart.exe", "suspstart32.exe" };
    for (int i = 0; i < 4; i++)
    {
        child_case(kids[i], "plain");
        child_case(kids[i], "rt");
    }
    child_case("suspstartx64.exe", "hijack");
    child_case("suspstartec.exe", "hijack");
    child_case("suspstart32.exe", "wow");
    self_case(0);
    self_case(1);
#elif defined(__aarch64__)
    static const char *const kids[] = { "suspstart.exe", "suspstartx64.exe", "suspstartec.exe", "suspstart32.exe" };
    for (int i = 0; i < 4; i++)
    {
        child_case(kids[i], "plain");
        child_case(kids[i], "rt");
    }
    /* Wow64Get/SetThreadContext from a native ARM64 parent (lane patch k6d 0003; Wine's aarch64 kernelbase
     * returned STATUS_NOT_IMPLEMENTED before) */
    child_case("suspstart32.exe", "wow");
#else
    child_case("suspstart32.exe", "plain");
    child_case("suspstart32.exe", "rt");
#endif
    printf("suspstart %s: %d failure(s)\n", PARENT, failures);
    return failures ? 1 : 0;
}
