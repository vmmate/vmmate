/* ffprobe 4: the vertex-blending cases section K.2 of d3d9-tables.md marks NEEDS-SOURCE (K-8a, K-10a to K-10c,
 * K-10d, K-12a to K-12c, K-13a, K-13b; windows-probes.md WP-19 step B2). Our own probe, written from Microsoft's documentation
 * (Geometry Blending, Indexed Vertex Blending, Vertex Tweening, D3DVERTEXBLENDFLAGS, D3DTSS_TCI, D3DDECLTYPE); the
 * shader tokens follow Microsoft's "Shader Code Format" pages. It reuses ffprobe 3's machinery: each case draws one
 * point twice, with camera-space position and then camera-space normal generated into coordinate set 0 and written
 * out by a ps_2_0 shader, and prints one line; stdout is unbuffered, the probe runs itself as a child, and a case
 * that crashes or hangs is reported and skipped. No ProcessVertices (it crashed on Windows in ffprobe 3).
 * After run 21 (FG-6e) it also compiles predicated vertex shaders with Microsoft's D3DCompile (d3dcompiler_47.dll,
 * loaded at run time) and prints the compiler's setp tokens, its disassembly and CreateVertexShader's answer. */
#include <windows.h>
#include <d3d9.h>
#include <d3dcommon.h>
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
#define IF 40u
#define ENDIF 43u
#define DEF 81u
#define ONE 0x3F800000u

/* t0 as the colour, alpha 1, so that the pixel a point lands on can be found */
static const DWORD ps20raw[] = {0xFFFF0200, OP(DEF, 5), DST(R_CONST, 0), 0, 0, 0, ONE, OP(DCL, 2), 0x80000000,
    DST(R_TEXTURE, 0), OP(MOV, 2), DST(R_TEMP, 0), SRC(R_TEXTURE, 0), OP(MOV, 2), DSTM(R_TEMP, 0, 8u), SRC(R_CONST, 0),
    OP(MOV, 2), DST(R_COLOROUT, 0), SRC(R_TEMP, 0), END};

static IDirect3D9 *d3d;
static IDirect3DDevice9 *dev;
static IDirect3DSurface9 *frt, *fsys;
static D3DFORMAT ffmt = D3DFMT_A32B32G32R32F;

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


static D3DMATRIX ident(void)
{
    D3DMATRIX m;
    memset(&m, 0, sizeof(m));
    m._11 = m._22 = m._33 = m._44 = 1.0f;
    return m;
}


/* WORLDMATRIX(0..3) as ffprobe 3's set T: translations (1,0,0), (0,2,0), (0,0,3) after a scale (2,1,0.5), (4,4,4) */
static void world(void)
{
    static const float t[4][3] = {{1, 0, 0}, {0, 2, 0}, {0, 0, 3}, {4, 4, 4}};
    for (int i = 0; i < 4; i++) {
        D3DMATRIX m = ident();
        m._41 = t[i][0]; m._42 = t[i][1]; m._43 = t[i][2];
        if (i == 2) { m._11 = 2.0f; m._33 = 0.5f; }
        IDirect3DDevice9_SetTransform(dev, D3DTS_WORLDMATRIX(i), &m);
    }
}

/* draw vertex i of data as a point (DrawPrimitiveUP), once with camera-space positions and once with camera-space
 * normals as texture coordinate set 0 (ffprobe 3's run_b without ProcessVertices, which crashed on Windows) */
static void run_b(const char *tag, UINT n, DWORD fvf, IDirect3DVertexDeclaration9 *decl, const void *data, UINT stride)
{
    char a[128], b[128], ct[160];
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
}

struct bv3 { float x, y, z, b[3], nx, ny, nz; };
struct bv4 { float x, y, z, b[3]; DWORD idx; float nx, ny, nz; };
struct tw { float p[3], n[3], p2[3], n2[3]; };
static const float pos[2][3] = {{1, 2, 3}, {-1, 0.5f, 2}}, nrm[2][3] = {{0, 0, 1}, {0.6f, 0.8f, 0}};
static const float wts[4][3] = {{0.5f, 0.25f, 0.125f}, {1, 0, 0}, {0, 0, 0}, {0.7f, 0.7f, 0.7f}};

/* K-14a: two XYZ | NORMAL vertices in a vertex buffer of pool vpool, indices {1, 0} in an index buffer of pool
 * ipool; points drawn from start index 0 and 1, then from 0 again after the indices are rewritten to {0, 1} with
 * no new SetIndices */
static void ib_case(D3DPOOL vpool, D3DPOOL ipool, int f32, const char *tag)
{
    static const float vv[2][6] = {{1, 2, 3, 0, 0, 1}, {-1, 0.5f, 2, 0.6f, 0.8f, 0}};
    const DWORD fvf = D3DFVF_XYZ | D3DFVF_NORMAL;
    const UINT isz = f32 ? 4 : 2;
    IDirect3DVertexBuffer9 *vb = NULL;
    IDirect3DIndexBuffer9 *ib = NULL;
    HRESULT hv, hi, hd[4] = {0};
    char out[4][128] = {"-", "-", "-", "-"};
    void *p;
    if (!want(tag)) return;
    hv = IDirect3DDevice9_CreateVertexBuffer(dev, sizeof(vv), 0, fvf, vpool, &vb, NULL);
    hi = IDirect3DDevice9_CreateIndexBuffer(dev, 2 * isz, 0, f32 ? D3DFMT_INDEX32 : D3DFMT_INDEX16, ipool, &ib, NULL);
    if (SUCCEEDED(hv) && SUCCEEDED(hi)) {
        IDirect3DVertexBuffer9_Lock(vb, 0, 0, &p, 0);
        memcpy(p, vv, sizeof(vv));
        IDirect3DVertexBuffer9_Unlock(vb);
        for (int k = 0; k < 4; k++) {
            if (k == 0 || k == 2) {
                DWORD first = k ? 0 : 1, second = k ? 1 : 0;
                IDirect3DIndexBuffer9_Lock(ib, 0, 0, &p, 0);
                if (f32) { ((DWORD *)p)[0] = first; ((DWORD *)p)[1] = second; }
                else { ((WORD *)p)[0] = (WORD)first; ((WORD *)p)[1] = (WORD)second; }
                IDirect3DIndexBuffer9_Unlock(ib);
            }
            if (!k) {
                IDirect3DDevice9_SetStreamSource(dev, 0, vb, 0, 24);
                IDirect3DDevice9_SetIndices(dev, ib);
                IDirect3DDevice9_SetFVF(dev, fvf);
            }
            TSS(0, D3DTSS_TEXCOORDINDEX, D3DTSS_TCI_CAMERASPACEPOSITION);
            IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0, 1.0f, 0);
            IDirect3DDevice9_BeginScene(dev);
            hd[k] = IDirect3DDevice9_DrawIndexedPrimitive(dev, D3DPT_POINTLIST, 0, 0, 2, k & 1, k == 3 ? 2 : 1);
            IDirect3DDevice9_EndScene(dev);
            found(out[k], sizeof(out[k]));
        }
        IDirect3DDevice9_SetIndices(dev, NULL);
        IDirect3DDevice9_SetStreamSource(dev, 0, NULL, 0, 0);
    }
    printf("%s create=%08lx,%08lx start0 draw=%08lx pos %s | start1 draw=%08lx pos %s | rewritten draw=%08lx pos %s"
           " | overrun start1 count2 draw=%08lx pos %s\n",
           tag, (unsigned long)hv, (unsigned long)hi, (unsigned long)hd[0], out[0], (unsigned long)hd[1], out[1],
           (unsigned long)hd[2], out[2], (unsigned long)hd[3], out[3]);
    if (ib) IDirect3DIndexBuffer9_Release(ib);
    if (vb) IDirect3DVertexBuffer9_Release(vb);
}

