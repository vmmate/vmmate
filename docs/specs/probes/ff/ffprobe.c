/* ffprobe: fixed-function choices (d3d9-tables.md section K; windows-probes.md WP-18 and WP-19). Our own
 * probe, written from Microsoft's documentation (D3DTA, D3DTEXTUREOP, Geometry Blending, Indexed Vertex
 * Blending, Vertex Tweening, D3DVERTEXBLENDFLAGS, D3DTSS_TCI, IDirect3DDevice9::ProcessVertices); the
 * shader tokens follow Microsoft's "Shader Code Format" pages. Part A: what a texture stage that reads a
 * texture that is not bound gives, D3DTOP_PREMODULATE, and an unbound sampler in a pixel shader. Part B:
 * vertex blending (plain, indexed, tweening), read back through camera-space texture coordinate
 * generation and ProcessVertices. Part C: pre-transformed vertices' rhw. Each case prints one line.
 * ffprobe 3: stdout is unbuffered, and a case that crashes or hangs the process is isolated. The probe runs
 * itself as a child; the child keeps its current case in memory shared with the parent, and a crash prints
 * "<case> crashed code=<exception> at=<module>+<offset>". The parent then reruns a child from the next case. */
#include <windows.h>
#include <d3d9.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define END 0x0000FFFFu
#define RT(t) ((((t) & 7u) << 28) | ((((t) >> 3) & 3u) << 11))
#define DSTM(t, n, m) (0x80000000u | RT(t) | ((m) << 16) | (n))
#define DST(t, n) DSTM(t, n, 0xFu)
#define SRC(t, n) (0x80000000u | RT(t) | 0x00E40000u | (n))
enum { R_TEMP = 0, R_CONST = 2, R_TEXTURE = 3, R_COLOROUT = 8, R_SAMPLER = 10 };
#define OP(op, len) ((op) | ((len) << 24))
#define MOV 1u
#define DCL 31u
#define TEX 66u
#define DEF 81u
#define ONE 0x3F800000u

static const DWORD ps11tex[] = {0xFFFF0101, OP(TEX, 0), DST(R_TEXTURE, 0), OP(MOV, 0), DST(R_TEMP, 0), SRC(R_TEXTURE, 0), END};
static const DWORD ps20tex[] = {0xFFFF0200, OP(DCL, 2), 0x80000000, DST(R_TEXTURE, 0), OP(DCL, 2), 0x90000000,
    DST(R_SAMPLER, 0), OP(TEX, 3), DST(R_TEMP, 0), SRC(R_TEXTURE, 0), SRC(R_SAMPLER, 0), OP(MOV, 2), DST(R_COLOROUT, 0),
    SRC(R_TEMP, 0), END};
/* t0 as the colour, alpha 1, so that the pixel a point lands on can be found */
static const DWORD ps20raw[] = {0xFFFF0200, OP(DEF, 5), DST(R_CONST, 0), 0, 0, 0, ONE, OP(DCL, 2), 0x80000000,
    DST(R_TEXTURE, 0), OP(MOV, 2), DST(R_TEMP, 0), SRC(R_TEXTURE, 0), OP(MOV, 2), DSTM(R_TEMP, 0, 8u), SRC(R_CONST, 0),
    OP(MOV, 2), DST(R_COLOROUT, 0), SRC(R_TEMP, 0), END};

static IDirect3D9 *d3d;
static IDirect3DDevice9 *dev;
static IDirect3DSurface9 *bb, *bbsys, *frt, *fsys;
static D3DFORMAT ffmt = D3DFMT_A32B32G32R32F;
static IDirect3DTexture9 *white, *grey;

/* cases are numbered in print order; a child started from case n skips the cases before n */
struct progress { LONG idx, reported; char tag[160]; };
static struct progress *prog;
static LONG ncase, from;
static DWORD main_tid;

static int want(const char *tag)
{
    LONG i = ncase++;
    if (i < from) return 0;
    snprintf(prog->tag, sizeof(prog->tag), "%s", tag);
    prog->idx = i;
    return 1;
}

static LONG WINAPI crashed(EXCEPTION_POINTERS *e)
{
    char name[MAX_PATH] = "?", *base;
    HMODULE m = NULL;
    void *a = e->ExceptionRecord->ExceptionAddress;
    if (GetModuleHandleExA(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                           (LPCSTR)a, &m))
        GetModuleFileNameA(m, name, sizeof(name));
    base = strrchr(name, '\\');
    printf("%s crashed code=%08lx at=%s+%lx thread=%s\n", prog->tag, (unsigned long)e->ExceptionRecord->ExceptionCode,
           base ? base + 1 : name, (unsigned long)((ULONG_PTR)a - (ULONG_PTR)m),
           GetCurrentThreadId() == main_tid ? "main" : "other");
    prog->reported = 1;
    TerminateProcess(GetCurrentProcess(), e->ExceptionRecord->ExceptionCode);
    return EXCEPTION_EXECUTE_HANDLER;
}

#define TSS(s, k, v) IDirect3DDevice9_SetTextureStageState(dev, s, k, v)
#define RS(k, v) IDirect3DDevice9_SetRenderState(dev, k, v)

static DWORD fbits(float f) { DWORD d; memcpy(&d, &f, 4); return d; }

