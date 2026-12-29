/* resprobe: lock rectangles and boxes, the pitch of ATI1N / ATI2N, and DirectDraw cube maps with some faces
 * (d3d9-tables.md section L; windows-probes.md WP-28). Our own probe, written from Microsoft's documentation
 * (IDirect3DSurface9::LockRect, IDirect3DTexture9::LockRect, IDirect3DVolume9::LockBox, D3DLOCKED_RECT,
 * Width vs. Pitch, DDSCAPS2 and the DirectX 7 SDK header ddraw.h). Each case prints one line. */
#include <windows.h>
#include <d3d9.h>
#include <ddraw.h>
#include <stdio.h>
#include <string.h>

static IDirect3D9 *d3d;
static IDirect3DDevice9 *dev;

static const RECT rects[] = {{8, 8, 16, 16}, {0, 0, 64, 64}, {60, 60, 70, 70}, {70, 70, 80, 80}, {10, 10, 5, 5},
                             {8, 8, 8, 8}, {-4, 0, 4, 4}, {1, 1, 8, 8}, {0, 0, 6, 6}, {4, 4, 12, 12}};

static void rect_line(const char *res, IDirect3DSurface9 *s, IDirect3DTexture9 *t, UINT level)
{
    D3DLOCKED_RECT lr;
    BYTE *base = NULL;
    HRESULT hr = t ? IDirect3DTexture9_LockRect(t, level, &lr, NULL, 0) : IDirect3DSurface9_LockRect(s, &lr, NULL, 0);
    printf("L %s NULL hr=%08lx", res, (unsigned long)hr);
    if (SUCCEEDED(hr)) {
        base = lr.pBits;
        printf(" pitch=%d", lr.Pitch);
        if (t) IDirect3DTexture9_UnlockRect(t, level); else IDirect3DSurface9_UnlockRect(s);
    }
    printf("\n");
    for (unsigned i = 0; i < sizeof(rects) / sizeof(rects[0]); i++) {
        const RECT *r = &rects[i];
        hr = t ? IDirect3DTexture9_LockRect(t, level, &lr, r, 0) : IDirect3DSurface9_LockRect(s, &lr, r, 0);
        printf("L %s rect=%ld,%ld,%ld,%ld hr=%08lx", res, r->left, r->top, r->right, r->bottom, (unsigned long)hr);
        if (SUCCEEDED(hr)) {
            printf(" pitch=%d offset=%ld", lr.Pitch, base ? (long)((BYTE *)lr.pBits - base) : -999999L);
            if (t) IDirect3DTexture9_UnlockRect(t, level); else IDirect3DSurface9_UnlockRect(s);
        }
        printf("\n");
    }
}

static void tex_case(const char *res, UINT w, UINT h, UINT levels, DWORD usage, D3DFORMAT f, D3DPOOL pool, UINT level)
{
    IDirect3DTexture9 *t = NULL;
    HRESULT hr = IDirect3DDevice9_CreateTexture(dev, w, h, levels, usage, f, pool, &t, NULL);
    if (FAILED(hr)) { printf("L %s create=%08lx\n", res, (unsigned long)hr); return; }
    rect_line(res, NULL, t, level);
    IDirect3DTexture9_Release(t);
}

static void surf_case(const char *res, UINT w, UINT h, D3DFORMAT f, D3DPOOL pool)
{
    IDirect3DSurface9 *s = NULL;
    HRESULT hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, w, h, f, pool, &s, NULL);
    if (FAILED(hr)) { printf("L %s create=%08lx\n", res, (unsigned long)hr); return; }
    rect_line(res, s, NULL, 0);
    IDirect3DSurface9_Release(s);
}

