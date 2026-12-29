/* d8lifeprobe (WP-20, and WP-29 (6) c): Direct3D 8 object lifetimes, LockRect, CopyRects, render states after
 * Reset, the x87 control word (F8-1 to F8-4, F8-8 of d3d9-tables.md) and a Direct3D 8 declaration that binds one
 * register twice (D8-3); step 11 (13 Nov 2026) CopyRects of DXT1 rectangles on and off the 4 x 4 grid (F8-4a). Our
 * own probe, written from Microsoft's DirectX 8 documentation (IUnknown::AddRef and
 * Release return the new count; GetBackBuffer, GetRenderTarget, GetDepthStencilSurface, GetSurfaceLevel,
 * GetCubeMapSurface, GetVolumeLevel and IDirect3DSwapChain8::GetBackBuffer increase the reference count;
 * IDirect3D8::CreateDevice and D3DCREATE_FPU_PRESERVE; Reset; LockRect; CopyRects; CreateVertexShader and the
 * D3DVSD_* declaration tokens) and the SDK headers.
 * Each step runs in a child process of the probe (argv: step <n>), so that a crash ends only that step and is
 * reported as "CHILD step=<n> exit=<code>". A count is read as AddRef() followed by Release(). Every line is printed
 * before the call that could crash on a freed object.
 * d3d8.dll is loaded at run time; a 64-bit process gets no IDirect3D8 on Windows, so the oracle runs it on x86.
 * Build: i686-w64-mingw32-gcc -O1 -Wall -static -D__USE_MINGW_ANSI_STDIO=1 d8lifeprobe.c -luser32 -lgdi32 */
#define INITGUID
#include <windows.h>
#include <d3d8.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define W 64
#define H(x) ((unsigned long)(x))

static IDirect3D8 *d8;
static IDirect3DDevice8 *dev;
static HWND win, win2;
static D3DPRESENT_PARAMETERS pp;
static D3DDEVTYPE type = D3DDEVTYPE_HAL;

static ULONG cnt(void *p)
{
    IUnknown *u = p;
    u->lpVtbl->AddRef(u);
    return u->lpVtbl->Release(u);
}

static ULONG rel(void *p)
{
    IUnknown *u = p;
    return u->lpVtbl->Release(u);
}

static WORD getcw(void)
{
    WORD w = 0;
#if defined(__i386__) || defined(__x86_64__)
    __asm__ __volatile__("fnstcw %0" : "=m"(w));
#endif
    return w;
}

static void setcw(WORD w)
{
#if defined(__i386__) || defined(__x86_64__)
    __asm__ __volatile__("fnclex\n\tfldcw %0" : : "m"(w));
#else
    (void)w;
#endif
}

static HRESULT make(DWORD flags)
{
    D3DDISPLAYMODE dm;
    HRESULT hr;
    IDirect3D8_GetAdapterDisplayMode(d8, 0, &dm);
    memset(&pp, 0, sizeof(pp));
    pp.Windowed = TRUE;
    pp.SwapEffect = D3DSWAPEFFECT_COPY;
    pp.BackBufferWidth = W;
    pp.BackBufferHeight = W;
    pp.BackBufferFormat = D3DFMT_X8R8G8B8;
    pp.BackBufferCount = 1;
    pp.EnableAutoDepthStencil = TRUE;
    pp.AutoDepthStencilFormat = D3DFMT_D16;
    pp.Flags = D3DPRESENTFLAG_LOCKABLE_BACKBUFFER;
    pp.hDeviceWindow = win;
    if (FAILED(IDirect3D8_CheckDepthStencilMatch(d8, 0, type, dm.Format, D3DFMT_X8R8G8B8, D3DFMT_D16)))
        pp.AutoDepthStencilFormat = D3DFMT_D24S8;
    hr = IDirect3D8_CreateDevice(d8, 0, type, win, D3DCREATE_SOFTWARE_VERTEXPROCESSING | flags, &pp, &dev);
    if (FAILED(hr) && type == D3DDEVTYPE_HAL) {
        type = D3DDEVTYPE_REF;
        hr = IDirect3D8_CreateDevice(d8, 0, type, win, D3DCREATE_SOFTWARE_VERTEXPROCESSING | flags, &pp, &dev);
    }
    if (FAILED(hr)) dev = NULL;
    return hr;
}