/* ---------------------------------------------------------------- part A */
struct tlv { float x, y, z, rhw; DWORD diffuse, specular; float u, v; };
#define TLV_FVF (D3DFVF_XYZRHW | D3DFVF_DIFFUSE | D3DFVF_SPECULAR | D3DFVF_TEX1)
static const struct tlv quad[4] = {
    {-0.5f, -0.5f, 0.5f, 1.0f, 0x80402010, 0x10204080, 0.0f, 0.0f},
    {63.5f, -0.5f, 0.5f, 1.0f, 0x80402010, 0x10204080, 1.0f, 0.0f},
    {-0.5f, 63.5f, 0.5f, 1.0f, 0x80402010, 0x10204080, 0.0f, 1.0f},
    {63.5f, 63.5f, 0.5f, 1.0f, 0x80402010, 0x10204080, 1.0f, 1.0f},
};

static IDirect3DTexture9 *solid(DWORD c)
{
    IDirect3DTexture9 *t = NULL;
    D3DLOCKED_RECT lr;
    if (FAILED(IDirect3DDevice9_CreateTexture(dev, 1, 1, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED, &t, NULL))) return NULL;
    IDirect3DTexture9_LockRect(t, 0, &lr, NULL, 0);
    *(DWORD *)lr.pBits = c;
    IDirect3DTexture9_UnlockRect(t, 0);
    return t;
}

static void reset_stages(void)
{
    for (DWORD s = 0; s < 8; s++) {
        IDirect3DDevice9_SetTexture(dev, s, NULL);
        TSS(s, D3DTSS_COLOROP, s ? D3DTOP_DISABLE : D3DTOP_SELECTARG1);
        TSS(s, D3DTSS_ALPHAOP, s ? D3DTOP_DISABLE : D3DTOP_SELECTARG1);
        TSS(s, D3DTSS_COLORARG0, D3DTA_CURRENT); TSS(s, D3DTSS_ALPHAARG0, D3DTA_CURRENT);
        TSS(s, D3DTSS_COLORARG1, D3DTA_DIFFUSE); TSS(s, D3DTSS_ALPHAARG1, D3DTA_DIFFUSE);
        TSS(s, D3DTSS_COLORARG2, D3DTA_CURRENT); TSS(s, D3DTSS_ALPHAARG2, D3DTA_CURRENT);
        TSS(s, D3DTSS_RESULTARG, D3DTA_CURRENT);
        TSS(s, D3DTSS_TEXCOORDINDEX, 0);
        TSS(s, D3DTSS_TEXTURETRANSFORMFLAGS, D3DTTFF_DISABLE);
    }
}

static void stage(DWORD s, int alpha, DWORD op, DWORD a0, DWORD a1, DWORD a2)
{
    TSS(s, alpha ? D3DTSS_ALPHAOP : D3DTSS_COLOROP, op);
    TSS(s, alpha ? D3DTSS_ALPHAARG0 : D3DTSS_COLORARG0, a0);
    TSS(s, alpha ? D3DTSS_ALPHAARG1 : D3DTSS_COLORARG1, a1);
    TSS(s, alpha ? D3DTSS_ALPHAARG2 : D3DTSS_COLORARG2, a2);
}

static void draw_a(const char *tag)
{
    DWORD passes = 0, px = 0;
    D3DLOCKED_RECT lr;
    HRESULT v, d;
    IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0x12345678, 1.0f, 0);
    v = IDirect3DDevice9_ValidateDevice(dev, &passes);
    IDirect3DDevice9_BeginScene(dev);
    d = IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_TRIANGLESTRIP, 2, quad, sizeof(quad[0]));
    IDirect3DDevice9_EndScene(dev);
    IDirect3DDevice9_GetRenderTargetData(dev, bb, bbsys);
    if (SUCCEEDED(IDirect3DSurface9_LockRect(bbsys, &lr, NULL, D3DLOCK_READONLY))) {
        px = ((DWORD *)((BYTE *)lr.pBits + 32 * lr.Pitch))[32];
        IDirect3DSurface9_UnlockRect(bbsys);
    }
    printf("%s validate=%08lx passes=%lu draw=%08lx px=%08lx\n", tag, (unsigned long)v, (unsigned long)passes,
           (unsigned long)d, (unsigned long)px);
}

/* argument layouts: arg0, arg1, arg2 */
static const struct { const char *n; DWORD a0, a1, a2; } layout[4] = {
    {"L1", D3DTA_TFACTOR, D3DTA_TEXTURE, D3DTA_DIFFUSE},
    {"L2", D3DTA_TFACTOR, D3DTA_DIFFUSE, D3DTA_TEXTURE},
    {"L3", D3DTA_TEXTURE, D3DTA_DIFFUSE, D3DTA_TFACTOR},
    {"L4", D3DTA_SPECULAR, D3DTA_DIFFUSE, D3DTA_TFACTOR},
};

/* step 1: stage 0 varied, no texture; step 2: as 1, white texture at stage 1 which selects CURRENT;
 * step 3: stage 0 selects DIFFUSE, stage 1 varied with no texture; step 6 (ffprobe 2): as 3, but stage 0
 * selects TFACTOR, so that CURRENT and DIFFUSE differ at stage 1 */
