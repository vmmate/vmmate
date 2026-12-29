/* d3d9msaa: what a D3D9 implementation does with multisampling and depth textures, as JSON on
 * stdout (M9 probe for the Mac step M-M9, docs/designs/d3d9-msaa.md). In order:
 *   1. "answers": CheckDeviceMultiSampleType (types 2, 4, 8; windowed) for X8R8G8B8, A8R8G8B8,
 *      D24S8, D16, D16_LOCKABLE, INTZ, the 32-bit float formats (not resolvable on M1/M2:
 *      vmmate answers NOTAVAILABLE) and A16B16G16R16 / G16R16, and CheckDeviceFormat for
 *      INTZ, DF16, DF24 and RESZ;
 *   2. "stretch": a 4x render target with a white triangle on black, StretchRect into a 1-sample
 *      render target, GetRenderTargetData; counts the pixels whose red is neither 0 nor 255
 *      (anti-aliased edges: > 0 with a real resolve, 0 when only one sample survived);
 *   3. "intz": an INTZ texture bound as the depth surface, cleared to 0.5, then sampled by a
 *      full-screen quad through fixed-function stage 0 (INTZ reads depth in every channel);
 *   4. "resz": a 4x D24S8 depth surface cleared to 0.25, resolved into the INTZ texture at
 *      sampler 0 by SetRenderState(D3DRS_POINTSIZE, RESZ), then sampled as in 3.
 * Each step reports its HRESULTs, so a refusal is data, not a failure. The same exe runs on
 * Windows (the oracle), under vmmate with VMMATE_D3D9_MSAA=1 and without, and under builtin
 * d3d9 (wined3d), so the answers diff per field.
 *
 * Build (mingw-w64 or llvm-mingw):
 *   x86_64-w64-mingw32-gcc -O2 -Wall -o d3d9msaa.exe tests/engine/d3d9msaa.c -ld3d9
 *   (i686-w64-mingw32-gcc for the 32-bit build)
 * Run: d3d9msaa.exe [out.json]  (stdout without an argument; exit 0, 1 = cannot write the
 * file, 2 = no IDirect3D9, 3 = no device).
 */
#define COBJMACROS
#include <windows.h>
#include <stdio.h>
#include <d3d9.h>

#define FMT_INTZ ((D3DFORMAT)MAKEFOURCC('I', 'N', 'T', 'Z'))
#define FMT_DF16 ((D3DFORMAT)MAKEFOURCC('D', 'F', '1', '6'))
#define FMT_DF24 ((D3DFORMAT)MAKEFOURCC('D', 'F', '2', '4'))
#define FMT_RESZ ((D3DFORMAT)MAKEFOURCC('R', 'E', 'S', 'Z'))
#define RESZ_CODE 0x7fa05000
#define W 64
#define H 64

static FILE *out;

struct tv { float x, y, z, rhw; DWORD c; };
struct qv { float x, y, z, rhw, u, v; };

static void sep(int *first)
{
    if (!*first) fputc(',', out);
    *first = 0;
}

