/* rtprobe: which registry values Wine's runtime-class activation reads, and where a 32-bit COM class's
 * key lives (controller-winrt-classes.md). Usage: rtprobe <label> [regwrite|coget <clsid>]. */
#include <windows.h>
#include <stdio.h>
#include <string.h>
typedef HRESULT (WINAPI *RoInit_t)(int);
typedef HRESULT (WINAPI *WCS_t)(const WCHAR *, UINT32, void **);
typedef HRESULT (WINAPI *RoGAF_t)(void *, const GUID *, void **);
typedef HRESULT (WINAPI *CoInit_t)(void *, DWORD);
typedef HRESULT (WINAPI *CoGCO_t)(const GUID *, DWORD, void *, const GUID *, void **);
typedef HRESULT (WINAPI *CLSIDFS_t)(const WCHAR *, GUID *);
static int marker(void) { return GetFileAttributesW(L"C:\\rtprobe.marker") != INVALID_FILE_ATTRIBUTES; }
int main(int argc, char **argv)
{
    static const WCHAR cls[] = L"Windows.Media.SpeechSynthesis.SpeechSynthesizer";
    static const GUID iid_unknown = {0, 0, 0, {0xc0, 0, 0, 0, 0, 0, 0, 0x46}};
    static const GUID iid_factory = {1, 0, 0, {0xc0, 0, 0, 0, 0, 0, 0, 0x46}};
    const char *label = argc > 1 ? argv[1] : "case";
    void *name = NULL, *factory = NULL;
    HRESULT hr;
    DeleteFileW(L"C:\\rtprobe.marker");
    if (argc > 3 && !strcmp(argv[2], "regwrite")) {
        char path[160], dll[MAX_PATH];
        HKEY k;
        LONG e;
        GetModuleFileNameA(NULL, dll, MAX_PATH);
        strcpy(strrchr(dll, '.'), ".dll");
        snprintf(path, sizeof(path), "Software\\Classes\\CLSID\\%s\\InprocServer32", argv[3]);
        e = RegCreateKeyExA(HKEY_LOCAL_MACHINE, path, 0, NULL, 0, KEY_SET_VALUE, NULL, &k, NULL);
        if (!e) {
            e = RegSetValueExA(k, NULL, 0, REG_SZ, (const BYTE *)dll, (DWORD)strlen(dll) + 1);
            if (!e) e = RegSetValueExA(k, "ThreadingModel", 0, REG_SZ, (const BYTE *)"Both", 5);
            RegCloseKey(k);
        }
        printf("%s regwrite=%ld\n", label, e);
        return 0;
    }
    if (argc > 3 && !strcmp(argv[2], "coget")) {
        HMODULE o = LoadLibraryW(L"ole32.dll");
        CoInit_t co_init = (CoInit_t)GetProcAddress(o, "CoInitializeEx");
        CoGCO_t gco = (CoGCO_t)GetProcAddress(o, "CoGetClassObject");
        CLSIDFS_t cfs = (CLSIDFS_t)GetProcAddress(o, "CLSIDFromString");
        WCHAR w[64];
        GUID g;
        if (!co_init || !gco || !cfs) { printf("%s ole32=missing\n", label); return 1; }
        MultiByteToWideChar(CP_ACP, 0, argv[3], -1, w, 64);
        co_init(NULL, 0);
        if (cfs(w, &g)) { printf("%s clsid=bad\n", label); return 1; }
        hr = gco(&g, CLSCTX_INPROC_SERVER, NULL, &iid_factory, &factory);
        printf("%s hr=%08lx dll_called=%d\n", label, (unsigned long)hr, marker());
        return 0;
    }
    {
        HMODULE c = LoadLibraryW(L"combase.dll");
        RoInit_t ro_init = (RoInit_t)GetProcAddress(c, "RoInitialize");
        WCS_t wcs = (WCS_t)GetProcAddress(c, "WindowsCreateString");
        RoGAF_t gaf = (RoGAF_t)GetProcAddress(c, "RoGetActivationFactory");
        if (!ro_init || !wcs || !gaf) { printf("%s combase=missing\n", label); return 1; }
        ro_init(1);
        wcs(cls, (UINT32)(sizeof(cls) / sizeof(WCHAR) - 1), &name);
        hr = gaf(name, &iid_unknown, &factory);
        printf("%s hr=%08lx dll_called=%d\n", label, (unsigned long)hr, marker());
    }
    return 0;
}