/* WP-19 step B2: the blending cases section K.2 marks NEEDS-SOURCE; each block names its rule */
static void b2(void)
{
    struct v1 { float x, y, z, b, nx, ny, nz; } a1[2] = {{1, 2, 3, 0.5f, 0, 0, 1}, {-1, 0.5f, 2, 0.25f, 0.6f, 0.8f, 0}};
    struct v2 { float x, y, z, b[2], nx, ny, nz; } a2[2] = {{1, 2, 3, {0.5f, 0.25f}, 0, 0, 1},
                                                           {-1, 0.5f, 2, {0.25f, 0.25f}, 0.6f, 0.8f, 0}};
    struct v0 { float x, y, z, nx, ny, nz; } a0[2] = {{1, 2, 3, 0, 0, 1}, {-1, 0.5f, 2, 0.6f, 0.8f, 0}};
    static const D3DVERTEXELEMENT9 twe[] = {{0, 0, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_POSITION, 0},
        {0, 12, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_NORMAL, 0}, {0, 24, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_POSITION, 1},
        {0, 36, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_NORMAL, 1}, D3DDECL_END()};
    static const D3DVERTEXELEMENT9 twnp[] = {{0, 0, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_POSITION, 0},
        {0, 12, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_NORMAL, 0}, {0, 36, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_NORMAL, 1},
        D3DDECL_END()};
    static const D3DVERTEXELEMENT9 twnn[] = {{0, 0, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_POSITION, 0},
        {0, 12, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_NORMAL, 0}, {0, 24, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_POSITION, 1},
        D3DDECL_END()};
    static const DWORD modes[] = {D3DVBF_DISABLE, D3DVBF_1WEIGHTS, D3DVBF_2WEIGHTS, D3DVBF_3WEIGHTS};
    struct bv3 v3[8];
    struct bv4 v4[8], v4u[8];
    struct tw tv[2];
    IDirect3DVertexDeclaration9 *d_all = NULL, *d_nop = NULL, *d_non = NULL;
    D3DLIGHT9 light;
    D3DMATERIAL9 mat;
    D3DMATRIX proj = ident(), id = ident(), view = ident(), m1;
    HRESULT hr;
    char tag[128];

    for (int i = 0; i < 8; i++) {
        const float *p = pos[i / 4], *nn = nrm[i / 4], *w = wts[i % 4];
        struct bv3 a = {p[0], p[1], p[2], {w[0], w[1], w[2]}, nn[0], nn[1], nn[2]};
        struct bv4 b = {p[0], p[1], p[2], {w[0], w[1], w[2]}, 3u | (2u << 8) | (1u << 16), nn[0], nn[1], nn[2]};
        struct bv4 c = {p[0], p[1], p[2], {w[0], w[1], w[2]}, 200u | (2u << 8) | (1u << 16), nn[0], nn[1], nn[2]};
        v3[i] = a; v4[i] = b; v4u[i] = c;
    }
    for (int i = 0; i < 2; i++) {
        struct tw t = {{pos[i][0], pos[i][1], pos[i][2]}, {nrm[i][0], nrm[i][1], nrm[i][2]},
                       {pos[i][0] + 2, pos[i][1] - 1, pos[i][2] + 0.5f}, {(float)!i, 0, (float)i}};
        tv[i] = t;
    }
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
    world();
    RS(D3DRS_INDEXEDVERTEXBLENDENABLE, FALSE);

    /* 1. K-8a: fewer weights than the mode needs, and no weight element */
    for (DWORD m = 2; m <= 3; m++) {
        RS(D3DRS_VERTEXBLEND, m);
        sprintf(tag, "B2-1 XYZB1 vb=%lu", (unsigned long)m);
        run_b(tag, 2, D3DFVF_XYZB1 | D3DFVF_NORMAL, NULL, a1, sizeof(a1[0]));
        sprintf(tag, "B2-1 XYZB2 vb=%lu", (unsigned long)m);
        run_b(tag, 2, D3DFVF_XYZB2 | D3DFVF_NORMAL, NULL, a2, sizeof(a2[0]));
    }
    RS(D3DRS_VERTEXBLEND, D3DVBF_2WEIGHTS);
    run_b("B2-1 XYZ vb=2", 2, D3DFVF_XYZ | D3DFVF_NORMAL, NULL, a0, sizeof(a0[0]));

    /* 2. K-10a: a view matrix that rotates by 90 degrees about z and translates by (1, 2, 3); then also with
     * WORLDMATRIX(1)'s w column (_34 = 0.25, ffprobe 3's set P) */
    view._11 = 0; view._12 = 1; view._21 = -1; view._22 = 0; view._41 = 1; view._42 = 2; view._43 = 3;
    IDirect3DDevice9_SetTransform(dev, D3DTS_VIEW, &view);
    for (int projective = 0; projective < 2; projective++) {
        if (projective) {
            IDirect3DDevice9_GetTransform(dev, D3DTS_WORLDMATRIX(1), &m1);
            m1._34 = 0.25f;
            IDirect3DDevice9_SetTransform(dev, D3DTS_WORLDMATRIX(1), &m1);
        }
        for (unsigned m = 0; m < sizeof(modes) / sizeof(modes[0]); m++) {
            RS(D3DRS_VERTEXBLEND, modes[m]);
            sprintf(tag, "B2-2 view set=%s XYZB3 vb=%lu", projective ? "P" : "T", (unsigned long)modes[m]);
            run_b(tag, 8, D3DFVF_XYZB3 | D3DFVF_NORMAL, NULL, v3, sizeof(v3[0]));
        }
    }
    IDirect3DDevice9_SetTransform(dev, D3DTS_VIEW, &id);
    world();

    /* 3. K-10b: camera-space normals with lighting off, NORMALIZENORMALS FALSE and TRUE, and with lighting on and
     * NORMALIZENORMALS TRUE for comparison */
    for (int k = 0; k < 3; k++) {
        int lit = k == 2, norm = k != 0;
        RS(D3DRS_LIGHTING, lit); RS(D3DRS_NORMALIZENORMALS, norm);
        for (DWORD m = 1; m <= 3; m++) {
            RS(D3DRS_VERTEXBLEND, m);
            sprintf(tag, "B2-3 light=%d normalize=%d XYZB3 vb=%lu", lit, norm, (unsigned long)m);
            run_b(tag, 8, D3DFVF_XYZB3 | D3DFVF_NORMAL, NULL, v3, sizeof(v3[0]));
        }
    }
    RS(D3DRS_LIGHTING, TRUE); RS(D3DRS_NORMALIZENORMALS, FALSE);

    /* 4. K-10c: WORLDMATRIX(1) with a zero first column (determinant 0) */
    m1 = ident();
    m1._11 = 0; m1._21 = 0; m1._31 = 0; m1._41 = 0; m1._42 = 2;
    IDirect3DDevice9_SetTransform(dev, D3DTS_WORLDMATRIX(1), &m1);
    RS(D3DRS_VERTEXBLEND, D3DVBF_1WEIGHTS);
    run_b("B2-4 singular1 XYZB3 vb=1", 8, D3DFVF_XYZB3 | D3DFVF_NORMAL, NULL, v3, sizeof(v3[0]));
    world();

    /* 5. K-12a: indexing on with DISABLE and 0WEIGHTS, indices 3, 2, 1, 0 (lowest byte first) */
    RS(D3DRS_INDEXEDVERTEXBLENDENABLE, TRUE);
    RS(D3DRS_VERTEXBLEND, D3DVBF_DISABLE);
    run_b("B2-5 XYZB4_UBYTE4 idx=1 vb=0", 8, D3DFVF_XYZB4 | D3DFVF_LASTBETA_UBYTE4 | D3DFVF_NORMAL, NULL, v4, sizeof(v4[0]));
    RS(D3DRS_VERTEXBLEND, D3DVBF_0WEIGHTS);
    run_b("B2-5 XYZB4_UBYTE4 idx=1 vb=256", 8, D3DFVF_XYZB4 | D3DFVF_LASTBETA_UBYTE4 | D3DFVF_NORMAL, NULL, v4, sizeof(v4[0]));

    /* 6. K-12b: indices 200, 2, 1, 0 with WORLDMATRIX(200) never set */
    for (DWORD m = 1; m <= 2; m++) {
        RS(D3DRS_VERTEXBLEND, m);
        sprintf(tag, "B2-6 XYZB4_UBYTE4 idx=1 i0=200 vb=%lu", (unsigned long)m);
        run_b(tag, 8, D3DFVF_XYZB4 | D3DFVF_LASTBETA_UBYTE4 | D3DFVF_NORMAL, NULL, v4u, sizeof(v4u[0]));
    }
    RS(D3DRS_INDEXEDVERTEXBLENDENABLE, FALSE);

    /* 7. K-13a and K-13b: tween factors -0.5 and 1.5; declarations without POSITION1 and without NORMAL1 */
    hr = IDirect3DDevice9_CreateVertexDeclaration(dev, twe, &d_all);
    printf("B2-7 decl all=%08lx", (unsigned long)hr);
    hr = IDirect3DDevice9_CreateVertexDeclaration(dev, twnp, &d_nop);
    printf(" no-position1=%08lx", (unsigned long)hr);
    hr = IDirect3DDevice9_CreateVertexDeclaration(dev, twnn, &d_non);
    printf(" no-normal1=%08lx\n", (unsigned long)hr);
    RS(D3DRS_VERTEXBLEND, D3DVBF_TWEENING);
    if (d_all) {
        RS(D3DRS_TWEENFACTOR, fbits(-0.5f));
        run_b("B2-7 tween factor=-0.5", 2, 0, d_all, tv, sizeof(tv[0]));
        RS(D3DRS_TWEENFACTOR, fbits(1.5f));
        run_b("B2-7 tween factor=1.5", 2, 0, d_all, tv, sizeof(tv[0]));
    }
    RS(D3DRS_TWEENFACTOR, fbits(0.25f));
    if (d_nop) run_b("B2-7 tween no-position1 factor=0.25", 2, 0, d_nop, tv, sizeof(tv[0]));
    if (d_non) run_b("B2-7 tween no-normal1 factor=0.25", 2, 0, d_non, tv, sizeof(tv[0]));
    RS(D3DRS_VERTEXBLEND, D3DVBF_DISABLE);

    /* 8. K-10d: unblended vertices (DISABLE and 0WEIGHTS) whose WORLDMATRIX(0) has a w column (_34 = 0.25) */
    m1 = ident();
    m1._41 = 1; m1._34 = 0.25f;
    IDirect3DDevice9_SetTransform(dev, D3DTS_WORLDMATRIX(0), &m1);
    for (int lit = 1; lit >= 0; lit--) {
        RS(D3DRS_LIGHTING, lit);
        for (int k = 0; k < 2; k++) {
            RS(D3DRS_VERTEXBLEND, k ? D3DVBF_0WEIGHTS : D3DVBF_DISABLE);
            sprintf(tag, "B2-8 nonaffine0 light=%d XYZB3 vb=%lu", lit, k ? 256ul : 0ul);
            run_b(tag, 8, D3DFVF_XYZB3 | D3DFVF_NORMAL, NULL, v3, sizeof(v3[0]));
        }
    }
    /* K-10e: the same with a singular WORLDMATRIX(0) (zero first column, _34 = 0.25), lighting on */
    m1 = ident();
    m1._11 = 0; m1._34 = 0.25f;
    IDirect3DDevice9_SetTransform(dev, D3DTS_WORLDMATRIX(0), &m1);
    RS(D3DRS_LIGHTING, TRUE);
    for (int k = 0; k < 2; k++) {
        RS(D3DRS_VERTEXBLEND, k ? D3DVBF_0WEIGHTS : D3DVBF_DISABLE);
        sprintf(tag, "B2-8 singular0 light=1 XYZB3 vb=%lu", k ? 256ul : 0ul);
        run_b(tag, 8, D3DFVF_XYZB3 | D3DFVF_NORMAL, NULL, v3, sizeof(v3[0]));
    }
    RS(D3DRS_LIGHTING, FALSE);
    world();

    /* 9. K-12c: which w an indexed position has; i0 = the non-affine WORLDMATRIX(1), then only WORLDMATRIX(0)
     * non-affine (outside the index set under 1WEIGHTS, as i3 under 3WEIGHTS) */
    {
        struct bv4 vi[8];
        for (int i = 0; i < 8; i++) { vi[i] = v4[i]; vi[i].idx = 1u | (2u << 8) | (3u << 16); }
        RS(D3DRS_LIGHTING, TRUE);
        RS(D3DRS_INDEXEDVERTEXBLENDENABLE, TRUE);
        IDirect3DDevice9_GetTransform(dev, D3DTS_WORLDMATRIX(1), &m1);
        m1._34 = 0.25f;
        IDirect3DDevice9_SetTransform(dev, D3DTS_WORLDMATRIX(1), &m1);
        for (DWORD m = 1; m <= 3; m++) {
            RS(D3DRS_VERTEXBLEND, m);
            sprintf(tag, "B2-9 i=1,2,3,0 nonaffine1 vb=%lu", (unsigned long)m);
            run_b(tag, 8, D3DFVF_XYZB4 | D3DFVF_LASTBETA_UBYTE4 | D3DFVF_NORMAL, NULL, vi, sizeof(vi[0]));
        }
        world();
        IDirect3DDevice9_GetTransform(dev, D3DTS_WORLDMATRIX(0), &m1);
        m1._34 = 0.25f;
        IDirect3DDevice9_SetTransform(dev, D3DTS_WORLDMATRIX(0), &m1);
        for (DWORD m = 1; m <= 3; m += 2) {
            RS(D3DRS_VERTEXBLEND, m);
            sprintf(tag, "B2-9 i=3,2,1,0 nonaffine0 vb=%lu", (unsigned long)m);
            run_b(tag, 8, D3DFVF_XYZB4 | D3DFVF_LASTBETA_UBYTE4 | D3DFVF_NORMAL, NULL, v4, sizeof(v4[0]));
        }
        RS(D3DRS_INDEXEDVERTEXBLENDENABLE, FALSE);
        world();
    }
    /* 10. K-12d: D3DCOLOR indices; the DWORD's bytes from the lowest are 1, 2, 3, 0, so i0 is 1 if the lowest byte
     * comes first, 3 in RGBA order (red is bits 16-23) and 0 if the highest byte comes first */
    {
        static const D3DVERTEXELEMENT9 dce[] = {{0, 0, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_POSITION, 0},
            {0, 12, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_BLENDWEIGHT, 0},
            {0, 24, D3DDECLTYPE_D3DCOLOR, 0, D3DDECLUSAGE_BLENDINDICES, 0},
            {0, 28, D3DDECLTYPE_FLOAT3, 0, D3DDECLUSAGE_NORMAL, 0}, D3DDECL_END()};
        IDirect3DVertexDeclaration9 *d_col = NULL;
        struct bv4 vc[8];
        for (int i = 0; i < 8; i++) { vc[i] = v4[i]; vc[i].idx = 1u | (2u << 8) | (3u << 16); }
        hr = IDirect3DDevice9_CreateVertexDeclaration(dev, dce, &d_col);
        printf("B2-10 decl d3dcolor=%08lx\n", (unsigned long)hr);
        RS(D3DRS_LIGHTING, TRUE);
        RS(D3DRS_INDEXEDVERTEXBLENDENABLE, TRUE);
        for (DWORD m = 1; m <= 3; m += 2) {
            RS(D3DRS_VERTEXBLEND, m);
            sprintf(tag, "B2-10 fvf LASTBETA_D3DCOLOR bytes=1,2,3,0 vb=%lu", (unsigned long)m);
            run_b(tag, 8, D3DFVF_XYZB4 | D3DFVF_LASTBETA_D3DCOLOR | D3DFVF_NORMAL, NULL, vc, sizeof(vc[0]));
            sprintf(tag, "B2-10 decl BLENDINDICES D3DCOLOR bytes=1,2,3,0 vb=%lu", (unsigned long)m);
            if (d_col) run_b(tag, 8, 0, d_col, vc, sizeof(vc[0]));
        }
        RS(D3DRS_INDEXEDVERTEXBLENDENABLE, FALSE);
        for (DWORD m = 1; m <= 3 && d_col; m += 2) {
            RS(D3DRS_VERTEXBLEND, m);
            sprintf(tag, "B2-10 decl BLENDINDICES D3DCOLOR bytes=1,2,3,0 vb=%lu indexing=off", (unsigned long)m);
            run_b(tag, 8, 0, d_col, vc, sizeof(vc[0]));
        }
        if (d_col) IDirect3DVertexDeclaration9_Release(d_col);
    }
    RS(D3DRS_VERTEXBLEND, D3DVBF_DISABLE);
    RS(D3DRS_LIGHTING, FALSE);

    /* 11. K-14a: indexed draws from a system-memory index buffer, the default pool as the control */
    {
        static const D3DPOOL pools[3] = {D3DPOOL_SYSTEMMEM, D3DPOOL_DEFAULT, D3DPOOL_MANAGED};
        static const char *const pn[3] = {"sys", "def", "man"};
        for (int ip = 0; ip < 2; ip++)
            for (int vp = 0; vp < 3; vp++)
                for (int f32 = 0; f32 < 2; f32++) {
                    sprintf(tag, "B2-11 ib=%s vb=%s fmt=INDEX%d", pn[ip], pn[vp], f32 ? 32 : 16);
                    ib_case(pools[vp], pools[ip], f32, tag);
                }
    }
}