static void sweep(int step)
{
    DWORD st = step >= 3 ? 1 : 0;
    char tag[96];
    for (int alpha = 0; alpha < 2; alpha++)
        for (int l = 0; l < 4; l++)
            for (DWORD op = 1; op <= 26; op++) {
                if (l == 2 && op != D3DTOP_MULTIPLYADD && op != D3DTOP_LERP) continue;
                sprintf(tag, "A%d stage=%lu %s %s op=%lu", step, (unsigned long)st, alpha ? "alpha" : "color", layout[l].n,
                        (unsigned long)op);
                if (!want(tag)) continue;
                reset_stages();
                if (step == 6) {
                    stage(0, 0, D3DTOP_SELECTARG1, D3DTA_CURRENT, D3DTA_TFACTOR, D3DTA_CURRENT);
                    stage(0, 1, D3DTOP_SELECTARG1, D3DTA_CURRENT, D3DTA_TFACTOR, D3DTA_CURRENT);
                }
                if (st) {
                    stage(1, 0, D3DTOP_SELECTARG1, D3DTA_CURRENT, D3DTA_DIFFUSE, D3DTA_CURRENT);
                    stage(1, 1, D3DTOP_SELECTARG1, D3DTA_CURRENT, D3DTA_DIFFUSE, D3DTA_CURRENT);
                }
                stage(st, !alpha, D3DTOP_SELECTARG1, D3DTA_CURRENT, D3DTA_DIFFUSE, D3DTA_CURRENT);
                stage(st, alpha, op, layout[l].a0, layout[l].a1, layout[l].a2);
                if (step == 2) {
                    IDirect3DDevice9_SetTexture(dev, 1, (IDirect3DBaseTexture9 *)white);
                    stage(1, 0, D3DTOP_SELECTARG1, D3DTA_CURRENT, D3DTA_CURRENT, D3DTA_CURRENT);
                    stage(1, 1, D3DTOP_SELECTARG1, D3DTA_CURRENT, D3DTA_CURRENT, D3DTA_CURRENT);
                }
                draw_a(tag);
            }
}

static void premodulate(void)
{
    static const struct { const char *n; DWORD op0, a1, op1; int tex0, tex1; } c[] = {
        {"A4a PREMODULATE(TEXTURE,DIFFUSE) tex0 tex1 | MODULATE(TEXTURE,CURRENT)", D3DTOP_PREMODULATE, D3DTA_TEXTURE, D3DTOP_MODULATE, 1, 1},
        {"A4b MODULATE(TEXTURE,DIFFUSE) tex0 tex1 | MODULATE(TEXTURE,CURRENT)", D3DTOP_MODULATE, D3DTA_TEXTURE, D3DTOP_MODULATE, 1, 1},
        {"A4c PREMODULATE(TEXTURE,DIFFUSE) tex0 tex1 | SELECTARG1(CURRENT)", D3DTOP_PREMODULATE, D3DTA_TEXTURE, D3DTOP_SELECTARG1, 1, 1},
        {"A4d PREMODULATE(DIFFUSE,DIFFUSE) tex1 | SELECTARG1(CURRENT)", D3DTOP_PREMODULATE, D3DTA_DIFFUSE, D3DTOP_SELECTARG1, 0, 1},
        {"A4e PREMODULATE(TEXTURE,DIFFUSE) tex0 | SELECTARG1(CURRENT)", D3DTOP_PREMODULATE, D3DTA_TEXTURE, D3DTOP_SELECTARG1, 1, 0},
        {"A4f PREMODULATE(TEXTURE,DIFFUSE) tex0 tex1 | stage 1 disabled", D3DTOP_PREMODULATE, D3DTA_TEXTURE, D3DTOP_DISABLE, 1, 1},
    };
    for (unsigned i = 0; i < sizeof(c) / sizeof(c[0]); i++) {
        if (!want(c[i].n)) continue;
        reset_stages();
        if (c[i].tex0) IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)grey);
        if (c[i].tex1) IDirect3DDevice9_SetTexture(dev, 1, (IDirect3DBaseTexture9 *)grey);
        stage(0, 0, c[i].op0, D3DTA_CURRENT, c[i].a1, D3DTA_DIFFUSE);
        stage(0, 1, D3DTOP_SELECTARG1, D3DTA_CURRENT, D3DTA_DIFFUSE, D3DTA_CURRENT);
        stage(1, 0, c[i].op1, D3DTA_CURRENT, c[i].op1 == D3DTOP_MODULATE ? D3DTA_TEXTURE : D3DTA_CURRENT, D3DTA_CURRENT);
        if (c[i].op1 != D3DTOP_DISABLE) stage(1, 1, D3DTOP_SELECTARG1, D3DTA_CURRENT, D3DTA_CURRENT, D3DTA_CURRENT);
        draw_a(c[i].n);
    }
}

static void unbound_sampler(void)
{
    static const struct { const char *n; const DWORD *code; int bind; } c[] = {
        {"A5 ps_2_0 texld s0 unbound", ps20tex, 0}, {"A5 ps_2_0 texld s0 white", ps20tex, 1},
        {"A5 ps_1_1 tex t0 unbound", ps11tex, 0}, {"A5 ps_1_1 tex t0 white", ps11tex, 1},
    };
    for (unsigned i = 0; i < sizeof(c) / sizeof(c[0]); i++) {
        IDirect3DPixelShader9 *ps = NULL;
        HRESULT hr;
        if (!want(c[i].n)) continue;
        hr = IDirect3DDevice9_CreatePixelShader(dev, c[i].code, &ps);
        reset_stages();
        if (FAILED(hr)) { printf("%s create=%08lx\n", c[i].n, (unsigned long)hr); continue; }
        if (c[i].bind) IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)white);
        IDirect3DDevice9_SetPixelShader(dev, ps);
        draw_a(c[i].n);
        IDirect3DDevice9_SetPixelShader(dev, NULL);
        IDirect3DPixelShader9_Release(ps);
    }
}