/* step 1: the device's own surfaces and every Create* kind */
static void step1(void)
{
    IDirect3DSurface8 *bb = NULL, *bb2 = NULL, *ds = NULL, *rt = NULL;
    HRESULT hr;
    printf("L1 created dev=%lu\n", H(cnt(dev)));
    hr = IDirect3DDevice8_GetBackBuffer(dev, 0, D3DBACKBUFFER_TYPE_MONO, &bb);
    printf("L1 getbackbuffer hr=%08lx bb=%lu dev=%lu\n", H(hr), H(bb ? cnt(bb) : 0), H(cnt(dev)));
    hr = IDirect3DDevice8_GetDepthStencilSurface(dev, &ds);
    printf("L1 getdepthstencil hr=%08lx ds=%lu dev=%lu\n", H(hr), H(ds ? cnt(ds) : 0), H(cnt(dev)));
    hr = IDirect3DDevice8_GetRenderTarget(dev, &rt);
    printf("L1 getrendertarget hr=%08lx rt=%lu same-as-bb=%d bb=%lu dev=%lu\n", H(hr), H(rt ? cnt(rt) : 0),
           rt == bb, H(bb ? cnt(bb) : 0), H(cnt(dev)));
    if (rt) printf("L1 release rt=%lu dev=%lu\n", H(rel(rt)), H(cnt(dev)));
    if (ds) printf("L1 release ds=%lu dev=%lu\n", H(rel(ds)), H(cnt(dev)));
    if (bb) {
        printf("L1 release bb=%lu dev=%lu\n", H(rel(bb)), H(cnt(dev)));
        hr = IDirect3DDevice8_GetBackBuffer(dev, 0, D3DBACKBUFFER_TYPE_MONO, &bb2);
        printf("L1 getbackbuffer-again hr=%08lx same=%d bb=%lu dev=%lu\n", H(hr), bb2 == bb,
               H(bb2 ? cnt(bb2) : 0), H(cnt(dev)));
        if (bb2) printf("L1 release bb-again=%lu dev=%lu\n", H(rel(bb2)), H(cnt(dev)));
    }
    {
        void *o[8] = {0};
        static const char *const n[8] = {"texture", "cubetexture", "volumetexture", "vertexbuffer",
                                         "indexbuffer", "imagesurface", "rendertarget", "depthstencil"};
        HRESULT h[8];
        h[0] = IDirect3DDevice8_CreateTexture(dev, W, W, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED,
                                              (IDirect3DTexture8 **)&o[0]);
        h[1] = IDirect3DDevice8_CreateCubeTexture(dev, 16, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED,
                                                  (IDirect3DCubeTexture8 **)&o[1]);
        h[2] = IDirect3DDevice8_CreateVolumeTexture(dev, 16, 16, 4, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED,
                                                    (IDirect3DVolumeTexture8 **)&o[2]);
        h[3] = IDirect3DDevice8_CreateVertexBuffer(dev, 256, 0, 0, D3DPOOL_MANAGED, (IDirect3DVertexBuffer8 **)&o[3]);
        h[4] = IDirect3DDevice8_CreateIndexBuffer(dev, 256, 0, D3DFMT_INDEX16, D3DPOOL_MANAGED,
                                                  (IDirect3DIndexBuffer8 **)&o[4]);
        h[5] = IDirect3DDevice8_CreateImageSurface(dev, W, W, D3DFMT_A8R8G8B8, (IDirect3DSurface8 **)&o[5]);
        h[6] = IDirect3DDevice8_CreateRenderTarget(dev, W, W, D3DFMT_X8R8G8B8, D3DMULTISAMPLE_NONE, TRUE,
                                                   (IDirect3DSurface8 **)&o[6]);
        h[7] = IDirect3DDevice8_CreateDepthStencilSurface(dev, W, W, pp.AutoDepthStencilFormat, D3DMULTISAMPLE_NONE,
                                                          (IDirect3DSurface8 **)&o[7]);
        for (int i = 0; i < 8; i++)
            printf("L1 create %s hr=%08lx obj=%lu dev=%lu\n", n[i], H(h[i]), H(o[i] ? cnt(o[i]) : 0), H(cnt(dev)));
        for (int i = 0; i < 8; i++)
            if (o[i]) printf("L1 release %s=%lu dev=%lu\n", n[i], H(rel(o[i])), H(cnt(dev)));
    }
}

