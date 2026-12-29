/* What installers ask the system (engine patches 0189-0191 and 0193):
 *  1. IsWow64Process2's native machine; with VMMATE_HOST_MACHINE=x64 in the environment, x86 and x64
 *     code on an ARM64 system read AMD64 (Inno Setup's exact "x64" rule), native ARM64 code still ARM64,
 *     and an x64 system is unchanged;
 *  2. SHGetKnownFolderPath(FOLDERID_UserProgramFilesCommon) is <LocalAppData>\Programs\Common (Inno
 *     Setup's {autocf} in a per-user install);
 *  3. powershell.exe answers "is a program running?" queries (electron-builder's Win32_Process
 *     Path.StartsWith probe, Get-Process -Name) from the real process list, and exits 0 for any other
 *     command (installers that check the result of side work must not abort) and without one;
 *  4. IPropertySystem::EnumeratePropertyDescriptions gives an empty list and PSGetPropertyKeyFromName knows
 *     the shell's common names (TreeSize Free's start).
 * Prints one line per check and "instsetup ok" (exit 0) when all pass; exit 1 otherwise.
 * Build: x86_64-w64-mingw32-gcc -O1 instsetup.c -lshell32 -lole32 -lpropsys (also i686 and aarch64). */
#define COBJMACROS
#include <windows.h>
#include <shlobj.h>
#include <propsys.h>
#include <stdio.h>
#include <wchar.h>

#ifndef IMAGE_FILE_MACHINE_ARM64
#define IMAGE_FILE_MACHINE_ARM64 0xaa64
#endif

/* {BCBD3057-CA5C-4622-B42D-BC56DB0AE516} */
static const GUID user_program_files_common =
    {0xbcbd3057, 0xca5c, 0x4622, {0xb4, 0x2d, 0xbc, 0x56, 0xdb, 0x0a, 0xe5, 0x16}};

/* {CA724E8A-C3E6-442B-88A4-6FB0DB8035A3}, {1F9FC1D0-C39B-4B26-817F-011967D3440E} */
static const GUID iid_property_system =
    {0xca724e8a, 0xc3e6, 0x442b, {0x88, 0xa4, 0x6f, 0xb0, 0xdb, 0x80, 0x35, 0xa3}};
static const GUID iid_property_description_list =
    {0x1f9fc1d0, 0xc39b, 0x4b26, {0x81, 0x7f, 0x01, 0x19, 0x67, 0xd3, 0x44, 0x0e}};

static int failures;

static void check(int ok, const char *what)
{
    printf("%s  %s\n", ok ? "PASS" : "FAIL", what);
    failures += !ok;
}

static USHORT native_machine(void)
{
    BOOL (WINAPI *p)(HANDLE, USHORT *, USHORT *) =
        (void *)GetProcAddress(GetModuleHandleA("kernel32.dll"), "IsWow64Process2");
    USHORT process = 0, native = 0;
    if (!p || !p(GetCurrentProcess(), &process, &native)) return 0;
    return native;
}

static DWORD run(const wchar_t *cmdline)
{
    STARTUPINFOW si = {sizeof(si)};
    PROCESS_INFORMATION pi;
    wchar_t buf[2048];
    DWORD code = 0xffffffff;

    wcscpy(buf, cmdline);
    if (!CreateProcessW(NULL, buf, NULL, NULL, FALSE, CREATE_NO_WINDOW, NULL, NULL, &si, &pi)) return code;
    if (WaitForSingleObject(pi.hProcess, 60000) == WAIT_OBJECT_0) GetExitCodeProcess(pi.hProcess, &code);
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    return code;
}

