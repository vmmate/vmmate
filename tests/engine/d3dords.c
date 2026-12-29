/* d3dords.exe: vmmate's Direct3D forwarder DLLs as titles that import by ordinal see them.
 * Reads "<dll> <ordinal> <name or ->" lines (scripts/check-d3d-exports.py --table: Windows 11's
 * tables plus the Wine-only exports after them) from argv[1]: GetProcAddress by ordinal must resolve, and
 * to the same address as by name (an unnamed ordinal must not resolve by any name). Then the exports
 * added for Windows parity outside d3d12 (tests/engine/d3d12ords.c covers those) are called by ordinal.
 * Run by scripts/d3d-exports-test.sh beside the forwarders, vmmate_d3d.dll and Wine's own d3d9, d3d8 and
 * ddraw as *_wine.dll (an export forwarded to one this Wine lacks is a SKIP line). One line per failure or call, then "RESULT PASS" or "RESULT FAIL (<n> failures)". */
#include <windows.h>
#include <stdio.h>
#include <string.h>

static int failures;

static void check(const char *what, int ok, long long got)
{
    printf("%s %s (%#llx)\n", ok ? "ok  " : "FAIL", what, (unsigned long long)got);
    failures += !ok;
}

static FARPROC ord(const char *dll, WORD n)
{
    return GetProcAddress(GetModuleHandleA(dll), (LPCSTR)(ULONG_PTR)n);
}

int main(int argc, char **argv)
{
    char dll[64], name[128], last[64] = "";
    unsigned o, n = 0;
    void *p;
    HRESULT hr;
    FILE *f;
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc < 2 || !(f = fopen(argv[1], "r")))
    {
        printf("FAIL no table\nRESULT FAIL (1 failures)\n");
        return 1;
    }
    while (fscanf(f, "%63s %u %127s", dll, &o, name) == 3)
    {
        HMODULE h = LoadLibraryA(dll);
        FARPROC by_ord, by_name;
        char what[256];
        if (strcmp(dll, last))
        {
            strcpy(last, dll);
            check(dll, h != NULL, (long long)GetLastError());
        }
        if (!h)
            continue;
        by_ord = GetProcAddress(h, (LPCSTR)(ULONG_PTR)o);
        by_name = strcmp(name, "-") ? GetProcAddress(h, name) : NULL;
        sprintf(what, "%s #%u is %s", dll, o, name);
        n++;
        if (!by_ord && !by_name && strcmp(name, "-"))
            /* a forwarder into a *_wine.dll this machine's Wine lacks the export of (none today;
             * check-d3d-exports.py has checked the table itself) */
            printf("SKIP %s: this Wine does not export it\n", what);
        else if (!by_ord || (strcmp(name, "-") && by_ord != by_name))
            check(what, 0, (long long)(ULONG_PTR)by_ord);
    }
    fclose(f);
    printf("%u ordinals resolved\n", n);

    p = (void *)0xdeadbeef;
    hr = ((HRESULT (WINAPI *)(void *, void **))ord("d3d11.dll", 16))(NULL, &p);
    check("d3d11 #16 CreateDirect3D11DeviceFromDXGIDevice = E_NOTIMPL, NULL", hr == E_NOTIMPL && !p, hr);
    p = (void *)0xdeadbeef;
    hr = ((HRESULT (WINAPI *)(void *, void **))ord("d3d11.dll", 17))(NULL, &p);
    check("d3d11 #17 CreateDirect3D11SurfaceFromDXGISurface = E_NOTIMPL, NULL", hr == E_NOTIMPL && !p, hr);
    {
        int s = ((int (WINAPI *)(void))ord("d3d11.dll", 50))();
        check("d3d11 #50 D3DPerformance_GetStatus = 0", s == 0, s);
    }
    hr = ((HRESULT (WINAPI *)(void))ord("d3d11.dll", 1))();
    check("d3d11 #1 D3D11CreateDeviceForD3D12 = E_NOTIMPL", hr == E_NOTIMPL, hr);
    {
        int v = ((int (WINAPI *)(const char *, UINT64 *))ord("dxgi.dll", 3))("x", NULL);
        check("dxgi #3 CompatValue = FALSE", v == 0, v);
        v = ((int (WINAPI *)(void))ord("dxgi.dll", 7))();
        check("dxgi #7 PIXGetCaptureState = 0", v == 0, v);
    }
    hr = ((HRESULT (WINAPI *)(void *, void *, void *, const GUID *, void **))ord("dxgi.dll", 14))(NULL, NULL, NULL, NULL, &p);
    check("dxgi #14 DXGID3D10CreateLayeredDevice = E_NOTIMPL", hr == E_NOTIMPL, hr);
    {
        SIZE_T s = ((SIZE_T (WINAPI *)(const void *, UINT))ord("dxgi.dll", 15))(NULL, 0);
        check("dxgi #15 DXGID3D10GetLayeredDeviceSize = 0", s == 0, (long long)s);
    }
    hr = ((HRESULT (WINAPI *)(void))ord("dxgi.dll", 18))();
    check("dxgi #18 DXGIDisableVBlankVirtualization = S_OK", hr == S_OK, hr);
    hr = ((HRESULT (WINAPI *)(void))ord("dxgi.dll", 20))();
    check("dxgi #20 DXGIReportAdapterConfiguration = E_NOTIMPL", hr == E_NOTIMPL, hr);
    {
        int v = ((int (WINAPI *)(UINT))ord("d3d9.dll", 16))(1);
        check("d3d9 #16 = 0", v == 0, v);
        v = ((int (WINAPI *)(UINT))ord("d3d9.dll", 36))(1);
        check("d3d9 #36 Direct3D9EnableMaximizedWindowedModeShim = 0", v == 0, v);
        v = ((int (WINAPI *)(UINT))ord("d3d8.dll", 1))(1);
        check("d3d8 #1 Direct3D8EnableMaximizedWindowedModeShim = 0", v == 0, v);
    }
    /* a null out pointer: Direct3DCreate9Ex's own D3DERR_INVALIDCALL, so On12Ex delegates to it */
    hr = ((HRESULT (WINAPI *)(UINT, void *, UINT, void **))ord("d3d9.dll", 21))(32, NULL, 0, NULL);
    check("d3d9 #21 Direct3DCreate9On12Ex(NULL out) = D3DERR_INVALIDCALL", hr == (HRESULT)0x8876086c, hr);
    ((void (WINAPI *)(void))ord("ddraw.dll", 1))();
    ((void (WINAPI *)(void))ord("ddraw.dll", 21))();
    check("ddraw #1 AcquireDDThreadLock / #21 ReleaseDDThreadLock return", 1, 0);
    hr = ((HRESULT (WINAPI *)(void))ord("ddraw.dll", 22))();
    check("ddraw #22 SetAppCompatData = E_NOTIMPL", hr == E_NOTIMPL, hr);
    printf("RESULT %s (%d failures)\n", failures ? "FAIL" : "PASS", failures);
    return failures != 0;
}