/* step 2: a level of each texture kind, the texture released while the level is held */
static void step2(void)
{
    for (int k = 0; k < 3; k++) {
        static const char *const n[3] = {"texture", "cubetexture", "volumetexture"};
        void *t = NULL, *s = NULL, *c = NULL;
        HRESULT hr, hd = 0, hc = 0;
        if (k == 0) hr = IDirect3DDevice8_CreateTexture(dev, W, W, 3, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED,
                                                        (IDirect3DTexture8 **)&t);
        else if (k == 1) hr = IDirect3DDevice8_CreateCubeTexture(dev, 16, 3, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED,
                                                                 (IDirect3DCubeTexture8 **)&t);
        else hr = IDirect3DDevice8_CreateVolumeTexture(dev, 16, 16, 4, 3, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED,
                                                       (IDirect3DVolumeTexture8 **)&t);
        printf("L2 %s create=%08lx tex=%lu dev=%lu\n", n[k], H(hr), H(t ? cnt(t) : 0), H(cnt(dev)));
        if (!t) continue;
        if (k == 0) hr = IDirect3DTexture8_GetSurfaceLevel((IDirect3DTexture8 *)t, 1, (IDirect3DSurface8 **)&s);
        else if (k == 1) hr = IDirect3DCubeTexture8_GetCubeMapSurface((IDirect3DCubeTexture8 *)t,
                                                                      D3DCUBEMAP_FACE_POSITIVE_X, 1,
                                                                      (IDirect3DSurface8 **)&s);
        else hr = IDirect3DVolumeTexture8_GetVolumeLevel((IDirect3DVolumeTexture8 *)t, 1, (IDirect3DVolume8 **)&s);
        printf("L2 %s getlevel=%08lx tex=%lu level=%lu dev=%lu\n", n[k], H(hr), H(cnt(t)), H(s ? cnt(s) : 0),
               H(cnt(dev)));
        if (!s) { rel(t); continue; }
        printf("L2 %s level-addref=%lu level-release=%lu tex=%lu\n", n[k], H(((IUnknown *)s)->lpVtbl->AddRef(s)),
               H(rel(s)), H(cnt(t)));
        printf("L2 %s release-tex=%lu dev=%lu\n", n[k], H(rel(t)), H(cnt(dev)));
        if (k == 2) {
            D3DVOLUME_DESC vd;
            hd = IDirect3DVolume8_GetDesc((IDirect3DVolume8 *)s, &vd);
            printf("L2 %s level-getdesc=%08lx\n", n[k], H(hd));
            hc = IDirect3DVolume8_GetContainer((IDirect3DVolume8 *)s, &IID_IDirect3DVolumeTexture8, &c);
        } else {
            D3DSURFACE_DESC sd;
            hd = IDirect3DSurface8_GetDesc((IDirect3DSurface8 *)s, &sd);
            printf("L2 %s level-getdesc=%08lx\n", n[k], H(hd));
            hc = IDirect3DSurface8_GetContainer((IDirect3DSurface8 *)s,
                                                k ? &IID_IDirect3DCubeTexture8 : &IID_IDirect3DTexture8, &c);
        }
        printf("L2 %s level-getcontainer=%08lx same-as-tex=%d level=%lu\n", n[k], H(hc), c == t, H(cnt(s)));
        if (c) printf("L2 %s release-container=%lu\n", n[k], H(rel(c)));
        printf("L2 %s release-level=%lu dev=%lu\n", n[k], H(rel(s)), H(cnt(dev)));
    }
}

/* step 3: an additional swap chain released while its back buffer is held */
static void step3(void)
{
    D3DPRESENT_PARAMETERS p2 = pp;
    IDirect3DSwapChain8 *sc = NULL;
    IDirect3DSurface8 *b = NULL;
    D3DSURFACE_DESC sd;
    HRESULT hr;
    p2.BackBufferWidth = 32;
    p2.BackBufferHeight = 32;
    p2.EnableAutoDepthStencil = FALSE;
    p2.hDeviceWindow = win2;
    hr = IDirect3DDevice8_CreateAdditionalSwapChain(dev, &p2, &sc);
    printf("L3 createswapchain=%08lx sc=%lu dev=%lu\n", H(hr), H(sc ? cnt(sc) : 0), H(cnt(dev)));
    if (!sc) return;
    hr = IDirect3DSwapChain8_GetBackBuffer(sc, 0, D3DBACKBUFFER_TYPE_MONO, &b);
    printf("L3 getbackbuffer=%08lx bb=%lu sc=%lu dev=%lu\n", H(hr), H(b ? cnt(b) : 0), H(cnt(sc)), H(cnt(dev)));
    printf("L3 release-sc=%lu dev=%lu\n", H(rel(sc)), H(cnt(dev)));
    if (!b) return;
    printf("L3 bb=%lu\n", H(cnt(b)));
    printf("L3 bb-getdesc=%08lx\n", H(IDirect3DSurface8_GetDesc(b, &sd)));
    hr = IDirect3DDevice8_Reset(dev, &pp);
    printf("L3 reset-while-held=%08lx bb=%lu dev=%lu\n", H(hr), H(cnt(b)), H(cnt(dev)));
    printf("L3 release-bb=%lu dev=%lu\n", H(rel(b)), H(cnt(dev)));
}