/* ---------------------------------------------------------------- part B */
static float half(WORD h)
{
    DWORD s = (h >> 15) & 1, e = (h >> 10) & 31, m = h & 1023, f;
    float v;
    if (e == 0) { v = m / 16777216.0f; return s ? -v : v; }
    f = (s << 31) | ((e == 31 ? 255 : e + 112) << 23) | (m << 13);
    memcpy(&v, &f, 4);
    return v;
}

static void texel(const D3DLOCKED_RECT *lr, int x, int y, float o[4])
{
    const BYTE *row = (const BYTE *)lr->pBits + y * lr->Pitch;
    if (ffmt == D3DFMT_A32B32G32R32F) memcpy(o, row + x * 16, 16);
    else for (int k = 0; k < 4; k++) o[k] = half(((const WORD *)(row + x * 8))[k]);
}

/* the pixels a draw wrote (alpha > 0.5): count, first position, its value */
static void found(char *out, size_t n)
{
    D3DLOCKED_RECT lr;
    float v[4], first[4] = {0};
    int cnt = 0, fx = -1, fy = -1;
    IDirect3DDevice9_GetRenderTargetData(dev, frt, fsys);
    if (FAILED(IDirect3DSurface9_LockRect(fsys, &lr, NULL, D3DLOCK_READONLY))) { snprintf(out, n, "lock-failed"); return; }
    for (int y = 0; y < 100; y++)
        for (int x = 0; x < 100; x++) {
            texel(&lr, x, y, v);
            if (v[3] > 0.5f && !cnt++) { fx = x; fy = y; memcpy(first, v, 16); }
        }
    IDirect3DSurface9_UnlockRect(fsys);
    snprintf(out, n, "n=%d at=%d,%d %.4f %.4f %.4f", cnt, fx, fy, first[0], first[1], first[2]);
}

static void at(int x, int y, char *out, size_t n)
{
    D3DLOCKED_RECT lr;
    float v[4];
    IDirect3DDevice9_GetRenderTargetData(dev, frt, fsys);
    if (FAILED(IDirect3DSurface9_LockRect(fsys, &lr, NULL, D3DLOCK_READONLY))) { snprintf(out, n, "lock-failed"); return; }
    texel(&lr, x, y, v);
    IDirect3DSurface9_UnlockRect(fsys);
    snprintf(out, n, "px%d,%d=%.4f %.4f %.4f %.4f", x, y, v[0], v[1], v[2], v[3]);
}

static D3DMATRIX ident(void)
{
    D3DMATRIX m;
    memset(&m, 0, sizeof(m));
    m._11 = m._22 = m._33 = m._44 = 1.0f;
    return m;
}

/* WORLDMATRIX(0..3): translations (1,0,0), (0,2,0), (0,0,3) after a scale (2,1,0.5), (4,4,4); set P also gives
 * matrix 1 a w column (_34 = 0.25) */
static void world(int projective)
{
    static const float t[4][3] = {{1, 0, 0}, {0, 2, 0}, {0, 0, 3}, {4, 4, 4}};
    for (int i = 0; i < 4; i++) {
        D3DMATRIX m = ident();
        m._41 = t[i][0]; m._42 = t[i][1]; m._43 = t[i][2];
        if (i == 2) { m._11 = 2.0f; m._33 = 0.5f; }
        if (i == 1 && projective) m._34 = 0.25f;
        IDirect3DDevice9_SetTransform(dev, D3DTS_WORLDMATRIX(i), &m);
    }
}

struct bv3 { float x, y, z, b[3], nx, ny, nz; };
struct bv4 { float x, y, z, b[3]; DWORD idx; float nx, ny, nz; };
struct tw { float p[3], n[3], p2[3], n2[3]; };
static const float pos[2][3] = {{1, 2, 3}, {-1, 0.5f, 2}}, nrm[2][3] = {{0, 0, 1}, {0.6f, 0.8f, 0}};
static const float wts[4][3] = {{0.5f, 0.25f, 0.125f}, {1, 0, 0}, {0, 0, 0}, {0.7f, 0.7f, 0.7f}};

static IDirect3DVertexBuffer9 *dstvb;
static IDirect3DVertexDeclaration9 *dstdecl;

/* draw vertex i of data as a point (DrawPrimitiveUP), once with camera-space positions and once with
 * camera-space normals as texture coordinate set 0; then ProcessVertices of all n vertices of vb into
 * XYZRHW | DIFFUSE (ffprobe 2: ffprobe 1 drew from vb, which drew nothing on build A) */
