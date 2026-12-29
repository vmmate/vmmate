/* An empty DLL built as "msys-2.0.dll" and "Qt6Core.dll": loading either turns on the engine's
 * "%gs = TEB" mode (patch 0006), without needing the real MSYS2 runtime. */
#include <windows.h>

BOOL WINAPI DllMain(HINSTANCE inst, DWORD reason, void *reserved) { return TRUE; }