/* WP-19 step B2 set (12), section M (fog): the fixed-function pixel stage selects the diffuse colour (green,
 * alpha 1 unless a case says otherwise), the fog colour is red with alpha 0, and one point is drawn into an
 * A8R8G8B8 target cleared to 0, so the drawn pixel's green is f and its red 1 - f (FG-4) */
enum { R_INPUT = 1, R_RASTOUT = 4, R_ATTROUT = 5, R_OUTPUT = 6, R_CONSTBOOL = 14 };
#define SRCX(t, n) (0x80000000u | RT(t) | (n))
static const DWORD vs11_fog[] = {0xFFFE0101, DCL, 0x80000000, DST(R_INPUT, 0), MOV, DST(R_RASTOUT, 0), SRC(R_INPUT, 0),
    MOV, DSTM(R_RASTOUT, 1, 1u), SRCX(R_CONST, 4), MOV, DST(R_ATTROUT, 0), SRC(R_CONST, 5), MOV, DST(R_ATTROUT, 1),
    SRC(R_CONST, 6), END};
/* vs11_fogf: as vs11_fog with oFog written under a full write mask (run 9: every record refused vs11_fog's .x mask
 * with D3DERR_INVALIDCALL) */
static const DWORD vs11_fogf[] = {0xFFFE0101, DCL, 0x80000000, DST(R_INPUT, 0), MOV, DST(R_RASTOUT, 0), SRC(R_INPUT, 0),
    MOV, DST(R_RASTOUT, 1), SRCX(R_CONST, 4), MOV, DST(R_ATTROUT, 0), SRC(R_CONST, 5), MOV, DST(R_ATTROUT, 1),
    SRC(R_CONST, 6), END};
/* second run (FG-6d, FG-6e, FG-9 questions): oD1 written without .w, no oD1, and vs_3_0 without a fog output */
static const DWORD vs11_d1rgb[] = {0xFFFE0101, DCL, 0x80000000, DST(R_INPUT, 0), MOV, DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), MOV, DST(R_ATTROUT, 0), SRC(R_CONST, 5), MOV, DSTM(R_ATTROUT, 1, 7u), SRC(R_CONST, 6), END};
static const DWORD vs11_nod1[] = {0xFFFE0101, DCL, 0x80000000, DST(R_INPUT, 0), MOV, DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), MOV, DST(R_ATTROUT, 0), SRC(R_CONST, 5), END};
static const DWORD vs30_nofog[] = {0xFFFE0300, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(DCL, 2), 0x80000000,
    DST(R_OUTPUT, 0), OP(DCL, 2), 0x8000000A, DST(R_OUTPUT, 1), OP(MOV, 2), DST(R_OUTPUT, 0), SRC(R_INPUT, 0),
    OP(MOV, 2), DST(R_OUTPUT, 1), SRC(R_CONST, 5), END};
/* second run (FG-6e): vs_2_0 that writes oFog (c4.x) only inside "if b0", oD0 green and oD1 alpha 0.75 */
static const DWORD vs20_fogif[] = {0xFFFE0200, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(MOV, 2), DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), OP(MOV, 2), DST(R_ATTROUT, 0), SRC(R_CONST, 5), OP(MOV, 2), DST(R_ATTROUT, 1), SRC(R_CONST, 6),
    OP(IF, 1), SRC(R_CONSTBOOL, 0), OP(MOV, 2), DST(R_RASTOUT, 1), SRCX(R_CONST, 4), OP(ENDIF, 0), END};
/* third run (FG-6e): oD1.xyz from c7 (alpha 0.5, never written to oD1 before), and "if b0" writing oFog = c7.x
 * (0.6) and oD0 = c8 (blue), so the pixel shows whether the branch ran */
