/* d7probe: the Direct3D 7 device cases of d3d9-tables.md CU-4a, CU-5 (section L) and LR-10, LR-13b (section J);
 * windows-probes.md WP-28 step 5 and WP-25 steps J2 (its LR-10 part) and J3; also WP-25's Direct3D 7
 * z-bias (ZB-2, ZB-3; lines "ZB7 ...") and texture-stage filter and address Sets and Gets (TS-2, TS-5; "TS7 ...";
 * WP-25 step J4, "TS7 J4 ...", added 13 Nov 2026).
 * Our own probe, written from Microsoft's
 * DirectX 7 documentation and SDK headers (IDirect3D7::EnumDevices, IDirect3D7::CreateDevice, D3DDEVICEDESC7,
 * IDirect3DDevice7::Load, BeginStateBlock, EndStateBlock, CreateStateBlock, ApplyStateBlock, DeleteStateBlock,
 * GetTextureStageState, GetRenderState). It is separate from resprobe because d3d.h and d3d9.h cannot be included
 * together. Each case prints one line. */
#include <windows.h>
#include <ddraw.h>
#include <d3d.h>
#include <stdio.h>
#include <string.h>

static IDirectDraw7 *dd;
static IDirect3DDevice7 *dev;
static DWORD devmem;
static const GUID *devguid;
static IDirect3D7 *d3;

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

static HRESULT CALLBACK enum_cb(char *description, char *name, D3DDEVICEDESC7 *d, void *ctx)
{
    (void)description; (void)ctx;
    printf("C4a enum name=\"%s\" TextureCaps=%08lx cube=%d\n", name, (unsigned long)d->dpcTriCaps.dwTextureCaps,
           (d->dpcTriCaps.dwTextureCaps & D3DPTEXTURECAPS_CUBEMAP) ? 1 : 0);
    return D3DENUMRET_OK;
}

/* the surface of cube root s for face bit f (the root itself when it is that face), or NULL */
static IDirectDrawSurface7 *face_of(IDirectDrawSurface7 *s, DWORD f)
{
    DDSURFACEDESC2 sd;
    DDSCAPS2 want;
    IDirectDrawSurface7 *a = NULL;
    memset(&sd, 0, sizeof(sd));
    sd.dwSize = sizeof(sd);
    IDirectDrawSurface7_GetSurfaceDesc(s, &sd);
    if (sd.ddsCaps.dwCaps2 & f) { IDirectDrawSurface7_AddRef(s); return s; }
    memset(&want, 0, sizeof(want));
    want.dwCaps2 = f;
    if (FAILED(IDirectDrawSurface7_GetAttachedSurface(s, &want, &a))) return NULL;
    return a;
}

static int pixel(IDirectDrawSurface7 *s, DWORD *v, int write)
{
    DDSURFACEDESC2 sd;
    memset(&sd, 0, sizeof(sd));
    sd.dwSize = sizeof(sd);
    if (FAILED(IDirectDrawSurface7_Lock(s, NULL, &sd, DDLOCK_WAIT, NULL))) return 0;
    if (write) *(DWORD *)sd.lpSurface = *v; else *v = *(DWORD *)sd.lpSurface;
    IDirectDrawSurface7_Unlock(s, NULL);
    return 1;
}

static IDirectDrawSurface7 *cube(DWORD caps2, DWORD mem, DWORD base)
{
    DDSURFACEDESC2 sd;
    IDirectDrawSurface7 *s = NULL;
    HRESULT hr;
    desc32(&sd, 16, DDSCAPS_TEXTURE | DDSCAPS_COMPLEX | mem, DDSCAPS2_CUBEMAP | caps2);
    hr = IDirectDraw7_CreateSurface(dd, &sd, &s, NULL);
    if (FAILED(hr)) { printf(" create=%08lx", (unsigned long)hr); return NULL; }
    for (int f = 0; f < 6; f++) {
        IDirectDrawSurface7 *a = face_of(s, faces[f]);
        DWORD v = base ? base + f : 0;
        if (a) { pixel(a, &v, 1); IDirectDrawSurface7_Release(a); }
    }
    return s;
}

