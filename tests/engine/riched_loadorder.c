/* excel-ribbon: which riched20 a program gets when it loads a native RICHED20.DLL by full path (argv[1]).
 * Office programs get their own (HKCU\Software\Wine\AppDefaults\<exe>\DllOverrides riched20=native,builtin,
 * written by the controller), every other program Wine's builtin (its default load order).
 * Prints "RICHED path=<loaded file> builtin=<0|1>" and RICHED PASS when argv[2] ("builtin" or "native")
 * matches, RICHED FAIL otherwise. Build: x86_64-w64-mingw32-clang -O2 -o riched_loadorder.exe riched_loadorder.c */
#include <windows.h>
#include <stdio.h>
#include <string.h>

int wmain(int argc, WCHAR **argv)
{
    HMODULE mod;
    WCHAR path[MAX_PATH];
    const IMAGE_DOS_HEADER *dos;
    int builtin;

    if (argc < 3)
    {
        printf("usage: riched_loadorder <full path of a native riched20.dll> builtin|native\n");
        return 2;
    }
    if (!(mod = LoadLibraryW(argv[1])))
    {
        printf("RICHED FAIL LoadLibrary error %lu\n", GetLastError());
        return 1;
    }
    GetModuleFileNameW(mod, path, MAX_PATH);
    /* Wine marks its builtin PE files with this string right after the DOS header */
    dos = (const IMAGE_DOS_HEADER *)mod;
    builtin = !memcmp((const char *)dos + sizeof(*dos), "Wine builtin DLL", 17);
    printf("RICHED path=%ls builtin=%d\n", path, builtin);
    if (builtin == !wcscmp(argv[2], L"builtin"))
    {
        printf("RICHED PASS\n");
        return 0;
    }
    printf("RICHED FAIL expected %ls\n", argv[2]);
    return 1;
}
