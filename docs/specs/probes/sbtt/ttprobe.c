/* ttprobe: D3DTTFF_PROJECTED and texture-coordinate counts across vertex and pixel processing modes
 * (d3d9-tables.md section C and C.2; windows-probes.md WP-27). Our own probe, written from Microsoft's
 * documentation; the shader tokens follow Microsoft's "Shader Code Format" pages. For each texture
 * coordinate element count n (1-4), vertex mode (FF, vs_1_1, vs_2_0, vs_3_0), pixel mode and flags value
 * of D3DTSS_TEXTURETRANSFORMFLAGS, it draws one quad and prints the centre pixel. */
#include <windows.h>
#include <d3d9.h>
#include <stdio.h>

#define END 0x0000FFFFu
/* register types (D3DSHADER_PARAM_REGISTER_TYPE) placed in bits 28-30 and 11-12 */
#define RT(t) ((((t) & 7u) << 28) | ((((t) >> 3) & 3u) << 11))
#define DST(t, n) (0x80000000u | RT(t) | 0x000F0000u | (n))
#define SRC(t, n) (0x80000000u | RT(t) | 0x00E40000u | (n))
enum { R_TEMP = 0, R_INPUT = 1, R_TEXTURE = 3, R_RASTOUT = 4, R_OUTPUT = 6, R_COLOROUT = 8, R_SAMPLER = 10 };
#define OP(op, len) ((op) | ((len) << 24))
#define MOV 1u
#define DCL 31u
#define TEX 66u

static const DWORD vs11[] = {0xFFFE0101, OP(DCL, 0), 0x80000000, DST(R_INPUT, 0), OP(DCL, 0), 0x80000005,
    DST(R_INPUT, 1), OP(MOV, 0), DST(R_RASTOUT, 0), SRC(R_INPUT, 0), OP(MOV, 0), DST(R_OUTPUT, 0), SRC(R_INPUT, 1), END};
static const DWORD vs20[] = {0xFFFE0200, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(DCL, 2), 0x80000005,
    DST(R_INPUT, 1), OP(MOV, 2), DST(R_RASTOUT, 0), SRC(R_INPUT, 0), OP(MOV, 2), DST(R_OUTPUT, 0), SRC(R_INPUT, 1), END};
static const DWORD vs30[] = {0xFFFE0300, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(DCL, 2), 0x80000005,
    DST(R_INPUT, 1), OP(DCL, 2), 0x80000000, DST(R_OUTPUT, 0), OP(DCL, 2), 0x80000005, DST(R_OUTPUT, 1),
    OP(MOV, 2), DST(R_OUTPUT, 0), SRC(R_INPUT, 0), OP(MOV, 2), DST(R_OUTPUT, 1), SRC(R_INPUT, 1), END};
static const DWORD ps11[] = {0xFFFF0101, OP(TEX, 0), DST(R_TEXTURE, 0), OP(MOV, 0), DST(R_TEMP, 0), SRC(R_TEXTURE, 0), END};
static const DWORD ps13[] = {0xFFFF0103, OP(TEX, 0), DST(R_TEXTURE, 0), OP(MOV, 0), DST(R_TEMP, 0), SRC(R_TEXTURE, 0), END};
static const DWORD ps14[] = {0xFFFF0104, OP(TEX, 0), DST(R_TEMP, 0), SRC(R_TEXTURE, 0), END};
static const DWORD ps20[] = {0xFFFF0200, OP(DCL, 2), 0x80000000, DST(R_TEXTURE, 0), OP(DCL, 2), 0x90000000,
    DST(R_SAMPLER, 0), OP(TEX, 3), DST(R_TEMP, 0), SRC(R_TEXTURE, 0), SRC(R_SAMPLER, 0), OP(MOV, 2), DST(R_COLOROUT, 0),
    SRC(R_TEMP, 0), END};