static const DWORD vs11_d1rgb2[] = {0xFFFE0101, DCL, 0x80000000, DST(R_INPUT, 0), MOV, DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), MOV, DST(R_ATTROUT, 0), SRC(R_CONST, 5), MOV, DSTM(R_ATTROUT, 1, 7u), SRC(R_CONST, 7), END};
static const DWORD vs20_fogif2[] = {0xFFFE0200, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(MOV, 2), DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), OP(MOV, 2), DST(R_ATTROUT, 0), SRC(R_CONST, 5), OP(MOV, 2), DST(R_ATTROUT, 1), SRC(R_CONST, 6),
    OP(IF, 1), SRC(R_CONSTBOOL, 0), OP(MOV, 2), DST(R_RASTOUT, 1), SRCX(R_CONST, 7), OP(MOV, 2), DST(R_ATTROUT, 0),
    SRC(R_CONST, 8), OP(ENDIF, 0), END};
/* third run (FG-6e): oD1 = c6 (alpha 0.75) written only inside "if b0", with oD0 = c8 (blue) in the same branch; no
 * oFog */
static const DWORD vs20_d1if[] = {0xFFFE0200, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(MOV, 2), DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), OP(MOV, 2), DST(R_ATTROUT, 0), SRC(R_CONST, 5), OP(IF, 1), SRC(R_CONSTBOOL, 0), OP(MOV, 2),
    DST(R_ATTROUT, 1), SRC(R_CONST, 6), OP(MOV, 2), DST(R_ATTROUT, 0), SRC(R_CONST, 8), OP(ENDIF, 0), END};
/* fourth run (FG-6e corners): oD1 = c7 (alpha 0.5) and then oD1.xyz = c6 (alpha 0.75); the same .xyz write
 * inside "if b0" after the full write; and vs_2_x predicated .xyz writes of c6 whose predicate's .w lane is false
 * (c9 > c10 gives true, true, true, false) or true (c11 > c10) */
#define SETP 94u
#define PREDICATED 0x10000000u
enum { R_PRED = 19 };
static const DWORD vs11_d1two[] = {0xFFFE0101, DCL, 0x80000000, DST(R_INPUT, 0), MOV, DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), MOV, DST(R_ATTROUT, 0), SRC(R_CONST, 5), MOV, DST(R_ATTROUT, 1), SRC(R_CONST, 7), MOV,
    DSTM(R_ATTROUT, 1, 7u), SRC(R_CONST, 6), END};
static const DWORD vs20_d1mif[] = {0xFFFE0200, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(MOV, 2), DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), OP(MOV, 2), DST(R_ATTROUT, 0), SRC(R_CONST, 5), OP(MOV, 2), DST(R_ATTROUT, 1), SRC(R_CONST, 7),
    OP(IF, 1), SRC(R_CONSTBOOL, 0), OP(MOV, 2), DSTM(R_ATTROUT, 1, 7u), SRC(R_CONST, 6), OP(MOV, 2), DST(R_ATTROUT, 0),
    SRC(R_CONST, 8), OP(ENDIF, 0), END};
/* run after run 16 (FG-6e): crs, whose destination Microsoft requires to be a temporary register, writing oD1.xyz
 * after a full write of c7 (alpha 0.5); CreateVertexShader's answer, and the draw if it is accepted */
#define CRS 33u
static const DWORD vs20_crs_d1[] = {0xFFFE0200, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(MOV, 2), DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), OP(MOV, 2), DST(R_ATTROUT, 0), SRC(R_CONST, 5), OP(MOV, 2), DST(R_ATTROUT, 1), SRC(R_CONST, 7),
    OP(CRS, 3), DSTM(R_ATTROUT, 1, 7u), SRC(R_CONST, 9), SRC(R_CONST, 10), END};
static const DWORD vs2x_d1pred0[] = {0xFFFE0201, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(MOV, 2),
    DST(R_RASTOUT, 0), SRC(R_INPUT, 0), OP(MOV, 2), DST(R_ATTROUT, 0), SRC(R_CONST, 5), OP(SETP | (1u << 16), 3),
    DST(R_PRED, 0), SRC(R_CONST, 9), SRC(R_CONST, 10), OP(MOV | PREDICATED, 3), DSTM(R_ATTROUT, 1, 7u), SRC(R_PRED, 0),
    SRC(R_CONST, 6), END};
static const DWORD vs2x_d1pred1[] = {0xFFFE0201, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(MOV, 2),
    DST(R_RASTOUT, 0), SRC(R_INPUT, 0), OP(MOV, 2), DST(R_ATTROUT, 0), SRC(R_CONST, 5), OP(SETP | (1u << 16), 3),
    DST(R_PRED, 0), SRC(R_CONST, 11), SRC(R_CONST, 10), OP(MOV | PREDICATED, 3), DSTM(R_ATTROUT, 1, 7u), SRC(R_PRED, 0),
    SRC(R_CONST, 6), END};
/* run after run 16 (FG-6e): why CreateVertexShader refused vs2x_d1pred0 and vs2x_d1pred1 (run 15) although VS20Caps
 * has D3DVS20CAPS_PREDICATION: setp alone (oD1 = c7, alpha 0.5), and a predicated write of a temporary register
 * (r0 = c7, then (p0) mov r0, c6 with every lane of p0 true, then oD1 = r0: alpha 0.75 if the predicated write ran) */
static const DWORD vs2x_setp[] = {0xFFFE0201, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(MOV, 2), DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), OP(MOV, 2), DST(R_ATTROUT, 0), SRC(R_CONST, 5), OP(MOV, 2), DST(R_ATTROUT, 1), SRC(R_CONST, 7),
    OP(SETP | (1u << 16), 3), DST(R_PRED, 0), SRC(R_CONST, 11), SRC(R_CONST, 10), END};
static const DWORD vs2x_predtmp[] = {0xFFFE0201, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(MOV, 2),
    DST(R_RASTOUT, 0), SRC(R_INPUT, 0), OP(MOV, 2), DST(R_ATTROUT, 0), SRC(R_CONST, 5), OP(MOV, 2), DST(R_TEMP, 0),
    SRC(R_CONST, 7), OP(SETP | (1u << 16), 3), DST(R_PRED, 0), SRC(R_CONST, 11), SRC(R_CONST, 10),
    OP(MOV | PREDICATED, 3), DST(R_TEMP, 0), SRC(R_PRED, 0), SRC(R_CONST, 6), OP(MOV, 2), DST(R_ATTROUT, 1),
    SRC(R_TEMP, 0), END};
/* run after run 18 (FG-6e): vs2x_setp and vs2x_predtmp were refused too; the vs_2_x version token alone, without
 * setp (oD1 = c7, alpha 0.5), tells a refused setp from a refused version token */
/* after run 21 (FG-6e): predicated shaders compiled by Microsoft's D3DCompile, so that the record shows Microsoft's
 * own setp encoding beside ours (vs2x_setp) and CreateVertexShader's answer to it; oD1 = c7 (alpha 0.5), then c6
 * (alpha 0.75) if c11.x > c10.x, which holds */
#define HL_HEAD "float4 c5 : register(c5); float4 c6 : register(c6); float4 c7 : register(c7);" \
                "float4 c10 : register(c10); float4 c11 : register(c11);" \
                "struct O { float4 p : POSITION; float4 d0 : COLOR0; float4 d1 : COLOR1; };" \
                "O main(float4 v : POSITION) { O o; o.p = v; o.d0 = c5; o.d1 = c7; "
static const struct { const char *name, *profile, *body; } hls[4] = {
    {"hl2a_predicate", "vs_2_a", "[predicate] if (c11.x > c10.x) o.d1 = c6; return o; }"},
    {"hl2a_flatten", "vs_2_a", "[flatten] if (c11.x > c10.x) o.d1 = c6; return o; }"},
    {"hl2a_select", "vs_2_a", "o.d1 = c11.x > c10.x ? c6 : c7; return o; }"},
    {"hl30_predicate", "vs_3_0", "[predicate] if (c11.x > c10.x) o.d1 = c6; return o; }"}};
typedef HRESULT(WINAPI *compile_fn)(LPCVOID, SIZE_T, LPCSTR, const void *, void *, LPCSTR, LPCSTR, UINT, UINT,
                                    ID3DBlob **, ID3DBlob **);
typedef HRESULT(WINAPI *disasm_fn)(LPCVOID, SIZE_T, UINT, LPCSTR, ID3DBlob **);