/* CU-5: Load from a source cube map to a destination cube map with other faces; which destination faces changed */
static void loads(void)
{
    static const struct { const char *n; DWORD src, dst; } c[] = {
        {"allfaces->+x-x+z", DDSCAPS2_CUBEMAP_ALLFACES,
         DDSCAPS2_CUBEMAP_POSITIVEX | DDSCAPS2_CUBEMAP_NEGATIVEX | DDSCAPS2_CUBEMAP_POSITIVEZ},
        {"+x-x+z->allfaces", DDSCAPS2_CUBEMAP_POSITIVEX | DDSCAPS2_CUBEMAP_NEGATIVEX | DDSCAPS2_CUBEMAP_POSITIVEZ,
         DDSCAPS2_CUBEMAP_ALLFACES},
        {"-y+y->+x", DDSCAPS2_CUBEMAP_NEGATIVEY | DDSCAPS2_CUBEMAP_POSITIVEY, DDSCAPS2_CUBEMAP_POSITIVEX},
        {"allfaces->allfaces", DDSCAPS2_CUBEMAP_ALLFACES, DDSCAPS2_CUBEMAP_ALLFACES},
    };
    for (unsigned i = 0; i < sizeof(c) / sizeof(c[0]); i++) {
        IDirectDrawSurface7 *src, *dst;
        HRESULT hr;
        printf("C5 load %s", c[i].n);
        src = cube(c[i].src, DDSCAPS_SYSTEMMEMORY, 0xFF102030);
        dst = src ? cube(c[i].dst, devmem, 0) : NULL;
        if (src && dst) {
            hr = IDirect3DDevice7_Load(dev, dst, NULL, src, NULL, DDSCAPS2_CUBEMAP_ALLFACES);
            printf(" load=%08lx dst:", (unsigned long)hr);
            for (int f = 0; f < 6; f++) {
                IDirectDrawSurface7 *a = face_of(dst, faces[f]);
                DWORD v = 0;
                if (!a) { printf(" -"); continue; }
                if (pixel(a, &v, 0)) printf(" %08lx", (unsigned long)v); else printf(" lock-failed");
                IDirectDrawSurface7_Release(a);
            }
        }
        if (dst) IDirectDrawSurface7_Release(dst);
        if (src) IDirectDrawSurface7_Release(src);
        printf("\n");
    }
}

static void get_both(const char *tag)
{
    DWORD mag = 0xdeadbeef, z = 0xdeadbeef;
    HRESULT h1 = IDirect3DDevice7_GetTextureStageState(dev, 0, D3DTSS_MAGFILTER, &mag);
    HRESULT h2 = IDirect3DDevice7_GetRenderState(dev, D3DRENDERSTATE_ZBIAS, &z);
    printf("J %s get=%08lx,%08lx magfilter=%lu zbias=%lu\n", tag, (unsigned long)h1, (unsigned long)h2,
           (unsigned long)mag, (unsigned long)z);
}

static void set(DWORD mag, DWORD z)
{
    IDirect3DDevice7_SetTextureStageState(dev, 0, D3DTSS_MAGFILTER, mag);
    IDirect3DDevice7_SetRenderState(dev, D3DRENDERSTATE_ZBIAS, z);
}

/* LR-10 (a Get straight after a Set inside a recording) and LR-13b (CreateStateBlock and DeleteStateBlock while
 * recording) */