/* step 4: Reset while the application holds the back buffer */
static void step4(void)
{
    IDirect3DSurface8 *bb = NULL;
    HRESULT hr = IDirect3DDevice8_GetBackBuffer(dev, 0, D3DBACKBUFFER_TYPE_MONO, &bb);
    printf("L4 getbackbuffer=%08lx bb=%lu dev=%lu\n", H(hr), H(bb ? cnt(bb) : 0), H(cnt(dev)));
    hr = IDirect3DDevice8_Reset(dev, &pp);
    printf("L4 reset-while-held=%08lx dev=%lu\n", H(hr), H(cnt(dev)));
    if (bb) {
        printf("L4 bb=%lu\n", H(cnt(bb)));
        printf("L4 release-bb=%lu dev=%lu\n", H(rel(bb)), H(cnt(dev)));
    }
    hr = IDirect3DDevice8_Reset(dev, &pp);
    printf("L4 reset-after-release=%08lx dev=%lu\n", H(hr), H(cnt(dev)));
    hr = IDirect3DDevice8_GetBackBuffer(dev, 0, D3DBACKBUFFER_TYPE_MONO, &bb);
    printf("L4 getbackbuffer-after-reset=%08lx bb=%lu dev=%lu\n", H(hr), H(bb ? cnt(bb) : 0), H(cnt(dev)));
    if (SUCCEEDED(hr)) printf("L4 release-bb2=%lu dev=%lu\n", H(rel(bb)), H(cnt(dev)));
}

/* step 5: the device released while a texture is held */
static void step5(void)
{
    IDirect3DTexture8 *t = NULL;
    IDirect3DDevice8 *d = NULL;
    HRESULT hr = IDirect3DDevice8_CreateTexture(dev, W, W, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED, &t);
    printf("L5 create=%08lx tex=%lu dev=%lu\n", H(hr), H(t ? cnt(t) : 0), H(cnt(dev)));
    if (!t) return;
    printf("L5 release-dev=%lu\n", H(rel(dev)));
    hr = IDirect3DTexture8_GetDevice(t, &d);
    printf("L5 getdevice=%08lx same=%d\n", H(hr), d == dev);
    if (d) {
        printf("L5 dev=%lu\n", H(cnt(d)));
        printf("L5 release-dev-again=%lu\n", H(rel(d)));
    }
    printf("L5 release-tex=%lu\n", H(rel(t)));
    dev = NULL;
}

/* step 6: LockRect rectangles on a managed texture level and an image surface */
static void step6(void)
{
    static const RECT rs[6] = {{0, 0, 64, 64}, {60, 60, 70, 70}, {10, 10, 5, 5}, {0, 0, 0, 0}, {-1, 0, 4, 4},
                               {0, 0, 4, 4}};
    static const char *const rn[7] = {"null", "0,0,64,64", "60,60,70,70", "10,10,5,5", "0,0,0,0", "-1,0,4,4",
                                      "second"};
    IDirect3DTexture8 *t = NULL;
    IDirect3DSurface8 *s = NULL;
    HRESULT ht = IDirect3DDevice8_CreateTexture(dev, W, W, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED, &t);
    HRESULT hs = IDirect3DDevice8_CreateImageSurface(dev, W, W, D3DFMT_A8R8G8B8, &s);
    printf("L6 create texture=%08lx imagesurface=%08lx\n", H(ht), H(hs));
    for (int o = 0; o < 2; o++) {
        BYTE *base = NULL;
        D3DLOCKED_RECT lr;
        if ((o == 0 && !t) || (o == 1 && !s)) continue;
        for (int i = 0; i < 7; i++) {
            const RECT *r = i == 0 || i == 6 ? NULL : &rs[i - 1];
            HRESULT hr, h2 = 0;
            D3DLOCKED_RECT l2;
            lr.Pitch = 0x55555555;
            lr.pBits = (void *)(ULONG_PTR)0x66666666;
            hr = o ? IDirect3DSurface8_LockRect(s, &lr, r, 0) : IDirect3DTexture8_LockRect(t, 0, &lr, r, 0);
            if (i == 6 && SUCCEEDED(hr)) {
                l2.Pitch = 0x55555555;
                l2.pBits = (void *)(ULONG_PTR)0x66666666;
                h2 = o ? IDirect3DSurface8_LockRect(s, &l2, NULL, 0) : IDirect3DTexture8_LockRect(t, 0, &l2, NULL, 0);
                printf("L6 %s %s first=%08lx hr=%08lx pitch=", o ? "imagesurface" : "texture", rn[i], H(hr), H(h2));
                lr = l2;
                hr = h2;
            } else
                printf("L6 %s %s hr=%08lx pitch=", o ? "imagesurface" : "texture", rn[i], H(hr));
            if (lr.Pitch == 0x55555555) printf("preset"); else printf("%ld", (long)lr.Pitch);
            if (lr.pBits == (void *)(ULONG_PTR)0x66666666) printf(" bits=preset\n");
            else if (!lr.pBits) printf(" bits=null\n");
            else if (i == 0) { base = lr.pBits; printf(" bits=base\n"); }
            else if (base) printf(" bits=base%+ld\n", (long)((BYTE *)lr.pBits - base));
            else printf(" bits=set\n");
            if (SUCCEEDED(hr) || i == 6) {
                if (o) IDirect3DSurface8_UnlockRect(s); else IDirect3DTexture8_UnlockRect(t, 0);
            }
        }
    }
    if (t) rel(t);
    if (s) rel(s);
}

