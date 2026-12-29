/* resprobe 3: the section L cases the clean lane found unspecified (d3d9-tables.md LK-3a, AT-3a, CU-2a and CU-2b;
 * windows-probes.md WP-28 step 5). Our own probe, written from Microsoft's documentation (IDirect3DVolume9::LockBox,
 * D3DBOX, D3DFORMAT, DDSCAPS2, DDSURFACEDESC2, IDirectDrawSurface7::GetAttachedSurface and the DirectX 7 SDK header
 * ddraw.h). CU-4a and CU-5 need a Direct3D 7 device and are in d7probe.c. Each case prints one line. */
#include <windows.h>
#include <d3d9.h>
#include <ddraw.h>
#include <stdio.h>
#include <string.h>

static IDirect3D9 *d3d;
static IDirect3DDevice9 *dev;

/* LK-3a: a DXT volume 16 x 16 x 4 and boxes that are aligned, start off the 4 x 4 grid, or end off it */
static void dxt_volume(const char *fmtname, D3DFORMAT f, const char *poolname, D3DPOOL pool)
{
    static const D3DBOX boxes[] = {{4, 4, 8, 8, 0, 1}, {1, 1, 8, 8, 0, 1}, {4, 4, 6, 6, 0, 1}, {0, 0, 16, 16, 0, 4},
                                   {0, 0, 16, 16, 1, 3}, {2, 0, 16, 16, 0, 1}};
    IDirect3DVolumeTexture9 *v = NULL;
    D3DLOCKED_BOX lb;
    BYTE *base = NULL;
    HRESULT hr = IDirect3DDevice9_CreateVolumeTexture(dev, 16, 16, 4, 1, 0, f, pool, &v, NULL);
    if (FAILED(hr)) { printf("L3a %s %s volume create=%08lx\n", fmtname, poolname, (unsigned long)hr); return; }
    hr = IDirect3DVolumeTexture9_LockBox(v, 0, &lb, NULL, 0);
    printf("L3a %s %s volume NULL hr=%08lx", fmtname, poolname, (unsigned long)hr);
    if (SUCCEEDED(hr)) {
        base = lb.pBits;
        printf(" row=%d slice=%d", lb.RowPitch, lb.SlicePitch);
        IDirect3DVolumeTexture9_UnlockBox(v, 0);
    }
    printf("\n");
    for (unsigned i = 0; i < sizeof(boxes) / sizeof(boxes[0]); i++) {
        const D3DBOX *b = &boxes[i];
        hr = IDirect3DVolumeTexture9_LockBox(v, 0, &lb, b, 0);
        printf("L3a %s %s volume box=%u,%u,%u,%u,%u,%u hr=%08lx", fmtname, poolname, b->Left, b->Top, b->Front, b->Right,
               b->Bottom, b->Back, (unsigned long)hr);
        if (SUCCEEDED(hr)) {
            printf(" row=%d slice=%d offset=%ld", lb.RowPitch, lb.SlicePitch, base ? (long)((BYTE *)lb.pBits - base) : -999999L);
            IDirect3DVolumeTexture9_UnlockBox(v, 0);
        }
        printf("\n");
    }
    IDirect3DVolumeTexture9_Release(v);
}

/* AT-3a: ATI1N and ATI2N volume textures, without VMMATE's switch (Windows has none: the driver decides) */
static void ati_volume(const char *name, D3DFORMAT f)
{
    HRESULT hr = IDirect3D9_CheckDeviceFormat(d3d, 0, D3DDEVTYPE_HAL, D3DFMT_X8R8G8B8, 0, D3DRTYPE_VOLUMETEXTURE, f);
    printf("P3a %s volume check=%08lx\n", name, (unsigned long)hr);
    for (int kind = 0; kind < 3; kind++) {
        static const D3DPOOL pools[] = {D3DPOOL_SCRATCH, D3DPOOL_MANAGED, D3DPOOL_SYSTEMMEM};
        static const char *const names[] = {"scratch", "managed", "systemmem"};
        IDirect3DVolumeTexture9 *v = NULL;
        D3DLOCKED_BOX lb;
        hr = IDirect3DDevice9_CreateVolumeTexture(dev, 16, 16, 4, 1, 0, f, pools[kind], &v, NULL);
        printf("P3a %s %s volume create=%08lx", name, names[kind], (unsigned long)hr);
        if (SUCCEEDED(hr)) {
            hr = IDirect3DVolumeTexture9_LockBox(v, 0, &lb, NULL, 0);
            printf(" lock=%08lx", (unsigned long)hr);
            if (SUCCEEDED(hr)) {
                printf(" row=%d slice=%d", lb.RowPitch, lb.SlicePitch);
                IDirect3DVolumeTexture9_UnlockBox(v, 0);
            }
            IDirect3DVolumeTexture9_Release(v);
        }
        printf("\n");
    }
}