static void blocks(void)
{
    DWORD b = 0, r = 0, c = 0, r2 = 0;
    HRESULT hr;
    set(D3DTFG_FLATCUBIC, 3);
    get_both("j10 before");
    hr = IDirect3DDevice7_BeginStateBlock(dev);
    printf("J j10 begin=%08lx\n", (unsigned long)hr);
    set(D3DTFG_LINEAR, 9);
    get_both("j10 in-recording");
    hr = IDirect3DDevice7_EndStateBlock(dev, &r);
    printf("J j10 end=%08lx handle=%lu\n", (unsigned long)hr, (unsigned long)r);
    get_both("j10 after-end");
    hr = IDirect3DDevice7_ApplyStateBlock(dev, r);
    printf("J j10 apply=%08lx\n", (unsigned long)hr);
    get_both("j10 after-apply");
    IDirect3DDevice7_DeleteStateBlock(dev, r);

    set(D3DTFG_FLATCUBIC, 3);
    hr = IDirect3DDevice7_CreateStateBlock(dev, D3DSBT_ALL, &b);
    printf("J j3 create-before=%08lx handle=%lu\n", (unsigned long)hr, (unsigned long)b);
    hr = IDirect3DDevice7_BeginStateBlock(dev);
    printf("J j3 begin=%08lx\n", (unsigned long)hr);
    hr = IDirect3DDevice7_CreateStateBlock(dev, D3DSBT_ALL, &c);
    printf("J j3 create-in-recording=%08lx handle=%lu\n", (unsigned long)hr, (unsigned long)c);
    hr = IDirect3DDevice7_DeleteStateBlock(dev, b);
    printf("J j3 delete-b-in-recording=%08lx\n", (unsigned long)hr);
    hr = IDirect3DDevice7_DeleteStateBlock(dev, 0);
    printf("J j3 delete-0-in-recording=%08lx\n", (unsigned long)hr);
    IDirect3DDevice7_SetTextureStageState(dev, 0, D3DTSS_MAGFILTER, D3DTFG_POINT);
    hr = IDirect3DDevice7_EndStateBlock(dev, &r2);
    printf("J j3 end=%08lx handle=%lu\n", (unsigned long)hr, (unsigned long)r2);
    get_both("j3 after-end");
    hr = IDirect3DDevice7_ApplyStateBlock(dev, b);
    printf("J j3 apply-b=%08lx\n", (unsigned long)hr);
    get_both("j3 after-apply-b");
    hr = IDirect3DDevice7_ApplyStateBlock(dev, r2);
    printf("J j3 apply-r=%08lx\n", (unsigned long)hr);
    get_both("j3 after-apply-r");
    if (c) {
        hr = IDirect3DDevice7_ApplyStateBlock(dev, c);
        printf("J j3 apply-c=%08lx\n", (unsigned long)hr);
        printf("J j3 delete-c=%08lx\n", (unsigned long)IDirect3DDevice7_DeleteStateBlock(dev, c));
    }
    printf("J j3 delete-r=%08lx\n", (unsigned long)IDirect3DDevice7_DeleteStateBlock(dev, r2));
    printf("J j3 delete-b=%08lx\n", (unsigned long)IDirect3DDevice7_DeleteStateBlock(dev, b));
}

/* WP-25 on Direct3D 7: a second device on a 64 x 64 target with a 16-bit z-buffer; red quad at z0 with ZBIAS 0,
 * green at z0 + d with ZBIAS n, ZFUNC LESS; bisection (24 steps, d in 0 to 0.01) for the largest d that passes */
static IDirect3DDevice7 *zdev;
static IDirectDrawSurface7 *zrt;

static void zquad(float z, DWORD c)
{
    struct { float x, y, z, rhw; DWORD c; } q[4] = {{0, 0, z, 1, c}, {64, 0, z, 1, c}, {0, 64, z, 1, c},
                                                    {64, 64, z, 1, c}};
    IDirect3DDevice7_DrawPrimitive(zdev, D3DPT_TRIANGLESTRIP, D3DFVF_XYZRHW | D3DFVF_DIFFUSE, q, 4, 0);
}

static int zgreen(float zr, DWORD nr, float zg, DWORD ng)
{
    DWORD v = 0;
    IDirect3DDevice7_Clear(zdev, 0, NULL, D3DCLEAR_TARGET | D3DCLEAR_ZBUFFER, 0, 1.0f, 0);
    IDirect3DDevice7_BeginScene(zdev);
    IDirect3DDevice7_SetRenderState(zdev, D3DRENDERSTATE_ZBIAS, nr);
    zquad(zr, 0xFFFF0000);
    IDirect3DDevice7_SetRenderState(zdev, D3DRENDERSTATE_ZBIAS, ng);
    zquad(zg, 0xFF00FF00);
    IDirect3DDevice7_EndScene(zdev);
    return pixel(zrt, &v, 0) && (v & 0x00FFFFFF) == 0x0000FF00;
}

