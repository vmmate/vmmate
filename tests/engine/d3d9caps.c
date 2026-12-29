/* d3d9caps: the M-C9 probe for VMMATE_D3D9_CAPS (docs/designs/d3d9-caps.md): prints the D3D9 caps the
 * switch changes, CheckDeviceFormat for ATI1N/ATI2N, and the read-back centre pixels of four draws:
 *   blend  fixed-function vertex blending (D3DFVF_XYZB3, D3DVBF_3WEIGHTS): weights (0, 0, 0) select
 *          WORLDMATRIX(3) = identity, the other world matrices move the quad off screen, so the centre is
 *          the quad's white only when the device blends (Wine's test_vertex_blending idea)
 *   dec3n  a vs_2_0 quad whose COLOR0 is DEC3N (511, 0, 255): expect about (255, 0, 127)
 *   udec3  the same with UDEC3 (1023, 0, 512) scaled by c0 = 1/1023: expect about (255, 0, 128)
 *   ati1 / ati2  a 4x4 ATI1N / ATI2N texture with Wine's test_3dc_formats blocks on a quad
 * plus LockRect pitches of 5x6 ATI1N / ATI2N textures (Windows: the width) and an ATI2N UpdateSurface from
 * SYSTEMMEM to DEFAULT. Each line is "name result". Same exe on Windows (the oracle), under vmmate with
 * VMMATE_D3D9_CAPS=1 and unset, and under CrossOver / Wine.
 *
 * Build: x86_64-w64-mingw32-gcc -O2 -o d3d9caps.exe tests/engine/d3d9caps.c -ld3d9 -lgdi32 (i686-w64-mingw32-gcc
 * for the 32-bit build). Run: d3d9caps.exe; exit 0, 2 = no Direct3D 9, 3 = no device.
 */
#define COBJMACROS
#include <windows.h>
#include <stdio.h>
#include <string.h>
#include <d3d9.h>

#define ATI1 ((D3DFORMAT)MAKEFOURCC('A', 'T', 'I', '1'))
#define ATI2 ((D3DFORMAT)MAKEFOURCC('A', 'T', 'I', '2'))
#define W 64
#define H 64

static IDirect3DDevice9 *dev;

static DWORD centre(const char *name)
{
    IDirect3DSurface9 *rt = NULL, *sys = NULL;
    D3DLOCKED_RECT l;
    DWORD c = 0xdeadbeef;
    HRESULT hr = IDirect3DDevice9_GetRenderTarget(dev, 0, &rt);
    if (SUCCEEDED(hr))
        hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, W, H, D3DFMT_X8R8G8B8, D3DPOOL_SYSTEMMEM, &sys, NULL);
    if (SUCCEEDED(hr))
        hr = IDirect3DDevice9_GetRenderTargetData(dev, rt, sys);
    if (SUCCEEDED(hr) && SUCCEEDED(hr = IDirect3DSurface9_LockRect(sys, &l, NULL, D3DLOCK_READONLY)))
    {
        c = ((DWORD *)((BYTE *)l.pBits + l.Pitch * (H / 2)))[W / 2] & 0xffffff;
        IDirect3DSurface9_UnlockRect(sys);
    }
    printf("%s pixel=%06lx hr=%#lx\n", name, (unsigned long)c, (unsigned long)hr);
    if (sys) IDirect3DSurface9_Release(sys);
    if (rt) IDirect3DSurface9_Release(rt);
    return c;
}

static void begin(void)
{
    IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0xff0000ff, 1.0f, 0);
    IDirect3DDevice9_BeginScene(dev);
}

static void end(void)
{
    IDirect3DDevice9_EndScene(dev);
}

static D3DMATRIX translate(float x)
{
    D3DMATRIX m;
    memset(&m, 0, sizeof(m));
    m._11 = m._22 = m._33 = m._44 = 1.0f;
    m._41 = x;
    return m;
}

static void blend(void)
{
    static const struct { float x, y, z, w[3]; } q[] = {
        {-0.5f, -0.5f, 0.5f, {0, 0, 0}}, {-0.5f, 0.5f, 0.5f, {0, 0, 0}},
        {0.5f, -0.5f, 0.5f, {0, 0, 0}}, {0.5f, 0.5f, 0.5f, {0, 0, 0}},
    };
    D3DMATRIX away = translate(10.0f), id = translate(0.0f);
    int i;
    for (i = 0; i < 3; ++i)
        IDirect3DDevice9_SetTransform(dev, D3DTS_WORLDMATRIX(i), &away);
    IDirect3DDevice9_SetTransform(dev, D3DTS_WORLDMATRIX(3), &id);
    IDirect3DDevice9_SetTransform(dev, D3DTS_VIEW, &id);
    IDirect3DDevice9_SetTransform(dev, D3DTS_PROJECTION, &id);
    IDirect3DDevice9_SetRenderState(dev, D3DRS_LIGHTING, FALSE);
    IDirect3DDevice9_SetRenderState(dev, D3DRS_CULLMODE, D3DCULL_NONE);
    IDirect3DDevice9_SetRenderState(dev, D3DRS_VERTEXBLEND, D3DVBF_3WEIGHTS);
    IDirect3DDevice9_SetFVF(dev, D3DFVF_XYZB3);
    begin();
    printf("blend draw hr=%#lx\n", (unsigned long)IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_TRIANGLESTRIP, 2, q, sizeof(q[0])));
    end();
    centre("blend");
    IDirect3DDevice9_SetRenderState(dev, D3DRS_VERTEXBLEND, D3DVBF_DISABLE);
    IDirect3DDevice9_SetTransform(dev, D3DTS_WORLD, &id);
}