static const DWORD faces[6] = {DDSCAPS2_CUBEMAP_POSITIVEX, DDSCAPS2_CUBEMAP_NEGATIVEX, DDSCAPS2_CUBEMAP_POSITIVEY,
                               DDSCAPS2_CUBEMAP_NEGATIVEY, DDSCAPS2_CUBEMAP_POSITIVEZ, DDSCAPS2_CUBEMAP_NEGATIVEZ};

static void desc32(DDSURFACEDESC2 *sd, DWORD w, DWORD caps, DWORD caps2)
{
    memset(sd, 0, sizeof(*sd));
    sd->dwSize = sizeof(*sd);
    sd->dwFlags = DDSD_CAPS | DDSD_WIDTH | DDSD_HEIGHT | DDSD_PIXELFORMAT;
    sd->dwWidth = w; sd->dwHeight = w;
    sd->ddsCaps.dwCaps = caps;
    sd->ddsCaps.dwCaps2 = caps2;
    sd->ddpfPixelFormat.dwSize = sizeof(sd->ddpfPixelFormat);
    sd->ddpfPixelFormat.dwFlags = DDPF_RGB | DDPF_ALPHAPIXELS;
    sd->ddpfPixelFormat.dwRGBBitCount = 32;
    sd->ddpfPixelFormat.dwRBitMask = 0x00FF0000; sd->ddpfPixelFormat.dwGBitMask = 0x0000FF00;
    sd->ddpfPixelFormat.dwBBitMask = 0x000000FF; sd->ddpfPixelFormat.dwRGBAlphaBitMask = 0xFF000000;
}

static void caps_of(IDirectDrawSurface7 *s)
{
    DDSURFACEDESC2 sd;
    memset(&sd, 0, sizeof(sd));
    sd.dwSize = sizeof(sd);
    IDirectDrawSurface7_GetSurfaceDesc(s, &sd);
    printf("[caps=%08lx caps2=%08lx w=%lu]", (unsigned long)sd.ddsCaps.dwCaps, (unsigned long)sd.ddsCaps.dwCaps2,
           (unsigned long)sd.dwWidth);
}

/* GetAttachedSurface of s for each face bit: the HRESULT and what it found */
static void per_face(IDirectDrawSurface7 *s)
{
    for (int f = 0; f < 6; f++) {
        DDSCAPS2 want;
        IDirectDrawSurface7 *a = NULL;
        HRESULT hr;
        memset(&want, 0, sizeof(want));
        want.dwCaps2 = faces[f];
        hr = IDirectDrawSurface7_GetAttachedSurface(s, &want, &a);
        printf(" %08lx", (unsigned long)hr);
        if (a) { caps_of(a); IDirectDrawSurface7_Release(a); }
    }
}