static void zbias7(void)
{
    static const DWORD ns[3] = {1, 8, 16};
    DDSURFACEDESC2 sd;
    IDirectDrawSurface7 *z = NULL;
    D3DVIEWPORT7 vp = {0, 0, 64, 64, 0.0f, 1.0f};
    HRESULT hr;
    desc32(&sd, 64, DDSCAPS_OFFSCREENPLAIN | DDSCAPS_3DDEVICE | devmem, 0);
    hr = IDirectDraw7_CreateSurface(dd, &sd, &zrt, NULL);
    printf("ZB7 target=%08lx", (unsigned long)hr);
    if (FAILED(hr)) { printf("\n"); zrt = NULL; return; }
    memset(&sd, 0, sizeof(sd));
    sd.dwSize = sizeof(sd);
    sd.dwFlags = DDSD_CAPS | DDSD_WIDTH | DDSD_HEIGHT | DDSD_PIXELFORMAT;
    sd.dwWidth = 64; sd.dwHeight = 64;
    sd.ddsCaps.dwCaps = DDSCAPS_ZBUFFER | devmem;
    sd.ddpfPixelFormat.dwSize = sizeof(sd.ddpfPixelFormat);
    sd.ddpfPixelFormat.dwFlags = DDPF_ZBUFFER;
    sd.ddpfPixelFormat.dwZBufferBitDepth = 16;
    sd.ddpfPixelFormat.dwZBitMask = 0xFFFF;
    hr = IDirectDraw7_CreateSurface(dd, &sd, &z, NULL);
    printf(" zbuffer16=%08lx", (unsigned long)hr);
    if (SUCCEEDED(hr)) printf(" attach=%08lx", (unsigned long)IDirectDrawSurface7_AddAttachedSurface(zrt, z));
    hr = SUCCEEDED(hr) ? IDirect3D7_CreateDevice(d3, devguid, zrt, &zdev) : hr;
    printf(" device=%08lx\n", (unsigned long)hr);
    if (FAILED(hr)) zdev = NULL;
    if (zdev) {
        IDirect3DDevice7_SetViewport(zdev, &vp);
        IDirect3DDevice7_SetRenderState(zdev, D3DRENDERSTATE_LIGHTING, FALSE);
        IDirect3DDevice7_SetRenderState(zdev, D3DRENDERSTATE_CULLMODE, D3DCULL_NONE);
        IDirect3DDevice7_SetRenderState(zdev, D3DRENDERSTATE_ZENABLE, D3DZB_TRUE);
        IDirect3DDevice7_SetRenderState(zdev, D3DRENDERSTATE_ZWRITEENABLE, TRUE);
        IDirect3DDevice7_SetRenderState(zdev, D3DRENDERSTATE_ZFUNC, D3DCMP_LESS);
        printf("ZB7 control d=0 n=0 green=%d\n", zgreen(0.5f, 0, 0.5f, 0));
        for (unsigned i = 0; i < 3; i++) {
            float lo = 0, hi = 0.01f;
            DWORD get = 0xdeadbeef;
            int at0 = zgreen(0.5f, 0, 0.5f, ns[i]), athi = zgreen(0.5f, 0, 0.5f + hi, ns[i]);
            IDirect3DDevice7_GetRenderState(zdev, D3DRENDERSTATE_ZBIAS, &get);
            if (at0 && !athi)
                for (int s = 0; s < 24; s++) {
                    float mid = (lo + hi) / 2;
                    if (zgreen(0.5f, 0, 0.5f + mid, ns[i])) lo = mid; else hi = mid;
                }
            printf("ZB7 D16 z0=0.50 n=%lu pass-at-0=%d pass-at-0.01=%d offset=%.9g get=%lu\n", (unsigned long)ns[i],
                   at0, athi, at0 && !athi ? lo : -1.0f, (unsigned long)get);
        }
        {
            DWORD get = 0xdeadbeef;
            HRESULT hs, hg;
            IDirect3DDevice7_SetRenderState(zdev, D3DRENDERSTATE_ZBIAS, 5);
            hs = IDirect3DDevice7_SetRenderState(zdev, D3DRENDERSTATE_ZBIAS, 17);
            hg = IDirect3DDevice7_GetRenderState(zdev, D3DRENDERSTATE_ZBIAS, &get);
            printf("ZB7 range set17=%08lx get=%08lx,%lu\n", (unsigned long)hs, (unsigned long)hg, (unsigned long)get);
        }
        IDirect3DDevice7_Release(zdev);
    }
    if (z) IDirectDrawSurface7_Release(z);
    IDirectDrawSurface7_Release(zrt);
}