static void answers(IDirect3D9 *d3d)
{
    static const struct { D3DFORMAT f; const char *name; } fmts[] = {
        {D3DFMT_X8R8G8B8, "X8R8G8B8"}, {D3DFMT_A8R8G8B8, "A8R8G8B8"}, {D3DFMT_D24S8, "D24S8"},
        {D3DFMT_D16, "D16"}, {D3DFMT_D16_LOCKABLE, "D16_LOCKABLE"}, {FMT_INTZ, "INTZ"},
        {D3DFMT_R32F, "R32F"}, {D3DFMT_G32R32F, "G32R32F"}, {D3DFMT_A32B32G32R32F, "A32B32G32R32F"},
        {D3DFMT_A16B16G16R16, "A16B16G16R16"}, {D3DFMT_G16R16, "G16R16"},
    };
    static const struct { D3DFORMAT f; const char *name; } tex[] = {
        {FMT_INTZ, "INTZ"}, {FMT_DF16, "DF16"}, {FMT_DF24, "DF24"}, {FMT_RESZ, "RESZ"},
    };
    int first = 1;
    unsigned i, t;
    fprintf(out, "\"answers\":{\"multisample\":[");
    for (i = 0; i < sizeof(fmts) / sizeof(fmts[0]); i++)
        for (t = 2; t <= 8; t *= 2) {
            DWORD q = 0xffffffff;
            HRESULT hr = IDirect3D9_CheckDeviceMultiSampleType(d3d, 0, D3DDEVTYPE_HAL, fmts[i].f, TRUE,
                                                               (D3DMULTISAMPLE_TYPE)t, &q);
            sep(&first);
            fprintf(out, "{\"format\":\"%s\",\"type\":%u,\"hr\":\"0x%08lx\",\"quality\":%lu}", fmts[i].name, t,
                    (unsigned long)hr, (unsigned long)q);
        }
    fprintf(out, "],\"format\":[");
    first = 1;
    for (i = 0; i < sizeof(tex) / sizeof(tex[0]); i++) {
        HRESULT ds = IDirect3D9_CheckDeviceFormat(d3d, 0, D3DDEVTYPE_HAL, D3DFMT_X8R8G8B8, D3DUSAGE_DEPTHSTENCIL,
                                                  D3DRTYPE_TEXTURE, tex[i].f);
        HRESULT sf = IDirect3D9_CheckDeviceFormat(d3d, 0, D3DDEVTYPE_HAL, D3DFMT_X8R8G8B8, 0, D3DRTYPE_SURFACE,
                                                  tex[i].f);
        sep(&first);
        fprintf(out, "{\"format\":\"%s\",\"depth_texture\":\"0x%08lx\",\"surface\":\"0x%08lx\"}", tex[i].name,
                (unsigned long)ds, (unsigned long)sf);
    }
    fprintf(out, "]}");
}

/* Reads the 1-sample render target rt back: *mid = pixels whose red is strictly between 0 and
 * 255, *red = the centre pixel's red. */
static HRESULT readback(IDirect3DDevice9 *dev, IDirect3DSurface9 *rt, int *mid, int *red)
{
    IDirect3DSurface9 *sys = NULL;
    D3DLOCKED_RECT lr;
    HRESULT hr;
    int x, y;
    *mid = -1;
    *red = -1;
    hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, W, H, D3DFMT_X8R8G8B8, D3DPOOL_SYSTEMMEM, &sys, NULL);
    if (FAILED(hr)) return hr;
    hr = IDirect3DDevice9_GetRenderTargetData(dev, rt, sys);
    if (SUCCEEDED(hr)) hr = IDirect3DSurface9_LockRect(sys, &lr, NULL, D3DLOCK_READONLY);
    if (SUCCEEDED(hr)) {
        *mid = 0;
        for (y = 0; y < H; y++)
            for (x = 0; x < W; x++) {
                DWORD r = (((DWORD *)((BYTE *)lr.pBits + y * lr.Pitch))[x] >> 16) & 0xff;
                if (r != 0 && r != 255) (*mid)++;
            }
        *red = (((DWORD *)((BYTE *)lr.pBits + (H / 2) * lr.Pitch))[W / 2] >> 16) & 0xff;
        IDirect3DSurface9_UnlockRect(sys);
    }
    IDirect3DSurface9_Release(sys);
    return hr;
}

static void stretch(IDirect3DDevice9 *dev, IDirect3DSurface9 *rt1)
{
    static const struct tv tri[3] = {
        {2.0f, 3.0f, 0.5f, 1.0f, 0xffffffff},
        {61.0f, 9.0f, 0.5f, 1.0f, 0xffffffff},
        {13.0f, 60.0f, 0.5f, 1.0f, 0xffffffff},
    };
    IDirect3DSurface9 *ms = NULL;
    HRESULT create, draw = E_FAIL, sr = E_FAIL, rb = E_FAIL;
    int mid = -1, red = -1;
    create = IDirect3DDevice9_CreateRenderTarget(dev, W, H, D3DFMT_X8R8G8B8, D3DMULTISAMPLE_4_SAMPLES, 0, FALSE,
                                                 &ms, NULL);
    if (SUCCEEDED(create)) {
        IDirect3DDevice9_SetRenderTarget(dev, 0, ms);
        IDirect3DDevice9_SetDepthStencilSurface(dev, NULL);
        IDirect3DDevice9_SetRenderState(dev, D3DRS_ZENABLE, FALSE);
        IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0xff000000, 1.0f, 0);
        IDirect3DDevice9_SetRenderState(dev, D3DRS_MULTISAMPLEANTIALIAS, TRUE);
        IDirect3DDevice9_SetFVF(dev, D3DFVF_XYZRHW | D3DFVF_DIFFUSE);
        IDirect3DDevice9_BeginScene(dev);
        draw = IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_TRIANGLELIST, 1, tri, sizeof(tri[0]));
        IDirect3DDevice9_EndScene(dev);
        sr = IDirect3DDevice9_StretchRect(dev, ms, NULL, rt1, NULL, D3DTEXF_NONE);
        rb = readback(dev, rt1, &mid, &red);
        IDirect3DDevice9_SetRenderTarget(dev, 0, rt1);
        IDirect3DSurface9_Release(ms);
    }
    fprintf(out,
            ",\"stretch\":{\"create\":\"0x%08lx\",\"draw\":\"0x%08lx\",\"stretch_rect\":\"0x%08lx\","
            "\"readback\":\"0x%08lx\",\"edge_pixels\":%d,\"centre_red\":%d}",
            (unsigned long)create, (unsigned long)draw, (unsigned long)sr, (unsigned long)rb, mid, red);
}