/* step 7: CopyRects between two system-memory surfaces */
static void step7(void)
{
    IDirect3DSurface8 *a = NULL, *b = NULL;
    static const RECT re = {4, 4, 4, 8}, ri = {8, 0, 4, 4}, r0 = {0, 0, 4, 4};
    static const POINT pt = {8, 8};
    HRESULT h1 = IDirect3DDevice8_CreateImageSurface(dev, W, W, D3DFMT_X8R8G8B8, &a);
    HRESULT h2 = IDirect3DDevice8_CreateImageSurface(dev, W, W, D3DFMT_X8R8G8B8, &b);
    printf("L7 create %08lx %08lx\n", H(h1), H(h2));
    if (!a || !b) return;
    for (int c = 0; c < 4; c++) {
        static const char *const n[4] = {"empty", "inverted", "null-rects", "count0"};
        D3DLOCKED_RECT lr;
        HRESULT hr;
        int fx = -1, fy = -1;
        IDirect3DSurface8 *sf[2] = {a, b};
        for (int k = 0; k < 2; k++)
            if (SUCCEEDED(IDirect3DSurface8_LockRect(sf[k], &lr, NULL, 0))) {
                for (int y = 0; y < W; y++) memset((BYTE *)lr.pBits + y * lr.Pitch, 0, W * 4);
                if (!k) {
                    ((DWORD *)((BYTE *)lr.pBits + 5 * lr.Pitch))[5] = 0x00123456;
                    ((DWORD *)((BYTE *)lr.pBits + 0 * lr.Pitch))[0] = 0x00654321;
                }
                IDirect3DSurface8_UnlockRect(sf[k]);
            }
        if (c == 0) hr = IDirect3DDevice8_CopyRects(dev, a, &re, 1, b, &pt);
        else if (c == 1) hr = IDirect3DDevice8_CopyRects(dev, a, &ri, 1, b, &pt);
        else if (c == 2) hr = IDirect3DDevice8_CopyRects(dev, a, NULL, 0, b, &pt);
        else hr = IDirect3DDevice8_CopyRects(dev, a, &r0, 0, b, &pt);
        if (SUCCEEDED(IDirect3DSurface8_LockRect(b, &lr, NULL, D3DLOCK_READONLY))) {
            int gx = -1, gy = -1;
            for (int y = 0; y < W; y++)
                for (int x = 0; x < W; x++) {
                    DWORD v = ((DWORD *)((BYTE *)lr.pBits + y * lr.Pitch))[x] & 0xFFFFFF;
                    if (v == 0x123456 && fx < 0) { fx = x; fy = y; }
                    if (v == 0x654321 && gx < 0) { gx = x; gy = y; }
                }
            IDirect3DSurface8_UnlockRect(b);
            printf("L7 %s hr=%08lx mark5,5-at=%d,%d mark0,0-at=%d,%d\n", n[c], H(hr), fx, fy, gx, gy);
        } else
            printf("L7 %s hr=%08lx unreadable\n", n[c], H(hr));
    }
    rel(a);
    rel(b);
}

/* step 8: render states after CreateDevice, and after Reset */
static void step8(void)
{
    static const D3DRENDERSTATETYPE rs[4] = {10, 30, 40, 164};
    HRESULT hr;
    for (int i = 0; i < 4; i++) {
        DWORD v = 0xdeadbeef;
        IDirect3DDevice8_GetRenderState(dev, rs[i], &v);
        printf("L8 created rs%u=%08lx\n", (unsigned)rs[i], H(v));
        IDirect3DDevice8_SetRenderState(dev, rs[i], 7);
    }
    hr = IDirect3DDevice8_Reset(dev, &pp);
    printf("L8 reset=%08lx\n", H(hr));
    for (int i = 0; i < 4; i++) {
        DWORD v = 0xdeadbeef;
        IDirect3DDevice8_GetRenderState(dev, rs[i], &v);
        printf("L8 after-reset rs%u=%08lx\n", (unsigned)rs[i], H(v));
    }
}