static void run_b(const char *tag, UINT n, DWORD fvf, IDirect3DVertexDeclaration9 *decl, const void *data,
                  UINT stride, IDirect3DVertexBuffer9 *vb)
{
    char a[128], b[128], ct[128], line[512];
    HRESULT hr;
    float *p;
    int len;
    for (UINT i = 0; i < n; i++) {
        HRESULT h1, h2;
        snprintf(ct, sizeof(ct), "%s v=%u", tag, i);
        if (!want(ct)) continue;
        if (decl) IDirect3DDevice9_SetVertexDeclaration(dev, decl);
        else IDirect3DDevice9_SetFVF(dev, fvf);
        TSS(0, D3DTSS_TEXCOORDINDEX, D3DTSS_TCI_CAMERASPACEPOSITION);
        IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0, 1.0f, 0);
        IDirect3DDevice9_BeginScene(dev);
        h1 = IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_POINTLIST, 1, (const BYTE *)data + i * stride, stride);
        IDirect3DDevice9_EndScene(dev);
        found(a, sizeof(a));
        TSS(0, D3DTSS_TEXCOORDINDEX, D3DTSS_TCI_CAMERASPACENORMAL);
        IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0, 1.0f, 0);
        IDirect3DDevice9_BeginScene(dev);
        h2 = IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_POINTLIST, 1, (const BYTE *)data + i * stride, stride);
        IDirect3DDevice9_EndScene(dev);
        found(b, sizeof(b));
        printf("%s draw=%08lx,%08lx pos %s | nrm %s\n", ct, (unsigned long)h1, (unsigned long)h2, a, b);
    }
    snprintf(ct, sizeof(ct), "%s pv", tag);
    if (!want(ct)) return;
    IDirect3DDevice9_SetStreamSource(dev, 0, vb, 0, stride);
    hr = IDirect3DDevice9_ProcessVertices(dev, 0, 0, n, dstvb, dstdecl, 0);
    len = snprintf(line, sizeof(line), "%s pv=%08lx", tag, (unsigned long)hr);
    if (SUCCEEDED(hr) && SUCCEEDED(IDirect3DVertexBuffer9_Lock(dstvb, 0, 0, (void **)&p, D3DLOCK_READONLY))) {
        for (UINT i = 0; i < n; i++)
            len += snprintf(line + len, sizeof(line) - len, " [%.4f %.4f %.4f %.4f %08lx]", p[i * 5], p[i * 5 + 1],
                            p[i * 5 + 2], p[i * 5 + 3], (unsigned long)((DWORD *)p)[i * 5 + 4]);
        IDirect3DVertexBuffer9_Unlock(dstvb);
    }
    printf("%s\n", line);
}

static IDirect3DVertexBuffer9 *vb_of(const void *data, UINT size)
{
    IDirect3DVertexBuffer9 *vb = NULL;
    void *p;
    if (FAILED(IDirect3DDevice9_CreateVertexBuffer(dev, size, 0, 0, D3DPOOL_SYSTEMMEM, &vb, NULL))) return NULL;
    IDirect3DVertexBuffer9_Lock(vb, 0, 0, &p, 0);
    memcpy(p, data, size);
    IDirect3DVertexBuffer9_Unlock(vb);
    return vb;
}

