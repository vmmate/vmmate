/* ordload.exe <dll>: LoadLibraryA(dll) and one line saying whether it loaded and whether the module is our
 * native file (it exports vmmprobe_id) or another one (LIC4-SPEC). A console program: it opens no
 * window and suppresses the loader's error boxes. */
#include <windows.h>
#include <stdio.h>

int main(int argc, char **argv)
{
    const char *name = argc > 1 ? argv[1] : "vmmprobe.dll";
    char path[MAX_PATH];
    HMODULE pre, mod;

    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX | SEM_NOGPFAULTERRORBOX);
    pre = GetModuleHandleA(name);
    mod = LoadLibraryA(name);
    if (!mod)
    {
        printf("preloaded %d loaded 0 err %lu\n", pre != NULL, GetLastError());
        return 0;
    }
    path[0] = 0;
    GetModuleFileNameA(mod, path, sizeof(path));
    printf("preloaded %d loaded 1 ours %d path %s\n", pre != NULL, GetProcAddress(mod, "vmmprobe_id") != NULL, path);
    return 0;
}