/* step 9: the x87 control word around CreateDevice and later calls, without and with D3DCREATE_FPU_PRESERVE */
static void step9(void)
{
    for (int f = 0; f < 2; f++) {
        HRESULT hr;
        IDirect3DSurface8 *bb = NULL;
        setcw(0x27F);
        hr = make(f ? D3DCREATE_FPU_PRESERVE : 0);
        printf("L9 %s create=%08lx cw-after-create=%04x\n", f ? "preserve" : "default", H(hr), getcw());
        if (!dev) continue;
        setcw(0x27F);
        IDirect3DDevice8_SetRenderState(dev, D3DRS_LIGHTING, FALSE);
        printf("L9 %s cw-after-setrenderstate=%04x\n", f ? "preserve" : "default", getcw());
        setcw(0x27F);
        IDirect3DDevice8_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0, 1.0f, 0);
        printf("L9 %s cw-after-clear=%04x\n", f ? "preserve" : "default", getcw());
        setcw(0x27F);
        IDirect3DDevice8_GetBackBuffer(dev, 0, D3DBACKBUFFER_TYPE_MONO, &bb);
        printf("L9 %s cw-after-getbackbuffer=%04x\n", f ? "preserve" : "default", getcw());
        if (bb) rel(bb);
        setcw(0x27F);
        IDirect3DDevice8_Present(dev, NULL, NULL, NULL, NULL);
        printf("L9 %s cw-after-present=%04x\n", f ? "preserve" : "default", getcw());
        setcw(0x27F);
        hr = IDirect3DDevice8_Reset(dev, &pp);
        printf("L9 %s reset=%08lx cw-after-reset=%04x\n", f ? "preserve" : "default", H(hr), getcw());
        setcw(0x27F);
        rel(dev);
        dev = NULL;
        printf("L9 %s cw-after-release=%04x\n", f ? "preserve" : "default", getcw());
    }
}

/* step 10 (WP-29 (6) c, D8-3): a declaration that binds one register twice; the centre pixel shows which binding
 * the device reads (clear colour 0x000000ff blue, red 0x00ff0000 from the first binding, green from the second) */
static DWORD centre(void)
{
    IDirect3DSurface8 *bb = NULL;
    D3DLOCKED_RECT lr;
    DWORD px = 0xFFFFFFFF;
    if (SUCCEEDED(IDirect3DDevice8_GetBackBuffer(dev, 0, D3DBACKBUFFER_TYPE_MONO, &bb))) {
        if (SUCCEEDED(IDirect3DSurface8_LockRect(bb, &lr, NULL, D3DLOCK_READONLY))) {
            px = ((DWORD *)((BYTE *)lr.pBits + (W / 2) * lr.Pitch))[W / 2] & 0x00FFFFFF;
            IDirect3DSurface8_UnlockRect(bb);
        }
        rel(bb);
    }
    return px;
}

static IDirect3DVertexBuffer8 *vbuf(const void *data, UINT size)
{
    IDirect3DVertexBuffer8 *vb = NULL;
    BYTE *p;
    if (FAILED(IDirect3DDevice8_CreateVertexBuffer(dev, size, 0, 0, D3DPOOL_MANAGED, &vb))) return NULL;
    if (SUCCEEDED(IDirect3DVertexBuffer8_Lock(vb, 0, size, &p, 0))) {
        memcpy(p, data, size);
        IDirect3DVertexBuffer8_Unlock(vb);
    }
    return vb;
}

static void draw_case(const char *name, const DWORD *decl, IDirect3DVertexBuffer8 *v0, UINT s0,
                      IDirect3DVertexBuffer8 *v1, UINT s1)
{
    DWORD h = 0;
    HRESULT hr = IDirect3DDevice8_CreateVertexShader(dev, decl, NULL, &h, 0);
    HRESULT hs = 0, hd = 0;
    DWORD px = 0xFFFFFFFF;
    if (SUCCEEDED(hr)) {
        IDirect3DDevice8_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0x000000FF, 1.0f, 0);
        IDirect3DDevice8_BeginScene(dev);
        hs = IDirect3DDevice8_SetVertexShader(dev, h);
        IDirect3DDevice8_SetStreamSource(dev, 0, v0, s0);
        if (v1) IDirect3DDevice8_SetStreamSource(dev, 1, v1, s1);
        hd = IDirect3DDevice8_DrawPrimitive(dev, D3DPT_TRIANGLELIST, 0, 1);
        IDirect3DDevice8_EndScene(dev);
        px = centre();
        IDirect3DDevice8_SetStreamSource(dev, 1, NULL, 0);
        IDirect3DDevice8_SetVertexShader(dev, D3DFVF_XYZ);
        IDirect3DDevice8_DeleteVertexShader(dev, h);
    }
    printf("L10 %s create=%08lx set=%08lx draw=%08lx px=%06lx\n", name, H(hr), H(hs), H(hd), H(px));
}