static void blending(void)
{
    static const D3DVERTEXELEMENT9 de[] = {{0, 0, D3DDECLTYPE_FLOAT4, 0, D3DDECLUSAGE_POSITIONT, 0},
        {0, 16, D3DDECLTYPE_D3DCOLOR, 0, D3DDECLUSAGE_COLOR, 0}, D3DDECL_END()};
    static const D3DVERTEXELEMENT9 twe[] = {{0, 0, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_POSITION, 0},
        {0, 12, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_NORMAL, 0}, {0, 24, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_POSITION, 1},
        {0, 36, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_NORMAL, 1}, D3DDECL_END()};
    static const DWORD modes[] = {D3DVBF_DISABLE, D3DVBF_1WEIGHTS, D3DVBF_2WEIGHTS, D3DVBF_3WEIGHTS, D3DVBF_0WEIGHTS};
    struct bv3 v3[8];
    struct bv4 v4[8];
    struct tw tv[2];
    IDirect3DVertexBuffer9 *vb3, *vb4, *vbt;
    IDirect3DVertexDeclaration9 *twd = NULL;
    D3DLIGHT9 light;
    D3DMATERIAL9 mat;
    D3DMATRIX proj = ident(), id = ident();
    char tag[96];

    for (int i = 0; i < 8; i++) {
        const float *p = pos[i / 4], *nn = nrm[i / 4], *w = wts[i % 4];
        struct bv3 a = {p[0], p[1], p[2], {w[0], w[1], w[2]}, nn[0], nn[1], nn[2]};
        struct bv4 b = {p[0], p[1], p[2], {w[0], w[1], w[2]}, 3u | (2u << 8) | (1u << 16), nn[0], nn[1], nn[2]};
        v3[i] = a; v4[i] = b;
    }
    for (int i = 0; i < 2; i++) {
        struct tw t = {{pos[i][0], pos[i][1], pos[i][2]}, {nrm[i][0], nrm[i][1], nrm[i][2]},
                       {pos[i][0] + 2, pos[i][1] - 1, pos[i][2] + 0.5f}, {(float)!i, 0, (float)i}};
        tv[i] = t;
    }
    vb3 = vb_of(v3, sizeof(v3)); vb4 = vb_of(v4, sizeof(v4)); vbt = vb_of(tv, sizeof(tv));
    IDirect3DDevice9_CreateVertexDeclaration(dev, de, &dstdecl);
    IDirect3DDevice9_CreateVertexDeclaration(dev, twe, &twd);
    IDirect3DDevice9_CreateVertexBuffer(dev, 8 * 20, 0, D3DFVF_XYZRHW | D3DFVF_DIFFUSE, D3DPOOL_SYSTEMMEM, &dstvb, NULL);
    if (!vb3 || !vb4 || !vbt || !dstdecl || !twd || !dstvb) { printf("B setup failed\n"); return; }

    memset(&light, 0, sizeof(light));
    light.Type = D3DLIGHT_DIRECTIONAL;
    light.Diffuse.r = light.Diffuse.g = light.Diffuse.b = light.Diffuse.a = 1.0f;
    light.Direction.z = -1.0f;
    memset(&mat, 0, sizeof(mat));
    mat.Diffuse.r = mat.Diffuse.g = mat.Diffuse.b = mat.Diffuse.a = 1.0f;
    IDirect3DDevice9_SetLight(dev, 0, &light);
    IDirect3DDevice9_LightEnable(dev, 0, TRUE);
    IDirect3DDevice9_SetMaterial(dev, &mat);
    RS(D3DRS_LIGHTING, TRUE); RS(D3DRS_AMBIENT, 0); RS(D3DRS_NORMALIZENORMALS, FALSE);
    proj._11 = proj._22 = 0.125f; proj._33 = 0.0625f; proj._43 = 0.5f;
    IDirect3DDevice9_SetTransform(dev, D3DTS_VIEW, &id);
    IDirect3DDevice9_SetTransform(dev, D3DTS_PROJECTION, &proj);

    /* B0: one unblended XYZ | NORMAL point, from a pointer, a system-memory and a default-pool vertex buffer */
    {
        struct pn { float x, y, z, nx, ny, nz; } pt = {1, 2, 3, 0, 0, 1};
        IDirect3DVertexBuffer9 *vs = vb_of(&pt, sizeof(pt)), *vd = NULL;
        char a[128];
        void *q;
        HRESULT hr;
        world(0);
        RS(D3DRS_VERTEXBLEND, D3DVBF_DISABLE);
        IDirect3DDevice9_CreateVertexBuffer(dev, sizeof(pt), D3DUSAGE_WRITEONLY, 0, D3DPOOL_DEFAULT, &vd, NULL);
        if (vd && SUCCEEDED(IDirect3DVertexBuffer9_Lock(vd, 0, 0, &q, 0))) { memcpy(q, &pt, sizeof(pt)); IDirect3DVertexBuffer9_Unlock(vd); }
        IDirect3DDevice9_SetFVF(dev, D3DFVF_XYZ | D3DFVF_NORMAL);
        TSS(0, D3DTSS_TEXCOORDINDEX, D3DTSS_TCI_CAMERASPACEPOSITION);
        for (int k = 0; k < 3; k++) {
            const char *kn = k == 0 ? "pointer" : k == 1 ? "systemmem-vb" : "default-vb";
            snprintf(a, sizeof(a), "B0 %s", kn);
            if (!want(a)) continue;
            IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0, 1.0f, 0);
            IDirect3DDevice9_BeginScene(dev);
            if (k == 0) hr = IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_POINTLIST, 1, &pt, sizeof(pt));
            else {
                IDirect3DDevice9_SetStreamSource(dev, 0, k == 1 ? vs : vd, 0, sizeof(pt));
                hr = IDirect3DDevice9_DrawPrimitive(dev, D3DPT_POINTLIST, 0, 1);
            }
            IDirect3DDevice9_EndScene(dev);
            found(a, sizeof(a));
            printf("B0 %s draw=%08lx pos %s\n", kn, (unsigned long)hr, a);
        }
        if (vs) IDirect3DVertexBuffer9_Release(vs);
        if (vd) IDirect3DVertexBuffer9_Release(vd);
    }
    for (int projective = 0; projective < 2; projective++) {
        world(projective);
        for (unsigned m = 0; m < sizeof(modes) / sizeof(modes[0]); m++) {
            RS(D3DRS_VERTEXBLEND, modes[m]); RS(D3DRS_INDEXEDVERTEXBLENDENABLE, FALSE);
            sprintf(tag, "B set=%s XYZB3 vb=%lu idx=0", projective ? "P" : "T", (unsigned long)modes[m]);
            run_b(tag, 8, D3DFVF_XYZB3 | D3DFVF_NORMAL, NULL, v3, sizeof(struct bv3), vb3);
        }
        for (int idx = 0; idx < 2; idx++)
            for (DWORD m = 1; m <= 3; m++) {
                RS(D3DRS_VERTEXBLEND, m); RS(D3DRS_INDEXEDVERTEXBLENDENABLE, idx);
                sprintf(tag, "B set=%s XYZB4_UBYTE4 vb=%lu idx=%d", projective ? "P" : "T", (unsigned long)m, idx);
                run_b(tag, 8, D3DFVF_XYZB4 | D3DFVF_LASTBETA_UBYTE4 | D3DFVF_NORMAL, NULL, v4, sizeof(struct bv4), vb4);
            }
    }
    world(0);
    RS(D3DRS_INDEXEDVERTEXBLENDENABLE, FALSE);
    RS(D3DRS_TWEENFACTOR, fbits(0.25f));
    RS(D3DRS_VERTEXBLEND, D3DVBF_TWEENING);
    run_b("B tween vb=255 factor=0.25", 2, 0, twd, tv, sizeof(struct tw), vbt);
    RS(D3DRS_VERTEXBLEND, D3DVBF_DISABLE);
    run_b("B tween vb=0 factor=0.25", 2, 0, twd, tv, sizeof(struct tw), vbt);
    RS(D3DRS_LIGHTING, FALSE);
}