/* WP-25 step J4 (TS-2, 13 Nov 2026): the Gets of ADDRESS, ADDRESSU and ADDRESSV of stage 0 after a Set */
static void addr_gets(const char *step)
{
    DWORD a = 0xdeadbeef, u = 0xdeadbeef, w = 0xdeadbeef;
    HRESULT ha = IDirect3DDevice7_GetTextureStageState(dev, 0, D3DTSS_ADDRESS, &a);
    HRESULT hu = IDirect3DDevice7_GetTextureStageState(dev, 0, D3DTSS_ADDRESSU, &u);
    HRESULT hv = IDirect3DDevice7_GetTextureStageState(dev, 0, D3DTSS_ADDRESSV, &w);
    printf("TS7 J4 %s address=%08lx,%lu u=%08lx,%lu v=%08lx,%lu\n", step, (unsigned long)ha, (unsigned long)a,
           (unsigned long)hu, (unsigned long)u, (unsigned long)hv, (unsigned long)w);
}

/* TS-2 and TS-5 on Direct3D 7: each filter value's Set and the Get after it; ADDRESS, then the U and V states */
static void stage7(void)
{
    static const struct { const char *n; D3DTEXTURESTAGESTATETYPE s; DWORD first, last; } f[] = {
        {"MAGFILTER", D3DTSS_MAGFILTER, 1, 5}, {"MINFILTER", D3DTSS_MINFILTER, 1, 3},
        {"MIPFILTER", D3DTSS_MIPFILTER, 1, 3}};
    for (unsigned i = 0; i < 3; i++)
        for (DWORD v = f[i].first; v <= f[i].last; v++) {
            DWORD g = 0xdeadbeef;
            HRESULT hs = IDirect3DDevice7_SetTextureStageState(dev, 0, f[i].s, v);
            HRESULT hg = IDirect3DDevice7_GetTextureStageState(dev, 0, f[i].s, &g);
            printf("TS7 %s set=%lu hr=%08lx get=%08lx,%lu\n", f[i].n, (unsigned long)v, (unsigned long)hs,
                   (unsigned long)hg, (unsigned long)g);
        }
    {
        DWORD a = 0xdeadbeef, u = 0xdeadbeef, w = 0xdeadbeef;
        HRESULT hs, ha, hu, hv;
        IDirect3DDevice7_SetTextureStageState(dev, 0, D3DTSS_ADDRESSU, D3DTADDRESS_WRAP);
        IDirect3DDevice7_SetTextureStageState(dev, 0, D3DTSS_ADDRESSV, D3DTADDRESS_WRAP);
        hs = IDirect3DDevice7_SetTextureStageState(dev, 0, D3DTSS_ADDRESS, D3DTADDRESS_CLAMP);
        ha = IDirect3DDevice7_GetTextureStageState(dev, 0, D3DTSS_ADDRESS, &a);
        hu = IDirect3DDevice7_GetTextureStageState(dev, 0, D3DTSS_ADDRESSU, &u);
        hv = IDirect3DDevice7_GetTextureStageState(dev, 0, D3DTSS_ADDRESSV, &w);
        printf("TS7 ADDRESS set=%lu hr=%08lx get=%08lx,%lu u=%08lx,%lu v=%08lx,%lu\n",
               (unsigned long)D3DTADDRESS_CLAMP, (unsigned long)hs, (unsigned long)ha, (unsigned long)a,
               (unsigned long)hu, (unsigned long)u, (unsigned long)hv, (unsigned long)w);
    }
    {
        static const struct { D3DTEXTURESTAGESTATETYPE st; DWORD v; const char *n; } j4[] = {
            {D3DTSS_ADDRESSU, D3DTADDRESS_WRAP, "set-u=1"}, {D3DTSS_ADDRESSV, D3DTADDRESS_WRAP, "set-v=1"},
            {D3DTSS_ADDRESS, D3DTADDRESS_CLAMP, "set-address=3"}, {D3DTSS_ADDRESSU, D3DTADDRESS_MIRROR, "set-u=2"},
            {D3DTSS_ADDRESS, D3DTADDRESS_BORDER, "set-address=4"}, {D3DTSS_ADDRESSV, D3DTADDRESS_MIRROR, "set-v=2"}};
        char step[64];
        for (unsigned i = 0; i < sizeof(j4) / sizeof(j4[0]); i++) {
            HRESULT hs = IDirect3DDevice7_SetTextureStageState(dev, 0, j4[i].st, j4[i].v);
            snprintf(step, sizeof(step), "%s hr=%08lx", j4[i].n, (unsigned long)hs);
            addr_gets(step);
        }
    }
}