static void step11(void)
{
    static const struct { const char *name; RECT r; POINT p; } cs[6] = {
        {"grid", {4, 4, 8, 8}, {8, 8}},      {"rect-off", {2, 2, 6, 6}, {8, 8}}, {"point-off", {4, 4, 8, 8}, {6, 6}},
        {"end-edge", {12, 12, 16, 16}, {0, 0}},
        {"end-off", {4, 4, 7, 7}, {8, 8}}, {"two-blocks", {0, 0, 8, 4}, {4, 8}}};
    for (int c = 0; c < 6; c++) {
        IDirect3DSurface8 *a = NULL, *b = NULL;
        D3DLOCKED_RECT lr;
        HRESULT h1 = IDirect3DDevice8_CreateImageSurface(dev, 16, 16, D3DFMT_DXT1, &a);
        HRESULT h2 = IDirect3DDevice8_CreateImageSurface(dev, 16, 16, D3DFMT_DXT1, &b);
        HRESULT hr;
        char map[80] = "unreadable";
        int pitch = -1;
        if (!a || !b) {
            printf("L11 %s create %08lx %08lx\n", cs[c].name, H(h1), H(h2));
            if (a) rel(a);
            if (b) rel(b);
            continue;
        }
        if (SUCCEEDED(IDirect3DSurface8_LockRect(a, &lr, NULL, 0))) {
            for (int by = 0; by < 4; by++)
                for (int bx = 0; bx < 4; bx++) memset((BYTE *)lr.pBits + by * lr.Pitch + bx * 8, by * 4 + bx + 1, 8);
            IDirect3DSurface8_UnlockRect(a);
        }
        if (SUCCEEDED(IDirect3DSurface8_LockRect(b, &lr, NULL, 0))) {
            for (int by = 0; by < 4; by++) memset((BYTE *)lr.pBits + by * lr.Pitch, 0, 32);
            IDirect3DSurface8_UnlockRect(b);
        }
        hr = IDirect3DDevice8_CopyRects(dev, a, &cs[c].r, 1, b, &cs[c].p);
        if (SUCCEEDED(IDirect3DSurface8_LockRect(b, &lr, NULL, D3DLOCK_READONLY))) {
            int o = 0;
            pitch = lr.Pitch;
            for (int by = 0; by < 4; by++) {
                for (int bx = 0; bx < 4; bx++)
                    o += sprintf(map + o, "%02x", ((BYTE *)lr.pBits)[by * lr.Pitch + bx * 8]);
                if (by < 3) map[o++] = '/';
            }
            map[o] = 0;
            IDirect3DSurface8_UnlockRect(b);
        }
        printf("L11 %s hr=%08lx pitch=%d map=%s\n", cs[c].name, H(hr), pitch, map);
        rel(a);
        rel(b);
    }
}

static void step10(void)
{
    struct { float x, y, z; DWORD c; } one[3] = {{-1, -1, 0.5f, 0xFFFF0000}, {-1, 3, 0.5f, 0xFFFF0000},
                                                 {3, -1, 0.5f, 0xFFFF0000}};
    struct { float x, y, z, x2, y2, z2; DWORD c; } twice[3] = {{-1, -1, 0.5f, 5, 5, 0.5f, 0xFFFF0000},
                                                               {-1, 3, 0.5f, 5, 5, 0.5f, 0xFFFF0000},
                                                               {3, -1, 0.5f, 5, 5, 0.5f, 0xFFFF0000}};
    DWORD green[3] = {0xFF00FF00, 0xFF00FF00, 0xFF00FF00};
    static const DWORD d_one[] = {D3DVSD_STREAM(0), D3DVSD_REG(0, D3DVSDT_FLOAT3), D3DVSD_REG(5, D3DVSDT_D3DCOLOR),
                                  D3DVSD_END()};
    static const DWORD d_pos2[] = {D3DVSD_STREAM(0), D3DVSD_REG(0, D3DVSDT_FLOAT3), D3DVSD_REG(0, D3DVSDT_FLOAT3),
                                   D3DVSD_REG(5, D3DVSDT_D3DCOLOR), D3DVSD_END()};
    static const DWORD d_col2[] = {D3DVSD_STREAM(0), D3DVSD_REG(0, D3DVSDT_FLOAT3), D3DVSD_REG(5, D3DVSDT_D3DCOLOR),
                                   D3DVSD_STREAM(1), D3DVSD_REG(5, D3DVSDT_D3DCOLOR), D3DVSD_END()};
    IDirect3DVertexBuffer8 *vo = vbuf(one, sizeof(one)), *vt = vbuf(twice, sizeof(twice)),
                           *vg = vbuf(green, sizeof(green));
    IDirect3DDevice8_SetRenderState(dev, D3DRS_LIGHTING, FALSE);
    IDirect3DDevice8_SetRenderState(dev, D3DRS_CULLMODE, D3DCULL_NONE);
    IDirect3DDevice8_SetRenderState(dev, D3DRS_ZENABLE, D3DZB_FALSE);
    printf("L10 buffers %d %d %d\n", vo != NULL, vt != NULL, vg != NULL);
    if (vo) draw_case("control", d_one, vo, sizeof(one[0]), NULL, 0);
    if (vt) draw_case("reg0-twice-stream0", d_pos2, vt, sizeof(twice[0]), NULL, 0);
    if (vo && vg) draw_case("reg5-streams0and1", d_col2, vo, sizeof(one[0]), vg, sizeof(DWORD));
    if (vo) rel(vo);
    if (vt) rel(vt);
    if (vg) rel(vg);
}

