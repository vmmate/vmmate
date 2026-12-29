/* corpusdll.c: a DLL with named exports, an ordinal-only export, a data export, an export
 * forwarder (see corpusdll.def), a TLS callback, DllMain, static functions only reachable
 * through an exported callback table, and a switch-heavy exported function. */
#include <windows.h>
#include <stdio.h>
#include "common.h"

volatile LONG corpus_dll_counter = 0;            /* data export */
const char corpus_dll_version[] = "corpus-dll 1"; /* data export */

static void NTAPI corpus_tls_callback(PVOID module, DWORD reason, PVOID reserved)
{
    (void)module;
    (void)reserved;
    if (reason == DLL_THREAD_ATTACH || reason == DLL_PROCESS_ATTACH)
        InterlockedIncrement(&corpus_dll_counter);
}

/* Registered in the mingw CRT's TLS callback array (between __xl_a and __xl_z); the
 * reference to _tls_used pulls in the CRT's TLS directory, which a DLL does not get otherwise. */
__attribute__((section(".CRT$XLB"), used)) PIMAGE_TLS_CALLBACK corpus_tls_callback_ptr = corpus_tls_callback;
extern const IMAGE_TLS_DIRECTORY _tls_used;
__attribute__((used)) const void *const corpus_tls_directory_ref = &_tls_used;

BOOL WINAPI DllMain(HINSTANCE inst, DWORD reason, LPVOID reserved)
{
    (void)inst;
    (void)reserved;
    if (reason == DLL_PROCESS_ATTACH)
        InterlockedAdd(&corpus_dll_counter, 100);
    return TRUE;
}

static int cb_square(int x) { return x * x; }
static int cb_cube(int x) { return x * x * x; }
static int cb_negate(int x) { return -x; }
static int cb_popcount(int x) { return __builtin_popcount((unsigned)x); }

typedef int (*corpus_cb)(int);
static const corpus_cb g_callbacks[] = { cb_square, cb_cube, cb_negate, cb_popcount };

__declspec(dllexport) corpus_cb corpus_get_callback(unsigned i)
{
    return i < sizeof g_callbacks / sizeof g_callbacks[0] ? g_callbacks[i] : NULL;
}

__declspec(dllexport) int corpus_add(int a, int b)
{
    return a + b;
}

NOINLINE static int helper_tail(int v, int k)
{
    return (v ^ k) * 31 + (int)corpus_dll_counter;
}

__declspec(dllexport) int corpus_tail(int v)
{
    return helper_tail(v + 1, 0x55);
}

__declspec(dllexport) int corpus_switch(int code)
{
    switch (code) {
    case 0: return ERROR_SUCCESS;
    case 1: return ERROR_INVALID_FUNCTION;
    case 2: return ERROR_FILE_NOT_FOUND;
    case 3: return ERROR_PATH_NOT_FOUND;
    case 4: return ERROR_TOO_MANY_OPEN_FILES;
    case 5: return ERROR_ACCESS_DENIED;
    case 6: return ERROR_INVALID_HANDLE;
    case 7: return ERROR_ARENA_TRASHED;
    case 8: return ERROR_NOT_ENOUGH_MEMORY;
    case 9: return ERROR_INVALID_BLOCK;
    case 10: return ERROR_BAD_ENVIRONMENT;
    case 11: return ERROR_BAD_FORMAT;
    case 12: return ERROR_INVALID_ACCESS;
    case 13: return ERROR_INVALID_DATA;
    default: return -1;
    }
}

NORETURN COLD static void dll_fatal(int code)
{
    RaiseException(0xE0000001u, EXCEPTION_NONCONTINUABLE, 0, NULL);
    ExitProcess((UINT)code);
}

__declspec(dllexport) int corpus_checked(int v)
{
    if (UNLIKELY(v < 0))
        dll_fatal(v);
    return v * 3;
}

__declspec(dllexport) int __stdcall corpus_stdcall(int a, int b, int c)
{
    return a * 100 + b * 10 + c;
}

/* Exported only by ordinal (NONAME in the .def file). */
int corpus_by_ordinal(int v)
{
    return v + 1000;
}

__declspec(dllexport) int corpus_format(char *out, int n, int v)
{
    return snprintf(out, (size_t)n, "v=%d c=%ld", v, (long)corpus_dll_counter);
}
