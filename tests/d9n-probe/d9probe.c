/* D9N W4 (docs/designs/d3d9-wow64-native.md §6 W4): the native Direct3D 9 probe on an engine. An i686
 * program loads a lane snapshot's i686 vmmate_d3d.dll and, on a lane engine whose
 * libvmmate_d3d_ndll.dylib carries the native D3D9 family, creates a windowed HAL device and checks:
 * the device is native (its vtable is the faces' exports); setter order (the last of several sets wins:
 * render states, transforms, shader constants); Lock pointers (a managed vertex buffer and texture keep
 * what was written, a dynamic buffer's DISCARD and NOOVERWRITE locks); Clear and a drawn triangle read
 * back through GetRenderTargetData; Present through a vtable swap and EndScene through a Detours
 * trampoline (overlay hooks); Reset (refused while a DEFAULT-pool resource lives, then a new back buffer
 * size); the shim rows (GetRasterStatus, GetDirect3D, SetCursorProperties, SetCursorPosition, ShowCursor,
 * Set/GetGammaRamp, GetDC/ReleaseDC, the swap chain's GetRasterStatus and Present, CreateAdditionalSwapChain
 * with its size filled, its Present and its Reset block); a thread that calls the device and exits (Wine thread exit, the provider's TLS destructors);
 * 4 threads x 20000 AddRef/Release; the 32-bit address space used by 32 managed textures and given
 * back after their release; D3D9Ex CreateDeviceEx, Set/GetMaximumFrameLatency, WaitForVBlank, CheckDeviceState,
 * ResetEx and PresentEx; the final Releases.
 * Lost-device states need an exclusive fullscreen device and are left to the smoke.
 * Prints "D9NPROBE PASS checks=N fails=0". Run by d9probe-run.py. */
#define COBJMACROS
#include <windows.h>
#include <d3d9.h>
#include <stdio.h>
#include <string.h>

static int fails, checks;
#define CHECK(c, ...) do { checks++; if (!(c)) { fails++; printf("FAIL line %d: ", __LINE__); printf(__VA_ARGS__); printf("\n"); } } while (0)

typedef IDirect3D9 *(WINAPI *Create9)(UINT);
typedef HRESULT(WINAPI *Create9Ex)(UINT, IDirect3D9Ex **);
typedef HRESULT(WINAPI *PresentFn)(IDirect3DDevice9 *, const RECT *, const RECT *, HWND, const RGNDATA *);
typedef HRESULT(WINAPI *EndSceneFn)(IDirect3DDevice9 *);

static HMODULE dll;
static IDirect3DDevice9 *dev;
static PresentFn present_orig;
static EndSceneFn endscene_tramp;
static volatile LONG present_hits, endscene_hits;

static HRESULT WINAPI present_hook(IDirect3DDevice9 *self, const RECT *a, const RECT *b, HWND w, const RGNDATA *r)
{
    InterlockedIncrement(&present_hits);
    return present_orig(self, a, b, w, r);
}

static HRESULT WINAPI endscene_hook(IDirect3DDevice9 *self)
{
    InterlockedIncrement(&endscene_hits);
    return endscene_tramp(self);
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
        IDirect3DDevice9_AddRef(dev);
        IDirect3DDevice9_Release(dev);
    }
    return 0;
}

static DWORD WINAPI caller_then_exit(void *p)
{
    DWORD v = 1;
    (void)p;
    IDirect3DDevice9_SetRenderState(dev, D3DRS_FOGENABLE, FALSE);
    IDirect3DDevice9_GetRenderState(dev, D3DRS_FOGENABLE, &v);
    ExitThread(v == FALSE ? 0 : 1);
}