static void vol_case(const char *res, D3DPOOL pool)
{
    static const D3DBOX boxes[] = {{4, 4, 8, 8, 4, 8}, {12, 12, 20, 20, 12, 20}, {8, 8, 4, 4, 8, 4}, {4, 4, 4, 4, 4, 4},
                                   {4, 4, 8, 8, 4, 4}, {0, 0, 16, 16, 0, 16}};
    IDirect3DVolumeTexture9 *v = NULL;
    D3DLOCKED_BOX lb;
    BYTE *base = NULL;
    HRESULT hr = IDirect3DDevice9_CreateVolumeTexture(dev, 16, 16, 16, 1, 0, D3DFMT_A8R8G8B8, pool, &v, NULL);
    if (FAILED(hr)) { printf("L %s create=%08lx\n", res, (unsigned long)hr); return; }
    hr = IDirect3DVolumeTexture9_LockBox(v, 0, &lb, NULL, 0);
    printf("L %s NULL hr=%08lx", res, (unsigned long)hr);
    if (SUCCEEDED(hr)) {
        base = lb.pBits;
        printf(" row=%d slice=%d", lb.RowPitch, lb.SlicePitch);
        IDirect3DVolumeTexture9_UnlockBox(v, 0);
    }
    printf("\n");
    for (unsigned i = 0; i < sizeof(boxes) / sizeof(boxes[0]); i++) {
        const D3DBOX *b = &boxes[i];
        hr = IDirect3DVolumeTexture9_LockBox(v, 0, &lb, b, 0);
        printf("L %s box=%u,%u,%u,%u,%u,%u hr=%08lx", res, b->Left, b->Top, b->Front, b->Right, b->Bottom, b->Back,
               (unsigned long)hr);
        if (SUCCEEDED(hr)) {
            printf(" offset=%ld", base ? (long)((BYTE *)lb.pBits - base) : -999999L);
            IDirect3DVolumeTexture9_UnlockBox(v, 0);
        }
        printf("\n");
    }
    IDirect3DVolumeTexture9_Release(v);
}

static void ati_case(const char *name, D3DFORMAT f)
{
    static const RECT r[] = {{60, 60, 68, 68}, {64, 64, 72, 72}, {4, 4, 8, 8}, {1, 1, 3, 3}};
    HRESULT hr = IDirect3D9_CheckDeviceFormat(d3d, 0, D3DDEVTYPE_HAL, D3DFMT_X8R8G8B8, 0, D3DRTYPE_TEXTURE, f);
    printf("P %s check=%08lx\n", name, (unsigned long)hr);
    for (int kind = 0; kind < 2; kind++) {
        IDirect3DSurface9 *s = NULL;
        IDirect3DTexture9 *t = NULL;
        D3DLOCKED_RECT lr;
        BYTE *base = NULL;
        const char *k = kind ? "managed-texture" : "scratch-surface";
        hr = kind ? IDirect3DDevice9_CreateTexture(dev, 128, 128, 1, 0, f, D3DPOOL_MANAGED, &t, NULL)
                  : IDirect3DDevice9_CreateOffscreenPlainSurface(dev, 128, 128, f, D3DPOOL_SCRATCH, &s, NULL);
        if (FAILED(hr)) { printf("P %s %s create=%08lx\n", name, k, (unsigned long)hr); continue; }
        hr = t ? IDirect3DTexture9_LockRect(t, 0, &lr, NULL, 0) : IDirect3DSurface9_LockRect(s, &lr, NULL, 0);
        printf("P %s %s NULL hr=%08lx", name, k, (unsigned long)hr);
        if (SUCCEEDED(hr)) {
            base = lr.pBits;
            printf(" pitch=%d", lr.Pitch);
            if (t) IDirect3DTexture9_UnlockRect(t, 0); else IDirect3DSurface9_UnlockRect(s);
        }
        printf("\n");
        for (unsigned i = 0; i < sizeof(r) / sizeof(r[0]); i++) {
            hr = t ? IDirect3DTexture9_LockRect(t, 0, &lr, &r[i], 0) : IDirect3DSurface9_LockRect(s, &lr, &r[i], 0);
            printf("P %s %s rect=%ld,%ld,%ld,%ld hr=%08lx", name, k, r[i].left, r[i].top, r[i].right, r[i].bottom,
                   (unsigned long)hr);
            if (SUCCEEDED(hr)) {
                printf(" pitch=%d offset=%ld", lr.Pitch, base ? (long)((BYTE *)lr.pBits - base) : -999999L);
                if (t) IDirect3DTexture9_UnlockRect(t, 0); else IDirect3DSurface9_UnlockRect(s);
            }
            printf("\n");
        }
        if (t) IDirect3DTexture9_Release(t);
        if (s) IDirect3DSurface9_Release(s);
    }
}

static HRESULT WINAPI count_cb(IDirectDrawSurface7 *s, DDSURFACEDESC2 *d, void *ctx)
{
    printf(" %08lx", (unsigned long)d->ddsCaps.dwCaps2);
    ++*(int *)ctx;
    IDirectDrawSurface7_Release(s);
    return DDENUMRET_OK;
}