static const DWORD ps30[] = {0xFFFF0300, OP(DCL, 2), 0x80000005, DST(R_INPUT, 0), OP(DCL, 2), 0x90000000,
    DST(R_SAMPLER, 0), OP(TEX, 3), DST(R_TEMP, 0), SRC(R_INPUT, 0), SRC(R_SAMPLER, 0), OP(MOV, 2), DST(R_COLOROUT, 0),
    SRC(R_TEMP, 0), END};
/* raw modes: the interpolated coordinate itself as the colour */
static const DWORD ps20raw[] = {0xFFFF0200, OP(DCL, 2), 0x80000000, DST(R_TEXTURE, 0), OP(MOV, 2), DST(R_COLOROUT, 0),
    SRC(R_TEXTURE, 0), END};
static const DWORD ps30raw[] = {0xFFFF0300, OP(DCL, 2), 0x80000005, DST(R_INPUT, 0), OP(MOV, 2), DST(R_COLOROUT, 0),
    SRC(R_INPUT, 0), END};

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    static const char *vsn[4] = {"ff", "vs_1_1", "vs_2_0", "vs_3_0"};
    static const DWORD *vsc[4] = {NULL, vs11, vs20, vs30};
    static const char *psn[8] = {"ff", "ps_1_1", "ps_1_3", "ps_1_4", "ps_2_0", "ps_3_0", "raw_2_0", "raw_3_0"};
    static const DWORD *psc[8] = {NULL, ps11, ps13, ps14, ps20, ps30, ps20raw, ps30raw};
    static const DWORD flags[] = {0, 1, 2, 3, 4, 0x100, 0x101, 0x102, 0x103, 0x104};
    static const float coord[4] = {0.5f, 0.25f, 2.0f, 4.0f};
    IDirect3D9 *d3d = Direct3DCreate9(D3D_SDK_VERSION);
    IDirect3DDevice9 *dev;
    IDirect3DVertexShader9 *vs[4] = {0};
    IDirect3DPixelShader9 *ps[8] = {0};
    IDirect3DTexture9 *tex;
    IDirect3DSurface9 *rt, *sys;
    D3DPRESENT_PARAMETERS pp = {0};
    D3DFORMAT fmt = D3DFMT_A32B32G32R32F;
    D3DLOCKED_RECT lr;
    D3DCAPS9 caps;
    HRESULT hr;
    HWND w = CreateWindowA("static", "ttprobe", WS_OVERLAPPEDWINDOW, 0, 0, 64, 64, 0, 0, 0, 0);
    pp.Windowed = TRUE; pp.SwapEffect = D3DSWAPEFFECT_DISCARD; pp.BackBufferWidth = 64;
    pp.BackBufferHeight = 64; pp.BackBufferFormat = D3DFMT_A8R8G8B8; pp.hDeviceWindow = w;
    if (!d3d) { printf("ttprobe no-d3d9\n"); return 1; }
    hr = IDirect3D9_CreateDevice(d3d, 0, D3DDEVTYPE_HAL, w, D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, &dev);
    if (FAILED(hr)) { printf("ttprobe createdevice=%08lx\n", (unsigned long)hr); return 1; }
    IDirect3DDevice9_GetDeviceCaps(dev, &caps);
    if (FAILED(IDirect3D9_CheckDeviceFormat(d3d, 0, D3DDEVTYPE_HAL, D3DFMT_X8R8G8B8, D3DUSAGE_RENDERTARGET,
                                            D3DRTYPE_SURFACE, fmt)))
        fmt = D3DFMT_A16B16G16R16F;
    if (FAILED(IDirect3D9_CheckDeviceFormat(d3d, 0, D3DDEVTYPE_HAL, D3DFMT_X8R8G8B8, D3DUSAGE_RENDERTARGET,
                                            D3DRTYPE_SURFACE, fmt)))
        fmt = D3DFMT_A8R8G8B8;
    printf("# ttprobe 3; rt=%s VertexShaderVersion=%08lx PixelShaderVersion=%08lx\n",
           fmt == D3DFMT_A32B32G32R32F ? "A32B32G32R32F" : fmt == D3DFMT_A16B16G16R16F ? "A16B16G16R16F" : "A8R8G8B8",
           (unsigned long)caps.VertexShaderVersion, (unsigned long)caps.PixelShaderVersion);
    for (int i = 1; i < 4; i++) {
        hr = IDirect3DDevice9_CreateVertexShader(dev, vsc[i], &vs[i]);
        if (FAILED(hr)) printf("create %s=%08lx\n", vsn[i], (unsigned long)hr);
    }
    for (int i = 1; i < 8; i++) {
        hr = IDirect3DDevice9_CreatePixelShader(dev, psc[i], &ps[i]);
        if (FAILED(hr)) printf("create %s=%08lx\n", psn[i], (unsigned long)hr);
    }
    IDirect3DDevice9_CreateRenderTarget(dev, 64, 64, fmt, D3DMULTISAMPLE_NONE, 0, FALSE, &rt, NULL);
    IDirect3DDevice9_CreateOffscreenPlainSurface(dev, 64, 64, fmt, D3DPOOL_SYSTEMMEM, &sys, NULL);
    IDirect3DDevice9_SetRenderTarget(dev, 0, rt);
    IDirect3DDevice9_CreateTexture(dev, 256, 256, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED, &tex, NULL);
    IDirect3DTexture9_LockRect(tex, 0, &lr, NULL, 0);
    for (int y = 0; y < 256; y++)
        for (int x = 0; x < 256; x++)
            ((DWORD *)((BYTE *)lr.pBits + y * lr.Pitch))[x] = 0xFF000000u | (DWORD)x << 16 | (DWORD)y << 8;
    IDirect3DTexture9_UnlockRect(tex, 0);
    IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)tex);
    IDirect3DDevice9_SetSamplerState(dev, 0, D3DSAMP_MINFILTER, D3DTEXF_POINT);
    IDirect3DDevice9_SetSamplerState(dev, 0, D3DSAMP_MAGFILTER, D3DTEXF_POINT);
    IDirect3DDevice9_SetSamplerState(dev, 0, D3DSAMP_MIPFILTER, D3DTEXF_NONE);
    IDirect3DDevice9_SetSamplerState(dev, 0, D3DSAMP_ADDRESSU, D3DTADDRESS_CLAMP);
    IDirect3DDevice9_SetSamplerState(dev, 0, D3DSAMP_ADDRESSV, D3DTADDRESS_CLAMP);
    IDirect3DDevice9_SetTextureStageState(dev, 0, D3DTSS_COLOROP, D3DTOP_SELECTARG1);
    IDirect3DDevice9_SetTextureStageState(dev, 0, D3DTSS_COLORARG1, D3DTA_TEXTURE);
    IDirect3DDevice9_SetTextureStageState(dev, 0, D3DTSS_ALPHAOP, D3DTOP_SELECTARG1);
    IDirect3DDevice9_SetTextureStageState(dev, 0, D3DTSS_ALPHAARG1, D3DTA_TEXTURE);
    IDirect3DDevice9_SetRenderState(dev, D3DRS_LIGHTING, FALSE);
    IDirect3DDevice9_SetRenderState(dev, D3DRS_CULLMODE, D3DCULL_NONE);
    IDirect3DDevice9_SetRenderState(dev, D3DRS_ZENABLE, D3DZB_FALSE);
    for (int n = 1; n <= 4; n++) {
        D3DVERTEXELEMENT9 el[] = {{0, 0, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_POSITION, 0},
                                  {0, 12, (BYTE)(D3DDECLTYPE_FLOAT1 + n - 1), 0, D3DDECLUSAGE_TEXCOORD, 0},
                                  D3DDECL_END()};
        IDirect3DVertexDeclaration9 *decl;
        float v[4 * 7], *q = v;
        static const float pos[4][2] = {{-1, -1}, {-1, 1}, {1, -1}, {1, 1}};
        for (int i = 0; i < 4; i++) {
            *q++ = pos[i][0]; *q++ = pos[i][1]; *q++ = 0.5f;
            for (int k = 0; k < n; k++) *q++ = coord[k];
        }
        IDirect3DDevice9_CreateVertexDeclaration(dev, el, &decl);
        IDirect3DDevice9_SetVertexDeclaration(dev, decl);
        for (int vm = 0; vm < 4; vm++)
            for (int pm = 0; pm < 8; pm++)
                for (unsigned f = 0; f < sizeof flags / sizeof flags[0]; f++) {
                    float px[4] = {0};
                    if ((vm && !vs[vm]) || (pm && !ps[pm])) continue;
                    IDirect3DDevice9_SetVertexShader(dev, vs[vm]);
                    IDirect3DDevice9_SetPixelShader(dev, ps[pm]);
                    IDirect3DDevice9_SetTextureStageState(dev, 0, D3DTSS_TEXTURETRANSFORMFLAGS, flags[f]);
                    IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0x00000000, 1.0f, 0);
                    IDirect3DDevice9_BeginScene(dev);
                    hr = IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_TRIANGLESTRIP, 2, v, 3 * 4 + n * 4);
                    IDirect3DDevice9_EndScene(dev);
                    IDirect3DDevice9_GetRenderTargetData(dev, rt, sys);
                    IDirect3DSurface9_LockRect(sys, &lr, NULL, D3DLOCK_READONLY);
                    {
                        BYTE *row = (BYTE *)lr.pBits + 32 * lr.Pitch;
                        if (fmt == D3DFMT_A32B32G32R32F) {
                            float *p = (float *)row + 32 * 4;
                            for (int k = 0; k < 4; k++) px[k] = p[k];
                        } else if (fmt == D3DFMT_A16B16G16R16F) {
                            WORD *p = (WORD *)row + 32 * 4;
                            for (int k = 0; k < 4; k++) {
                                unsigned h = p[k], e = (h >> 10) & 31, m = h & 1023;
                                float x = e ? (float)(1024 + m) / 1024.0f : (float)m / 1024.0f;
                                int s = (int)e - 15;
                                if (!e) s = -14;
                                while (s > 0) { x *= 2; s--; }
                                while (s < 0) { x /= 2; s++; }
                                px[k] = (h & 0x8000) ? -x : x;
                            }
                        } else {
                            DWORD c = ((DWORD *)row)[32];
                            px[0] = ((c >> 16) & 255) / 255.0f; px[1] = ((c >> 8) & 255) / 255.0f;
                            px[2] = (c & 255) / 255.0f; px[3] = (c >> 24) / 255.0f;
                        }
                    }
                    IDirect3DSurface9_UnlockRect(sys);
                    if (pm >= 6)
                        printf("n=%d %s %s flags=0x%03lx hr=%08lx raw %.4f %.4f %.4f %.4f\n", n, vsn[vm], psn[pm],
                               (unsigned long)flags[f], (unsigned long)hr, px[0], px[1], px[2], px[3]);
                    else
                        printf("n=%d %s %s flags=0x%03lx hr=%08lx texel %.1f %.1f\n", n, vsn[vm], psn[pm],
                               (unsigned long)flags[f], (unsigned long)hr, px[0] * 255.0f, px[1] * 255.0f);
                }
        IDirect3DDevice9_SetVertexDeclaration(dev, NULL);
        IDirect3DVertexDeclaration9_Release(decl);
    }
    /* Part 2 (ttprobe 2): fixed-function vertex processing with two non-identity texture matrices,
     * T (identity with row 4 = 0.1, 0.2, 0.3, 1.4) and S (diagonal 2, 3, 4, 5), for the raw and the
     * fixed-function pixel modes. */
    for (int mi = 0; mi < 2; mi++) {
        D3DMATRIX m = {{{1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1}}};
        if (mi == 0) { m._41 = 0.1f; m._42 = 0.2f; m._43 = 0.3f; m._44 = 1.4f; }
        else { m._11 = 2; m._22 = 3; m._33 = 4; m._44 = 5; }
        IDirect3DDevice9_SetTransform(dev, D3DTS_TEXTURE0, &m);
        for (int n = 1; n <= 4; n++) {
            D3DVERTEXELEMENT9 el[] = {{0, 0, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_POSITION, 0},
                                      {0, 12, (BYTE)(D3DDECLTYPE_FLOAT1 + n - 1), 0, D3DDECLUSAGE_TEXCOORD, 0},
                                      D3DDECL_END()};
            IDirect3DVertexDeclaration9 *decl;
            float v[4 * 7], *q = v;
            static const float pos[4][2] = {{-1, -1}, {-1, 1}, {1, -1}, {1, 1}};
            for (int i = 0; i < 4; i++) {
                *q++ = pos[i][0]; *q++ = pos[i][1]; *q++ = 0.5f;
                for (int k = 0; k < n; k++) *q++ = coord[k];
            }
            IDirect3DDevice9_CreateVertexDeclaration(dev, el, &decl);
            IDirect3DDevice9_SetVertexDeclaration(dev, decl);
            IDirect3DDevice9_SetVertexShader(dev, NULL);
            for (int pm = 0; pm < 2; pm++) {
                IDirect3DDevice9_SetPixelShader(dev, pm ? NULL : ps[6]);
                for (unsigned f = 0; f < sizeof flags / sizeof flags[0]; f++) {
                    float px[4] = {0};
                    BYTE *row;
                    IDirect3DDevice9_SetTextureStageState(dev, 0, D3DTSS_TEXTURETRANSFORMFLAGS, flags[f]);
                    IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0x00000000, 1.0f, 0);
                    IDirect3DDevice9_BeginScene(dev);
                    hr = IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_TRIANGLESTRIP, 2, v, 3 * 4 + n * 4);
                    IDirect3DDevice9_EndScene(dev);
                    IDirect3DDevice9_GetRenderTargetData(dev, rt, sys);
                    IDirect3DSurface9_LockRect(sys, &lr, NULL, D3DLOCK_READONLY);
                    row = (BYTE *)lr.pBits + 32 * lr.Pitch;
                    if (fmt == D3DFMT_A32B32G32R32F)
                        for (int k = 0; k < 4; k++) px[k] = ((float *)row)[32 * 4 + k];
                    IDirect3DSurface9_UnlockRect(sys);
                    if (pm == 0)
                        printf("m=%c n=%d ff raw_2_0 flags=0x%03lx hr=%08lx raw %.4f %.4f %.4f %.4f\n", mi ? 'S' : 'T',
                               n, (unsigned long)flags[f], (unsigned long)hr, px[0], px[1], px[2], px[3]);
                    else
                        printf("m=%c n=%d ff ff flags=0x%03lx hr=%08lx texel %.1f %.1f\n", mi ? 'S' : 'T', n,
                               (unsigned long)flags[f], (unsigned long)hr, px[0] * 255.0f, px[1] * 255.0f);
                }
            }
            IDirect3DDevice9_SetVertexDeclaration(dev, NULL);
            IDirect3DVertexDeclaration9_Release(decl);
        }
    }
    /* Part 3 (ttprobe 3): fixed-function vertex processing with a coordinate set the vertex does not supply
     * (src=none: no TEXCOORD element; src=set1: TEXCOORD0 supplied, the stage reads set 1) and with generated
     * camera-space positions (src=campos, D3DTSS_TCI_CAMERASPACEPOSITION), identity (I) and T matrices, the
     * raw and the fixed-function pixel modes (d3d9-tables.md TT-12f and TT-12g). */
    IDirect3DDevice9_SetRenderState(dev, D3DRS_LIGHTING, FALSE);
    for (int mi = 0; mi < 2; mi++) {
        static const char *srcn[3] = {"none", "set1", "campos"};
        static const DWORD tci[3] = {0, 1, D3DTSS_TCI_CAMERASPACEPOSITION};
        D3DMATRIX m = {{{1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1}}};
        if (mi) { m._41 = 0.1f; m._42 = 0.2f; m._43 = 0.3f; m._44 = 1.4f; }
        IDirect3DDevice9_SetTransform(dev, D3DTS_TEXTURE0, &m);
        for (int c = 0; c < 3; c++) {
            D3DVERTEXELEMENT9 el[] = {{0, 0, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_POSITION, 0},
                                      {0, 12, D3DDECLTYPE_FLOAT2, 0, D3DDECLUSAGE_TEXCOORD, 0}, D3DDECL_END()};
            IDirect3DVertexDeclaration9 *decl;
            float v[4 * 5], *q = v;
            static const float pos[4][2] = {{-1, -1}, {-1, 1}, {1, -1}, {1, 1}};
            if (c != 1) el[1] = el[2];
            for (int i = 0; i < 4; i++) {
                *q++ = pos[i][0]; *q++ = pos[i][1]; *q++ = 0.5f; *q++ = 0.5f; *q++ = 0.25f;
            }
            IDirect3DDevice9_CreateVertexDeclaration(dev, el, &decl);
            IDirect3DDevice9_SetVertexDeclaration(dev, decl);
            IDirect3DDevice9_SetVertexShader(dev, NULL);
            IDirect3DDevice9_SetTextureStageState(dev, 0, D3DTSS_TEXCOORDINDEX, tci[c]);
            for (int pm = 0; pm < 2; pm++) {
                IDirect3DDevice9_SetPixelShader(dev, pm ? NULL : ps[6]);
                for (unsigned f = 0; f < sizeof flags / sizeof flags[0]; f++) {
                    float px[4] = {0};
                    BYTE *row;
                    IDirect3DDevice9_SetTextureStageState(dev, 0, D3DTSS_TEXTURETRANSFORMFLAGS, flags[f]);
                    IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0x00000000, 1.0f, 0);
                    IDirect3DDevice9_BeginScene(dev);
                    hr = IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_TRIANGLESTRIP, 2, v, 5 * 4);
                    IDirect3DDevice9_EndScene(dev);
                    IDirect3DDevice9_GetRenderTargetData(dev, rt, sys);
                    IDirect3DSurface9_LockRect(sys, &lr, NULL, D3DLOCK_READONLY);
                    row = (BYTE *)lr.pBits + 32 * lr.Pitch;
                    if (fmt == D3DFMT_A32B32G32R32F)
                        for (int k = 0; k < 4; k++) px[k] = ((float *)row)[32 * 4 + k];
                    IDirect3DSurface9_UnlockRect(sys);
                    if (pm == 0)
                        printf("m=%c src=%s ff raw_2_0 flags=0x%03lx hr=%08lx raw %.4f %.4f %.4f %.4f\n", mi ? 'T' : 'I',
                               srcn[c], (unsigned long)flags[f], (unsigned long)hr, px[0], px[1], px[2], px[3]);
                    else
                        printf("m=%c src=%s ff ff flags=0x%03lx hr=%08lx texel %.1f %.1f\n", mi ? 'T' : 'I', srcn[c],
                               (unsigned long)flags[f], (unsigned long)hr, px[0] * 255.0f, px[1] * 255.0f);
                }
            }
            IDirect3DDevice9_SetTextureStageState(dev, 0, D3DTSS_TEXCOORDINDEX, 0);
            IDirect3DDevice9_SetVertexDeclaration(dev, NULL);
            IDirect3DVertexDeclaration9_Release(decl);
        }
    }
    printf("# ttprobe done\n");
    return 0;
}
