/* COM registration probe (scripts/comreg-probe.py): which DLL serves a class
 * after the environment's registrations. A Rust front module (scripts/build-module.py's <m>.dll,
 * or vmmate-uianimation) forwards what it does not implement to Wine's own copy <m>_wine.dll; when
 * Wine's DllRegisterServer runs inside that copy it writes its own path as InprocServer32, and COM
 * then loads Wine's copy directly in every later process.
 *
 *   comregprobe <clsid> <module>
 *
 *   comregprobe register <dll>       LoadLibrary + DllRegisterServer in this process's face
 *                                    (an x64 installer's registration: regsvr32 is aarch64 or i386)
 *
 * Prints one line:
 *   comreg reg=<InprocServer32 value> hr=<CoCreateInstance> front=<0|1> wine=<0|1> vtbl=<file> loaded=<files>
 * front: the system <module>.dll is mapped (COM loaded the front); wine: <module>_wine.dll is
 * mapped; vtbl: the module holding the object's first vtable entry; loaded: every mapped module
 * whose file name contains <module>. Built for aarch64, x86-64 (ARM64EC) and i386: -municode -lole32 -luuid -lpsapi */
#include <windows.h>
#include <psapi.h>
#include <stdio.h>
#include <wchar.h>

static const wchar_t *base(const wchar_t *p)
{
    const wchar_t *s = wcsrchr(p, L'\\');
    return s ? s + 1 : p;
}

int wmain(int argc, wchar_t **argv)
{
    wchar_t key[128], val[MAX_PATH] = L"", front[96], wine[96], vt[MAX_PATH] = L"-";
    DWORD n = sizeof(val);
    CLSID clsid;
    IUnknown *obj = NULL;
    HRESULT hr;
    HMODULE mods[1024], h;
    DWORD need = 0;
    int is_front = 0, is_wine = 0;

    if (argc == 3 && !wcscmp(argv[1], L"register")) {
        HMODULE m = LoadLibraryW(argv[2]);
        HRESULT (WINAPI *reg)(void) = m ? (void *)GetProcAddress(m, "DllRegisterServer") : NULL;
        CoInitialize(NULL);
        printf("comreg register %ls hr=0x%08lx\n", argv[2], reg ? (unsigned long)reg() : 0xdeadUL);
        CoUninitialize();
        return 0;
    }
    if (argc < 3 || CLSIDFromString(argv[1], &clsid) != S_OK) {
        printf("comreg usage: comregprobe {clsid} module\n");
        return 2;
    }
    swprintf(key, 128, L"CLSID\\%ls\\InprocServer32", argv[1]);
    if (RegGetValueW(HKEY_CLASSES_ROOT, key, NULL, RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
                     NULL, val, &n) != ERROR_SUCCESS)
        wcscpy(val, L"(none)");
    swprintf(front, 96, L"%ls.dll", argv[2]);
    swprintf(wine, 96, L"%ls_wine.dll", argv[2]);
    CoInitialize(NULL);
    hr = CoCreateInstance(&clsid, NULL, CLSCTX_INPROC_SERVER, &IID_IUnknown, (void **)&obj);
    if (SUCCEEDED(hr) && obj &&
        GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                           (LPCWSTR)*(void **)*(void **)obj, &h)) {
        wchar_t p[MAX_PATH];
        if (GetModuleFileNameW(h, p, MAX_PATH)) wcscpy(vt, base(p));
    }
    printf("comreg reg=%ls hr=0x%08lx", val, (unsigned long)hr);
    if (K32EnumProcessModules(GetCurrentProcess(), mods, sizeof(mods), &need)) {
        wchar_t list[2048] = L"";
        for (DWORD i = 0; i < need / sizeof(HMODULE) && i < 1024; i++) {
            wchar_t p[MAX_PATH], low[MAX_PATH], m[96];
            if (!GetModuleFileNameW(mods[i], p, MAX_PATH)) continue;
            const wchar_t *b = base(p);
            wcsncpy(low, b, MAX_PATH - 1);
            low[MAX_PATH - 1] = 0;
            _wcslwr(low);
            wcsncpy(m, argv[2], 95);
            m[95] = 0;
            _wcslwr(m);
            if (!wcsstr(low, m)) continue;
            if (!_wcsicmp(b, front)) is_front = 1;
            if (!_wcsicmp(b, wine)) is_wine = 1;
            if (wcslen(list) + wcslen(b) + 2 < 2048) {
                if (list[0]) wcscat(list, L",");
                wcscat(list, b);
            }
        }
        printf(" front=%d wine=%d vtbl=%ls loaded=%ls\n", is_front, is_wine, vt, list[0] ? list : L"-");
    } else {
        printf(" front=? wine=? vtbl=%ls loaded=?\n", vt);
    }
    if (obj) obj->lpVtbl->Release(obj);
    CoUninitialize();
    return 0;
}