static void cubes(HWND w)
{
    static const struct { const char *n; DWORD caps2; } sets[] = {
        {"allfaces", DDSCAPS2_CUBEMAP | DDSCAPS2_CUBEMAP_ALLFACES},
        {"+x-x+z", DDSCAPS2_CUBEMAP | DDSCAPS2_CUBEMAP_POSITIVEX | DDSCAPS2_CUBEMAP_NEGATIVEX | DDSCAPS2_CUBEMAP_POSITIVEZ},
    };
    IDirectDraw7 *dd = NULL;
    HRESULT hr = DirectDrawCreateEx(NULL, (void **)&dd, &IID_IDirectDraw7, NULL);
    if (FAILED(hr)) { printf("D create=%08lx\n", (unsigned long)hr); return; }
    hr = IDirectDraw7_SetCooperativeLevel(dd, w, DDSCL_NORMAL);
    printf("D cooperative=%08lx\n", (unsigned long)hr);
    for (int mem = 0; mem < 2; mem++) {
        DWORD m = mem ? DDSCAPS_VIDEOMEMORY : DDSCAPS_SYSTEMMEMORY;
        const char *mn = mem ? "video" : "system";
        /* CU-2a: a cube map request without DDSCAPS_TEXTURE */
        for (unsigned i = 0; i < 2; i++) {
            DDSURFACEDESC2 sd;
            IDirectDrawSurface7 *s = NULL;
            desc32(&sd, 64, DDSCAPS_COMPLEX | m, sets[i].caps2);
            hr = IDirectDraw7_CreateSurface(dd, &sd, &s, NULL);
            printf("D2a %s no-texture %s create=%08lx", sets[i].n, mn, (unsigned long)hr);
            if (s) { printf(" root="); caps_of(s); IDirectDrawSurface7_Release(s); }
            printf("\n");
        }
        /* CU-2b: a mipmapped cube map (3 levels): from the root, and from the root's level-1 surface */
        for (unsigned i = 0; i < 2; i++) {
            DDSURFACEDESC2 sd;
            DDSCAPS2 mip;
            IDirectDrawSurface7 *s = NULL, *l1 = NULL;
            desc32(&sd, 64, DDSCAPS_TEXTURE | DDSCAPS_COMPLEX | DDSCAPS_MIPMAP | m, sets[i].caps2);
            sd.dwFlags |= DDSD_MIPMAPCOUNT;
            sd.dwMipMapCount = 3;
            hr = IDirectDraw7_CreateSurface(dd, &sd, &s, NULL);
            printf("D2b %s mip3 %s create=%08lx", sets[i].n, mn, (unsigned long)hr);
            if (!s) { printf("\n"); continue; }
            printf(" root="); caps_of(s);
            printf(" root-get:"); per_face(s);
            memset(&mip, 0, sizeof(mip));
            mip.dwCaps = DDSCAPS_MIPMAP;
            hr = IDirectDrawSurface7_GetAttachedSurface(s, &mip, &l1);
            printf(" mip-get=%08lx", (unsigned long)hr);
            if (l1) {
                caps_of(l1);
                printf(" level1-get:"); per_face(l1);
                IDirectDrawSurface7_Release(l1);
            }
            printf("\n");
            IDirectDrawSurface7_Release(s);
        }
    }
    IDirectDraw7_Release(dd);
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    D3DPRESENT_PARAMETERS pp = {0};
    HRESULT hr;
    HWND w = CreateWindowA("static", "resprobe3", WS_OVERLAPPEDWINDOW, 0, 0, 64, 64, 0, 0, 0, 0);
    printf("# resprobe 3\n");
    d3d = Direct3DCreate9(D3D_SDK_VERSION);
    if (!d3d) { printf("resprobe no-d3d9\n"); cubes(w); printf("# resprobe3 done\n"); return 0; }
    pp.Windowed = TRUE; pp.SwapEffect = D3DSWAPEFFECT_DISCARD; pp.BackBufferWidth = 64;
    pp.BackBufferHeight = 64; pp.BackBufferFormat = D3DFMT_A8R8G8B8; pp.hDeviceWindow = w;
    hr = IDirect3D9_CreateDevice(d3d, 0, D3DDEVTYPE_HAL, w, D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, &dev);
    if (FAILED(hr)) printf("resprobe createdevice=%08lx\n", (unsigned long)hr);
    else {
        static const D3DPOOL pools[] = {D3DPOOL_MANAGED, D3DPOOL_SYSTEMMEM, D3DPOOL_SCRATCH};
        static const char *const pn[] = {"managed", "systemmem", "scratch"};
        for (int p = 0; p < 3; p++) {
            dxt_volume("DXT1", D3DFMT_DXT1, pn[p], pools[p]);
            dxt_volume("DXT5", D3DFMT_DXT5, pn[p], pools[p]);
        }
        ati_volume("ATI1N", (D3DFORMAT)MAKEFOURCC('A', 'T', 'I', '1'));
        ati_volume("ATI2N", (D3DFORMAT)MAKEFOURCC('A', 'T', 'I', '2'));
        ati_volume("DXT1", D3DFMT_DXT1);
        IDirect3DDevice9_Release(dev);
    }
    IDirect3D9_Release(d3d);
    cubes(w);
    printf("# resprobe3 done\n");
    return 0;
}
