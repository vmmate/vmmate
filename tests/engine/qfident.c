/* Engine probe (engine patch 0241, crates/vmmate-d3d/src/gpuident.rs).
 *   qfident.exe disk                  GetDiskFreeSpaceExW / GetDiskFreeSpaceW on C:\ (one line each)
 *   qfident.exe ident <vmmate_d3d>   the registry identity (DirectX key, display class key) and what
 *                                     vmmate_d3d.dll's DXGI adapter and D3D9 identifier report; exit 0
 *                                     only when vendor, device, description and driver version agree
 * Built for aarch64 and i686 with llvm-mingw: the i686 build checks the 64-bit registry view from WoW64. */
#define COBJMACROS
#define INITGUID
#include <windows.h>
#include <stdio.h>
#include <dxgi.h>
#include <d3d10.h>
#include <d3d9.h>

static int disk(void)
{
    ULARGE_INTEGER caller, total, avail;
    DWORD spc, bps, freec, totc;
    if (!GetDiskFreeSpaceExW(L"C:\\", &caller, &total, &avail)) { printf("DISK_FAIL %lu\n", GetLastError()); return 1; }
    printf("DISK_EX caller=%llu total=%llu free=%llu\n", caller.QuadPart, total.QuadPart, avail.QuadPart);
    if (GetDiskFreeSpaceW(L"C:\\", &spc, &bps, &freec, &totc))
        printf("DISK clusters free=%lu total=%lu bytes_per_cluster=%lu\n", freec, totc, spc * bps);
    return 0;
}

struct reg_ident { DWORD vendor, device; WCHAR desc[128]; ULONGLONG qver; WCHAR sver[64]; };

static void read_registry(struct reg_ident *r)
{
    HKEY dx, k;
    WCHAR name[128];
    DWORD i, n, sz;
    memset(r, 0, sizeof(*r));
    if (!RegOpenKeyExW(HKEY_LOCAL_MACHINE, L"Software\\Microsoft\\DirectX", 0, KEY_READ | KEY_WOW64_64KEY, &dx))
    {
        for (i = 0; n = 128, !RegEnumKeyExW(dx, i, name, &n, NULL, NULL, NULL, NULL); i++)
        {
            if (name[0] != '{' || RegOpenKeyExW(dx, name, 0, KEY_READ | KEY_WOW64_64KEY, &k)) continue;
            sz = 4;
            if (!RegQueryValueExW(k, L"VendorId", NULL, NULL, (BYTE *)&r->vendor, &sz))
            {
                sz = 4; RegQueryValueExW(k, L"DeviceId", NULL, NULL, (BYTE *)&r->device, &sz);
                sz = sizeof(r->desc); RegQueryValueExW(k, L"Description", NULL, NULL, (BYTE *)r->desc, &sz);
                sz = 8; RegQueryValueExW(k, L"DriverVersion", NULL, NULL, (BYTE *)&r->qver, &sz);
                RegCloseKey(k);
                break;
            }
            RegCloseKey(k);
        }
        RegCloseKey(dx);
    }
    if (!RegOpenKeyExW(HKEY_LOCAL_MACHINE,
            L"System\\CurrentControlSet\\Control\\Class\\{4d36e968-e325-11ce-bfc1-08002be10318}\\0000",
            0, KEY_READ | KEY_WOW64_64KEY, &k))
    {
        sz = sizeof(r->sver); RegQueryValueExW(k, L"DriverVersion", NULL, NULL, (BYTE *)r->sver, &sz);
        RegCloseKey(k);
    }
}

static void ver(ULONGLONG v, char *b) { sprintf(b, "%u.%u.%u.%u", (UINT)(v >> 48), (UINT)(v >> 32) & 0xffff, (UINT)(v >> 16) & 0xffff, (UINT)v & 0xffff); }

static int ident(const WCHAR *dll)
{
    struct reg_ident r;
    HMODULE m;
    HRESULT (WINAPI *create_factory)(REFIID, void **);
    IDirect3D9 *(WINAPI *create9)(UINT);
    IDXGIFactory1 *f = NULL;
    IDXGIAdapter1 *a = NULL;
    DXGI_ADAPTER_DESC1 d;
    LARGE_INTEGER umd;
    D3DADAPTER_IDENTIFIER9 id9;
    IDirect3D9 *d9;
    char regdesc[256], rq[32], uq[32], nq[32], dxgidesc[256];
    int ok = 1;

    /* vmmate_d3d asks first: the DirectX adapter key is volatile and win32u writes it on the
     * session's first display enumeration, which the DLL's own read must trigger (no display call
     * happens before it here). The registry is read afterwards, so it sees the keys the DLL woke. */
    int have9;
    if (!(m = LoadLibraryW(dll))) { printf("LOAD_FAIL %lu\n", GetLastError()); return 2; }
    create_factory = (void *)GetProcAddress(m, "CreateDXGIFactory1");
    create9 = (void *)GetProcAddress(m, "Direct3DCreate9");
    if (!create_factory || FAILED(create_factory(&IID_IDXGIFactory1, (void **)&f))
        || FAILED(IDXGIFactory1_EnumAdapters1(f, 0, &a)) || FAILED(IDXGIAdapter1_GetDesc1(a, &d)))
    { printf("DXGI_FAIL\n"); return 2; }
    if (FAILED(IDXGIAdapter1_CheckInterfaceSupport(a, &IID_ID3D10Device, &umd))) umd.QuadPart = 0;
    have9 = create9 && (d9 = create9(D3D_SDK_VERSION)) && SUCCEEDED(IDirect3D9_GetAdapterIdentifier(d9, 0, 0, &id9));

    read_registry(&r);
    WideCharToMultiByte(CP_UTF8, 0, r.desc, -1, regdesc, sizeof(regdesc), NULL, NULL);
    ver(r.qver, rq);
    printf("REG vendor=%#lx device=%#lx desc=\"%s\" dx_driver=%s class_driver=%ls\n", r.vendor, r.device, regdesc, rq, r.sver);

    WideCharToMultiByte(CP_UTF8, 0, d.Description, -1, dxgidesc, sizeof(dxgidesc), NULL, NULL);
    ver(umd.QuadPart, uq);
    printf("DXGI vendor=%#x device=%#x desc=\"%s\" umd=%s\n", d.VendorId, d.DeviceId, dxgidesc, uq);
    ok &= d.VendorId == r.vendor && d.DeviceId == r.device && !lstrcmpW(d.Description, r.desc)
          && (ULONGLONG)umd.QuadPart == r.qver;

    if (have9)
    {
        ver(id9.DriverVersion.QuadPart, nq);
        printf("D3D9 vendor=%#lx device=%#lx desc=\"%s\" driver=%s\n", id9.VendorId, id9.DeviceId, id9.Description, nq);
        ok &= id9.VendorId == r.vendor && id9.DeviceId == r.device && !strcmp(id9.Description, regdesc)
              && (ULONGLONG)id9.DriverVersion.QuadPart == r.qver;
    }
    else { printf("D3D9_FAIL\n"); ok = 0; }
    printf(ok ? "IDENT_OK\n" : "IDENT_MISMATCH\n");
    return ok ? 0 : 1;
}

int main(void)
{
    int argc;
    WCHAR **argv = CommandLineToArgvW(GetCommandLineW(), &argc);
    if (argc >= 2 && !lstrcmpW(argv[1], L"disk")) return disk();
    if (argc >= 3 && !lstrcmpW(argv[1], L"ident")) return ident(argv[2]);
    printf("usage: qfident disk | ident <vmmate_d3d.dll>\n");
    return 2;
}