/* compiles hls[i], prints what the compiler made and CreateVertexShader's answer; returns the shader or NULL */
static IDirect3DVertexShader9 *hl_shader(int i)
{
    static HMODULE m;
    static compile_fn compile;
    static disasm_fn disasm;
    char src[1024];
    ID3DBlob *code = NULL, *err = NULL, *dis = NULL;
    IDirect3DVertexShader9 *v = NULL;
    HRESULT hc, hv = E_FAIL;
    int setp = 0, pred = 0, n = 0;
    if (!m) {
        m = LoadLibraryA("d3dcompiler_47.dll");
        compile = m ? (compile_fn)(void *)GetProcAddress(m, "D3DCompile") : NULL;
        disasm = m ? (disasm_fn)(void *)GetProcAddress(m, "D3DDisassemble") : NULL;
    }
    if (!compile) {
        printf("# FOG hlsl %s no-compiler %s\n", hls[i].name, m ? "export" : "load");
        return NULL;
    }
    snprintf(src, sizeof(src), "%s%s", HL_HEAD, hls[i].body);
    hc = compile(src, strlen(src), hls[i].name, NULL, NULL, "main", hls[i].profile, 0, 0, &code, &err);
    if (err) {
        const char *e = err->lpVtbl->GetBufferPointer(err);
        size_t l = err->lpVtbl->GetBufferSize(err), k = 0;
        while (k < l && e[k] && e[k] != '\n' && e[k] != '\r') k++;
        printf("# FOG hlsl %s message=%.*s\n", hls[i].name, (int)(k > 200 ? 200 : k), e);
        err->lpVtbl->Release(err);
    }
    if (SUCCEEDED(hc) && code) {
        const DWORD *t = code->lpVtbl->GetBufferPointer(code);
        size_t nt = code->lpVtbl->GetBufferSize(code) / 4;
        char line[600];
        int o = 0;
        n = (int)nt;
        for (size_t k = 1; k < nt && t[k] != 0x0000FFFFu;) {
            DWORD op = t[k] & 0xFFFFu, len = op == 0xFFFEu ? (t[k] >> 16) & 0x7FFFu : (t[k] >> 24) & 0xFu;
            if (op == 94u) {
                setp++;
                for (DWORD j = 0; j <= len && k + j < nt && o < 500; j++)
                    o += snprintf(line + o, sizeof(line) - o, "%s%08lx", j ? "," : "", (unsigned long)t[k + j]);
                if (o < 500) o += snprintf(line + o, sizeof(line) - o, " ");
            }
            if (op != 0xFFFEu && (t[k] & 0x10000000u)) pred++;
            k += 1 + len;
        }
        hv = IDirect3DDevice9_CreateVertexShader(dev, t, &v);
        printf("# FOG hlsl %s profile=%s compile=%08lx version=%08lx tokens=%d setp=%d predicated=%d create=%08lx\n",
               hls[i].name, hls[i].profile, (unsigned long)hc, (unsigned long)t[0], n, setp, pred, (unsigned long)hv);
        if (setp) printf("# FOG hlsl %s setp-tokens=%s\n", hls[i].name, line);
        if (disasm && SUCCEEDED(disasm(t, nt * 4, 0, NULL, &dis)) && dis) {
            const char *d = dis->lpVtbl->GetBufferPointer(dis);
            size_t l = dis->lpVtbl->GetBufferSize(dis);
            for (size_t a = 0; a < l && d[a];) {
                size_t b = a;
                while (b < l && d[b] && d[b] != '\n') b++;
                if (b - a < 200) {
                    char s[200];
                    memcpy(s, d + a, b - a);
                    s[b - a] = 0;
                    if (strstr(s, "setp") || strstr(s, "(p0") || strstr(s, "(!p0") || strstr(s, "vs_"))
                        printf("# FOG hlsl %s asm:%s\n", hls[i].name, s);
                }
                a = b + 1;
            }
            dis->lpVtbl->Release(dis);
        }
        code->lpVtbl->Release(code);
    } else
        printf("# FOG hlsl %s profile=%s compile=%08lx\n", hls[i].name, hls[i].profile, (unsigned long)hc);
    return v;
}

static const DWORD vs2x_plain[] = {0xFFFE0201, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(MOV, 2), DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), OP(MOV, 2), DST(R_ATTROUT, 0), SRC(R_CONST, 5), OP(MOV, 2), DST(R_ATTROUT, 1), SRC(R_CONST, 7), END};
/* run after run 14 (FG-6e): oD1 written by m3x3 (.xyz), m3x2 (.xy) or m4x3 (.xyz), which leave .w unaffected, after
 * a full write of c7 (alpha 0.5) or as the only write; v0 times the matrix c9 to c11 */
#define M4X3 21u
#define M3X3 23u
#define M3X2 24u
static const DWORD vs11_d1m33[] = {0xFFFE0101, DCL, 0x80000000, DST(R_INPUT, 0), MOV, DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), MOV, DST(R_ATTROUT, 0), SRC(R_CONST, 5), MOV, DST(R_ATTROUT, 1), SRC(R_CONST, 7), M3X3,
    DSTM(R_ATTROUT, 1, 7u), SRC(R_INPUT, 0), SRC(R_CONST, 9), END};
static const DWORD vs11_m33only[] = {0xFFFE0101, DCL, 0x80000000, DST(R_INPUT, 0), MOV, DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), MOV, DST(R_ATTROUT, 0), SRC(R_CONST, 5), M3X3, DSTM(R_ATTROUT, 1, 7u), SRC(R_INPUT, 0),
    SRC(R_CONST, 9), END};
static const DWORD vs11_m32only[] = {0xFFFE0101, DCL, 0x80000000, DST(R_INPUT, 0), MOV, DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), MOV, DST(R_ATTROUT, 0), SRC(R_CONST, 5), M3X2, DSTM(R_ATTROUT, 1, 3u), SRC(R_INPUT, 0),
    SRC(R_CONST, 9), END};
static const DWORD vs11_m43only[] = {0xFFFE0101, DCL, 0x80000000, DST(R_INPUT, 0), MOV, DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), MOV, DST(R_ATTROUT, 0), SRC(R_CONST, 5), M4X3, DSTM(R_ATTROUT, 1, 7u), SRC(R_INPUT, 0),
    SRC(R_CONST, 9), END};
static const DWORD vs11_nofog[] = {0xFFFE0101, DCL, 0x80000000, DST(R_INPUT, 0), MOV, DST(R_RASTOUT, 0),
    SRC(R_INPUT, 0), MOV, DST(R_ATTROUT, 0), SRC(R_CONST, 5), MOV, DST(R_ATTROUT, 1), SRC(R_CONST, 6), END};
static const DWORD vs30_fog[] = {0xFFFE0300, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(DCL, 2), 0x80000000,
    DST(R_OUTPUT, 0), OP(DCL, 2), 0x8000000A, DST(R_OUTPUT, 1), OP(DCL, 2), 0x8000000B, DSTM(R_OUTPUT, 2, 1u),
    OP(MOV, 2), DST(R_OUTPUT, 0), SRC(R_INPUT, 0), OP(MOV, 2), DST(R_OUTPUT, 1), SRC(R_CONST, 5), OP(MOV, 2),
    DSTM(R_OUTPUT, 2, 1u), SRCX(R_CONST, 4), END};
static const DWORD ps20_v0[] = {0xFFFF0200, OP(DCL, 2), 0x80000000, DST(R_INPUT, 0), OP(MOV, 2), DST(R_COLOROUT, 0),
    SRC(R_INPUT, 0), END};
static const DWORD ps20_v1[] = {0xFFFF0200, OP(DCL, 2), 0x80000000, DST(R_INPUT, 1), OP(MOV, 2), DST(R_COLOROUT, 0),
    SRC(R_INPUT, 1), END};
static const DWORD ps30_v0[] = {0xFFFF0300, OP(DCL, 2), 0x8000000A, DST(R_INPUT, 0), OP(MOV, 2), DST(R_COLOROUT, 0),
    SRC(R_INPUT, 0), END};
struct fpt { float x, y, z; DWORD diff, spec; };
struct tpt { float x, y, z, rhw; DWORD diff, spec; };
static IDirect3DSurface9 *crt, *csys;

static void fog_state(DWORD on, DWORD table, DWORD vert, float start, float end, float density, DWORD range)
{
    RS(D3DRS_FOGENABLE, on); RS(D3DRS_FOGTABLEMODE, table); RS(D3DRS_FOGVERTEXMODE, vert);
    RS(D3DRS_FOGSTART, fbits(start)); RS(D3DRS_FOGEND, fbits(end)); RS(D3DRS_FOGDENSITY, fbits(density));
    RS(D3DRS_RANGEFOGENABLE, range);
}

/* draw one point (fvf and data as given) and print the first pixel that is not the clear value */
static void fog_draw(const char *tag, DWORD fvf, const void *v, UINT stride)
{
    D3DLOCKED_RECT lr;
    HRESULT hr;
    DWORD px = 0;
    int fx = -1, fy = -1, cnt = 0;
    if (!want(tag)) return;
    if (fvf) IDirect3DDevice9_SetFVF(dev, fvf);
    IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0, 1.0f, 0);
    IDirect3DDevice9_BeginScene(dev);
    hr = IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_POINTLIST, 1, v, stride);
    IDirect3DDevice9_EndScene(dev);
    IDirect3DDevice9_GetRenderTargetData(dev, crt, csys);
    if (SUCCEEDED(IDirect3DSurface9_LockRect(csys, &lr, NULL, D3DLOCK_READONLY))) {
        for (int y = 0; y < 100; y++)
            for (int x = 0; x < 100; x++) {
                DWORD c = ((const DWORD *)((const BYTE *)lr.pBits + y * lr.Pitch))[x];
                if (c && !cnt++) { px = c; fx = x; fy = y; }
            }
        IDirect3DSurface9_UnlockRect(csys);
    }
    printf("%s draw=%08lx n=%d at=%d,%d px=%08lx\n", tag, (unsigned long)hr, cnt, fx, fy, (unsigned long)px);
}