static HWND window(int w, int h)
{
    WNDCLASSA wc;
    memset(&wc, 0, sizeof(wc));
    wc.lpfnWndProc = DefWindowProcA;
    wc.hInstance = GetModuleHandleA(NULL);
    wc.lpszClassName = "d9nprobe";
    RegisterClassA(&wc);
    return CreateWindowA("d9nprobe", "d9nprobe", WS_OVERLAPPEDWINDOW, 0, 0, w, h, NULL, NULL, wc.hInstance, NULL);
}

static D3DPRESENT_PARAMETERS params(HWND hwnd, UINT w, UINT h)
{
    D3DPRESENT_PARAMETERS pp;
    memset(&pp, 0, sizeof(pp));
    pp.BackBufferWidth = w;
    pp.BackBufferHeight = h;
    pp.BackBufferFormat = D3DFMT_X8R8G8B8;
    pp.BackBufferCount = 1;
    pp.SwapEffect = D3DSWAPEFFECT_DISCARD;
    pp.hDeviceWindow = hwnd;
    pp.Windowed = TRUE;
    pp.EnableAutoDepthStencil = TRUE;
    pp.AutoDepthStencilFormat = D3DFMT_D24S8;
    pp.PresentationInterval = D3DPRESENT_INTERVAL_IMMEDIATE;
    return pp;
}

/* The back buffer's pixel at (x, y) through GetRenderTargetData, 0xdeadbeef on failure. */
static DWORD readback(int x, int y)
{
    IDirect3DSurface9 *bb = NULL, *sys = NULL;
    D3DSURFACE_DESC d;
    D3DLOCKED_RECT lr;
    DWORD px = 0xdeadbeef;
    if (FAILED(IDirect3DDevice9_GetBackBuffer(dev, 0, 0, D3DBACKBUFFER_TYPE_MONO, &bb))) return px;
    IDirect3DSurface9_GetDesc(bb, &d);
    if (SUCCEEDED(IDirect3DDevice9_CreateOffscreenPlainSurface(dev, d.Width, d.Height, d.Format, D3DPOOL_SYSTEMMEM, &sys, NULL))) {
        if (SUCCEEDED(IDirect3DDevice9_GetRenderTargetData(dev, bb, sys))
            && SUCCEEDED(IDirect3DSurface9_LockRect(sys, &lr, NULL, D3DLOCK_READONLY))) {
            px = ((DWORD *)((BYTE *)lr.pBits + y * lr.Pitch))[x] & 0x00ffffff;
            IDirect3DSurface9_UnlockRect(sys);
        }
        IDirect3DSurface9_Release(sys);
    }
    IDirect3DSurface9_Release(bb);
    return px;
}

static int close_rgb(DWORD a, DWORD b)
{
    for (int i = 0; i < 3; i++) {
        int x = (a >> (8 * i)) & 0xff, y = (b >> (8 * i)) & 0xff;
        if (x - y > 1 || y - x > 1) return 0;
    }
    return 1;
}

static DWORDLONG avail_virtual(void)
{
    MEMORYSTATUSEX m;
    m.dwLength = sizeof(m);
    GlobalMemoryStatusEx(&m);
    return m.ullAvailVirtual;
}