/* vs_2_0: dcl_position v0; dcl_color v1; mov oPos, v0; mul oD0, v1, c0 */
static const DWORD vs_color[] = {
    0xfffe0200, 0x0200001f, 0x80000000, 0x900f0000, 0x0200001f, 0x8000000a, 0x900f0001,
    0x02000001, 0xc00f0000, 0x90e40000, 0x03000005, 0xd00f0000, 0x90e40001, 0xa0e40000, 0x0000ffff,
};

static void packed(const char *name, BYTE type, DWORD word, float scale)
{
    D3DVERTEXELEMENT9 el[] = {
        {0, 0, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_POSITION, 0},
        {0, 12, type, 0, D3DDECLUSAGE_COLOR, 0},
        D3DDECL_END(),
    };
    struct { float x, y, z; DWORD c; } q[] = {
        {-1, -1, 0.5f, word}, {-1, 1, 0.5f, word}, {1, -1, 0.5f, word}, {1, 1, 0.5f, word},
    };
    float c0[4] = {scale, scale, scale, scale};
    IDirect3DVertexDeclaration9 *decl = NULL;
    IDirect3DVertexShader9 *vs = NULL;
    HRESULT hr = IDirect3DDevice9_CreateVertexDeclaration(dev, el, &decl);
    printf("%s decl hr=%#lx\n", name, (unsigned long)hr);
    if (FAILED(hr) || FAILED(IDirect3DDevice9_CreateVertexShader(dev, vs_color, &vs)))
        return;
    IDirect3DDevice9_SetVertexDeclaration(dev, decl);
    IDirect3DDevice9_SetVertexShader(dev, vs);
    IDirect3DDevice9_SetVertexShaderConstantF(dev, 0, c0, 1);
    begin();
    printf("%s draw hr=%#lx\n", name, (unsigned long)IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_TRIANGLESTRIP, 2, q, sizeof(q[0])));
    end();
    centre(name);
    IDirect3DDevice9_SetVertexShader(dev, NULL);
    IDirect3DVertexShader9_Release(vs);
    IDirect3DVertexDeclaration9_Release(decl);
}

static DWORD dec3(int x, int y, int z)
{
    return (x & 0x3ff) | (y & 0x3ff) << 10 | (z & 0x3ff) << 20;
}

/* Wine's test_3dc_formats blocks (visual.c): one 4x4 block each */
static const BYTE ati1_block[8] = {0x7f, 0x7f, 0, 0, 0, 0, 0, 0};
static const BYTE ati2_block[16] = {0xff, 0xff, 0, 0, 0, 0, 0, 0, 0x7f, 0x7f, 0, 0, 0, 0, 0, 0};

static void textured(const char *name, D3DFORMAT f, const BYTE *block, unsigned n)
{
    static const struct { float x, y, z, u, v; } q[] = {
        {-1, -1, 0.5f, 0, 1}, {-1, 1, 0.5f, 0, 0}, {1, -1, 0.5f, 1, 1}, {1, 1, 0.5f, 1, 0},
    };
    IDirect3DTexture9 *t = NULL;
    D3DLOCKED_RECT l;
    HRESULT hr = IDirect3DDevice9_CreateTexture(dev, 4, 4, 1, 0, f, D3DPOOL_MANAGED, &t, NULL);
    printf("%s create hr=%#lx\n", name, (unsigned long)hr);
    if (FAILED(hr))
        return;
    if (SUCCEEDED(IDirect3DTexture9_LockRect(t, 0, &l, NULL, 0)))
    {
        memcpy(l.pBits, block, n);
        IDirect3DTexture9_UnlockRect(t, 0);
    }
    IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)t);
    IDirect3DDevice9_SetTextureStageState(dev, 0, D3DTSS_COLOROP, D3DTOP_SELECTARG1);
    IDirect3DDevice9_SetTextureStageState(dev, 0, D3DTSS_COLORARG1, D3DTA_TEXTURE);
    IDirect3DDevice9_SetFVF(dev, D3DFVF_XYZ | D3DFVF_TEX1);
    begin();
    printf("%s draw hr=%#lx\n", name, (unsigned long)IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_TRIANGLESTRIP, 2, q, sizeof(q[0])));
    end();
    centre(name);
    IDirect3DDevice9_SetTexture(dev, 0, NULL);
    IDirect3DTexture9_Release(t);
}

