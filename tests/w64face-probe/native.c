/* W4: the native-front probe on an engine. An i686 program loads the shipped-triple
 * vmmate_d3d.dll of a lane snapshot, creates a device through D3D11CreateDevice with
 * VMMATE_D3D_WOW64_NATIVE=1 on a lane engine (the real provider, libvmmate_d3d_ndll.dylib, and the Mac
 * executor), and checks: the device is native (its vtables are the faces' exports); a clear read back
 * through a staging copy; GetType and GetResourceMinLOD through the private call; a Detours trampoline
 * and a vtable swap on a face; guest AddRef/Release from 4 threads against the native holds.
 * Prints "W64NATIVE PASS checks=N fails=0". Run by native-run.py. */
#define COBJMACROS
#include <windows.h>
#include <d3d11.h>
#include <stdio.h>
#include <string.h>

static int fails, checks;
#define CHECK(c, ...) do { checks++; if (!(c)) { fails++; printf("FAIL line %d: ", __LINE__); printf(__VA_ARGS__); printf("\n"); } } while (0)

static HMODULE dll;
static ID3D11Device *dev;
static UINT(WINAPI *tramp)(ID3D11DeviceContext *);
static volatile LONG hits;

static UINT WINAPI detour(ID3D11DeviceContext *self)
{
    InterlockedIncrement(&hits);
    return tramp(self);
}

static void jmp(unsigned char *at, void *to)
{
    unsigned rel = (unsigned)to - ((unsigned)at + 5);
    at[0] = 0xe9;
    memcpy(at + 1, &rel, 4);
}

static DWORD WINAPI churn(void *p)
{
    (void)p;
    for (int i = 0; i < 20000; i++) {
        ID3D11Device_AddRef(dev);
        ID3D11Device_Release(dev);
    }
    return 0;
}