/* part C, pre-transformed vertices: a point at pixel (40, 60) for several rhw, and a triangle whose third
 * vertex's rhw varies (the texture coordinate at pixel (30, 30)) */
static void rhw(void)
{
    struct tv { float x, y, z, rhw, u, v; };
    static const float r[] = {1.0f, 2.0f, 0.5f, 0.0f, -1.0f};
    static const float r3[] = {1.0f, 4.0f, 0.0f, -1.0f};
    char a[128], b[128];
    HRESULT hr;
    TSS(0, D3DTSS_TEXCOORDINDEX, 0);
    IDirect3DDevice9_SetFVF(dev, D3DFVF_XYZRHW | D3DFVF_TEX1);
    for (unsigned i = 0; i < sizeof(r) / sizeof(r[0]); i++) {
        struct tv p = {40.0f, 60.0f, 0.5f, r[i], 0.25f, 0.75f};
        snprintf(a, sizeof(a), "C point rhw=%.2f", r[i]);
        if (!want(a)) continue;
        IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0, 1.0f, 0);
        IDirect3DDevice9_BeginScene(dev);
        hr = IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_POINTLIST, 1, &p, sizeof(p));
        IDirect3DDevice9_EndScene(dev);
        found(a, sizeof(a));
        printf("C point rhw=%.2f draw=%08lx %s\n", r[i], (unsigned long)hr, a);
    }
    for (unsigned i = 0; i < sizeof(r3) / sizeof(r3[0]); i++) {
        struct tv t[3] = {{10.0f, 10.0f, 0.5f, 1.0f, 0.0f, 0.0f}, {90.0f, 10.0f, 0.5f, 1.0f, 1.0f, 0.0f},
                          {10.0f, 90.0f, 0.5f, r3[i], 0.0f, 1.0f}};
        snprintf(a, sizeof(a), "C triangle rhw3=%.2f", r3[i]);
        if (!want(a)) continue;
        IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0, 1.0f, 0);
        IDirect3DDevice9_BeginScene(dev);
        hr = IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_TRIANGLELIST, 1, t, sizeof(t[0]));
        IDirect3DDevice9_EndScene(dev);
        found(a, sizeof(a));
        at(30, 30, b, sizeof(b));
        printf("C triangle rhw3=%.2f draw=%08lx %s %s\n", r3[i], (unsigned long)hr, a, b);
    }
}

static int probe(void)
{
    D3DPRESENT_PARAMETERS pp = {0};
    D3DCAPS9 dc, ac;
    IDirect3DPixelShader9 *praw = NULL;
    HRESULT hr;
    HWND w = CreateWindowA("static", "ffprobe", WS_OVERLAPPEDWINDOW, 0, 0, 64, 64, 0, 0, 0, 0);
    d3d = Direct3DCreate9(D3D_SDK_VERSION);
    if (!d3d) { printf("ffprobe no-d3d9\n"); return 1; }
    pp.Windowed = TRUE; pp.SwapEffect = D3DSWAPEFFECT_DISCARD; pp.BackBufferWidth = 64;
    pp.BackBufferHeight = 64; pp.BackBufferFormat = D3DFMT_A8R8G8B8; pp.hDeviceWindow = w;
    hr = IDirect3D9_CreateDevice(d3d, 0, D3DDEVTYPE_HAL, w, D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, &dev);
    if (FAILED(hr)) { printf("ffprobe createdevice=%08lx\n", (unsigned long)hr); return 1; }
    IDirect3D9_GetDeviceCaps(d3d, 0, D3DDEVTYPE_HAL, &ac);
    IDirect3DDevice9_GetDeviceCaps(dev, &dc);
    if (!from) printf("# ffprobe 3; adapter caps: TextureOpCaps=%08lx MaxTextureBlendStages=%lu MaxSimultaneousTextures=%lu "
           "MaxVertexBlendMatrices=%lu MaxVertexBlendMatrixIndex=%lu VertexProcessingCaps=%08lx\n",
           (unsigned long)ac.TextureOpCaps, (unsigned long)ac.MaxTextureBlendStages, (unsigned long)ac.MaxSimultaneousTextures,
           (unsigned long)ac.MaxVertexBlendMatrices, (unsigned long)ac.MaxVertexBlendMatrixIndex,
           (unsigned long)ac.VertexProcessingCaps);
    if (!from) printf("# software device caps: MaxVertexBlendMatrices=%lu MaxVertexBlendMatrixIndex=%lu VertexProcessingCaps=%08lx "
           "PixelShaderVersion=%08lx\n", (unsigned long)dc.MaxVertexBlendMatrices,
           (unsigned long)dc.MaxVertexBlendMatrixIndex, (unsigned long)dc.VertexProcessingCaps,
           (unsigned long)dc.PixelShaderVersion);

    IDirect3DDevice9_GetBackBuffer(dev, 0, 0, D3DBACKBUFFER_TYPE_MONO, &bb);
    IDirect3DDevice9_CreateOffscreenPlainSurface(dev, 64, 64, D3DFMT_A8R8G8B8, D3DPOOL_SYSTEMMEM, &bbsys, NULL);
    white = solid(0xFFFFFFFF);
    grey = solid(0x80808080);
    if (!bb || !bbsys || !white || !grey) { printf("A setup failed\n"); return 1; }
    RS(D3DRS_LIGHTING, FALSE); RS(D3DRS_ZENABLE, FALSE); RS(D3DRS_CULLMODE, D3DCULL_NONE);
    RS(D3DRS_TEXTUREFACTOR, 0x20406080); RS(D3DRS_SPECULARENABLE, FALSE); RS(D3DRS_FOGENABLE, FALSE);
    IDirect3DDevice9_SetFVF(dev, TLV_FVF);
    sweep(1); sweep(2); sweep(3); sweep(6);
    premodulate();
    unbound_sampler();

    if (FAILED(IDirect3DDevice9_CreateRenderTarget(dev, 100, 100, ffmt, D3DMULTISAMPLE_NONE, 0, FALSE, &frt, NULL))) {
        ffmt = D3DFMT_A16B16G16R16F;
        if (FAILED(IDirect3DDevice9_CreateRenderTarget(dev, 100, 100, ffmt, D3DMULTISAMPLE_NONE, 0, FALSE, &frt, NULL))) {
            printf("B no float render target\n");
            return 1;
        }
    }
    IDirect3DDevice9_CreateOffscreenPlainSurface(dev, 100, 100, ffmt, D3DPOOL_SYSTEMMEM, &fsys, NULL);
    hr = IDirect3DDevice9_CreatePixelShader(dev, ps20raw, &praw);
    if (FAILED(hr) || !fsys) { printf("B setup create=%08lx\n", (unsigned long)hr); return 1; }
    if (ncase >= from) printf("# part B rt=%s\n", ffmt == D3DFMT_A32B32G32R32F ? "A32B32G32R32F" : "A16B16G16R16F");
    IDirect3DDevice9_SetRenderTarget(dev, 0, frt);
    reset_stages();
    IDirect3DDevice9_SetPixelShader(dev, praw);
    blending();
    rhw();
    printf("# ffprobe done\n");
    return 0;
}

