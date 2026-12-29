/* spawn.exe: what a process created from Windows inherits (engine patch 0027, posix_spawn from
 * the intermediate child instead of a second fork; patches 0043/0045, no fork:
 * the creator posix_spawns the loader or hands the creation to a pre-started one).
 *
 *   spawn.exe <report> [denied-path] [child-sleep-ms] [parent-linger-ms] [spare-gap-ms]
 *       parent: creates two children of itself, one sharing the parent's console/stdio (no new
 *       session) and one DETACHED_PROCESS (a new session), with an inheritable file handle, an
 *       environment variable, a current directory, a pipe as stdout and a quoted command line;
 *       each child checks what it got and answers through the pipe, the inherited handle and
 *       its exit code. With a denied path (the sandbox must refuse it), the parent and both
 *       children must fail to open it while C:\windows\win.ini opens.
 *       Writes one line per check to <report>; exit 0 if every check passed. The parent stays
 *       parent-linger-ms after its children exited (the probe looks for zombies then). With
 *       spare-gap-ms, two throwaway children are created first and the parent waits that long
 *       before each child (time for a pre-started loader to be ready).
 *   spawn.exe child <tag> <handle> <dir> "<quoted arg>" [denied-path] [sleep-ms]
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int opens(const char *path)
{
    HANDLE h = CreateFileA(path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL);
    if (h == INVALID_HANDLE_VALUE) return 0;
    CloseHandle(h);
    return 1;
}

static int child(int argc, char **argv)
{
    char buf[MAX_PATH], line[512];
    HANDLE inh = (HANDLE)(ULONG_PTR)strtoull(argv[3], NULL, 16);
    DWORD n, bits = 0;
    int ok;

    /* 1: environment */
    if (GetEnvironmentVariableA("VMM_SPAWN_PROBE", buf, sizeof(buf)) && !strcmp(buf, "inherited value 42")) bits |= 1;
    /* 2: current directory */
    if (GetCurrentDirectoryA(sizeof(buf), buf) && !_stricmp(buf, argv[4])) bits |= 2;
    /* 4: command line argument with spaces and quotes survived */
    if (argc > 5 && !strcmp(argv[5], "a b \"c\" d")) bits |= 4;
    /* 8: the inherited handle works */
    snprintf(line, sizeof(line), "%s wrote through the inherited handle\r\n", argv[2]);
    if (WriteFile(inh, line, strlen(line), &n, NULL) && n == strlen(line)) bits |= 8;
    /* 16: sandbox: the denied path stays denied, a prefix file opens */
    ok = opens("C:\\windows\\win.ini");
    if (argc > 6 && strcmp(argv[6], "-")) ok = ok && !opens(argv[6]);
    if (ok) bits |= 16;
    snprintf(line, sizeof(line), "%s stdout bits %lu\n", argv[2], bits);
    WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), line, strlen(line), &n, NULL);
    if (argc > 7) Sleep(atoi(argv[7]));
    return 100 + bits;
}

int main(int argc, char **argv)
{
    static const char *tags[2] = { "shared", "detached" };
    SECURITY_ATTRIBUTES sa = { sizeof(sa), NULL, TRUE };
    HANDLE inh, rd, wr;
    FILE *out;
    char exe[MAX_PATH], cmd[2048], buf[4096], text[8192] = "";
    const char *denied;
    DWORD n, code, len = 0;
    int i, fails = 0;

    if (argc > 1 && !strcmp(argv[1], "child")) return child(argc, argv);
    if (argc < 2 || !(out = fopen(argv[1], "w"))) return 2;
    denied = argc > 2 ? argv[2] : "-";
    SetEnvironmentVariableA("VMM_SPAWN_PROBE", "inherited value 42");
    GetModuleFileNameA(NULL, exe, sizeof(exe));
    inh = CreateFileA("C:\\spawn-inherited.txt", GENERIC_WRITE, FILE_SHARE_READ, &sa, CREATE_ALWAYS, 0, NULL);
    if (!CreatePipe(&rd, &wr, &sa, 0) || inh == INVALID_HANDLE_VALUE) return 3;
    SetHandleInformation(rd, HANDLE_FLAG_INHERIT, 0);
    if (strcmp(denied, "-"))
    {
        int ok = opens("C:\\windows\\win.ini") && !opens(denied);
        fprintf(out, "parent sandbox %s\n", ok ? "ok" : "FAIL");
        fails += !ok;
    }
    /* two throwaway children: a creator asks for spares once it creates processes in a row */
    for (i = 0; argc > 5 && atoi(argv[5]) > 0 && i < 2; i++)
    {
        STARTUPINFOA si = { sizeof(si) };
        PROCESS_INFORMATION pi;
        snprintf(cmd, sizeof(cmd), "\"%s\" child warm 0 C:\\windows x - 0", exe);
        if (CreateProcessA(exe, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
        {
            WaitForSingleObject(pi.hProcess, INFINITE);
            CloseHandle(pi.hProcess);
            CloseHandle(pi.hThread);
        }
    }
    for (i = 0; i < 2; i++)
    {
        STARTUPINFOA si = { sizeof(si) };
        PROCESS_INFORMATION pi;
        if (argc > 5 && atoi(argv[5]) > 0) Sleep(atoi(argv[5]));
        si.dwFlags = STARTF_USESTDHANDLES;
        si.hStdInput = GetStdHandle(STD_INPUT_HANDLE);
        si.hStdOutput = wr;
        si.hStdError = wr;
        snprintf(cmd, sizeof(cmd), "\"%s\" child %s %llx C:\\windows \"a b \\\"c\\\" d\" \"%s\" %s", exe, tags[i],
                 (unsigned long long)(ULONG_PTR)inh, denied, argc > 3 ? argv[3] : "0");
        if (!CreateProcessA(exe, cmd, NULL, NULL, TRUE, i ? DETACHED_PROCESS : 0, NULL, "C:\\windows", &si, &pi))
        {
            fprintf(out, "%s CreateProcess FAIL %lu\n", tags[i], GetLastError());
            fails++;
            continue;
        }
        WaitForSingleObject(pi.hProcess, INFINITE);
        GetExitCodeProcess(pi.hProcess, &code);
        fprintf(out, "%s exit %lu (env %s, cwd %s, args %s, handle %s, sandbox %s)\n", tags[i], code,
                code >= 100 && (code - 100) & 1 ? "ok" : "FAIL", code >= 100 && (code - 100) & 2 ? "ok" : "FAIL",
                code >= 100 && (code - 100) & 4 ? "ok" : "FAIL", code >= 100 && (code - 100) & 8 ? "ok" : "FAIL",
                code >= 100 && (code - 100) & 16 ? "ok" : "FAIL");
        fails += code != 131;
        CloseHandle(pi.hProcess);
        CloseHandle(pi.hThread);
    }
    CloseHandle(wr);
    while (ReadFile(rd, buf, sizeof(buf) - 1, &n, NULL) && n && len + n < sizeof(text))
    {
        memcpy(text + len, buf, n);
        len += n;
    }
    text[len] = 0;
    fprintf(out, "pipe: %s", text);
    for (i = 0; i < 2; i++)
    {
        char want[64];
        snprintf(want, sizeof(want), "%s stdout bits 31", tags[i]);
        if (!strstr(text, want)) { fprintf(out, "%s stdout FAIL\n", tags[i]); fails++; }
    }
    CloseHandle(inh);
    fprintf(out, "result %s\n", fails ? "FAIL" : "ok");
    fclose(out);
    if (argc > 4) Sleep(atoi(argv[4]));
    return fails ? 1 : 0;
}
