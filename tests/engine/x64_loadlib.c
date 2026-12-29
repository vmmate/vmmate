/* x64_loadlib.exe + x64_dll.dll: an x86-64 program loading an x86-64 DLL (with its own C runtime
 * start-up and DllMain) at run time, calling into it, and unloading it; then calling ntdll's
 * NtWriteFile x64 export directly (its x64 system-call stub).
 * DLL mapping notifications invalidate translations while x64 code is live, and ntdll's x64
 * syscall stubs must reach the native system call.
 *
 * Build (crates/vmmate-xtajit/build.sh tests):
 *   x86_64-w64-mingw32-clang -O2 -shared -DX64_DLL -o x64_dll.dll x64_loadlib.c
 *   x86_64-w64-mingw32-clang -O2 -o x64_loadlib.exe x64_loadlib.c
 */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <string.h>

#ifdef X64_DLL

static int attached;
static char table[256];

BOOL WINAPI DllMain(HINSTANCE inst, DWORD reason, void *reserved)
{
    int i;
    if (reason == DLL_PROCESS_ATTACH)
    {
        for (i = 0; i < 256; i++) table[i] = (char)(i * 7);
        attached = 1;
    }
    return TRUE;
}

__declspec(dllexport) int __cdecl dll_sum(const char *s)
{
    int t = attached ? 1000 : 0;
    while (*s) t += table[(unsigned char)*s++];
    return t;
}

#else

typedef NTSTATUS (WINAPI *NtWriteFile_t)(HANDLE, HANDLE, void *, void *, IO_STATUS_BLOCK *, const void *,
                                          ULONG, LARGE_INTEGER *, ULONG *);

int main(void)
{
    int round, ok = 1;
    for (round = 0; round < 3; round++)
    {
        HMODULE h = LoadLibraryA("x64_dll.dll");
        int (__cdecl *sum)(const char *);
        if (!h) { printf("LoadLibrary failed %lu\n", GetLastError()); return 1; }
        sum = (void *)GetProcAddress(h, "dll_sum");
        printf("round %d: dll_sum = %d\n", round, sum ? sum("vmmate") : -1);
        ok &= sum && sum("vmmate") == 804;   /* 1000 (DllMain ran) + signed table bytes */
        FreeLibrary(h);
    }
    {
        NtWriteFile_t nt = (NtWriteFile_t)GetProcAddress(GetModuleHandleA("ntdll.dll"), "NtWriteFile");
        IO_STATUS_BLOCK io;
        static const char msg[] = "NtWriteFile from x64 code\n";
        NTSTATUS st = nt(GetStdHandle(STD_OUTPUT_HANDLE), NULL, NULL, NULL, &io, msg, sizeof(msg) - 1, NULL, NULL);
        printf("NtWriteFile status %#lx, wrote %lu\n", (unsigned long)st, (unsigned long)io.Information);
        ok &= st == 0;
    }
    printf("%s\n", ok ? "loadlib ok" : "loadlib FAILED");
    return ok ? 0 : 1;
}

#endif