/* run children from case 0 until one ends with 0 or 1; after a crash or a hang, from the next case */
static int parent(void)
{
    SECURITY_ATTRIBUTES sa = {sizeof(sa), NULL, TRUE};
    HANDLE h[3] = {GetStdHandle(STD_INPUT_HANDLE), GetStdHandle(STD_OUTPUT_HANDLE), GetStdHandle(STD_ERROR_HANDLE)};
    HANDLE map = CreateFileMappingA(INVALID_HANDLE_VALUE, &sa, PAGE_READWRITE, 0, sizeof(struct progress), NULL);
    char self[MAX_PATH], cmd[MAX_PATH + 64];
    LONG next = 0;
    if (!map || !(prog = MapViewOfFile(map, FILE_MAP_WRITE, 0, 0, sizeof(*prog))) ||
        !GetModuleFileNameA(NULL, self, sizeof(self))) {
        printf("# ffprobe parent setup error=%lu\n", (unsigned long)GetLastError());
        return 1;
    }
    for (int k = 0; k < 3; k++) SetHandleInformation(h[k], HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
    for (int run = 0; run < 64; run++) {
        STARTUPINFOA si = {0};
        PROCESS_INFORMATION pi;
        DWORD code = 0, w;
        prog->idx = -1; prog->reported = 0; prog->tag[0] = 0;
        si.cb = sizeof(si);
        si.dwFlags = STARTF_USESTDHANDLES;
        si.hStdInput = h[0]; si.hStdOutput = h[1]; si.hStdError = h[2];
        snprintf(cmd, sizeof(cmd), "\"%s\" --child %ld %lu", self, (long)next, (unsigned long)(ULONG_PTR)map);
        if (!CreateProcessA(NULL, cmd, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi)) {
            printf("# ffprobe child create error=%lu\n", (unsigned long)GetLastError());
            return 1;
        }
        w = WaitForSingleObject(pi.hProcess, 60000);
        if (w == WAIT_TIMEOUT) { TerminateProcess(pi.hProcess, 1); WaitForSingleObject(pi.hProcess, 5000); }
        GetExitCodeProcess(pi.hProcess, &code);
        CloseHandle(pi.hThread); CloseHandle(pi.hProcess);
        if (w != WAIT_TIMEOUT && code <= 1) return (int)code;
        if (prog->idx < next) {
            printf("# ffprobe %s outside a case code=%08lx\n", w == WAIT_TIMEOUT ? "hung" : "crashed", (unsigned long)code);
            return 1;
        }
        if (w == WAIT_TIMEOUT) printf("%s hung (killed after 60 s)\n", prog->tag);
        else if (!prog->reported) printf("%s crashed code=%08lx at=unknown\n", prog->tag, (unsigned long)code);
        next = prog->idx + 1;
    }
    printf("# ffprobe stopped after 64 crashes\n");
    return 1;
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc != 4 || strcmp(argv[1], "--child")) return parent();
    from = strtol(argv[2], NULL, 10);
    prog = MapViewOfFile((HANDLE)(ULONG_PTR)strtoul(argv[3], NULL, 10), FILE_MAP_WRITE, 0, 0, sizeof(*prog));
    if (!prog) return 1;
    main_tid = GetCurrentThreadId();
    if (from) printf("# ffprobe restarted at case %ld\n", (long)from);
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    SetUnhandledExceptionFilter(crashed);
    return probe();
}