static void cubes(HWND w)
{
    static const struct { const char *n; DWORD caps2; DWORD wd, ht; } c[] = {
        {"allfaces", DDSCAPS2_CUBEMAP | DDSCAPS2_CUBEMAP_ALLFACES, 64, 64},
        {"+x", DDSCAPS2_CUBEMAP | DDSCAPS2_CUBEMAP_POSITIVEX, 64, 64},
        {"-z", DDSCAPS2_CUBEMAP | DDSCAPS2_CUBEMAP_NEGATIVEZ, 64, 64},
        {"+x-x+z", DDSCAPS2_CUBEMAP | DDSCAPS2_CUBEMAP_POSITIVEX | DDSCAPS2_CUBEMAP_NEGATIVEX | DDSCAPS2_CUBEMAP_POSITIVEZ, 64, 64},
        {"-y+y", DDSCAPS2_CUBEMAP | DDSCAPS2_CUBEMAP_NEGATIVEY | DDSCAPS2_CUBEMAP_POSITIVEY, 64, 64},
        {"no-face", DDSCAPS2_CUBEMAP, 64, 64},
        {"face-without-cubemap", DDSCAPS2_CUBEMAP_POSITIVEX, 64, 64},
        {"allfaces-64x32", DDSCAPS2_CUBEMAP | DDSCAPS2_CUBEMAP_ALLFACES, 64, 32},
    };
    static const DWORD faces[6] = {DDSCAPS2_CUBEMAP_POSITIVEX, DDSCAPS2_CUBEMAP_NEGATIVEX, DDSCAPS2_CUBEMAP_POSITIVEY,
                                   DDSCAPS2_CUBEMAP_NEGATIVEY, DDSCAPS2_CUBEMAP_POSITIVEZ, DDSCAPS2_CUBEMAP_NEGATIVEZ};
    IDirectDraw7 *dd = NULL;
    HRESULT hr = DirectDrawCreateEx(NULL, (void **)&dd, &IID_IDirectDraw7, NULL);
    if (FAILED(hr)) { printf("D create=%08lx\n", (unsigned long)hr); return; }
    hr = IDirectDraw7_SetCooperativeLevel(dd, w, DDSCL_NORMAL);
    printf("D cooperative=%08lx\n", (unsigned long)hr);
    for (unsigned i = 0; i < sizeof(c) / sizeof(c[0]); i++) {
        for (int mem = 0; mem < 2; mem++) {
            DDSURFACEDESC2 sd;
            IDirectDrawSurface7 *s = NULL;
            int n = 0;
            memset(&sd, 0, sizeof(sd));
            sd.dwSize = sizeof(sd);
            sd.dwFlags = DDSD_CAPS | DDSD_WIDTH | DDSD_HEIGHT | DDSD_PIXELFORMAT;
            sd.dwWidth = c[i].wd; sd.dwHeight = c[i].ht;
            sd.ddsCaps.dwCaps = DDSCAPS_TEXTURE | DDSCAPS_COMPLEX | (mem ? DDSCAPS_VIDEOMEMORY : DDSCAPS_SYSTEMMEMORY);
            sd.ddsCaps.dwCaps2 = c[i].caps2;
            sd.ddpfPixelFormat.dwSize = sizeof(sd.ddpfPixelFormat);
            sd.ddpfPixelFormat.dwFlags = DDPF_RGB | DDPF_ALPHAPIXELS;
            sd.ddpfPixelFormat.dwRGBBitCount = 32;
            sd.ddpfPixelFormat.dwRBitMask = 0x00FF0000; sd.ddpfPixelFormat.dwGBitMask = 0x0000FF00;
            sd.ddpfPixelFormat.dwBBitMask = 0x000000FF; sd.ddpfPixelFormat.dwRGBAlphaBitMask = 0xFF000000;
            hr = IDirectDraw7_CreateSurface(dd, &sd, &s, NULL);
            printf("D %s %s create=%08lx", c[i].n, mem ? "video" : "system", (unsigned long)hr);
            if (SUCCEEDED(hr)) {
                memset(&sd, 0, sizeof(sd));
                sd.dwSize = sizeof(sd);
                IDirectDrawSurface7_GetSurfaceDesc(s, &sd);
                printf(" root=%08lx attached:", (unsigned long)sd.ddsCaps.dwCaps2);
                IDirectDrawSurface7_EnumAttachedSurfaces(s, &n, count_cb);
                printf(" (%d) get:", n);
                for (int f = 0; f < 6; f++) {
                    DDSCAPS2 want;
                    IDirectDrawSurface7 *a = NULL;
                    memset(&want, 0, sizeof(want));
                    want.dwCaps2 = faces[f];
                    hr = IDirectDrawSurface7_GetAttachedSurface(s, &want, &a);
                    printf(" %08lx", (unsigned long)hr);
                    if (a) IDirectDrawSurface7_Release(a);
                }
                IDirectDrawSurface7_Release(s);
            }
            printf("\n");
        }
    }
    IDirectDraw7_Release(dd);
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    D3DPRESENT_PARAMETERS pp = {0};
    HRESULT hr;
    HWND w = CreateWindowA("static", "resprobe", WS_OVERLAPPEDWINDOW, 0, 0, 64, 64, 0, 0, 0, 0);
    printf("# resprobe 2\n");
    d3d = Direct3DCreate9(D3D_SDK_VERSION);
    if (!d3d) { printf("resprobe no-d3d9\n"); return 1; }
    pp.Windowed = TRUE; pp.SwapEffect = D3DSWAPEFFECT_DISCARD; pp.BackBufferWidth = 64;
    pp.BackBufferHeight = 64; pp.BackBufferFormat = D3DFMT_A8R8G8B8; pp.hDeviceWindow = w;
    hr = IDirect3D9_CreateDevice(d3d, 0, D3DDEVTYPE_HAL, w, D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, &dev);
    if (FAILED(hr)) { printf("resprobe createdevice=%08lx\n", (unsigned long)hr); return 1; }
    tex_case("A8R8G8B8 managed texture", 64, 64, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED, 0);
    tex_case("A8R8G8B8 systemmem texture", 64, 64, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_SYSTEMMEM, 0);
    tex_case("A8R8G8B8 default dynamic texture", 64, 64, 1, D3DUSAGE_DYNAMIC, D3DFMT_A8R8G8B8, D3DPOOL_DEFAULT, 0);
    surf_case("A8R8G8B8 scratch surface", 64, 64, D3DFMT_A8R8G8B8, D3DPOOL_SCRATCH);
    surf_case("A8R8G8B8 systemmem surface", 64, 64, D3DFMT_A8R8G8B8, D3DPOOL_SYSTEMMEM);
    surf_case("A8R8G8B8 default surface", 64, 64, D3DFMT_A8R8G8B8, D3DPOOL_DEFAULT);
    tex_case("DXT1 managed texture", 64, 64, 1, 0, D3DFMT_DXT1, D3DPOOL_MANAGED, 0);
    tex_case("DXT1 systemmem texture", 64, 64, 1, 0, D3DFMT_DXT1, D3DPOOL_SYSTEMMEM, 0);
    tex_case("DXT1 default dynamic texture", 64, 64, 1, D3DUSAGE_DYNAMIC, D3DFMT_DXT1, D3DPOOL_DEFAULT, 0);
    surf_case("DXT1 scratch surface", 64, 64, D3DFMT_DXT1, D3DPOOL_SCRATCH);
    surf_case("DXT1 default surface", 64, 64, D3DFMT_DXT1, D3DPOOL_DEFAULT);
    tex_case("DXT1 managed texture level 5 (2x2)", 64, 64, 0, 0, D3DFMT_DXT1, D3DPOOL_MANAGED, 5);
    vol_case("A8R8G8B8 managed volume", D3DPOOL_MANAGED);
    vol_case("A8R8G8B8 systemmem volume", D3DPOOL_SYSTEMMEM);
    vol_case("A8R8G8B8 scratch volume", D3DPOOL_SCRATCH);
    ati_case("ATI1N", (D3DFORMAT)MAKEFOURCC('A', 'T', 'I', '1'));
    ati_case("ATI2N", (D3DFORMAT)MAKEFOURCC('A', 'T', 'I', '2'));
    ati_case("DXT1", D3DFMT_DXT1);
    IDirect3DDevice9_Release(dev);
    IDirect3D9_Release(d3d);
    cubes(w);
    printf("# resprobe done\n");
    return 0;
}