static void pitches(void)
{
    D3DFORMAT f[2] = {ATI1, ATI2};
    int i;
    for (i = 0; i < 2; ++i)
    {
        IDirect3DTexture9 *t = NULL;
        D3DLOCKED_RECT l = {0};
        RECT r = {4, 4, 5, 6};
        HRESULT hr = IDirect3DDevice9_CreateTexture(dev, 5, 6, 1, 0, f[i], D3DPOOL_MANAGED, &t, NULL);
        if (SUCCEEDED(hr) && SUCCEEDED(hr = IDirect3DTexture9_LockRect(t, 0, &l, NULL, 0)))
        {
            BYTE *base = l.pBits;
            printf("ati%d 5x6 pitch=%d\n", i + 1, l.Pitch);
            IDirect3DTexture9_UnlockRect(t, 0);
            if (SUCCEEDED(IDirect3DTexture9_LockRect(t, 0, &l, &r, 0)))
            {
                printf("ati%d 5x6 offset(4,4)=%d\n", i + 1, (int)((BYTE *)l.pBits - base));
                IDirect3DTexture9_UnlockRect(t, 0);
            }
        }
        else
            printf("ati%d 5x6 hr=%#lx\n", i + 1, (unsigned long)hr);
        if (t) IDirect3DTexture9_Release(t);
    }
    {
        IDirect3DTexture9 *s = NULL, *d = NULL;
        IDirect3DSurface9 *ss = NULL, *ds = NULL;
        HRESULT hr = IDirect3DDevice9_CreateTexture(dev, 4, 4, 1, 0, ATI2, D3DPOOL_SYSTEMMEM, &s, NULL);
        if (SUCCEEDED(hr))
            hr = IDirect3DDevice9_CreateTexture(dev, 4, 4, 1, 0, ATI2, D3DPOOL_DEFAULT, &d, NULL);
        if (SUCCEEDED(hr))
        {
            IDirect3DTexture9_GetSurfaceLevel(s, 0, &ss);
            IDirect3DTexture9_GetSurfaceLevel(d, 0, &ds);
            hr = IDirect3DDevice9_UpdateSurface(dev, ss, NULL, ds, NULL);
            IDirect3DSurface9_Release(ss);
            IDirect3DSurface9_Release(ds);
        }
        printf("ati2 updatesurface hr=%#lx\n", (unsigned long)hr);
        if (s) IDirect3DTexture9_Release(s);
        if (d) IDirect3DTexture9_Release(d);
    }
}

int main(void)
{
    IDirect3D9 *d3d = Direct3DCreate9(D3D_SDK_VERSION);
    D3DPRESENT_PARAMETERS pp;
    D3DCAPS9 caps;
    HWND wnd;
    D3DFORMAT f[2] = {ATI1, ATI2};
    D3DRESOURCETYPE rt[3] = {D3DRTYPE_TEXTURE, D3DRTYPE_CUBETEXTURE, D3DRTYPE_VOLUMETEXTURE};
    int i, j;
    if (!d3d)
        return 2;
    IDirect3D9_GetDeviceCaps(d3d, 0, D3DDEVTYPE_HAL, &caps);
    printf("caps DeclTypes=%#lx MaxVertexBlendMatrices=%lu MaxVertexBlendMatrixIndex=%lu\n",
           (unsigned long)caps.DeclTypes, (unsigned long)caps.MaxVertexBlendMatrices,
           (unsigned long)caps.MaxVertexBlendMatrixIndex);
    for (i = 0; i < 2; ++i)
        for (j = 0; j < 3; ++j)
            printf("check ati%d rtype=%d hr=%#lx\n", i + 1, rt[j],
                   (unsigned long)IDirect3D9_CheckDeviceFormat(d3d, 0, D3DDEVTYPE_HAL, D3DFMT_X8R8G8B8, 0, rt[j], f[i]));
    wnd = CreateWindowA("static", "d3d9caps", WS_OVERLAPPEDWINDOW | WS_VISIBLE, 0, 0, W, H, NULL, NULL, NULL, NULL);
    memset(&pp, 0, sizeof(pp));
    pp.Windowed = TRUE;
    pp.SwapEffect = D3DSWAPEFFECT_DISCARD;
    pp.BackBufferWidth = W;
    pp.BackBufferHeight = H;
    pp.BackBufferFormat = D3DFMT_X8R8G8B8;
    pp.hDeviceWindow = wnd;
    if (FAILED(IDirect3D9_CreateDevice(d3d, 0, D3DDEVTYPE_HAL, wnd, D3DCREATE_HARDWARE_VERTEXPROCESSING, &pp, &dev)))
    {
        printf("device none\n");
        return 3;
    }
    blend();
    packed("dec3n", D3DDECLTYPE_DEC3N, dec3(511, 0, 255), 1.0f);
    packed("udec3", D3DDECLTYPE_UDEC3, dec3(1023, 0, 512), 1.0f / 1023.0f);
    textured("ati1", ATI1, ati1_block, sizeof(ati1_block));
    textured("ati2", ATI2, ati2_block, sizeof(ati2_block));
    pitches();
    IDirect3DDevice9_Release(dev);
    IDirect3D9_Release(d3d);
    DestroyWindow(wnd);
    return 0;
}