static void fogset(const D3DCAPS9 *dc)
{
    static const DWORD modes[3] = {D3DFOG_LINEAR, D3DFOG_EXP, D3DFOG_EXP2};
    static const char *const mn[4] = {"NONE", "EXP", "EXP2", "LINEAR"};
    static const float c4[4] = {0.25f, 0, 0, 0}, c5[4] = {0, 1, 0, 1}, c6[4] = {0, 0, 0, 0.75f};
    static const float c7[4] = {0.6f, 0, 0, 0.5f}, c8[4] = {0, 0, 1, 1};
    static const float c9[4] = {1, 1, 1, 0}, c10[4] = {0, 0, 0, 0}, c11[4] = {1, 1, 1, 1};
    const DWORD fvf = D3DFVF_XYZ | D3DFVF_DIFFUSE | D3DFVF_SPECULAR, tfvf = D3DFVF_XYZRHW | D3DFVF_DIFFUSE | D3DFVF_SPECULAR;
    D3DMATRIX id = ident(), pm = ident(), vw = ident();
    IDirect3DVertexShader9 *vfog = NULL, *vnofog = NULL, *v30 = NULL, *vfogf = NULL, *vd1rgb = NULL, *vnod1 = NULL,
                           *v30nf = NULL, *v20if = NULL, *vd1rgb2 = NULL, *v20if2 = NULL, *v20d1if = NULL,
                           *vd1two = NULL, *v20d1mif = NULL, *v2xp0 = NULL, *v2xp1 = NULL, *vm33a = NULL,
                           *vm33 = NULL, *vm32 = NULL, *vm43 = NULL, *vcrs = NULL,
                           *vsetp = NULL, *vptmp = NULL, *vplain = NULL, *vhl[4] = {NULL, NULL, NULL, NULL};
    IDirect3DPixelShader9 *p0 = NULL, *p1 = NULL, *p30 = NULL;
    HRESULT h[26];
    char tag[128];
    pm._33 = 10.0f / 9; pm._43 = -10.0f / 9; pm._34 = 1; pm._44 = 0;
    vw._43 = 0.25f;
    if (FAILED(IDirect3DDevice9_CreateRenderTarget(dev, 100, 100, D3DFMT_A8R8G8B8, D3DMULTISAMPLE_NONE, 0, FALSE, &crt, NULL))
        || FAILED(IDirect3DDevice9_CreateOffscreenPlainSurface(dev, 100, 100, D3DFMT_A8R8G8B8, D3DPOOL_SYSTEMMEM, &csys,
                                                                 NULL))) {
        printf("FOG setup failed\n");
        return;
    }
    h[0] = IDirect3DDevice9_CreateVertexShader(dev, vs11_fog, &vfog);
    h[1] = IDirect3DDevice9_CreateVertexShader(dev, vs11_nofog, &vnofog);
    h[6] = IDirect3DDevice9_CreateVertexShader(dev, vs11_fogf, &vfogf);
    h[7] = IDirect3DDevice9_CreateVertexShader(dev, vs11_d1rgb, &vd1rgb);
    h[8] = IDirect3DDevice9_CreateVertexShader(dev, vs11_nod1, &vnod1);
    h[9] = IDirect3DDevice9_CreateVertexShader(dev, vs30_nofog, &v30nf);
    h[10] = IDirect3DDevice9_CreateVertexShader(dev, vs20_fogif, &v20if);
    h[11] = IDirect3DDevice9_CreateVertexShader(dev, vs11_d1rgb2, &vd1rgb2);
    h[12] = IDirect3DDevice9_CreateVertexShader(dev, vs20_fogif2, &v20if2);
    h[13] = IDirect3DDevice9_CreateVertexShader(dev, vs20_d1if, &v20d1if);
    h[14] = IDirect3DDevice9_CreateVertexShader(dev, vs11_d1two, &vd1two);
    h[15] = IDirect3DDevice9_CreateVertexShader(dev, vs20_d1mif, &v20d1mif);
    h[16] = IDirect3DDevice9_CreateVertexShader(dev, vs2x_d1pred0, &v2xp0);
    h[17] = IDirect3DDevice9_CreateVertexShader(dev, vs2x_d1pred1, &v2xp1);
    h[18] = IDirect3DDevice9_CreateVertexShader(dev, vs11_d1m33, &vm33a);
    h[19] = IDirect3DDevice9_CreateVertexShader(dev, vs11_m33only, &vm33);
    h[20] = IDirect3DDevice9_CreateVertexShader(dev, vs11_m32only, &vm32);
    h[21] = IDirect3DDevice9_CreateVertexShader(dev, vs11_m43only, &vm43);
    h[22] = IDirect3DDevice9_CreateVertexShader(dev, vs20_crs_d1, &vcrs);
    h[23] = IDirect3DDevice9_CreateVertexShader(dev, vs2x_setp, &vsetp);
    h[24] = IDirect3DDevice9_CreateVertexShader(dev, vs2x_predtmp, &vptmp);
    h[25] = IDirect3DDevice9_CreateVertexShader(dev, vs2x_plain, &vplain);
    for (int i = 0; i < 4; i++) vhl[i] = hl_shader(i);
    h[2] = IDirect3DDevice9_CreateVertexShader(dev, vs30_fog, &v30);
    h[3] = IDirect3DDevice9_CreatePixelShader(dev, ps20_v0, &p0);
    h[4] = IDirect3DDevice9_CreatePixelShader(dev, ps20_v1, &p1);
    h[5] = IDirect3DDevice9_CreatePixelShader(dev, ps30_v0, &p30);
    if (!from)
        printf("# FOG RasterCaps=%08lx PrimitiveMiscCaps=%08lx shaders=%08lx,%08lx,%08lx,%08lx,%08lx,%08lx,%08lx\n",
               (unsigned long)dc->RasterCaps, (unsigned long)dc->PrimitiveMiscCaps, (unsigned long)h[0],
               (unsigned long)h[1], (unsigned long)h[2], (unsigned long)h[3], (unsigned long)h[4], (unsigned long)h[5],
               (unsigned long)h[6]);
    if (!from)
        printf("# FOG shaders2=%08lx,%08lx,%08lx,%08lx\n", (unsigned long)h[7], (unsigned long)h[8], (unsigned long)h[9],
               (unsigned long)h[10]);
    if (!from) printf("# FOG shaders3=%08lx,%08lx,%08lx\n", (unsigned long)h[11], (unsigned long)h[12],
                      (unsigned long)h[13]);
    printf("# FOG shaders4=%08lx,%08lx,%08lx,%08lx VS20Caps=%08lx\n", (unsigned long)h[14],
                      (unsigned long)h[15], (unsigned long)h[16], (unsigned long)h[17],
                      (unsigned long)dc->VS20Caps.Caps);
    printf("# FOG shaders5=%08lx,%08lx,%08lx,%08lx\n", (unsigned long)h[18], (unsigned long)h[19],
                      (unsigned long)h[20], (unsigned long)h[21]);
    printf("# FOG shaders6=%08lx\n", (unsigned long)h[22]);
    printf("# FOG shaders7=%08lx,%08lx\n", (unsigned long)h[23], (unsigned long)h[24]);
    printf("# FOG shaders8=%08lx\n", (unsigned long)h[25]);
    IDirect3DDevice9_SetRenderTarget(dev, 0, crt);
    IDirect3DDevice9_SetPixelShader(dev, NULL);
    IDirect3DDevice9_SetVertexShader(dev, NULL);
    TSS(0, D3DTSS_TEXCOORDINDEX, 0);
    TSS(0, D3DTSS_COLOROP, D3DTOP_SELECTARG1); TSS(0, D3DTSS_COLORARG1, D3DTA_DIFFUSE);
    TSS(0, D3DTSS_ALPHAOP, D3DTOP_SELECTARG1); TSS(0, D3DTSS_ALPHAARG1, D3DTA_DIFFUSE);
    TSS(1, D3DTSS_COLOROP, D3DTOP_DISABLE);
    RS(D3DRS_LIGHTING, FALSE); RS(D3DRS_SPECULARENABLE, FALSE); RS(D3DRS_FOGCOLOR, 0x00FF0000);
    RS(D3DRS_VERTEXBLEND, D3DVBF_DISABLE); RS(D3DRS_INDEXEDVERTEXBLENDENABLE, FALSE);
    IDirect3DDevice9_SetTransform(dev, D3DTS_WORLD, &id);
    IDirect3DDevice9_SetTransform(dev, D3DTS_VIEW, &id);
    IDirect3DDevice9_SetTransform(dev, D3DTS_PROJECTION, &id);
    IDirect3DDevice9_SetVertexShaderConstantF(dev, 4, c4, 1);
    IDirect3DDevice9_SetVertexShaderConstantF(dev, 5, c5, 1);
    IDirect3DDevice9_SetVertexShaderConstantF(dev, 6, c6, 1);
    IDirect3DDevice9_SetVertexShaderConstantF(dev, 7, c7, 1);
    IDirect3DDevice9_SetVertexShaderConstantF(dev, 8, c8, 1);
    IDirect3DDevice9_SetVertexShaderConstantF(dev, 9, c9, 1);
    IDirect3DDevice9_SetVertexShaderConstantF(dev, 10, c10, 1);
    IDirect3DDevice9_SetVertexShaderConstantF(dev, 11, c11, 1);
    {
        /* 1. FG-2, FG-3, FG-6a: vertex fog of a point at camera (0.5, 0, 0.5): depth 0.5, range 0.7071 */
        struct fpt a = {0.5f, 0, 0.5f, 0xFF00FF00, 0x40000000}, b = {0, 0, 0.25f, 0xFF00FF00, 0x40000000};
        fog_state(FALSE, D3DFOG_NONE, D3DFOG_LINEAR, 0, 1, 1, FALSE);
        fog_draw("FOG s1 off vertex=LINEAR 0,1", fvf, &a, sizeof(a));
        for (int m = 0; m < 3; m++)
            for (int range = 0; range < 2; range++) {
                fog_state(TRUE, D3DFOG_NONE, modes[m], 0, 1, 1, range);
                sprintf(tag, "FOG s1 vertex=%s start=0 end=1 density=1 range=%d z=0.5 x=0.5", mn[modes[m]], range);
                fog_draw(tag, fvf, &a, sizeof(a));
            }
        fog_state(TRUE, D3DFOG_NONE, D3DFOG_LINEAR, 0, 0.25f, 1, FALSE);
        fog_draw("FOG s1 vertex=LINEAR start=0 end=0.25 z=0.5 (f=-1)", fvf, &a, sizeof(a));
        fog_state(TRUE, D3DFOG_NONE, D3DFOG_LINEAR, 0.75f, 1, 1, FALSE);
        fog_draw("FOG s1 vertex=LINEAR start=0.75 end=1 z=0.5 (f=2)", fvf, &a, sizeof(a));
        IDirect3DDevice9_SetTransform(dev, D3DTS_VIEW, &vw);
        fog_state(TRUE, D3DFOG_NONE, D3DFOG_LINEAR, 0, 1, 1, FALSE);
        fog_draw("FOG s1 vertex=LINEAR 0,1 view z+0.25 world z=0.25", fvf, &b, sizeof(b));
        IDirect3DDevice9_SetTransform(dev, D3DTS_VIEW, &id);
        /* 2. FG-6b: FOGVERTEXMODE NONE takes the specular alpha (0.25) */
        fog_state(TRUE, D3DFOG_NONE, D3DFOG_NONE, 0, 1, 1, FALSE);
        fog_draw("FOG s2 vertex=NONE spec.a=0.25 z=0.5", fvf, &a, sizeof(a));
        /* 9. FG-4: a diffuse alpha of 0.5 under vertex LINEAR f = 0.5 */
        a.diff = 0x8000FF00;
        fog_state(TRUE, D3DFOG_NONE, D3DFOG_LINEAR, 0, 1, 1, FALSE);
        fog_draw("FOG s9 vertex=LINEAR 0,1 diffuse.a=0.5 fogcolor.a=0 z=0.5", fvf, &a, sizeof(a));
        RS(D3DRS_FOGCOLOR, 0xFFFF0000);
        fog_draw("FOG s9 vertex=LINEAR 0,1 diffuse.a=0.5 fogcolor.a=1 z=0.5", fvf, &a, sizeof(a));
        RS(D3DRS_FOGCOLOR, 0x00FF0000);
        a.diff = 0xFF00FF00;
        /* 5. FG-3a: LINEAR with start = end = 0.5, depths 0.25 and 0.75, vertex and table (affine) */
        for (int t = 0; t < 2; t++)
            for (int k = 0; k < 2; k++) {
                struct fpt c = {0, 0, k ? 0.75f : 0.25f, 0xFF00FF00, 0x40000000};
                fog_state(TRUE, t ? D3DFOG_LINEAR : D3DFOG_NONE, t ? D3DFOG_NONE : D3DFOG_LINEAR, 0.5f, 0.5f, 1, FALSE);
                sprintf(tag, "FOG s5 %s=LINEAR start=end=0.5 z=%s", t ? "table" : "vertex", k ? "0.75" : "0.25");
                fog_draw(tag, fvf, &c, sizeof(c));
            }
        /* 6. FG-5: table LINEAR 0,1 (f = 0.75 at z 0.25) beside vertex EXP density 4 (f = 0.3679) */
        fog_state(TRUE, D3DFOG_LINEAR, D3DFOG_EXP, 0, 1, 4, FALSE);
        fog_draw("FOG s6 table=LINEAR 0,1 vertex=EXP density=4 z=0.25", fvf, &b, sizeof(b));
    }
    {
        /* 3. FG-6c: pre-transformed, specular alpha 0.25, whatever the vertex mode and range */
        struct tpt t = {50, 50, 0.5f, 1, 0xFF00FF00, 0x40000000};
        for (int k = 0; k < 3; k++) {
            fog_state(TRUE, D3DFOG_NONE, k ? D3DFOG_LINEAR : D3DFOG_NONE, 0, 1, 1, k == 2);
            sprintf(tag, "FOG s3 xyzrhw vertex=%s range=%d spec.a=0.25 z=0.5 rhw=1", k ? "LINEAR" : "NONE", k == 2);
            fog_draw(tag, tfvf, &t, sizeof(t));
        }
        /* 4. FG-7: table fog; untransformed at camera z 5 under a perspective projection (w 5, device z 0.8889),
         * untransformed at z 0.25 under identity, pre-transformed (z 0.3, rhw 0.2) under each projection */
        struct fpt u = {0, 0, 5, 0xFF00FF00, 0}, w = {0, 0, 0.25f, 0xFF00FF00, 0};
        t.z = 0.3f; t.rhw = 0.2f; t.spec = 0;
        IDirect3DDevice9_SetTransform(dev, D3DTS_PROJECTION, &pm);
        fog_state(TRUE, D3DFOG_LINEAR, D3DFOG_NONE, 0, 10, 1, FALSE);
        fog_draw("FOG s4 table=LINEAR 0,10 persp camera z=5", fvf, &u, sizeof(u));
        fog_state(TRUE, D3DFOG_EXP, D3DFOG_NONE, 0, 10, 0.1f, FALSE);
        fog_draw("FOG s4 table=EXP density=0.1 persp camera z=5", fvf, &u, sizeof(u));
        fog_state(TRUE, D3DFOG_LINEAR, D3DFOG_NONE, 0, 10, 1, FALSE);
        fog_draw("FOG s4 table=LINEAR 0,10 persp xyzrhw z=0.3 rhw=0.2", tfvf, &t, sizeof(t));
        IDirect3DDevice9_SetTransform(dev, D3DTS_PROJECTION, &id);
        fog_state(TRUE, D3DFOG_LINEAR, D3DFOG_NONE, 0, 1, 1, FALSE);
        fog_draw("FOG s4 table=LINEAR 0,1 identity z=0.25", fvf, &w, sizeof(w));
        fog_draw("FOG s4 table=LINEAR 0,1 identity xyzrhw z=0.3 rhw=0.2", tfvf, &t, sizeof(t));
    }
    {
        /* 7. FG-6d, FG-6e, FG-9: vs_1_1 with oFog = 0.25, oD0 green and oD1 alpha 0.75, and without oFog;
         * 8. FG-8: ps_2_0 and ps_3_0 (with vs_3_0) after vertex fog */
        static const float pt[3] = {0, 0, 0.5f};
        static const struct { const char *name; int vs, ps; } cs[] = {
            {"vs11_fog ff", 0, -1}, {"vs11_nofog ff", 1, -1}, {"vs11_fog ps20_v1", 0, 1}, {"vs11_nofog ps20_v1", 1, 1},
            {"vs11_fog ps20_v0", 0, 0}, {"vs30_fog ps30_v0", 2, 2}, {"vs11_fogf ff", 3, -1}, {"vs11_fogf ps20_v1", 3, 1},
            {"vs11_fogf ps20_v0", 3, 0}, {"vs11_d1rgb ff", 4, -1}, {"vs11_nod1 ff", 5, -1},
            {"vs30_nofog ff", 6, -1}, {"vs30_nofog ps20_v0", 6, 0}, {"vs30_fog ps20_v0", 2, 0}, {"vs30_fog ff", 2, -1}};
        IDirect3DVertexShader9 *vs[7] = {vfog, vnofog, v30, vfogf, vd1rgb, vnod1, v30nf};
        IDirect3DPixelShader9 *ps[3] = {p0, p1, p30};
        for (int m = 0; m < 3; m++)
            for (size_t k = 0; k < sizeof(cs) / sizeof(cs[0]); k++) {
                if (!vs[cs[k].vs] || (cs[k].ps >= 0 && !ps[cs[k].ps])) continue;
                fog_state(m < 2, D3DFOG_NONE, m == 1 ? D3DFOG_LINEAR : D3DFOG_NONE, 0, 1, 1, FALSE);
                IDirect3DDevice9_SetVertexShader(dev, vs[cs[k].vs]);
                IDirect3DDevice9_SetPixelShader(dev, cs[k].ps >= 0 ? ps[cs[k].ps] : NULL);
                sprintf(tag, "FOG s%d %s vertex=%s z=0.5", cs[k].ps == 1 ? 7 : cs[k].ps >= 0 ? 8 : 7, cs[k].name,
                        m == 2 ? "OFF" : m ? "LINEAR" : "NONE");
                fog_draw(tag, D3DFVF_XYZ, pt, sizeof(pt));
            }
        IDirect3DDevice9_SetVertexShader(dev, NULL);
        IDirect3DDevice9_SetPixelShader(dev, NULL);
    }
    {
        /* 7 (FG-6e): vs20_fogif with b0 FALSE and TRUE, vertex fog LINEAR and fog off, fixed-function pixel stage */
        static const float pt[3] = {0, 0, 0.5f};
        BOOL bv;
        IDirect3DVertexShader9 *const ifs[3] = {v20if, v20if2, v20d1if};
        static const char *const ifn[3] = {"vs20_fogif", "vs20_fogif2", "vs20_d1if"};
        for (int s = 0; s < 3; s++)
            for (int m = 1; m < 3 && ifs[s]; m++)
                for (int b = 0; b < 2; b++) {
                    bv = b;
                    fog_state(m < 2, D3DFOG_NONE, D3DFOG_LINEAR, 0, 1, 1, FALSE);
                    IDirect3DDevice9_SetVertexShaderConstantB(dev, 0, &bv, 1);
                    IDirect3DDevice9_SetVertexShader(dev, ifs[s]);
                    IDirect3DDevice9_SetPixelShader(dev, NULL);
                    sprintf(tag, "FOG s7 %s b0=%d ff vertex=%s z=0.5", ifn[s], b, m == 2 ? "OFF" : "LINEAR");
                    fog_draw(tag, D3DFVF_XYZ, pt, sizeof(pt));
                }
        /* run after run 16 (FG-6e): vs20_fogif2 with b0 FALSE straight after its b0 TRUE draw (oFog 0.6), vertex
         * fog LINEAR: f = 0.6 if WARP keeps the oFog the previous draw wrote */
        for (int b = 1; b >= 0 && v20if2; b--) {
            bv = b;
            fog_state(TRUE, D3DFOG_NONE, D3DFOG_LINEAR, 0, 1, 1, FALSE);
            IDirect3DDevice9_SetVertexShaderConstantB(dev, 0, &bv, 1);
            IDirect3DDevice9_SetVertexShader(dev, v20if2);
            IDirect3DDevice9_SetPixelShader(dev, NULL);
            sprintf(tag, "FOG s7 vs20_fogif2 b0=%d %s ff vertex=LINEAR z=0.5", b, b ? "first" : "after-b0=1");
            fog_draw(tag, D3DFVF_XYZ, pt, sizeof(pt));
        }
        /* third run (FG-6e): oD1 written under .xyz from c7 (alpha 0.5) */
        for (int m = 0; m < 2 && vd1rgb2; m++) {
            fog_state(TRUE, D3DFOG_NONE, m ? D3DFOG_LINEAR : D3DFOG_NONE, 0, 1, 1, FALSE);
            IDirect3DDevice9_SetVertexShader(dev, vd1rgb2);
            IDirect3DDevice9_SetPixelShader(dev, NULL);
            sprintf(tag, "FOG s7 vs11_d1rgb2 ff vertex=%s z=0.5", m ? "LINEAR" : "NONE");
            fog_draw(tag, D3DFVF_XYZ, pt, sizeof(pt));
        }
        /* fourth run (FG-6e corners): each shader with the fixed-function pixel stage under vertex fog NONE and
         * LINEAR (the pixel's green is f), and with ps20_v1 and fog off (the pixel's alpha is v1.w), b0 FALSE and
         * TRUE for vs20_d1mif */
        {
            IDirect3DVertexShader9 *const cv[18] = {vd1rgb, vd1rgb2, vd1two, v20d1mif, v20d1mif, v2xp0, v2xp1,
                                                    vm33a, vm33, vm32, vm43, vcrs, vsetp, vptmp, vplain, vhl[0], vhl[1], vhl[2]};
            static const char *const cn[18] = {"vs11_d1rgb", "vs11_d1rgb2", "vs11_d1two", "vs20_d1mif b0=0",
                                               "vs20_d1mif b0=1", "vs2x_d1pred0", "vs2x_d1pred1", "vs11_d1m33",
                                               "vs11_m33only", "vs11_m32only", "vs11_m43only", "vs20_crs_d1",
                                               "vs2x_setp", "vs2x_predtmp", "vs2x_plain", "hl2a_predicate",
                                               "hl2a_flatten", "hl2a_select"};
            for (int s = 0; s < 18; s++) {
                IDirect3DVertexShader9 *v = cv[s];
                if (!v) continue;
                bv = s == 4;
                IDirect3DDevice9_SetVertexShaderConstantB(dev, 0, &bv, 1);
                for (int m = 0; m < 3; m++) {
                    if (m < 2 && s < 2) continue;
                    if (m == 2 && !p1) continue;
                    fog_state(m < 2, D3DFOG_NONE, m ? D3DFOG_LINEAR : D3DFOG_NONE, 0, 1, 1, FALSE);
                    IDirect3DDevice9_SetVertexShader(dev, v);
                    IDirect3DDevice9_SetPixelShader(dev, m == 2 ? p1 : NULL);
                    sprintf(tag, "FOG s7 %s %s z=0.5", cn[s],
                            m == 2 ? "ps20_v1 fog=off" : m ? "ff vertex=LINEAR" : "ff vertex=NONE");
                    fog_draw(tag, D3DFVF_XYZ, pt, sizeof(pt));
                }
            }
            IDirect3DDevice9_SetPixelShader(dev, NULL);
        }
        bv = FALSE;
        IDirect3DDevice9_SetVertexShaderConstantB(dev, 0, &bv, 1);
        IDirect3DDevice9_SetVertexShader(dev, NULL);
    }
    {
        /* 10. FG-9: the fixed-function vertex pipeline with ps_2_0 reading v1 (specular alpha 0.25), fog off, vertex
         * LINEAR 0,1 and table LINEAR 0,1 at z 0.5; 11. FG-1: mode values outside 0 to 3 */
        struct fpt e = {0, 0, 0.5f, 0xFF00FF00, 0x40000000};
        static const char *const fm[3] = {"off", "vertex=LINEAR", "table=LINEAR"};
        for (int m = 0; m < 3 && p1; m++) {
            fog_state(m > 0, m == 2 ? D3DFOG_LINEAR : D3DFOG_NONE, m == 1 ? D3DFOG_LINEAR : D3DFOG_NONE, 0, 1, 1, FALSE);
            IDirect3DDevice9_SetPixelShader(dev, p1);
            sprintf(tag, "FOG s10 ff ps20_v1 %s spec.a=0.25 z=0.5", fm[m]);
            fog_draw(tag, fvf, &e, sizeof(e));
            IDirect3DDevice9_SetPixelShader(dev, NULL);
        }
        fog_state(TRUE, 4, D3DFOG_NONE, 0, 1, 1, FALSE);
        fog_draw("FOG s11 table=4 vertex=NONE spec.a=0.25 z=0.5", fvf, &e, sizeof(e));
        fog_state(TRUE, D3DFOG_NONE, 4, 0, 1, 1, FALSE);
        fog_draw("FOG s11 table=NONE vertex=4 spec.a=0.25 z=0.5", fvf, &e, sizeof(e));
    }
    fog_state(FALSE, D3DFOG_NONE, D3DFOG_NONE, 0, 1, 1, FALSE);
}