static int step_main(int n)
{
    HRESULT hr = 0;
    if (n != 9) {
        hr = make(0);
        printf("L%d device=%s create=%08lx\n", n, type == D3DDEVTYPE_HAL ? "hal" : "ref", H(hr));
        if (!dev) return 2;
    }
    switch (n) {
    case 1: step1(); break;
    case 2: step2(); break;
    case 3: step3(); break;
    case 4: step4(); break;
    case 5: step5(); break;
    case 6: step6(); break;
    case 7: step7(); break;
    case 8: step8(); break;
    case 9: step9(); break;
    case 10: step10(); break;
    case 11: step11(); break;
    }
    if (dev) printf("L%d release-dev=%lu\n", n, H(rel(dev)));
    printf("L%d done\n", n);
    return 0;
}

static void child(int n)
{
    char path[MAX_PATH], cmd[MAX_PATH + 32];
    STARTUPINFOA si;
    PROCESS_INFORMATION pi;
    DWORD w, code = 0;
    GetModuleFileNameA(NULL, path, MAX_PATH);
    snprintf(cmd, sizeof(cmd), "\"%s\" step %d", path, n);
    memset(&si, 0, sizeof(si));
    si.cb = sizeof(si);
    si.dwFlags = STARTF_USESTDHANDLES;
    si.hStdInput = GetStdHandle(STD_INPUT_HANDLE);
    si.hStdOutput = GetStdHandle(STD_OUTPUT_HANDLE);
    si.hStdError = GetStdHandle(STD_ERROR_HANDLE);
    SetHandleInformation(si.hStdOutput, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
    SetHandleInformation(si.hStdError, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
    fflush(stdout);
    if (!CreateProcessA(NULL, cmd, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi)) {
        printf("CHILD step=%d spawn-error=%lu\n", n, H(GetLastError()));
        return;
    }
    w = WaitForSingleObject(pi.hProcess, 20000);
    if (w == WAIT_TIMEOUT) {
        TerminateProcess(pi.hProcess, 1);
        printf("CHILD step=%d hung (killed after 20 s)\n", n);
    } else {
        GetExitCodeProcess(pi.hProcess, &code);
        printf("CHILD step=%d exit=%08lx\n", n, H(code));
    }
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
}

int main(int argc, char **argv)
{
    HMODULE m;
    IDirect3D8 *(WINAPI *create)(UINT);
    setvbuf(stdout, NULL, _IONBF, 0);
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    if (argc == 1) {
        printf("# d8lifeprobe 1, %d-bit\n", (int)(sizeof(void *) * 8));
        for (int n = 1; n <= 11; n++) child(n);
        printf("# d8lifeprobe done\n");
        return 0;
    }
    if (argc != 3 || strcmp(argv[1], "step")) return 3;
    m = LoadLibraryA("d3d8.dll");
    create = m ? (IDirect3D8 *(WINAPI *)(UINT))(void *)GetProcAddress(m, "Direct3DCreate8") : NULL;
    d8 = create ? create(D3D_SDK_VERSION) : NULL;
    if (!d8) {
        printf("L%s no-d3d8 %s\n", argv[2], !m ? "load" : !create ? "export" : "create");
        return 4;
    }
    win = CreateWindowA("static", "d8lifeprobe", WS_OVERLAPPEDWINDOW, 0, 0, W + 16, W + 39, 0, 0, 0, 0);
    win2 = CreateWindowA("static", "d8lifeprobe2", WS_OVERLAPPEDWINDOW, 100, 0, 48, 71, 0, 0, 0, 0);
    return step_main(atoi(argv[2]));
}