int main(void)
{
    Create9 create9;
    Create9Ex create9ex;
    IDirect3D9 *d3d;
    D3DPRESENT_PARAMETERS pp;
    HWND hwnd;
    HRESULT hr;
    void **vt;

    dll = LoadLibraryA("vmmate_d3d.dll");
    if (!dll) { printf("D9NPROBE FAIL LoadLibrary %lu\n", GetLastError()); return 2; }
    create9 = (Create9)GetProcAddress(dll, "Direct3DCreate9");
    create9ex = (Create9Ex)GetProcAddress(dll, "Direct3DCreate9Ex");
    if (!create9 || !create9ex) { printf("D9NPROBE FAIL exports\n"); return 2; }
    hwnd = window(320, 240);
    d3d = create9(D3D_SDK_VERSION);
    CHECK(d3d != NULL, "Direct3DCreate9");
    if (!d3d) goto out;
    pp = params(hwnd, 320, 240);
    hr = IDirect3D9_CreateDevice(d3d, D3DADAPTER_DEFAULT, D3DDEVTYPE_HAL, hwnd, D3DCREATE_HARDWARE_VERTEXPROCESSING, &pp, &dev);
    CHECK(hr == D3D_OK && dev, "CreateDevice %#lx", hr);
    if (!dev) goto out;
    vt = *(void ***)dev;
    CHECK(vt[0] == (void *)GetProcAddress(dll, "vmm_w64_IUnknown_QueryInterface")
              && vt[3] == (void *)GetProcAddress(dll, "vmm_w64_IDirect3DDevice9_TestCooperativeLevel"),
          "the device is native (its vtable is the faces' exports)");
    CHECK(IDirect3DDevice9_TestCooperativeLevel(dev) == D3D_OK, "TestCooperativeLevel");

    { /* setter order */
        DWORD v = 0;
        D3DMATRIX m, got;
        float c[8] = {1, 2, 3, 4, 5, 6, 7, 8}, back[8] = {0};
        IDirect3DDevice9_SetRenderState(dev, D3DRS_ZENABLE, D3DZB_FALSE);
        IDirect3DDevice9_SetRenderState(dev, D3DRS_CULLMODE, D3DCULL_CW);
        IDirect3DDevice9_SetRenderState(dev, D3DRS_ZENABLE, D3DZB_TRUE);
        IDirect3DDevice9_SetRenderState(dev, D3DRS_CULLMODE, D3DCULL_NONE);
        IDirect3DDevice9_GetRenderState(dev, D3DRS_ZENABLE, &v);
        CHECK(v == D3DZB_TRUE, "ZENABLE %lu after set false, set true", v);
        IDirect3DDevice9_GetRenderState(dev, D3DRS_CULLMODE, &v);
        CHECK(v == D3DCULL_NONE, "CULLMODE %lu", v);
        memset(&m, 0, sizeof(m));
        for (int i = 0; i < 4; i++) m.m[i][i] = 2.0f;
        IDirect3DDevice9_SetTransform(dev, D3DTS_WORLD, &m);
        m.m[3][0] = 7.0f;
        IDirect3DDevice9_SetTransform(dev, D3DTS_WORLD, &m);
        IDirect3DDevice9_GetTransform(dev, D3DTS_WORLD, &got);
        CHECK(memcmp(&m, &got, sizeof(m)) == 0, "the last SetTransform wins");
        IDirect3DDevice9_SetVertexShaderConstantF(dev, 10, c, 2);
        c[5] = 60;
        IDirect3DDevice9_SetVertexShaderConstantF(dev, 11, c + 4, 1);
        IDirect3DDevice9_GetVertexShaderConstantF(dev, 10, back, 2);
        CHECK(back[0] == 1 && back[3] == 4 && back[5] == 60, "shader constants %g %g %g", back[0], back[3], back[5]);
    }

    { /* Lock pointers */
        IDirect3DVertexBuffer9 *vb = NULL, *dyn = NULL;
        IDirect3DTexture9 *tex = NULL;
        BYTE *p = NULL, *q = NULL;
        D3DLOCKED_RECT lr;
        hr = IDirect3DDevice9_CreateVertexBuffer(dev, 4096, 0, 0, D3DPOOL_MANAGED, &vb, NULL);
        CHECK(hr == D3D_OK, "managed CreateVertexBuffer %#lx", hr);
        if (vb) {
            hr = IDirect3DVertexBuffer9_Lock(vb, 0, 0, (void **)&p, 0);
            CHECK(hr == D3D_OK && p, "Lock %#lx", hr);
            if (p) { for (int i = 0; i < 4096; i++) p[i] = (BYTE)(i * 7); IDirect3DVertexBuffer9_Unlock(vb); }
            hr = IDirect3DVertexBuffer9_Lock(vb, 1024, 16, (void **)&q, D3DLOCK_READONLY);
            CHECK(hr == D3D_OK && q && q[0] == (BYTE)(1024 * 7) && q[15] == (BYTE)(1039 * 7), "READONLY Lock at an offset sees the bytes");
            if (q) IDirect3DVertexBuffer9_Unlock(vb);
            IDirect3DVertexBuffer9_Release(vb);
        }
        hr = IDirect3DDevice9_CreateVertexBuffer(dev, 65536, D3DUSAGE_DYNAMIC | D3DUSAGE_WRITEONLY, 0, D3DPOOL_DEFAULT, &dyn, NULL);
        CHECK(hr == D3D_OK, "dynamic CreateVertexBuffer %#lx", hr);
        if (dyn) {
            p = q = NULL;
            hr = IDirect3DVertexBuffer9_Lock(dyn, 0, 4096, (void **)&p, D3DLOCK_DISCARD);
            CHECK(hr == D3D_OK && p, "DISCARD Lock %#lx", hr);
            if (p) { memset(p, 0x5a, 4096); IDirect3DVertexBuffer9_Unlock(dyn); }
            hr = IDirect3DVertexBuffer9_Lock(dyn, 4096, 4096, (void **)&q, D3DLOCK_NOOVERWRITE);
            CHECK(hr == D3D_OK && q, "NOOVERWRITE Lock %#lx", hr);
            if (q) { memset(q, 0xa5, 4096); IDirect3DVertexBuffer9_Unlock(dyn); }
            IDirect3DVertexBuffer9_Release(dyn);
        }
        hr = IDirect3DDevice9_CreateTexture(dev, 64, 64, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED, &tex, NULL);
        CHECK(hr == D3D_OK, "managed CreateTexture %#lx", hr);
        if (tex) {
            hr = IDirect3DTexture9_LockRect(tex, 0, &lr, NULL, 0);
            CHECK(hr == D3D_OK && lr.pBits && lr.Pitch >= 256, "LockRect %#lx pitch %d", hr, lr.Pitch);
            if (hr == D3D_OK) { ((DWORD *)((BYTE *)lr.pBits + 5 * lr.Pitch))[9] = 0x11223344; IDirect3DTexture9_UnlockRect(tex, 0); }
            hr = IDirect3DTexture9_LockRect(tex, 0, &lr, NULL, D3DLOCK_READONLY);
            CHECK(hr == D3D_OK && ((DWORD *)((BYTE *)lr.pBits + 5 * lr.Pitch))[9] == 0x11223344, "the texture keeps its texel");
            if (hr == D3D_OK) IDirect3DTexture9_UnlockRect(tex, 0);
            IDirect3DTexture9_Release(tex);
        }
    }

    { /* Clear, a drawn triangle, EndScene through a Detours trampoline, Present through a vtable swap */
        struct { float x, y, z, rhw; DWORD c; } tri[3] = {
            {0, 0, 0.5f, 1, 0xff00ff00}, {320, 0, 0.5f, 1, 0xff00ff00}, {0, 240, 0.5f, 1, 0xff00ff00}};
        unsigned char *es = (unsigned char *)GetProcAddress(dll, "vmm_w64_IDirect3DDevice9_EndScene");
        unsigned char *t = VirtualAlloc(NULL, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
        unsigned char saved[5];
        DWORD old;
        static const unsigned char hotpatch[5] = {0x8b, 0xff, 0x55, 0x8b, 0xec};
        CHECK(es && vt[42] == (void *)es, "vtable slot 42 is EndScene's export");
        CHECK(es && memcmp(es, hotpatch, 5) == 0, "EndScene's export opens with the hotpatch prologue");
        if (es && memcmp(es, hotpatch, 5) != 0) es = NULL;
        hr = IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET | D3DCLEAR_ZBUFFER, D3DCOLOR_XRGB(0x40, 0x80, 0xc0), 1.0f, 0);
        CHECK(hr == D3D_OK, "Clear %#lx", hr);
        CHECK(close_rgb(readback(300, 230), 0x4080c0), "cleared pixel %#lx", readback(300, 230));
        if (es && t) {
            memcpy(saved, es, 5);
            memcpy(t, es, 5);
            jmp(t + 5, es + 5);
            endscene_tramp = (EndSceneFn)t;
            VirtualProtect(es, 5, PAGE_EXECUTE_READWRITE, &old);
            jmp(es, (void *)endscene_hook);
            FlushInstructionCache(GetCurrentProcess(), es, 5);
        }
        IDirect3DDevice9_BeginScene(dev);
        IDirect3DDevice9_SetRenderState(dev, D3DRS_LIGHTING, FALSE);
        IDirect3DDevice9_SetRenderState(dev, D3DRS_ZENABLE, D3DZB_FALSE);
        IDirect3DDevice9_SetFVF(dev, D3DFVF_XYZRHW | D3DFVF_DIFFUSE);
        hr = IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_TRIANGLELIST, 1, tri, sizeof(tri[0]));
        CHECK(hr == D3D_OK, "DrawPrimitiveUP %#lx", hr);
        hr = IDirect3DDevice9_EndScene(dev);
        CHECK(hr == D3D_OK && endscene_hits == 1, "EndScene through a Detours trampoline: %#lx hits %ld", hr, endscene_hits);
        if (es && t) {
            memcpy(es, saved, 5);
            VirtualProtect(es, 5, old, &old);
            FlushInstructionCache(GetCurrentProcess(), es, 5);
        }
        CHECK(close_rgb(readback(10, 10), 0x00ff00), "the triangle's pixel %#lx", readback(10, 10));
        CHECK(close_rgb(readback(300, 230), 0x4080c0), "outside it the clear %#lx", readback(300, 230));
        present_orig = (PresentFn)vt[17];
        VirtualProtect(&vt[17], 4, PAGE_READWRITE, &old);
        vt[17] = (void *)present_hook;
        for (int i = 0; i < 3; i++) {
            hr = IDirect3DDevice9_Present(dev, NULL, NULL, NULL, NULL);
            CHECK(hr == D3D_OK, "Present %d %#lx", i, hr);
        }
        CHECK(present_hits == 3, "Present through a vtable swap: hits %ld", present_hits);
        vt[17] = (void *)present_orig;
        VirtualProtect(&vt[17], 4, old, &old);
    }

    { /* Reset */
        IDirect3DTexture9 *rt = NULL;
        IDirect3DSurface9 *bb = NULL;
        D3DSURFACE_DESC d;
        hr = IDirect3DDevice9_CreateTexture(dev, 32, 32, 1, D3DUSAGE_RENDERTARGET, D3DFMT_A8R8G8B8, D3DPOOL_DEFAULT, &rt, NULL);
        CHECK(hr == D3D_OK, "DEFAULT render target %#lx", hr);
        pp = params(hwnd, 200, 150);
        hr = IDirect3DDevice9_Reset(dev, &pp);
        CHECK(rt == NULL || hr == D3DERR_INVALIDCALL, "Reset with a live DEFAULT-pool texture %#lx", hr);
        if (rt) IDirect3DTexture9_Release(rt);
        if (hr != D3D_OK) {
            pp = params(hwnd, 200, 150);
            hr = IDirect3DDevice9_Reset(dev, &pp);
        }
        CHECK(hr == D3D_OK, "Reset %#lx", hr);
        CHECK(IDirect3DDevice9_TestCooperativeLevel(dev) == D3D_OK, "operational after Reset");
        if (SUCCEEDED(IDirect3DDevice9_GetBackBuffer(dev, 0, 0, D3DBACKBUFFER_TYPE_MONO, &bb))) {
            IDirect3DSurface9_GetDesc(bb, &d);
            CHECK(d.Width == 200 && d.Height == 150, "back buffer %ux%u after Reset", d.Width, d.Height);
            IDirect3DSurface9_Release(bb);
        }
        IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, D3DCOLOR_XRGB(0x10, 0x20, 0x30), 1.0f, 0);
        CHECK(close_rgb(readback(199, 149), 0x102030), "the new back buffer clears %#lx", readback(199, 149));
        CHECK(IDirect3DDevice9_Present(dev, NULL, NULL, NULL, NULL) == D3D_OK, "Present after Reset");
    }

    { /* the shim rows (their i686 bodies on the companion): what the wine32 suites cover only in part */
        D3DRASTER_STATUS rs;
        D3DGAMMARAMP ramp, got;
        IDirect3D9 *back = NULL;
        IDirect3DSurface9 *cur = NULL, *off = NULL;
        IDirect3DSwapChain9 *sc = NULL, *extra = NULL;
        D3DPRESENT_PARAMETERS xp;
        HDC dc = NULL;
        D3DLOCKED_RECT lr;
        memset(&rs, 0, sizeof(rs));
        CHECK(IDirect3DDevice9_GetRasterStatus(dev, 0, &rs) == D3D_OK, "GetRasterStatus");
        CHECK(IDirect3DDevice9_GetDirect3D(dev, &back) == D3D_OK && back == d3d, "GetDirect3D gives the IDirect3D9 back");
        if (back) IDirect3D9_Release(back);
        hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, 32, 32, D3DFMT_A8R8G8B8, D3DPOOL_SCRATCH, &cur, NULL);
        if (SUCCEEDED(hr) && SUCCEEDED(IDirect3DSurface9_LockRect(cur, &lr, NULL, 0))) {
            for (int y = 0; y < 32; y++) memset((BYTE *)lr.pBits + y * lr.Pitch, y < 16 ? 0xff : 0, 128);
            IDirect3DSurface9_UnlockRect(cur);
        }
        CHECK(cur && IDirect3DDevice9_SetCursorProperties(dev, 0, 0, cur) == D3D_OK, "SetCursorProperties");
        IDirect3DDevice9_SetCursorPosition(dev, 10, 10, 0);
        IDirect3DDevice9_ShowCursor(dev, TRUE);
        CHECK(IDirect3DDevice9_ShowCursor(dev, FALSE) == TRUE, "ShowCursor answers the previous state");
        if (cur) IDirect3DSurface9_Release(cur);
        for (int i = 0; i < 256; i++) ramp.red[i] = ramp.green[i] = ramp.blue[i] = (WORD)(i * 257);
        ramp.red[128] = 0x1234;
        IDirect3DDevice9_SetGammaRamp(dev, 0, D3DSGR_NO_CALIBRATION, &ramp);
        memset(&got, 0, sizeof(got));
        IDirect3DDevice9_GetGammaRamp(dev, 0, &got);
        CHECK(got.red[128] == 0x1234 && got.blue[255] == 0xffff, "GetGammaRamp after SetGammaRamp %#x", got.red[128]);
        for (int i = 0; i < 256; i++) ramp.red[i] = (WORD)(i * 257);
        IDirect3DDevice9_SetGammaRamp(dev, 0, D3DSGR_NO_CALIBRATION, &ramp);
        hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, 64, 64, D3DFMT_X8R8G8B8, D3DPOOL_SYSTEMMEM, &off, NULL);
        CHECK(hr == D3D_OK, "offscreen surface %#lx", hr);
        if (off) {
            hr = IDirect3DSurface9_GetDC(off, &dc);
            CHECK(hr == D3D_OK && dc, "GetDC %#lx", hr);
            if (dc) {
                SetPixel(dc, 3, 4, RGB(0x11, 0x22, 0x33));
                CHECK(IDirect3DSurface9_ReleaseDC(off, dc) == D3D_OK, "ReleaseDC");
                if (SUCCEEDED(IDirect3DSurface9_LockRect(off, &lr, NULL, D3DLOCK_READONLY))) {
                    DWORD px = ((DWORD *)((BYTE *)lr.pBits + 4 * lr.Pitch))[3] & 0xffffff;
                    CHECK(close_rgb(px, 0x112233), "a GDI pixel through GetDC lands in the surface %#lx", px);
                    IDirect3DSurface9_UnlockRect(off);
                }
            }
            IDirect3DSurface9_Release(off);
        }
        CHECK(IDirect3DDevice9_GetSwapChain(dev, 0, &sc) == D3D_OK && sc, "GetSwapChain");
        if (sc) {
            memset(&rs, 0, sizeof(rs));
            CHECK(IDirect3DSwapChain9_GetRasterStatus(sc, &rs) == D3D_OK, "swap chain GetRasterStatus");
            CHECK(IDirect3DSwapChain9_Present(sc, NULL, NULL, NULL, NULL, 0) == D3D_OK, "swap chain Present");
            IDirect3DSwapChain9_Release(sc);
        }
        xp = params(hwnd, 0, 0);
        xp.EnableAutoDepthStencil = FALSE;
        hr = IDirect3DDevice9_CreateAdditionalSwapChain(dev, &xp, &extra);
        CHECK(hr == D3D_OK && extra && xp.BackBufferWidth != 0, "CreateAdditionalSwapChain %#lx (size filled %ux%u)", hr, xp.BackBufferWidth, xp.BackBufferHeight);
        if (extra) {
            CHECK(IDirect3DSwapChain9_Present(extra, NULL, NULL, NULL, NULL, 0) == D3D_OK, "the additional swap chain presents");
            pp = params(hwnd, 200, 150);
            CHECK(IDirect3DDevice9_Reset(dev, &pp) == D3DERR_INVALIDCALL, "a live additional swap chain blocks Reset");
            IDirect3DSwapChain9_Release(extra);
            pp = params(hwnd, 200, 150);
            CHECK(IDirect3DDevice9_Reset(dev, &pp) == D3D_OK, "Reset after its release");
        }
    }

    { /* a thread that calls the device and exits, then threads of AddRef/Release */
        DWORD code = 7;
        ULONG base, now;
        HANDLE t[4], x = CreateThread(NULL, 0, caller_then_exit, NULL, 0, NULL);
        CHECK(WaitForSingleObject(x, 60000) == WAIT_OBJECT_0, "the exiting thread ended");
        GetExitCodeThread(x, &code);
        CloseHandle(x);
        CHECK(code == 0, "the exiting thread's calls answered (%lu)", code);
        CHECK(IDirect3DDevice9_SetRenderState(dev, D3DRS_FOGENABLE, TRUE) == D3D_OK, "calls after its exit");
        base = IDirect3DDevice9_AddRef(dev) - 1;
        IDirect3DDevice9_Release(dev);
        for (int i = 0; i < 4; i++) t[i] = CreateThread(NULL, 0, churn, NULL, 0, NULL);
        CHECK(WaitForMultipleObjects(4, t, TRUE, 60000) == WAIT_OBJECT_0, "the 4 churn threads ended");
        for (int i = 0; i < 4; i++) CloseHandle(t[i]);
        now = IDirect3DDevice9_AddRef(dev);
        IDirect3DDevice9_Release(dev);
        CHECK(now == base + 1, "refcount after 4 x 20000 AddRef/Release: %lu, want %lu", now, base + 1);
    }

    { /* the 32-bit address space: one warm-up round first, so a reservation the guest arena keeps
       * once grown (KEEP_IDLE) or Wine's own heap growth is not counted as a leak */
        IDirect3DTexture9 *tx[32] = {0};
        D3DLOCKED_RECT lr;
        DWORDLONG before = 0, held = 0, after = 0;
        for (int round = 0; round < 2; round++) {
            if (round == 1) before = avail_virtual();
            for (int i = 0; i < 32; i++) tx[i] = NULL;
            for (int i = 0; i < 32; i++) {
                if (FAILED(IDirect3DDevice9_CreateTexture(dev, 256, 256, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED, &tx[i], NULL))) break;
                if (SUCCEEDED(IDirect3DTexture9_LockRect(tx[i], 0, &lr, NULL, 0))) {
                    memset(lr.pBits, i, 256 * 4);
                    IDirect3DTexture9_UnlockRect(tx[i], 0);
                }
            }
            if (round == 1) held = avail_virtual();
            for (int i = 0; i < 32; i++) if (tx[i]) IDirect3DTexture9_Release(tx[i]);
            if (round == 1) after = avail_virtual();
        }
        printf("D9NPROBE addr32: available %llu MB before, %llu MB with 32 x 256 KB managed textures, %llu MB after their release\n",
               before >> 20, held >> 20, after >> 20);
        CHECK(held >= before || before - held <= (48ull << 20), "32 x 256 KB textures used %llu MB of address space", (before - held) >> 20);
        CHECK(after + (8ull << 20) >= before, "their release gave the address space back (%llu MB short)", before > after ? (before - after) >> 20 : 0);
    }

    printf("D9NPROBE final device Release: %lu\n", IDirect3DDevice9_Release(dev));
    IDirect3D9_Release(d3d);
    dev = NULL;

    { /* D3D9Ex */
        IDirect3D9Ex *ex = NULL;
        IDirect3DDevice9Ex *dx = NULL;
        hr = create9ex(D3D_SDK_VERSION, &ex);
        CHECK(hr == D3D_OK && ex, "Direct3DCreate9Ex %#lx", hr);
        if (ex) {
            pp = params(hwnd, 320, 240);
            hr = IDirect3D9Ex_CreateDeviceEx(ex, D3DADAPTER_DEFAULT, D3DDEVTYPE_HAL, hwnd, D3DCREATE_HARDWARE_VERTEXPROCESSING, &pp, NULL, &dx);
            CHECK(hr == D3D_OK && dx, "CreateDeviceEx %#lx", hr);
            if (dx) {
                CHECK((*(void ***)dx)[0] == (void *)GetProcAddress(dll, "vmm_w64_IUnknown_QueryInterface"), "the Ex device is native");
                UINT lat = 0;
                CHECK(IDirect3DDevice9Ex_SetMaximumFrameLatency(dx, 2) == D3D_OK
                          && IDirect3DDevice9Ex_GetMaximumFrameLatency(dx, &lat) == D3D_OK && lat == 2,
                      "Set/GetMaximumFrameLatency %u", lat);
                CHECK(IDirect3DDevice9Ex_WaitForVBlank(dx, 0) == D3D_OK, "WaitForVBlank");
                hr = IDirect3DDevice9Ex_CheckDeviceState(dx, hwnd);
                CHECK(hr == D3D_OK || hr == S_PRESENT_OCCLUDED, "CheckDeviceState %#lx", hr);
                pp = params(hwnd, 256, 128);
                hr = IDirect3DDevice9Ex_ResetEx(dx, &pp, NULL);
                CHECK(hr == D3D_OK, "ResetEx %#lx", hr);
                hr = IDirect3DDevice9Ex_PresentEx(dx, NULL, NULL, NULL, NULL, 0);
                CHECK(SUCCEEDED(hr), "PresentEx %#lx", hr);
                printf("D9NPROBE final Ex device Release: %lu\n", IDirect3DDevice9Ex_Release(dx));
            }
            IDirect3D9Ex_Release(ex);
        }
    }

out:
    if (hwnd) DestroyWindow(hwnd);
    printf("%s checks=%d fails=%d\n", fails ? "D9NPROBE FAIL" : "D9NPROBE PASS", checks, fails);
    return fails != 0;
}