static int probe(void)
{
    D3DPRESENT_PARAMETERS pp = {0};
    D3DCAPS9 dc;
    IDirect3DPixelShader9 *praw = NULL;
    HRESULT hr;
    HWND w = CreateWindowA("static", "ffprobe4", WS_OVERLAPPEDWINDOW, 0, 0, 64, 64, 0, 0, 0, 0);
    d3d = Direct3DCreate9(D3D_SDK_VERSION);
    if (!d3d) { printf("ffprobe4 no-d3d9\n"); return 1; }
    pp.Windowed = TRUE; pp.SwapEffect = D3DSWAPEFFECT_DISCARD; pp.BackBufferWidth = 64;
    pp.BackBufferHeight = 64; pp.BackBufferFormat = D3DFMT_A8R8G8B8; pp.hDeviceWindow = w;
    hr = IDirect3D9_CreateDevice(d3d, 0, D3DDEVTYPE_HAL, w, D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, &dev);
    if (FAILED(hr)) { printf("ffprobe4 createdevice=%08lx\n", (unsigned long)hr); return 1; }
    IDirect3DDevice9_GetDeviceCaps(dev, &dc);
    if (!from) printf("# ffprobe 4; software device caps: MaxVertexBlendMatrices=%lu MaxVertexBlendMatrixIndex=%lu "
           "VertexProcessingCaps=%08lx\n", (unsigned long)dc.MaxVertexBlendMatrices,
           (unsigned long)dc.MaxVertexBlendMatrixIndex, (unsigned long)dc.VertexProcessingCaps);
    RS(D3DRS_LIGHTING, FALSE); RS(D3DRS_ZENABLE, FALSE); RS(D3DRS_CULLMODE, D3DCULL_NONE);
    RS(D3DRS_SPECULARENABLE, FALSE); RS(D3DRS_FOGENABLE, FALSE);
    if (FAILED(IDirect3DDevice9_CreateRenderTarget(dev, 100, 100, ffmt, D3DMULTISAMPLE_NONE, 0, FALSE, &frt, NULL))) {
        ffmt = D3DFMT_A16B16G16R16F;
        if (FAILED(IDirect3DDevice9_CreateRenderTarget(dev, 100, 100, ffmt, D3DMULTISAMPLE_NONE, 0, FALSE, &frt, NULL))) {
            printf("B2 no float render target\n");
            return 1;
        }
    }
    IDirect3DDevice9_CreateOffscreenPlainSurface(dev, 100, 100, ffmt, D3DPOOL_SYSTEMMEM, &fsys, NULL);
    hr = IDirect3DDevice9_CreatePixelShader(dev, ps20raw, &praw);
    if (FAILED(hr) || !fsys) { printf("B2 setup create=%08lx\n", (unsigned long)hr); return 1; }
    if (!from) printf("# part B2 rt=%s\n", ffmt == D3DFMT_A32B32G32R32F ? "A32B32G32R32F" : "A16B16G16R16F");
    IDirect3DDevice9_SetRenderTarget(dev, 0, frt);
    TSS(0, D3DTSS_TEXTURETRANSFORMFLAGS, D3DTTFF_DISABLE);
    IDirect3DDevice9_SetPixelShader(dev, praw);
    b2();
    fogset(&dc);
    printf("# ffprobe4 done\n");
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
        printf("# ffprobe4 parent setup error=%lu\n", (unsigned long)GetLastError());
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
            printf("# ffprobe4 child create error=%lu\n", (unsigned long)GetLastError());
            return 1;
        }
        w = WaitForSingleObject(pi.hProcess, 60000);
        if (w == WAIT_TIMEOUT) { TerminateProcess(pi.hProcess, 1); WaitForSingleObject(pi.hProcess, 5000); }
        GetExitCodeProcess(pi.hProcess, &code);
        CloseHandle(pi.hThread); CloseHandle(pi.hProcess);
        if (w != WAIT_TIMEOUT && code <= 1) return (int)code;
        if (prog->idx < next) {
            printf("# ffprobe4 %s outside a case code=%08lx\n", w == WAIT_TIMEOUT ? "hung" : "crashed", (unsigned long)code);
            return 1;
        }
        if (w == WAIT_TIMEOUT) printf("%s hung (killed after 60 s)\n", prog->tag);
        else if (!prog->reported) printf("%s crashed code=%08lx at=unknown\n", prog->tag, (unsigned long)code);
        next = prog->idx + 1;
    }
    printf("# ffprobe4 stopped after 64 crashes\n");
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
    if (from) printf("# ffprobe4 restarted at case %ld\n", (long)from);
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    SetUnhandledExceptionFilter(crashed);
    return probe();
}