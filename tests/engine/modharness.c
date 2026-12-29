/* Module harness probe (scripts/module-harness.py): version.dll's answers for a set of
 * files, printed as text so a run on Wine's version.dll and runs on vmmate's (default, kill
 * switches, verify mode) can be compared line for line. Built for aarch64, x86-64 (an ARM64EC
 * process on a native engine) and i386 (WoW64). The last line names the Rust build that served
 * (vmmate_version_{arm64,ec,x86}.dll loaded) or "impl=wine". */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

/* the Ex functions are not in every mingw import library (i386): from the loaded module */
static DWORD (WINAPI *pSizeExW)(DWORD, const WCHAR *, DWORD *);
static BOOL (WINAPI *pInfoExW)(DWORD, const WCHAR *, DWORD, DWORD, void *);

static unsigned fnv(const unsigned char *p, size_t n)
{
    unsigned h = 2166136261u;
    while (n--) h = (h ^ *p++) * 16777619u;
    return h;
}

static void query(const char *tag, void *buf, const WCHAR *sub)
{
    void *p = (void *)0x1;
    UINT len = 0xdead;
    BOOL ok;
    SetLastError(0xbeef);
    ok = VerQueryValueW(buf, sub, &p, &len);
    printf("  %s %ls: ok=%d len=%u off=%ld err=%lu\n", tag, sub, ok, len,
           ok ? (long)((char *)p - (char *)buf) : -1L, GetLastError());
}

static void file(const WCHAR *name)
{
    DWORD h = 0x1234, size, size_ex, err;
    unsigned char *buf;
    WCHAR sub[128];
    void *p;
    UINT len;

    SetLastError(0xbeef);
    size = GetFileVersionInfoSizeW(name, &h);
    err = GetLastError();
    printf("%ls: size=%lu handle=%lu err=%lu\n", name, size, h, err);
    SetLastError(0xbeef);
    size_ex = pSizeExW(0, name, NULL);
    printf("  sizeEx(0)=%lu err=%lu\n", size_ex, GetLastError());
    if (!size) return;
    buf = calloc(1, size);
    SetLastError(0xbeef);
    printf("  info=%d err=%lu hash=%08x\n", GetFileVersionInfoW(name, 0, size, buf), GetLastError(), fnv(buf, size));
    /* a short buffer: only that much copied, no signature */
    memset(buf, 0x5a, size);
    printf("  info(64)=%d hash=%08x\n", pInfoExW(FILE_VER_GET_LOCALISED, name, 0, 64, buf), fnv(buf, size));
    memset(buf, 0, size);
    pInfoExW(0, name, 0, size, buf);
    query("q", buf, L"\\");
    query("q", buf, L"");
    query("q", buf, L"\\VarFileInfo\\Translation");
    query("q", buf, L"\\\\varfileinfo\\\\translation\\");
    query("q", buf, L"\\StringFileInfo");
    query("q", buf, L"\\Nope");
    if (VerQueryValueW(buf, L"\\VarFileInfo\\Translation", &p, &len) && len >= 4)
    {
        WORD *t = p;
        static const WCHAR *keys[] = {L"FileVersion", L"ProductName", L"CompanyName", L"FileDescription", L"Missing"};
        for (int i = 0; i < 5; i++)
        {
            swprintf(sub, 128, L"\\StringFileInfo\\%04x%04x\\%ls", t[0], t[1], keys[i]);
            query("s", buf, sub);
            if (VerQueryValueW(buf, sub, &p, &len)) printf("    = \"%ls\"\n", (WCHAR *)p);
        }
    }
    /* the ANSI side stays Wine's (forwarded) */
    {
        DWORD sa = GetFileVersionInfoSizeA("C:\\windows\\system32\\kernel32.dll", NULL);
        char *ba = calloc(1, sa ? sa : 1);
        char *pa;
        UINT la = 0;
        BOOL ok = sa && GetFileVersionInfoA("C:\\windows\\system32\\kernel32.dll", 0, sa, ba)
                  && VerQueryValueA(ba, "\\StringFileInfo\\040904b0\\FileVersion", (void **)&pa, &la);
        printf("  ansi: size=%lu ok=%d len=%u\n", sa, ok, la);
        free(ba);
    }
    free(buf);
}

int main(void)
{
    fprintf(stderr, "pid=%lu\n", (unsigned long)GetCurrentProcessId()); /* module-harness: this process's counters */
    WCHAR self[MAX_PATH];
    WCHAR lang[64];
    HMODULE v = GetModuleHandleW(L"version.dll");
    pSizeExW = (void *)GetProcAddress(v, "GetFileVersionInfoSizeExW");
    pInfoExW = (void *)GetProcAddress(v, "GetFileVersionInfoExW");
    if (!pSizeExW || !pInfoExW) { printf("no Ex exports\n"); return 1; }
    GetModuleFileNameW(NULL, self, MAX_PATH);
    file(L"C:\\windows\\system32\\kernel32.dll");
    file(L"C:\\windows\\system32\\notepad.exe");
    file(L"C:\\windows\\system32\\user32.dll");
    file(L"C:\\nope\\missing.dll");
    file(L"");
    file(self);
    /* Wine's own forward (kernel32.VerLanguageNameW) */
    printf("lang=%lu \"%ls\"\n", VerLanguageNameW(0x0409, lang, 64), lang);
    printf("impl=%s\n", GetModuleHandleW(L"vmmate_version_arm64.dll") ? "arm64"
                      : GetModuleHandleW(L"vmmate_version_ec.dll") ? "ec"
                      : GetModuleHandleW(L"vmmate_version_x86.dll") ? "x86" : "wine");
    fflush(stdout);
    return 0;
}
