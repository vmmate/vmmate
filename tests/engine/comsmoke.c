/* comsmoke [client|server|relaunch|stub] [count]: out-of-process COM activation (patch 0276,
 * docs/designs/opt-launch-com-regevent.md). "client" registers this exe as the
 * LocalServer32 of a test class under HKLM\Software\Classes (Wine's HKCR has no per-user classes), activates it `count` times with CLSCTX_LOCAL_SERVER (the server exits
 * after each release), and prints the median and worst activation in ms. "relaunch" registers "comsmoke.exe stub",
 * which starts "comsmoke.exe server" and exits at once (a self-relaunching LocalServer32): with the registration-event
 * wait on that activation fails (documented), and with VMMATE_COM_REGEVENT=0 it fails too: Wine, 0208 and Windows
 * all end the wait when the process they started exits in its first second. COM starts a LocalServer32 with " -Embedding" appended, so the server reads its idle limit only from a
 * numeric argument (OPT-T1b: atoi("-Embedding") = 0 made every server revoke its class at once, and every activation
 * failed with E_NOINTERFACE). Client and server use the multithreaded apartment, so no window or message pump is
 * needed under the null display. The stub's server idles only 3 s (a failed activation leaves no live class for the next one), and relaunch
 * mode waits 4 s between activations. client exits 0 when every activation succeeded; relaunch prints its count and
 * exits 0 (t1.sh judges it per switch). The key is deleted at the end. */
#define COBJMACROS
#include <windows.h>
#include <objbase.h>
#include <stdio.h>
#include <stdlib.h>

static const CLSID clsid = {0x6d1f8a3e, 0x2c4b, 0x4f0e, {0x9a, 0x51, 0x99, 0x4e, 0x03, 0x7c, 0xa2, 0x11}};
static HANDLE done;
static LONG objs;

static HRESULT WINAPI obj_qi(IUnknown *u, REFIID r, void **o)
{
    if (IsEqualIID(r, &IID_IUnknown)) { *o = u; IUnknown_AddRef(u); return S_OK; }
    *o = NULL;
    return E_NOINTERFACE;
}
static ULONG WINAPI obj_addref(IUnknown *u) { (void)u; return InterlockedIncrement(&objs); }
static ULONG WINAPI obj_release(IUnknown *u)
{
    LONG n = InterlockedDecrement(&objs);
    (void)u;
    if (!n) SetEvent(done);
    return n;
}
static IUnknownVtbl obj_vtbl = {obj_qi, obj_addref, obj_release};
static IUnknown obj = {&obj_vtbl};

static HRESULT WINAPI cf_qi(IClassFactory *f, REFIID r, void **o)
{
    if (IsEqualIID(r, &IID_IUnknown) || IsEqualIID(r, &IID_IClassFactory)) { *o = f; return S_OK; }
    *o = NULL;
    return E_NOINTERFACE;
}
static ULONG WINAPI cf_addref(IClassFactory *f) { (void)f; return 2; }
static ULONG WINAPI cf_release(IClassFactory *f) { (void)f; return 1; }
static HRESULT WINAPI cf_create(IClassFactory *f, IUnknown *outer, REFIID r, void **o)
{
    (void)f;
    if (outer) return CLASS_E_NOAGGREGATION;
    return obj_qi(&obj, r, o);
}
static HRESULT WINAPI cf_lock(IClassFactory *f, BOOL l) { (void)f; (void)l; return S_OK; }
static IClassFactoryVtbl cf_vtbl = {cf_qi, cf_addref, cf_release, cf_create, cf_lock};
static IClassFactory cf = {&cf_vtbl};

static int server(DWORD idle_ms)
{
    DWORD cookie;
    done = CreateEventW(NULL, TRUE, FALSE, NULL);
    CoInitializeEx(NULL, COINIT_MULTITHREADED);
    if (FAILED(CoRegisterClassObject(&clsid, (IUnknown *)&cf, CLSCTX_LOCAL_SERVER, REGCLS_SINGLEUSE, &cookie))) return 3;
    WaitForSingleObject(done, idle_ms);
    CoRevokeClassObject(cookie);
    CoUninitialize();
    return 0;
}

static int stub(void)
{
    wchar_t exe[MAX_PATH], cmd[MAX_PATH + 16];
    STARTUPINFOW si = {sizeof(si)};
    PROCESS_INFORMATION pi;
    GetModuleFileNameW(NULL, exe, MAX_PATH);
    swprintf(cmd, MAX_PATH + 16, L"\"%ls\" server 3000", exe);
    if (!CreateProcessW(exe, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) return 4;
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    return 0;
}

static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return (x > y) - (x < y); }

int main(int argc, char **argv)
{
    const char *mode = argc > 1 ? argv[1] : "client";
    int count = argc > 2 ? atoi(argv[2]) : 10, i, ok = 0, relaunch = !strcmp(mode, "relaunch");
    wchar_t exe[MAX_PATH], val[MAX_PATH + 16], key[128];
    double ms[64];
    LARGE_INTEGER f, a, b;
    HKEY k;
    if (!strcmp(mode, "server")) return server(argc > 2 && argv[2][0] >= '1' && argv[2][0] <= '9' ? (DWORD)atoi(argv[2]) : 30000);
    if (!strcmp(mode, "stub")) return stub();
    if (count < 1 || count > 64) return 2;
    GetModuleFileNameW(NULL, exe, MAX_PATH);
    swprintf(val, MAX_PATH + 16, L"\"%ls\" %ls", exe, relaunch ? L"stub" : L"server");
    wcscpy(key, L"Software\\Classes\\CLSID\\{6D1F8A3E-2C4B-4F0E-9A51-994E037CA211}\\LocalServer32");
    if (RegCreateKeyExW(HKEY_LOCAL_MACHINE, key, 0, NULL, 0, KEY_WRITE, NULL, &k, NULL)) return 5;
    RegSetValueExW(k, NULL, 0, REG_SZ, (const BYTE *)val, (DWORD)((wcslen(val) + 1) * sizeof(wchar_t)));
    RegCloseKey(k);
    CoInitializeEx(NULL, COINIT_MULTITHREADED);
    QueryPerformanceFrequency(&f);
    for (i = 0; i < count; i++) {
        IUnknown *u = NULL;
        HRESULT hr;
        QueryPerformanceCounter(&a);
        hr = CoCreateInstance(&clsid, NULL, CLSCTX_LOCAL_SERVER, &IID_IUnknown, (void **)&u);
        QueryPerformanceCounter(&b);
        ms[i] = (double)(b.QuadPart - a.QuadPart) * 1000.0 / (double)f.QuadPart;
        printf("comsmoke: %s %d hr 0x%08lx %.1f ms\n", mode, i, (unsigned long)hr, ms[i]);
        if (SUCCEEDED(hr)) { ok++; IUnknown_Release(u); }
        Sleep(relaunch ? 4000 : 200);
    }
    CoUninitialize();
    RegDeleteTreeW(HKEY_LOCAL_MACHINE, L"Software\\Classes\\CLSID\\{6D1F8A3E-2C4B-4F0E-9A51-994E037CA211}");
    qsort(ms, count, sizeof(ms[0]), cmpd);
    printf("comsmoke: %s ok %d/%d median %.1f ms worst %.1f ms\n", mode, ok, count, ms[count / 2], ms[count - 1]);
    return relaunch ? 0 : ok != count;
}