/* Draws tex over the whole 1-sample target rt1 through stage 0 and reads the centre back. */
static HRESULT sample(IDirect3DDevice9 *dev, IDirect3DSurface9 *rt1, IDirect3DTexture9 *tex, int *red)
{
    static const struct qv quad[4] = {
        {-0.5f, -0.5f, 0.0f, 1.0f, 0.0f, 0.0f},
        {W - 0.5f, -0.5f, 0.0f, 1.0f, 1.0f, 0.0f},
        {-0.5f, H - 0.5f, 0.0f, 1.0f, 0.0f, 1.0f},
        {W - 0.5f, H - 0.5f, 0.0f, 1.0f, 1.0f, 1.0f},
    };
    int mid;
    HRESULT hr;
    IDirect3DDevice9_SetRenderTarget(dev, 0, rt1);
    IDirect3DDevice9_SetDepthStencilSurface(dev, NULL);
    IDirect3DDevice9_SetRenderState(dev, D3DRS_ZENABLE, FALSE);
    IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0xff000000, 1.0f, 0);
    IDirect3DDevice9_SetFVF(dev, D3DFVF_XYZRHW | D3DFVF_TEX1);
    IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)tex);
    IDirect3DDevice9_SetTextureStageState(dev, 0, D3DTSS_COLOROP, D3DTOP_SELECTARG1);
    IDirect3DDevice9_SetTextureStageState(dev, 0, D3DTSS_COLORARG1, D3DTA_TEXTURE);
    IDirect3DDevice9_SetSamplerState(dev, 0, D3DSAMP_MINFILTER, D3DTEXF_POINT);
    IDirect3DDevice9_SetSamplerState(dev, 0, D3DSAMP_MAGFILTER, D3DTEXF_POINT);
    IDirect3DDevice9_BeginScene(dev);
    hr = IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_TRIANGLESTRIP, 2, quad, sizeof(quad[0]));
    IDirect3DDevice9_EndScene(dev);
    IDirect3DDevice9_SetTexture(dev, 0, NULL);
    if (SUCCEEDED(hr)) hr = readback(dev, rt1, &mid, red);
    return hr;
}

