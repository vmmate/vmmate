/* A native DLL for the override-order probe (LIC4-SPEC). Built twice: as vmmprobe.dll, a name no
 * engine has a builtin for, and as version.dll, a name it has one for. The export tells our file from a
 * builtin. */
#include <windows.h>

__declspec(dllexport) DWORD vmmprobe_id(void)
{
    return 0x564d4d50;
}

BOOL WINAPI DllMain(HINSTANCE inst, DWORD reason, LPVOID reserved)
{
    (void)inst;
    (void)reason;
    (void)reserved;
    return TRUE;
}