int main(void)
{
    static const struct { const char *n; const GUID *g; DWORD mem; } devs[] = {
        {"tnlhal", &IID_IDirect3DTnLHalDevice, DDSCAPS_VIDEOMEMORY},
        {"hal", &IID_IDirect3DHALDevice, DDSCAPS_VIDEOMEMORY},
        {"rgb", &IID_IDirect3DRGBDevice, DDSCAPS_SYSTEMMEMORY},
    };
    IDirectDrawSurface7 *rt = NULL;
    HRESULT hr;
    HWND w = CreateWindowA("static", "d7probe", WS_OVERLAPPEDWINDOW, 0, 0, 64, 64, 0, 0, 0, 0);
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("# d7probe 1, %d-bit\n", (int)(sizeof(void *) * 8));
    hr = DirectDrawCreateEx(NULL, (void **)&dd, &IID_IDirectDraw7, NULL);
    if (FAILED(hr)) { printf("D create=%08lx\n", (unsigned long)hr); return 1; }
    printf("D cooperative=%08lx\n", (unsigned long)IDirectDraw7_SetCooperativeLevel(dd, w, DDSCL_NORMAL));
    hr = IDirectDraw7_QueryInterface(dd, &IID_IDirect3D7, (void **)&d3);
    printf("C4a query-d3d7=%08lx\n", (unsigned long)hr);
    if (SUCCEEDED(hr)) {
        printf("C4a enum=%08lx\n", (unsigned long)IDirect3D7_EnumDevices(d3, enum_cb, NULL));
        for (unsigned i = 0; i < sizeof(devs) / sizeof(devs[0]) && !dev; i++) {
            DDSURFACEDESC2 sd;
            desc32(&sd, 64, DDSCAPS_OFFSCREENPLAIN | DDSCAPS_3DDEVICE | devs[i].mem, 0);
            hr = IDirectDraw7_CreateSurface(dd, &sd, &rt, NULL);
            printf("C4a %s target=%08lx", devs[i].n, (unsigned long)hr);
            if (SUCCEEDED(hr)) {
                hr = IDirect3D7_CreateDevice(d3, devs[i].g, rt, &dev);
                printf(" device=%08lx", (unsigned long)hr);
                if (SUCCEEDED(hr)) {
                    D3DDEVICEDESC7 dc;
                    memset(&dc, 0, sizeof(dc));
                    hr = IDirect3DDevice7_GetCaps(dev, &dc);
                    printf(" caps=%08lx TextureCaps=%08lx cube=%d", (unsigned long)hr,
                           (unsigned long)dc.dpcTriCaps.dwTextureCaps,
                           (dc.dpcTriCaps.dwTextureCaps & D3DPTEXTURECAPS_CUBEMAP) ? 1 : 0);
                    devmem = devs[i].mem;
                    devguid = devs[i].g;
                } else {
                    IDirectDrawSurface7_Release(rt);
                    rt = NULL;
                }
            }
            printf("\n");
        }
    }
    if (dev) {
        loads();
        blocks();
        stage7();
        zbias7();
        IDirect3DDevice7_Release(dev);
    } else printf("C5 no device\nJ no device\n");
    if (rt) IDirectDrawSurface7_Release(rt);
    if (d3) IDirect3D7_Release(d3);
    IDirectDraw7_Release(dd);
    printf("# d7probe done\n");
    return 0;
}