static void depth(IDirect3DDevice9 *dev, IDirect3DSurface9 *rt1)
{
    IDirect3DTexture9 *intz = NULL;
    IDirect3DSurface9 *level = NULL, *ms = NULL, *ms_rt = NULL;
    HRESULT create, clear = E_FAIL, draw = E_FAIL, msc = E_FAIL, resz = E_FAIL, rdraw = E_FAIL;
    int red = -1, rred = -1;
    create = IDirect3DDevice9_CreateTexture(dev, W, H, 1, D3DUSAGE_DEPTHSTENCIL, FMT_INTZ, D3DPOOL_DEFAULT, &intz,
                                            NULL);
    if (SUCCEEDED(create)) {
        IDirect3DTexture9_GetSurfaceLevel(intz, 0, &level);
        IDirect3DDevice9_SetRenderTarget(dev, 0, rt1);
        IDirect3DDevice9_SetDepthStencilSurface(dev, level);
        IDirect3DDevice9_BeginScene(dev);
        clear = IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_ZBUFFER, 0, 0.5f, 0);
        IDirect3DDevice9_EndScene(dev);
        draw = sample(dev, rt1, intz, &red);

        msc = IDirect3DDevice9_CreateDepthStencilSurface(dev, W, H, D3DFMT_D24S8, D3DMULTISAMPLE_4_SAMPLES, 0,
                                                         FALSE, &ms, NULL);
        if (SUCCEEDED(msc) && SUCCEEDED(IDirect3DDevice9_CreateRenderTarget(dev, W, H, D3DFMT_X8R8G8B8,
                                                                            D3DMULTISAMPLE_4_SAMPLES, 0, FALSE,
                                                                            &ms_rt, NULL))) {
            IDirect3DDevice9_SetRenderTarget(dev, 0, ms_rt);
            IDirect3DDevice9_SetDepthStencilSurface(dev, ms);
            IDirect3DDevice9_BeginScene(dev);
            IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_ZBUFFER | D3DCLEAR_TARGET, 0, 0.25f, 0);
            IDirect3DDevice9_EndScene(dev);
            IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)intz);
            resz = IDirect3DDevice9_SetRenderState(dev, D3DRS_POINTSIZE, RESZ_CODE);
            IDirect3DDevice9_SetTexture(dev, 0, NULL);
            rdraw = sample(dev, rt1, intz, &rred);
        }
        if (ms_rt) IDirect3DSurface9_Release(ms_rt);
        if (ms) IDirect3DSurface9_Release(ms);
        IDirect3DSurface9_Release(level);
        IDirect3DTexture9_Release(intz);
    }
    fprintf(out,
            ",\"intz\":{\"create\":\"0x%08lx\",\"clear\":\"0x%08lx\",\"draw\":\"0x%08lx\",\"centre_red\":%d,"
            "\"expect_red\":128}",
            (unsigned long)create, (unsigned long)clear, (unsigned long)draw, red);
    fprintf(out,
            ",\"resz\":{\"ms_depth\":\"0x%08lx\",\"set_render_state\":\"0x%08lx\",\"draw\":\"0x%08lx\","
            "\"centre_red\":%d,\"expect_red\":64}",
            (unsigned long)msc, (unsigned long)resz, (unsigned long)rdraw, rred);
}

int main(int argc, char **argv)
{
    IDirect3D9 *d3d;
    IDirect3DDevice9 *dev = NULL;
    IDirect3DSurface9 *rt1 = NULL;
    D3DPRESENT_PARAMETERS pp = {0};
    HWND hwnd;
    HRESULT hr;
    int code;
    out = argc > 1 ? fopen(argv[1], "w") : stdout;
    if (!out) return 1;
    d3d = Direct3DCreate9(D3D_SDK_VERSION);
    if (!d3d) return 2;
    fprintf(out, "{");
    answers(d3d);
    hwnd = CreateWindowA("static", "d3d9msaa", WS_OVERLAPPEDWINDOW, 0, 0, W, H, NULL, NULL, NULL, NULL);
    pp.Windowed = TRUE;
    pp.SwapEffect = D3DSWAPEFFECT_DISCARD;
    pp.BackBufferWidth = W;
    pp.BackBufferHeight = H;
    pp.BackBufferFormat = D3DFMT_X8R8G8B8;
    pp.hDeviceWindow = hwnd;
    hr = IDirect3D9_CreateDevice(d3d, 0, D3DDEVTYPE_HAL, hwnd, D3DCREATE_HARDWARE_VERTEXPROCESSING, &pp, &dev);
    fprintf(out, ",\"device\":\"0x%08lx\"", (unsigned long)hr);
    if (SUCCEEDED(hr) && SUCCEEDED(IDirect3DDevice9_CreateRenderTarget(dev, W, H, D3DFMT_X8R8G8B8,
                                                                       D3DMULTISAMPLE_NONE, 0, FALSE, &rt1, NULL))) {
        IDirect3DDevice9_SetRenderState(dev, D3DRS_LIGHTING, FALSE);
        IDirect3DDevice9_SetRenderState(dev, D3DRS_CULLMODE, D3DCULL_NONE);
        stretch(dev, rt1);
        depth(dev, rt1);
        IDirect3DSurface9_Release(rt1);
    }
    fprintf(out, "}\n");
    code = dev ? 0 : 3;
    if (dev) IDirect3DDevice9_Release(dev);
    IDirect3D9_Release(d3d);
    DestroyWindow(hwnd);
    if (out != stdout) fclose(out);
    return code;
}