int main(void)
{
    char line[256];
    USHORT before, after;
    wchar_t *path = NULL, local[MAX_PATH], want[MAX_PATH + 32], ps[MAX_PATH + 64];
    HRESULT hr;
    DWORD code;

    /* 1. the host machine an installer reads */
    SetEnvironmentVariableA("VMMATE_HOST_MACHINE", NULL);
    before = native_machine();
    SetEnvironmentVariableA("VMMATE_HOST_MACHINE", "x64");
    after = native_machine();
    SetEnvironmentVariableA("VMMATE_HOST_MACHINE", NULL);
#if defined(__aarch64__) && !defined(__arm64ec__)
    snprintf(line, sizeof(line), "native ARM64 code keeps its machine with VMMATE_HOST_MACHINE=x64 (%04x -> %04x)", before, after);
    check(after == before, line);
#else
    if (before == IMAGE_FILE_MACHINE_ARM64)
        snprintf(line, sizeof(line), "x86/x64 code on ARM64 reads AMD64 with VMMATE_HOST_MACHINE=x64 (%04x -> %04x)", before, after);
    else
        snprintf(line, sizeof(line), "an x64 host is unchanged by VMMATE_HOST_MACHINE (%04x -> %04x)", before, after);
    check(before && after == (before == IMAGE_FILE_MACHINE_ARM64 ? IMAGE_FILE_MACHINE_AMD64 : before), line);
#endif
    check(native_machine() == before, "without the variable the native answer is back");

    /* 2. FOLDERID_UserProgramFilesCommon */
    /* the folder need not exist yet (Inno Setup asks with KF_FLAG_CREATE) */
    hr = SHGetKnownFolderPath(&user_program_files_common, KF_FLAG_DONT_VERIFY, NULL, &path);
    GetEnvironmentVariableW(L"LOCALAPPDATA", local, MAX_PATH);
    swprintf(want, MAX_PATH + 32, L"%ls\\Programs\\Common", local);
    snprintf(line, sizeof(line), "UserProgramFilesCommon: hr %08lx, %ls", hr, path ? path : L"(none)");
    check(SUCCEEDED(hr) && path && !_wcsicmp(path, want), line);
    CoTaskMemFree(path);

    /* 3. the powershell.exe stub */
    GetSystemDirectoryW(ps, MAX_PATH);
    wcscat(ps, L"\\WindowsPowerShell\\v1.0\\powershell.exe");
    {
        /* electron-builder's CHECK_APP_RUNNING (allowOnlyOneInstallerInstance.nsh) */
        static const wchar_t running[] = L"\"%ls\" -NoProfile -NonInteractive -Command \"if ((Get-CimInstance "
            L"-ClassName Win32_Process | ? {$_.Path -and $_.Path.StartsWith('%ls', 'CurrentCultureIgnoreCase')}).Count "
            L"-gt 0) { exit 0 } else { exit 1 }\"";
        wchar_t cmd[2048], self[MAX_PATH], dir[MAX_PATH], *slash, *dot;

        GetModuleFileNameW(NULL, self, MAX_PATH);
        wcscpy(dir, self);
        if ((slash = wcsrchr(dir, '\\'))) slash[1] = 0;
        swprintf(cmd, 2048, running, ps, L"C:\\vmmate-nowhere\\app\\");
        code = run(cmd);
        snprintf(line, sizeof(line), "powershell: no process under a folder: \"not running\" (exit 1, got %lu)", code);
        check(code == 1, line);
        swprintf(cmd, 2048, running, ps, dir);
        code = run(cmd);
        snprintf(line, sizeof(line), "powershell: this probe runs under %ls: \"running\" (exit 0, got %lu)", dir, code);
        check(code == 0, line);
        swprintf(cmd, 2048, L"\"%ls\" -NoProfile -Command Get-Process -Name vmmate-nosuchprocess -ErrorAction SilentlyContinue", ps);
        code = run(cmd);
        snprintf(line, sizeof(line), "powershell: Get-Process of a name nothing runs as fails (exit 1, got %lu)", code);
        check(code == 1, line);
        slash = wcsrchr(self, '\\');
        if ((dot = wcsrchr(slash ? slash : self, '.'))) *dot = 0;
        swprintf(cmd, 2048, L"\"%ls\" -NoProfile -Command \"Get-Process '%ls'\"", ps, slash ? slash + 1 : self);
        code = run(cmd);
        snprintf(line, sizeof(line), "powershell: Get-Process of this probe's name succeeds (exit 0, got %lu)", code);
        check(code == 0, line);
        {
            static const wchar_t *const zero[] = {
                L"Get-Process vmmate-nosuchprocess -ErrorAction SilentlyContinue | Stop-Process -Force",
                L"Get-Process -Id 123",
                L"Get-Process | Where-Object { $_.Name -eq 'vmmate-nosuchprocess' }",
            };
            int k;
            for (k = 0; k < 3; k++)
            {
                swprintf(cmd, 2048, L"\"%ls\" -NoProfile -Command \"%ls\"", ps, zero[k]);
                code = run(cmd);
                snprintf(line, sizeof(line), "powershell: %ls exits 0 (got %lu)", zero[k], code);
                check(code == 0, line);
            }
        }
        swprintf(cmd, 2048, L"\"%ls\" -NoProfile -ExecutionPolicy Bypass -C \"Add-MpPreference -ExclusionPath 'C:\\x'; if ($?) { exit 0 } else { exit 1 }\"", ps);
        code = run(cmd);
        snprintf(line, sizeof(line), "powershell: any other command exits 0 (got %lu)", code);
        check(code == 0, line);
        swprintf(cmd, 2048, L"\"%ls\" -NoLogo -NonInteractive", ps);
        code = run(cmd);
        snprintf(line, sizeof(line), "powershell without a command exits 0 (got %lu)", code);
        check(code == 0, line);
    }

    /* 4. propsys: the property descriptions the system knows (none registered) */
    {
        IPropertySystem *sys = NULL;
        IPropertyDescriptionList *list = NULL;
        UINT count = 99;

        CoInitializeEx(NULL, COINIT_APARTMENTTHREADED);
        hr = PSGetPropertySystem(&iid_property_system, (void **)&sys);
        if (SUCCEEDED(hr))
            hr = IPropertySystem_EnumeratePropertyDescriptions(sys, PDEF_ALL, &iid_property_description_list, (void **)&list);
        if (SUCCEEDED(hr)) hr = IPropertyDescriptionList_GetCount(list, &count);
        snprintf(line, sizeof(line), "EnumeratePropertyDescriptions(PDEF_ALL): hr %08lx, %u descriptions", hr, count);
        check(SUCCEEDED(hr) && count == 0, line);
        {
            PROPERTYKEY key = {{0}};
            HRESULT hr2 = PSGetPropertyKeyFromName(L"System.Image.Compression", &key);
            snprintf(line, sizeof(line), "PSGetPropertyKeyFromName(System.Image.Compression): hr %08lx, pid %lu", hr2, key.pid);
            check(SUCCEEDED(hr2) && key.pid == 259, line);
        }
        if (list) IPropertyDescriptionList_Release(list);
        if (sys) IPropertySystem_Release(sys);
        CoUninitialize();
    }

    if (!failures) printf("instsetup ok\n");
    return failures ? 1 : 0;
}