int main(void)
{
    ID3D11DeviceContext *ctx = NULL;
    D3D_FEATURE_LEVEL level = 0;
    PFN_D3D11_CREATE_DEVICE create;
    HRESULT hr;
    void **cvt;
    int ks = -1;
    unsigned char *gettype;

    dll = LoadLibraryA("vmmate_d3d.dll");
    if (!dll) { printf("W64NATIVE FAIL LoadLibrary %lu\n", GetLastError()); return 2; }
    create = (PFN_D3D11_CREATE_DEVICE)GetProcAddress(dll, "D3D11CreateDevice");
    gettype = (unsigned char *)GetProcAddress(dll, "vmm_w64_ID3D11DeviceContext_GetType");
    if (!create || !gettype) { printf("W64NATIVE FAIL exports\n"); return 2; }
    hr = create(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, NULL, 0, D3D11_SDK_VERSION, &dev, &level, &ctx);
    CHECK(hr == S_OK && dev && ctx && level >= D3D_FEATURE_LEVEL_11_0, "device: hr %#lx level %#x", hr, level);
    if (!dev || !ctx) return 1;
    CHECK(*(void **)*(void ***)dev == (void *)GetProcAddress(dll, "vmm_w64_IUnknown_QueryInterface"),
          "the device is native (its vtable is the faces' exports)");
    cvt = *(void ***)ctx;
    for (int k = 0; k < 160; k++)
        if (cvt[k] == gettype) { ks = k; break; }
    CHECK(ks > 0, "the context vtable holds GetType");

    CHECK(ID3D11DeviceContext_GetType(ctx) == D3D11_DEVICE_CONTEXT_IMMEDIATE, "GetType");
    CHECK(ID3D11DeviceContext_GetResourceMinLOD(ctx, NULL) == 0.0f, "GetResourceMinLOD(NULL) is 0.0");

    {
        D3D11_TEXTURE2D_DESC d = {4, 4, 1, 1, DXGI_FORMAT_R8G8B8A8_UNORM, {1, 0}, D3D11_USAGE_DEFAULT,
                                  D3D11_BIND_RENDER_TARGET, 0, 0};
        ID3D11Texture2D *rt = NULL, *st = NULL;
        ID3D11RenderTargetView *rtv = NULL;
        D3D11_MAPPED_SUBRESOURCE m;
        static const float color[4] = {0.25f, 0.5f, 0.75f, 1.0f};
        hr = ID3D11Device_CreateTexture2D(dev, &d, NULL, &rt);
        CHECK(hr == S_OK, "CreateTexture2D %#lx", hr);
        d.Usage = D3D11_USAGE_STAGING;
        d.BindFlags = 0;
        d.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        hr = ID3D11Device_CreateTexture2D(dev, &d, NULL, &st);
        CHECK(hr == S_OK, "staging CreateTexture2D %#lx", hr);
        if (rt && st) {
            hr = ID3D11Device_CreateRenderTargetView(dev, (ID3D11Resource *)rt, NULL, &rtv);
            CHECK(hr == S_OK, "CreateRenderTargetView %#lx", hr);
            if (rtv) {
                ID3D11DeviceContext_ClearRenderTargetView(ctx, rtv, color);
                ID3D11DeviceContext_CopyResource(ctx, (ID3D11Resource *)st, (ID3D11Resource *)rt);
                hr = ID3D11DeviceContext_Map(ctx, (ID3D11Resource *)st, 0, D3D11_MAP_READ, 0, &m);
                CHECK(hr == S_OK, "Map %#lx", hr);
                if (hr == S_OK) {
                    unsigned px = *(unsigned *)m.pData, want = 0xffbf8040;
                    int ok = 1;
                    for (int i = 0; i < 4; i++) {
                        int a = (px >> (8 * i)) & 0xff, b = (want >> (8 * i)) & 0xff;
                        if (a - b > 1 || b - a > 1) ok = 0;
                    }
                    CHECK(ok, "cleared pixel %#x, want %#x (+-1)", px, want);
                    ID3D11DeviceContext_Unmap(ctx, (ID3D11Resource *)st, 0);
                }
                ID3D11RenderTargetView_Release(rtv);
            }
        }
        if (st) ID3D11Texture2D_Release(st);
        if (rt) ID3D11Texture2D_Release(rt);
    }

    {
        ULONG base = ID3D11Device_AddRef(dev) - 1, now;
        HANDLE t[4];
        ID3D11Device_Release(dev);
        for (int i = 0; i < 4; i++) t[i] = CreateThread(NULL, 0, churn, NULL, 0, NULL);
        WaitForMultipleObjects(4, t, TRUE, 60000);
        now = ID3D11Device_AddRef(dev);
        ID3D11Device_Release(dev);
        CHECK(now == base + 1, "refcount after 4 x 20000 AddRef/Release: %lu, want %lu", now, base + 1);
    }

    if (ks > 0) {
        unsigned char *t = VirtualAlloc(NULL, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
        unsigned char saved[5];
        DWORD old;
        UINT r;
        memcpy(saved, gettype, 5);
        memcpy(t, gettype, 5);
        jmp(t + 5, gettype + 5);
        tramp = (void *)t;
        VirtualProtect(gettype, 5, PAGE_EXECUTE_READWRITE, &old);
        jmp(gettype, (void *)detour);
        FlushInstructionCache(GetCurrentProcess(), gettype, 5);
        r = ID3D11DeviceContext_GetType(ctx);
        CHECK(r == D3D11_DEVICE_CONTEXT_IMMEDIATE && hits == 1, "trampoline: %u hits %ld", r, hits);
        memcpy(gettype, saved, 5);
        VirtualProtect(gettype, 5, old, &old);
        FlushInstructionCache(GetCurrentProcess(), gettype, 5);

        tramp = (void *)gettype;
        VirtualProtect(&cvt[ks], 4, PAGE_READWRITE, &old);
        cvt[ks] = (void *)detour;
        r = ID3D11DeviceContext_GetType(ctx);
        CHECK(r == D3D11_DEVICE_CONTEXT_IMMEDIATE && hits == 2, "vtable swap: %u hits %ld", r, hits);
        cvt[ks] = gettype;
        VirtualProtect(&cvt[ks], 4, old, &old);
    }

    ID3D11DeviceContext_Release(ctx);
    printf("final device Release: %lu\n", ID3D11Device_Release(dev));
    printf("%s checks=%d fails=%d\n", fails ? "W64NATIVE FAIL" : "W64NATIVE PASS", checks, fails);
    return fails != 0;
}
