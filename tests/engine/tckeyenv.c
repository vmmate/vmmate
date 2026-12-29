/* tckeyenv: the x86 emulator's translation-cache secret (VMMATE_X86_TC_KEY, x86-emulator.md 10.16) is not in a
 * Windows program's environment (engine lane patch x86tso2: ntdll's is_ignored_env_var). Prints "key absent" or
 * "key present", whether the whole environment block holds the value given as argv[1] anywhere, and the control
 * variable VMMATE_PROBE_CTRL (which must arrive: the probe's environment did reach the program). Exit 0 always
 * (engine-probes.py decides). */
#include <windows.h>
#include <stdio.h>
#include <string.h>

int main(int argc, char **argv)
{
    char buf[256];
    DWORD n = GetEnvironmentVariableA("VMMATE_X86_TC_KEY", buf, sizeof(buf));
    char *block = GetEnvironmentStringsA(), *p;
    int found = 0;

    printf("key %s\n", n || GetLastError() != ERROR_ENVVAR_NOT_FOUND ? "present" : "absent");
    if (block && argc > 1)
        for (p = block; *p; p += strlen(p) + 1)
            if (strstr(p, argv[1]) || !_strnicmp(p, "VMMATE_X86_TC_KEY=", 18)) found = 1;
    printf("block %s\n", found ? "holds it" : "clean");
    if (block) FreeEnvironmentStringsA(block);
    n = GetEnvironmentVariableA("VMMATE_PROBE_CTRL", buf, sizeof(buf));
    printf("ctrl %s\n", n && n < sizeof(buf) ? buf : "-");
    printf("tckeyenv done\n");
    return 0;
}
