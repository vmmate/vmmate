/* d3d9copy: pixel-checking probe of the Direct3D 9 copy paths older games use.
 *
 * Groups:
 *   A. StretchRect from DXT1..DXT5, A8R8G8B8, X8R8G8B8, R5G6B5 DEFAULT texture levels
 *      into a 64x64 3-level D3DUSAGE_RENDERTARGET X8R8G8B8 texture (ColorFill magenta):
 *      1 whole L0 (NULL rects), 2 aligned partial (8,12,40,52)->(4,0,36,40),
 *      3 unaligned partial (5,7,38,50)->(11,3,44,46), 4 2x enlarge (0,0,32,32)->whole,
 *      5 halve whole->(16,16,48,48) (non-block-edge samples), 6 L1->L1, 7 L2->L0 4x,
 *      8 D3DTEXF_LINEAR whole same size; read back via GetRenderTargetData.
 *   B. Refusals (must return D3DERR_INVALIDCALL and leave destination unchanged):
 *      StretchRect DXT1 DEFAULT->DXT1 non-RT, DXT1 DEFAULT->X8R8G8B8 non-RT,
 *      StretchRect SYSTEMMEM src; UpdateSurface diff format (DXT1->X8R8G8B8 RT),
 *      UpdateSurface DEFAULT src, UpdateSurface unaligned DXT1 rect (5,7,38,50),
 *      UpdateSurface SYSTEMMEM dst, UpdateSurface locked src, UpdateSurface locked dst.
 *   C. UpdateSurface for DXT1..DXT5 + X8R8G8B8: whole L0 and aligned partial
 *      (8,12,40,52)->(4,0), verified via StretchRect to X8R8G8B8 RT + readback.
 *      A never-written source copies black; a DC on level 1 blocks level 1 only.
 *   D. GDI TextOutA ("GL-01", 16px Arial, transparent bg, white) at (4,4) over a
 *      copied plate: lockable X8R8G8B8 render target (StretchRect from DXT1 L0) and
 *      D3DUSAGE_DYNAMIC X8R8G8B8 texture level (LockRect plate).
 *   E. If d3dx9_43.dll loads: D3DXLoadSurfaceFromSurface (D3DX_FILTER_NONE) from
 *      DXT1 DEFAULT L0 into X8R8G8B8 RT L0 and into a SYSTEMMEM X8R8G8B8 surface.
 *   F. If a Sketchpad.fx path is passed and D3DXCreateEffectFromFileA succeeds:
 *      exact reproduction of Orbiter 2024's Sketchpad StretchRect on 64x64 and 256x256
 *      X8R8G8B8 RENDERTARGET|AUTOGENMIPMAP (Mips=0) targets.
 *   G. Bound 64x64 X8R8G8B8 render target clear ordering with UpdateSurface (green 32x32
 *      SYSTEMMEM source): Clear magenta + UpdateSurface(NULL, NULL), Clear + UpdateSurface
 *      to (16,16) with a rect, and Clear + UpdateSurface + second Clear (all magenta).
 *
 * Build (mingw-w64, no d3dx9 headers needed):
 *   x86_64-w64-mingw32-gcc -O2 -Wall -o d3d9copy.exe tests/engine/d3d9copy.c -ld3d9 -lgdi32 -luser32
 *   (i686-w64-mingw32-gcc for 32-bit)
 * Run:
 *   d3d9copy.exe [Sketchpad.fx path]
 * Exit: 0 pass, 1 fail, 2 no IDirect3D9, 3 no device.
 */
#define COBJMACROS
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <d3d9.h>

#define BASE_SIZE    64
#define BASE_LEVELS  3
#define MAX_DIM      256
#define TOL          2
#define MAGENTA_ARGB 0xFFFF00FFu
#define MAGENTA_RGB  0x00FF00FFu
#define GREEN_ARGB   0xFF00FF00u
#define GREEN_RGB    0x0000FF00u
/* Sentinel RGB565 (R=31, G=62, B=0 -> 0xFFF800): outside pattern channel ranges [2..29, 4..59, 2..29]. */
#define SENTINEL_565 ((WORD)0xFFE0u)

#define D3DX_FILTER_NONE      0x00000001u
#define D3DXFX_DONOTSAVESTATE 0x00000001u
#define D3DXERR_INVALIDDATA   ((HRESULT)0x88760B59u)

/* Orbiter 2024 Sketchpad feature switches (OVP/D3D9Client/D3D9Pad.h) */
#define SKPSW_TEXTURE 0x000000FFu
#define SKPSW_CENTER  0x80000000u

/* Hand-declared minimal D3DX9 types and COM vtables (no d3dx9 headers required). */
typedef const char *MY_D3DXHANDLE;

typedef struct MY_D3DXVECTOR3 {
    float x, y, z;
} MY_D3DXVECTOR3;

typedef struct MY_D3DXVECTOR4 {
    float x, y, z, w;
} MY_D3DXVECTOR4;

typedef struct MY_ID3DXBuffer MY_ID3DXBuffer;
typedef struct MY_ID3DXBufferVtbl {
    HRESULT (STDMETHODCALLTYPE *QueryInterface)(MY_ID3DXBuffer *This, REFIID riid, void **out);
    ULONG   (STDMETHODCALLTYPE *AddRef)(MY_ID3DXBuffer *This);
    ULONG   (STDMETHODCALLTYPE *Release)(MY_ID3DXBuffer *This);
    void *  (STDMETHODCALLTYPE *GetBufferPointer)(MY_ID3DXBuffer *This);
    DWORD   (STDMETHODCALLTYPE *GetBufferSize)(MY_ID3DXBuffer *This);
} MY_ID3DXBufferVtbl;

struct MY_ID3DXBuffer {
    const MY_ID3DXBufferVtbl *lpVtbl;
};

typedef struct MY_ID3DXEffect MY_ID3DXEffect;
typedef struct MY_ID3DXEffectVtbl {
    /* IUnknown (slots 0..2) */
    HRESULT (STDMETHODCALLTYPE *QueryInterface)(MY_ID3DXEffect *This, REFIID riid, void **out);
    ULONG   (STDMETHODCALLTYPE *AddRef)(MY_ID3DXEffect *This);
    ULONG   (STDMETHODCALLTYPE *Release)(MY_ID3DXEffect *This);
    /* ID3DXBaseEffect (slots 3..56) */
    void *pad_03; /* GetDesc */
    void *pad_04; /* GetParameterDesc */
    void *pad_05; /* GetTechniqueDesc */
    void *pad_06; /* GetPassDesc */
    void *pad_07; /* GetFunctionDesc */
    void *pad_08; /* GetParameter */
    MY_D3DXHANDLE (STDMETHODCALLTYPE *GetParameterByName)(MY_ID3DXEffect *This, MY_D3DXHANDLE param, const char *name);
    void *pad_10; /* GetParameterBySemantic */
    void *pad_11; /* GetParameterElement */
    void *pad_12; /* GetTechnique */
    MY_D3DXHANDLE (STDMETHODCALLTYPE *GetTechniqueByName)(MY_ID3DXEffect *This, const char *name);
    void *pad_14; /* GetPass */
    void *pad_15; /* GetPassByName */
    void *pad_16; /* GetFunction */
    void *pad_17; /* GetFunctionByName */
    void *pad_18; /* GetAnnotation */
    void *pad_19; /* GetAnnotationByName */
    HRESULT (STDMETHODCALLTYPE *SetValue)(MY_ID3DXEffect *This, MY_D3DXHANDLE param, const void *data, UINT bytes);
    void *pad_21; /* GetValue */
    HRESULT (STDMETHODCALLTYPE *SetBool)(MY_ID3DXEffect *This, MY_D3DXHANDLE param, BOOL b);
    void *pad_23; /* GetBool */
    void *pad_24; /* SetBoolArray */
    void *pad_25; /* GetBoolArray */
    void *pad_26; /* SetInt */
    void *pad_27; /* GetInt */
    void *pad_28; /* SetIntArray */
    void *pad_29; /* GetIntArray */
    HRESULT (STDMETHODCALLTYPE *SetFloat)(MY_ID3DXEffect *This, MY_D3DXHANDLE param, FLOAT f);
    void *pad_31; /* GetFloat */
    void *pad_32; /* SetFloatArray */
    void *pad_33; /* GetFloatArray */
    HRESULT (STDMETHODCALLTYPE *SetVector)(MY_ID3DXEffect *This, MY_D3DXHANDLE param, const MY_D3DXVECTOR4 *vec);
    void *pad_35; /* GetVector */
    void *pad_36; /* SetVectorArray */
    void *pad_37; /* GetVectorArray */
    HRESULT (STDMETHODCALLTYPE *SetMatrix)(MY_ID3DXEffect *This, MY_D3DXHANDLE param, const D3DMATRIX *mat);
    void *pad_39; /* GetMatrix */
    void *pad_40; /* SetMatrixArray */
    void *pad_41; /* GetMatrixArray */
    void *pad_42; /* SetMatrixPointerArray */
    void *pad_43; /* GetMatrixPointerArray */
    void *pad_44; /* SetMatrixTranspose */
    void *pad_45; /* GetMatrixTranspose */
    void *pad_46; /* SetMatrixTransposeArray */
    void *pad_47; /* GetMatrixTransposeArray */
    void *pad_48; /* SetMatrixTransposePointerArray */
    void *pad_49; /* GetMatrixTransposePointerArray */
    void *pad_50; /* SetString */
    void *pad_51; /* GetString */
    HRESULT (STDMETHODCALLTYPE *SetTexture)(MY_ID3DXEffect *This, MY_D3DXHANDLE param, IDirect3DBaseTexture9 *tex);
    void *pad_53; /* GetTexture */
    void *pad_54; /* GetPixelShader */
    void *pad_55; /* GetVertexShader */
    void *pad_56; /* SetArrayRange */
    /* ID3DXEffect (slots 57..67) */
    void *pad_57; /* GetPool */
    HRESULT (STDMETHODCALLTYPE *SetTechnique)(MY_ID3DXEffect *This, MY_D3DXHANDLE tech);
    void *pad_59; /* GetCurrentTechnique */
    void *pad_60; /* ValidateTechnique */
    void *pad_61; /* FindNextValidTechnique */
    void *pad_62; /* IsParameterUsed */
    HRESULT (STDMETHODCALLTYPE *Begin)(MY_ID3DXEffect *This, UINT *passes, DWORD flags);
    HRESULT (STDMETHODCALLTYPE *BeginPass)(MY_ID3DXEffect *This, UINT pass);
    HRESULT (STDMETHODCALLTYPE *CommitChanges)(MY_ID3DXEffect *This);
    HRESULT (STDMETHODCALLTYPE *EndPass)(MY_ID3DXEffect *This);
    HRESULT (STDMETHODCALLTYPE *End)(MY_ID3DXEffect *This);
} MY_ID3DXEffectVtbl;

struct MY_ID3DXEffect {
    const MY_ID3DXEffectVtbl *lpVtbl;
};

typedef HRESULT (WINAPI *PFN_D3DXLoadSurfaceFromSurface)(
    IDirect3DSurface9 *pDestSurface,
    const PALETTEENTRY *pDestPalette,
    const RECT *pDestRect,
    IDirect3DSurface9 *pSrcSurface,
    const PALETTEENTRY *pSrcPalette,
    const RECT *pSrcRect,
    DWORD Filter,
    D3DCOLOR ColorKey);

typedef HRESULT (WINAPI *PFN_D3DXCreateEffectFromFileA)(
    IDirect3DDevice9 *pDevice,
    const char *pSrcFile,
    const void *pDefines,
    void *pInclude,
    DWORD Flags,
    void *pPool,
    MY_ID3DXEffect **ppEffect,
    MY_ID3DXBuffer **ppCompilationErrors);

/* Orbiter 2024 SkpVtx (OVP/D3D9Client/D3D9Pad.h) and SketchpadDecl (D3D9Util.h) */
typedef struct SkpVtx {
    float x, y, l;
    float nx, ny;
    float px, py;
    DWORD clr, fnc;
} SkpVtx;

typedef struct FmtInfo {
    D3DFORMAT fmt;
    const char *name;
    int compressed;
} FmtInfo;

static const FmtInfo g_all_fmts[] = {
    { D3DFMT_DXT1,     "DXT1",     1 },
    { D3DFMT_DXT2,     "DXT2",     1 },
    { D3DFMT_DXT3,     "DXT3",     1 },
    { D3DFMT_DXT4,     "DXT4",     1 },
    { D3DFMT_DXT5,     "DXT5",     1 },
    { D3DFMT_A8R8G8B8, "A8R8G8B8", 0 },
    { D3DFMT_X8R8G8B8, "X8R8G8B8", 0 },
    { D3DFMT_R5G6B5,   "R5G6B5",   0 },
};

static const FmtInfo g_update_fmts[] = {
    { D3DFMT_DXT1,     "DXT1",     1 },
    { D3DFMT_DXT2,     "DXT2",     1 },
    { D3DFMT_DXT3,     "DXT3",     1 },
    { D3DFMT_DXT4,     "DXT4",     1 },
    { D3DFMT_DXT5,     "DXT5",     1 },
    { D3DFMT_X8R8G8B8, "X8R8G8B8", 0 },
};

static int g_checks = 0;
static int g_fails = 0;
static DWORD g_readbuf[MAX_DIM * MAX_DIM];

static void pass_check(void)
{
    g_checks++;
}

static void fail_hr(const char *tag, HRESULT got, HRESULT want)
{
    g_checks++;
    g_fails++;
    printf("FAIL %s: got hr=0x%08lx want hr=0x%08lx\n",
           tag, (unsigned long)(DWORD)got, (unsigned long)(DWORD)want);
    fflush(stdout);
}

static void fail_px(const char *tag, int x, int y, DWORD got, DWORD want, int bad, int total)
{
    g_checks++;
    g_fails++;
    printf("FAIL %s: got 0x%06lx want 0x%06lx at (%d,%d) (%d/%d bad)\n",
           tag, (unsigned long)(got & 0x00FFFFFFu), (unsigned long)(want & 0x00FFFFFFu),
           x, y, bad, total);
    fflush(stdout);
}

static void fail_msg(const char *tag, const char *got, const char *want)
{
    g_checks++;
    g_fails++;
    printf("FAIL %s: got %s want %s\n", tag, got, want);
    fflush(stdout);
}

static void skip_case(const char *tag, const char *reason)
{
    printf("SKIP %s: %s\n", tag, reason);
    fflush(stdout);
}

/* Bijective RGB565 per (level, bx, by) for level in [0..3], bx,by in [0..63].
 * Channels stay in r5=[2..29], g6=[4..59], b5=[2..29] (43904 colours; gcd(19753,43904)=1):
 * never black, never magenta, never white, and distinct across every block and mip level.
 */
static WORD pattern_565(int level, int bx, int by)
{
    unsigned id = (unsigned)(level * 4096 + by * 64 + bx);
    unsigned v = (id * 19753u + 1357u) % 43904u;
    unsigned r5 = 2u + (v % 28u);
    unsigned g6 = 4u + ((v / 28u) % 56u);
    unsigned b5 = 2u + (v / (28u * 56u));
    return (WORD)((r5 << 11) | (g6 << 5) | b5);
}

static DWORD rgb565_to_888(WORD c)
{
    DWORD r5 = (c >> 11) & 0x1Fu;
    DWORD g6 = (c >> 5) & 0x3Fu;
    DWORD b5 = c & 0x1Fu;
    DWORD r8 = (r5 << 3) | (r5 >> 2);
    DWORD g8 = (g6 << 2) | (g6 >> 4);
    DWORD b8 = (b5 << 3) | (b5 >> 2);
    return (r8 << 16) | (g8 << 8) | b8;
}

static DWORD pattern_888(int level, int bx, int by)
{
    return rgb565_to_888(pattern_565(level, bx, by));
}

static int rgb_close(DWORD a, DWORD b, int tol)
{
    int dr = (int)((a >> 16) & 0xFFu) - (int)((b >> 16) & 0xFFu);
    int dg = (int)((a >> 8) & 0xFFu) - (int)((b >> 8) & 0xFFu);
    int db = (int)(a & 0xFFu) - (int)(b & 0xFFu);
    if (dr < 0) dr = -dr;
    if (dg < 0) dg = -dg;
    if (db < 0) db = -db;
    return dr <= tol && dg <= tol && db <= tol;
}

static void write_dxt_block(BYTE *dst, D3DFORMAT fmt, WORD c565)
{
    BYTE *cb = dst;
    if (fmt == D3DFMT_DXT2 || fmt == D3DFMT_DXT3) {
        memset(dst, 0xFF, 8);
        cb = dst + 8;
    } else if (fmt == D3DFMT_DXT4 || fmt == D3DFMT_DXT5) {
        dst[0] = 0xFF;
        dst[1] = 0xFF;
        memset(dst + 2, 0x00, 6);
        cb = dst + 8;
    }
    cb[0] = (BYTE)(c565 & 0xFFu);
    cb[1] = (BYTE)((c565 >> 8) & 0xFFu);
    cb[2] = cb[0];
    cb[3] = cb[1];
    cb[4] = 0;
    cb[5] = 0;
    cb[6] = 0;
    cb[7] = 0;
}

/* Fill one locked mip level with either the (level, bx, by) block pattern (solid == 0)
 * or a uniform RGB565 colour (solid != 0, colour in solid_c565).
 */
static void fill_locked_level(const D3DLOCKED_RECT *lr, D3DFORMAT fmt, int dim,
                              int level, int solid, WORD solid_c565)
{
    int bx, by, x, y;
    int blocks = dim / 4;
    if (fmt == D3DFMT_DXT1 || fmt == D3DFMT_DXT2 || fmt == D3DFMT_DXT3 ||
        fmt == D3DFMT_DXT4 || fmt == D3DFMT_DXT5) {
        int bsz = (fmt == D3DFMT_DXT1) ? 8 : 16;
        for (by = 0; by < blocks; by++) {
            BYTE *row = (BYTE *)lr->pBits + by * lr->Pitch;
            for (bx = 0; bx < blocks; bx++) {
                WORD c = solid ? solid_c565 : pattern_565(level, bx, by);
                write_dxt_block(row + bx * bsz, fmt, c);
            }
        }
    } else if (fmt == D3DFMT_R5G6B5) {
        for (y = 0; y < dim; y++) {
            WORD *row = (WORD *)((BYTE *)lr->pBits + y * lr->Pitch);
            for (x = 0; x < dim; x++) {
                row[x] = solid ? solid_c565 : pattern_565(level, x / 4, y / 4);
            }
        }
    } else {
        /* A8R8G8B8 or X8R8G8B8 */
        for (y = 0; y < dim; y++) {
            DWORD *row = (DWORD *)((BYTE *)lr->pBits + y * lr->Pitch);
            for (x = 0; x < dim; x++) {
                WORD c = solid ? solid_c565 : pattern_565(level, x / 4, y / 4);
                row[x] = 0xFF000000u | rgb565_to_888(c);
            }
        }
    }
}

static int format_supported(IDirect3D9 *d3d, D3DFORMAT fmt)
{
    HRESULT hr = IDirect3D9_CheckDeviceFormat(d3d, D3DADAPTER_DEFAULT, D3DDEVTYPE_HAL,
                                              D3DFMT_X8R8G8B8, 0, D3DRTYPE_TEXTURE, fmt);
    return SUCCEEDED(hr);
}

/* Create a SYSTEMMEM texture, fill all levels, and optionally upload via UpdateTexture to DEFAULT. */
static HRESULT create_filled_tex(IDirect3DDevice9 *dev, int dim, int levels, D3DFORMAT fmt,
                                 int solid, WORD solid_c565,
                                 IDirect3DTexture9 **out_sys, IDirect3DTexture9 **out_def)
{
    IDirect3DTexture9 *sys = NULL, *def = NULL;
    HRESULT hr;
    int lvl;

    if (out_sys) *out_sys = NULL;
    if (out_def) *out_def = NULL;

    hr = IDirect3DDevice9_CreateTexture(dev, (UINT)dim, (UINT)dim, (UINT)levels, 0,
                                        fmt, D3DPOOL_SYSTEMMEM, &sys, NULL);
    if (FAILED(hr)) return hr;

    for (lvl = 0; lvl < levels; lvl++) {
        D3DLOCKED_RECT lr;
        hr = IDirect3DTexture9_LockRect(sys, (UINT)lvl, &lr, NULL, 0);
        if (FAILED(hr)) {
            IDirect3DTexture9_Release(sys);
            return hr;
        }
        fill_locked_level(&lr, fmt, dim >> lvl, lvl, solid, solid_c565);
        IDirect3DTexture9_UnlockRect(sys, (UINT)lvl);
    }

    if (out_def) {
        hr = IDirect3DDevice9_CreateTexture(dev, (UINT)dim, (UINT)dim, (UINT)levels, 0,
                                            fmt, D3DPOOL_DEFAULT, &def, NULL);
        if (FAILED(hr)) {
            IDirect3DTexture9_Release(sys);
            return hr;
        }
        hr = IDirect3DDevice9_UpdateTexture(dev, (IDirect3DBaseTexture9 *)sys,
                                            (IDirect3DBaseTexture9 *)def);
        if (FAILED(hr)) {
            IDirect3DTexture9_Release(def);
            IDirect3DTexture9_Release(sys);
            return hr;
        }
        *out_def = def;
    }

    if (out_sys) {
        *out_sys = sys;
    } else {
        IDirect3DTexture9_Release(sys);
    }
    return D3D_OK;
}

static HRESULT readback_rt(IDirect3DDevice9 *dev, IDirect3DSurface9 *rt, int w, int h, DWORD *dst)
{
    IDirect3DSurface9 *sys = NULL;
    D3DLOCKED_RECT lr;
    HRESULT hr;
    int y;

    hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, (UINT)w, (UINT)h, D3DFMT_X8R8G8B8,
                                                      D3DPOOL_SYSTEMMEM, &sys, NULL);
    if (FAILED(hr)) return hr;

    hr = IDirect3DDevice9_GetRenderTargetData(dev, rt, sys);
    if (SUCCEEDED(hr)) hr = IDirect3DSurface9_LockRect(sys, &lr, NULL, D3DLOCK_READONLY);
    if (SUCCEEDED(hr)) {
        for (y = 0; y < h; y++) {
            const DWORD *row = (const DWORD *)((const BYTE *)lr.pBits + y * lr.Pitch);
            memcpy(dst + y * w, row, (size_t)w * sizeof(DWORD));
        }
        IDirect3DSurface9_UnlockRect(sys);
    }
    IDirect3DSurface9_Release(sys);
    return hr;
}

static void check_solid_buf(const char *tag, const DWORD *buf, int w, int h, DWORD want)
{
    int x, y, bad = 0, fx = 0, fy = 0;
    DWORD fgot = 0;
    for (y = 0; y < h; y++) {
        for (x = 0; x < w; x++) {
            DWORD got = buf[y * w + x] & 0x00FFFFFFu;
            if (!rgb_close(got, want, TOL)) {
                if (bad == 0) { fx = x; fy = y; fgot = got; }
                bad++;
            }
        }
    }
    if (bad) fail_px(tag, fx, fy, fgot, want, bad, w * h);
    else pass_check();
}

/* ============================================================================
 * Group A: StretchRect from 8 formats into 64x64 3-level RT X8R8G8B8 texture
 * ============================================================================ */
static void group_a_stretch_rect(IDirect3D9 *d3d, IDirect3DDevice9 *dev,
                                 IDirect3DTexture9 *rt_tex)
{
    IDirect3DSurface9 *rt_lvl[BASE_LEVELS] = { NULL, NULL, NULL };
    HRESULT hr;
    unsigned fi;
    int lvl;

    for (lvl = 0; lvl < BASE_LEVELS; lvl++) {
        hr = IDirect3DTexture9_GetSurfaceLevel(rt_tex, (UINT)lvl, &rt_lvl[lvl]);
        if (FAILED(hr)) {
            char tag[64];
            snprintf(tag, sizeof(tag), "A_get_rt_level%d", lvl);
            fail_hr(tag, hr, D3D_OK);
            goto cleanup;
        }
    }

    for (fi = 0; fi < sizeof(g_all_fmts) / sizeof(g_all_fmts[0]); fi++) {
        const FmtInfo *f = &g_all_fmts[fi];
        IDirect3DTexture9 *def_tex = NULL;
        IDirect3DSurface9 *src_lvl[BASE_LEVELS] = { NULL, NULL, NULL };
        char tag[80];
        int x, y;

        if (!format_supported(d3d, f->fmt)) {
            snprintf(tag, sizeof(tag), "A_%s", f->name);
            skip_case(tag, "CheckDeviceFormat unsupported");
            continue;
        }

        hr = create_filled_tex(dev, BASE_SIZE, BASE_LEVELS, f->fmt, 0, 0, NULL, &def_tex);
        if (FAILED(hr)) {
            snprintf(tag, sizeof(tag), "A_%s_create", f->name);
            fail_hr(tag, hr, D3D_OK);
            continue;
        }

        for (lvl = 0; lvl < BASE_LEVELS; lvl++) {
            hr = IDirect3DTexture9_GetSurfaceLevel(def_tex, (UINT)lvl, &src_lvl[lvl]);
            if (FAILED(hr)) {
                snprintf(tag, sizeof(tag), "A_%s_get_level%d", f->name, lvl);
                fail_hr(tag, hr, D3D_OK);
                break;
            }
        }
        if (lvl < BASE_LEVELS) goto next_fmt;

        /* A1: whole level 0 with NULL rects */
        snprintf(tag, sizeof(tag), "A1_%s_whole", f->name);
        IDirect3DDevice9_ColorFill(dev, rt_lvl[0], NULL, MAGENTA_ARGB);
        hr = IDirect3DDevice9_StretchRect(dev, src_lvl[0], NULL, rt_lvl[0], NULL, D3DTEXF_POINT);
        if (FAILED(hr)) {
            fail_hr(tag, hr, D3D_OK);
        } else if (FAILED(hr = readback_rt(dev, rt_lvl[0], 64, 64, g_readbuf))) {
            fail_hr(tag, hr, D3D_OK);
        } else {
            int bad = 0, fx = 0, fy = 0;
            DWORD fgot = 0, fwant = 0;
            for (y = 0; y < 64; y++) {
                for (x = 0; x < 64; x++) {
                    DWORD want = pattern_888(0, x / 4, y / 4);
                    DWORD got = g_readbuf[y * 64 + x] & 0x00FFFFFFu;
                    if (!rgb_close(got, want, TOL)) {
                        if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                        bad++;
                    }
                }
            }
            if (bad) fail_px(tag, fx, fy, fgot, fwant, bad, 64 * 64);
            else pass_check();
        }

        /* A2: block-aligned partial (8,12,40,52) -> (4,0,36,40); outside stays magenta */
        {
            RECT sr = { 8, 12, 40, 52 };
            RECT dr = { 4, 0, 36, 40 };
            snprintf(tag, sizeof(tag), "A2_%s_partial_aligned", f->name);
            IDirect3DDevice9_ColorFill(dev, rt_lvl[0], NULL, MAGENTA_ARGB);
            hr = IDirect3DDevice9_StretchRect(dev, src_lvl[0], &sr, rt_lvl[0], &dr, D3DTEXF_POINT);
            if (FAILED(hr)) {
                fail_hr(tag, hr, D3D_OK);
            } else if (FAILED(hr = readback_rt(dev, rt_lvl[0], 64, 64, g_readbuf))) {
                fail_hr(tag, hr, D3D_OK);
            } else {
                int bad = 0, fx = 0, fy = 0;
                DWORD fgot = 0, fwant = 0;
                for (y = 0; y < 64; y++) {
                    for (x = 0; x < 64; x++) {
                        DWORD want;
                        DWORD got = g_readbuf[y * 64 + x] & 0x00FFFFFFu;
                        if (x >= dr.left && x < dr.right && y >= dr.top && y < dr.bottom) {
                            int sx = sr.left + (x - dr.left);
                            int sy = sr.top + (y - dr.top);
                            want = pattern_888(0, sx / 4, sy / 4);
                        } else {
                            want = MAGENTA_RGB;
                        }
                        if (!rgb_close(got, want, TOL)) {
                            if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                            bad++;
                        }
                    }
                }
                if (bad) fail_px(tag, fx, fy, fgot, fwant, bad, 64 * 64);
                else pass_check();
            }
        }

        /* A3: partial not on block boundaries (5,7,38,50) -> (11,3,44,46) */
        {
            RECT sr = { 5, 7, 38, 50 };
            RECT dr = { 11, 3, 44, 46 };
            snprintf(tag, sizeof(tag), "A3_%s_partial_unaligned", f->name);
            IDirect3DDevice9_ColorFill(dev, rt_lvl[0], NULL, MAGENTA_ARGB);
            hr = IDirect3DDevice9_StretchRect(dev, src_lvl[0], &sr, rt_lvl[0], &dr, D3DTEXF_POINT);
            if (hr == D3DERR_INVALIDCALL && f->compressed) {
                skip_case(tag, "refused with D3DERR_INVALIDCALL");
            } else if (FAILED(hr)) {
                fail_hr(tag, hr, D3D_OK);
            } else if (FAILED(hr = readback_rt(dev, rt_lvl[0], 64, 64, g_readbuf))) {
                fail_hr(tag, hr, D3D_OK);
            } else {
                int bad = 0, fx = 0, fy = 0;
                DWORD fgot = 0, fwant = 0;
                for (y = 0; y < 64; y++) {
                    for (x = 0; x < 64; x++) {
                        DWORD want;
                        DWORD got = g_readbuf[y * 64 + x] & 0x00FFFFFFu;
                        if (x >= dr.left && x < dr.right && y >= dr.top && y < dr.bottom) {
                            int sx = sr.left + (x - dr.left);
                            int sy = sr.top + (y - dr.top);
                            want = pattern_888(0, sx / 4, sy / 4);
                        } else {
                            want = MAGENTA_RGB;
                        }
                        if (!rgb_close(got, want, TOL)) {
                            if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                            bad++;
                        }
                    }
                }
                if (bad) fail_px(tag, fx, fy, fgot, fwant, bad, 64 * 64);
                else pass_check();
            }
        }

        /* A4: 2x enlargement of (0,0,32,32) to the whole target */
        {
            RECT sr = { 0, 0, 32, 32 };
            snprintf(tag, sizeof(tag), "A4_%s_enlarge2x", f->name);
            IDirect3DDevice9_ColorFill(dev, rt_lvl[0], NULL, MAGENTA_ARGB);
            hr = IDirect3DDevice9_StretchRect(dev, src_lvl[0], &sr, rt_lvl[0], NULL, D3DTEXF_POINT);
            if (FAILED(hr)) {
                fail_hr(tag, hr, D3D_OK);
            } else if (FAILED(hr = readback_rt(dev, rt_lvl[0], 64, 64, g_readbuf))) {
                fail_hr(tag, hr, D3D_OK);
            } else {
                int bad = 0, fx = 0, fy = 0;
                DWORD fgot = 0, fwant = 0;
                for (y = 0; y < 64; y++) {
                    for (x = 0; x < 64; x++) {
                        DWORD want = pattern_888(0, (x / 2) / 4, (y / 2) / 4);
                        DWORD got = g_readbuf[y * 64 + x] & 0x00FFFFFFu;
                        if (!rgb_close(got, want, TOL)) {
                            if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                            bad++;
                        }
                    }
                }
                if (bad) fail_px(tag, fx, fy, fgot, fwant, bad, 64 * 64);
                else pass_check();
            }
        }

        /* A5: halving of whole source to (16,16,48,48), D3DTEXF_POINT; check pixels
         * whose source sample is not on a block edge (odd dx/dy inside dest rect map to
         * source texels 4k+2 / 4k+3, well inside block k under any rounding), plus outside
         * pixels stay magenta.
         */
        {
            RECT dr = { 16, 16, 48, 48 };
            snprintf(tag, sizeof(tag), "A5_%s_halve", f->name);
            IDirect3DDevice9_ColorFill(dev, rt_lvl[0], NULL, MAGENTA_ARGB);
            hr = IDirect3DDevice9_StretchRect(dev, src_lvl[0], NULL, rt_lvl[0], &dr, D3DTEXF_POINT);
            if (FAILED(hr)) {
                fail_hr(tag, hr, D3D_OK);
            } else if (FAILED(hr = readback_rt(dev, rt_lvl[0], 64, 64, g_readbuf))) {
                fail_hr(tag, hr, D3D_OK);
            } else {
                int bad = 0, checked = 0, fx = 0, fy = 0;
                DWORD fgot = 0, fwant = 0;
                for (y = 0; y < 64; y++) {
                    for (x = 0; x < 64; x++) {
                        DWORD want;
                        DWORD got = g_readbuf[y * 64 + x] & 0x00FFFFFFu;
                        if (x >= dr.left && x < dr.right && y >= dr.top && y < dr.bottom) {
                            int dx = x - dr.left;
                            int dy = y - dr.top;
                            if ((dx & 1) == 0 || (dy & 1) == 0) continue;
                            want = pattern_888(0, dx / 2, dy / 2);
                        } else {
                            want = MAGENTA_RGB;
                        }
                        checked++;
                        if (!rgb_close(got, want, TOL)) {
                            if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                            bad++;
                        }
                    }
                }
                if (bad) fail_px(tag, fx, fy, fgot, fwant, bad, checked);
                else pass_check();
            }
        }

        /* A6: level 1 (32x32) to level 1 of the target */
        snprintf(tag, sizeof(tag), "A6_%s_mip1", f->name);
        IDirect3DDevice9_ColorFill(dev, rt_lvl[1], NULL, MAGENTA_ARGB);
        hr = IDirect3DDevice9_StretchRect(dev, src_lvl[1], NULL, rt_lvl[1], NULL, D3DTEXF_POINT);
        if (FAILED(hr)) {
            fail_hr(tag, hr, D3D_OK);
        } else if (FAILED(hr = readback_rt(dev, rt_lvl[1], 32, 32, g_readbuf))) {
            fail_hr(tag, hr, D3D_OK);
        } else {
            int bad = 0, fx = 0, fy = 0;
            DWORD fgot = 0, fwant = 0;
            for (y = 0; y < 32; y++) {
                for (x = 0; x < 32; x++) {
                    DWORD want = pattern_888(1, x / 4, y / 4);
                    DWORD got = g_readbuf[y * 32 + x] & 0x00FFFFFFu;
                    if (!rgb_close(got, want, TOL)) {
                        if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                        bad++;
                    }
                }
            }
            if (bad) fail_px(tag, fx, fy, fgot, fwant, bad, 32 * 32);
            else pass_check();
        }

        /* A7: level 2 (16x16) to level 0 (64x64) enlarged 4x */
        snprintf(tag, sizeof(tag), "A7_%s_mip2_enlarge4x", f->name);
        IDirect3DDevice9_ColorFill(dev, rt_lvl[0], NULL, MAGENTA_ARGB);
        hr = IDirect3DDevice9_StretchRect(dev, src_lvl[2], NULL, rt_lvl[0], NULL, D3DTEXF_POINT);
        if (FAILED(hr)) {
            fail_hr(tag, hr, D3D_OK);
        } else if (FAILED(hr = readback_rt(dev, rt_lvl[0], 64, 64, g_readbuf))) {
            fail_hr(tag, hr, D3D_OK);
        } else {
            int bad = 0, fx = 0, fy = 0;
            DWORD fgot = 0, fwant = 0;
            for (y = 0; y < 64; y++) {
                for (x = 0; x < 64; x++) {
                    DWORD want = pattern_888(2, x / 16, y / 16);
                    DWORD got = g_readbuf[y * 64 + x] & 0x00FFFFFFu;
                    if (!rgb_close(got, want, TOL)) {
                        if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                        bad++;
                    }
                }
            }
            if (bad) fail_px(tag, fx, fy, fgot, fwant, bad, 64 * 64);
            else pass_check();
        }

        /* A8: D3DTEXF_LINEAR whole copy same size */
        snprintf(tag, sizeof(tag), "A8_%s_linear_whole", f->name);
        IDirect3DDevice9_ColorFill(dev, rt_lvl[0], NULL, MAGENTA_ARGB);
        hr = IDirect3DDevice9_StretchRect(dev, src_lvl[0], NULL, rt_lvl[0], NULL, D3DTEXF_LINEAR);
        if (FAILED(hr)) {
            fail_hr(tag, hr, D3D_OK);
        } else if (FAILED(hr = readback_rt(dev, rt_lvl[0], 64, 64, g_readbuf))) {
            fail_hr(tag, hr, D3D_OK);
        } else {
            int bad = 0, fx = 0, fy = 0;
            DWORD fgot = 0, fwant = 0;
            for (y = 0; y < 64; y++) {
                for (x = 0; x < 64; x++) {
                    DWORD want = pattern_888(0, x / 4, y / 4);
                    DWORD got = g_readbuf[y * 64 + x] & 0x00FFFFFFu;
                    if (!rgb_close(got, want, TOL)) {
                        if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                        bad++;
                    }
                }
            }
            if (bad) fail_px(tag, fx, fy, fgot, fwant, bad, 64 * 64);
            else pass_check();
        }

next_fmt:
        for (lvl = 0; lvl < BASE_LEVELS; lvl++) {
            if (src_lvl[lvl]) IDirect3DSurface9_Release(src_lvl[lvl]);
        }
        if (def_tex) IDirect3DTexture9_Release(def_tex);
    }

cleanup:
    for (lvl = 0; lvl < BASE_LEVELS; lvl++) {
        if (rt_lvl[lvl]) IDirect3DSurface9_Release(rt_lvl[lvl]);
    }
}

/* ============================================================================
 * Group B: Refusals (must return D3DERR_INVALIDCALL and leave destination intact)
 * ============================================================================ */
static void group_b_refusals(IDirect3D9 *d3d, IDirect3DDevice9 *dev,
                             IDirect3DSurface9 *rt_lvl0)
{
    int has_dxt1 = format_supported(d3d, D3DFMT_DXT1);
    int has_x8 = format_supported(d3d, D3DFMT_X8R8G8B8);
    DWORD sentinel_rgb = rgb565_to_888(SENTINEL_565);

    IDirect3DTexture9 *dxt1_sys = NULL, *dxt1_def = NULL, *dxt1_dst = NULL;
    IDirect3DTexture9 *x8_sys = NULL, *x8_def = NULL, *x8_dst = NULL;
    IDirect3DSurface9 *dxt1_sys_s = NULL, *dxt1_def_s = NULL, *dxt1_dst_s = NULL;
    IDirect3DSurface9 *x8_sys_s = NULL, *x8_def_s = NULL, *x8_dst_s = NULL;
    HRESULT hr;

    if (has_dxt1) {
        hr = create_filled_tex(dev, BASE_SIZE, 1, D3DFMT_DXT1, 0, 0, &dxt1_sys, &dxt1_def);
        if (FAILED(hr)) {
            fail_hr("B_DXT1_create_src", hr, D3D_OK);
            has_dxt1 = 0;
        } else {
            IDirect3DTexture9_GetSurfaceLevel(dxt1_sys, 0, &dxt1_sys_s);
            IDirect3DTexture9_GetSurfaceLevel(dxt1_def, 0, &dxt1_def_s);
        }
    }

    if (has_x8) {
        hr = create_filled_tex(dev, BASE_SIZE, 1, D3DFMT_X8R8G8B8, 0, 0, &x8_sys, &x8_def);
        if (FAILED(hr)) {
            fail_hr("B_X8R8G8B8_create_src", hr, D3D_OK);
            has_x8 = 0;
        } else {
            IDirect3DTexture9_GetSurfaceLevel(x8_sys, 0, &x8_sys_s);
            IDirect3DTexture9_GetSurfaceLevel(x8_def, 0, &x8_def_s);
        }
    }

    /* B1: StretchRect DXT1 DEFAULT level -> non-RT DXT1 DEFAULT texture level */
    if (!has_dxt1) {
        skip_case("B1_DXT1_stretch_to_dxt1_nonrt", "DXT1 unsupported");
    } else if (FAILED(hr = create_filled_tex(dev, BASE_SIZE, 1, D3DFMT_DXT1, 1, SENTINEL_565, NULL, &dxt1_dst))) {
        fail_hr("B1_DXT1_create_dst", hr, D3D_OK);
    } else {
        IDirect3DTexture9_GetSurfaceLevel(dxt1_dst, 0, &dxt1_dst_s);
        hr = IDirect3DDevice9_StretchRect(dev, dxt1_def_s, NULL, dxt1_dst_s, NULL, D3DTEXF_POINT);
        if (hr != D3DERR_INVALIDCALL) fail_hr("B1_DXT1_stretch_to_dxt1_nonrt_hr", hr, D3DERR_INVALIDCALL);
        else pass_check();

        IDirect3DDevice9_ColorFill(dev, rt_lvl0, NULL, MAGENTA_ARGB);
        hr = IDirect3DDevice9_StretchRect(dev, dxt1_dst_s, NULL, rt_lvl0, NULL, D3DTEXF_POINT);
        if (FAILED(hr) || FAILED(hr = readback_rt(dev, rt_lvl0, 64, 64, g_readbuf))) {
            fail_hr("B1_DXT1_stretch_to_dxt1_nonrt_verify", hr, D3D_OK);
        } else {
            check_solid_buf("B1_DXT1_stretch_to_dxt1_nonrt_unchanged", g_readbuf, 64, 64, sentinel_rgb);
        }
        IDirect3DSurface9_Release(dxt1_dst_s);
        dxt1_dst_s = NULL;
        IDirect3DTexture9_Release(dxt1_dst);
        dxt1_dst = NULL;
    }

    /* B2: StretchRect DXT1 DEFAULT level -> non-RT X8R8G8B8 DEFAULT texture level */
    if (!has_dxt1 || !has_x8) {
        skip_case("B2_DXT1_stretch_to_x8_nonrt", "DXT1 or X8R8G8B8 unsupported");
    } else if (FAILED(hr = create_filled_tex(dev, BASE_SIZE, 1, D3DFMT_X8R8G8B8, 1, SENTINEL_565, NULL, &x8_dst))) {
        fail_hr("B2_DXT1_create_dst", hr, D3D_OK);
    } else {
        IDirect3DTexture9_GetSurfaceLevel(x8_dst, 0, &x8_dst_s);
        hr = IDirect3DDevice9_StretchRect(dev, dxt1_def_s, NULL, x8_dst_s, NULL, D3DTEXF_POINT);
        if (hr != D3DERR_INVALIDCALL) fail_hr("B2_DXT1_stretch_to_x8_nonrt_hr", hr, D3DERR_INVALIDCALL);
        else pass_check();

        IDirect3DDevice9_ColorFill(dev, rt_lvl0, NULL, MAGENTA_ARGB);
        hr = IDirect3DDevice9_StretchRect(dev, x8_dst_s, NULL, rt_lvl0, NULL, D3DTEXF_POINT);
        if (FAILED(hr) || FAILED(hr = readback_rt(dev, rt_lvl0, 64, 64, g_readbuf))) {
            fail_hr("B2_DXT1_stretch_to_x8_nonrt_verify", hr, D3D_OK);
        } else {
            check_solid_buf("B2_DXT1_stretch_to_x8_nonrt_unchanged", g_readbuf, 64, 64, sentinel_rgb);
        }
        IDirect3DSurface9_Release(x8_dst_s);
        x8_dst_s = NULL;
        IDirect3DTexture9_Release(x8_dst);
        x8_dst = NULL;
    }

    /* B3: StretchRect with a SYSTEMMEM source */
    if (!has_x8) {
        skip_case("B3_X8R8G8B8_stretch_sysmem_src", "X8R8G8B8 unsupported");
    } else {
        IDirect3DDevice9_ColorFill(dev, rt_lvl0, NULL, MAGENTA_ARGB);
        hr = IDirect3DDevice9_StretchRect(dev, x8_sys_s, NULL, rt_lvl0, NULL, D3DTEXF_POINT);
        if (hr != D3DERR_INVALIDCALL) fail_hr("B3_X8R8G8B8_stretch_sysmem_src_hr", hr, D3DERR_INVALIDCALL);
        else pass_check();

        if (FAILED(hr = readback_rt(dev, rt_lvl0, 64, 64, g_readbuf))) {
            fail_hr("B3_X8R8G8B8_stretch_sysmem_src_verify", hr, D3D_OK);
        } else {
            check_solid_buf("B3_X8R8G8B8_stretch_sysmem_src_unchanged", g_readbuf, 64, 64, MAGENTA_RGB);
        }
    }

    /* B4: UpdateSurface with different formats (DXT1 SYSTEMMEM -> X8R8G8B8 DEFAULT RT) */
    if (!has_dxt1) {
        skip_case("B4_DXT1_updatesurf_diff_fmt", "DXT1 unsupported");
    } else {
        IDirect3DDevice9_ColorFill(dev, rt_lvl0, NULL, MAGENTA_ARGB);
        hr = IDirect3DDevice9_UpdateSurface(dev, dxt1_sys_s, NULL, rt_lvl0, NULL);
        if (hr != D3DERR_INVALIDCALL) fail_hr("B4_DXT1_updatesurf_diff_fmt_hr", hr, D3DERR_INVALIDCALL);
        else pass_check();

        if (FAILED(hr = readback_rt(dev, rt_lvl0, 64, 64, g_readbuf))) {
            fail_hr("B4_DXT1_updatesurf_diff_fmt_verify", hr, D3D_OK);
        } else {
            check_solid_buf("B4_DXT1_updatesurf_diff_fmt_unchanged", g_readbuf, 64, 64, MAGENTA_RGB);
        }
    }

    /* B5: UpdateSurface from a DEFAULT source */
    if (!has_x8) {
        skip_case("B5_X8R8G8B8_updatesurf_default_src", "X8R8G8B8 unsupported");
    } else {
        IDirect3DDevice9_ColorFill(dev, rt_lvl0, NULL, MAGENTA_ARGB);
        hr = IDirect3DDevice9_UpdateSurface(dev, x8_def_s, NULL, rt_lvl0, NULL);
        if (hr != D3DERR_INVALIDCALL) fail_hr("B5_X8R8G8B8_updatesurf_default_src_hr", hr, D3DERR_INVALIDCALL);
        else pass_check();

        if (FAILED(hr = readback_rt(dev, rt_lvl0, 64, 64, g_readbuf))) {
            fail_hr("B5_X8R8G8B8_updatesurf_default_src_verify", hr, D3D_OK);
        } else {
            check_solid_buf("B5_X8R8G8B8_updatesurf_default_src_unchanged", g_readbuf, 64, 64, MAGENTA_RGB);
        }
    }

    /* B6: UpdateSurface of an unaligned DXT1 rect (5,7,38,50) */
    if (!has_dxt1) {
        skip_case("B6_DXT1_updatesurf_unaligned", "DXT1 unsupported");
    } else if (FAILED(hr = create_filled_tex(dev, BASE_SIZE, 1, D3DFMT_DXT1, 1, SENTINEL_565, NULL, &dxt1_dst))) {
        fail_hr("B6_DXT1_create_dst", hr, D3D_OK);
    } else {
        RECT sr = { 5, 7, 38, 50 };
        POINT dp = { 0, 0 };
        IDirect3DTexture9_GetSurfaceLevel(dxt1_dst, 0, &dxt1_dst_s);
        hr = IDirect3DDevice9_UpdateSurface(dev, dxt1_sys_s, &sr, dxt1_dst_s, &dp);
        if (hr != D3DERR_INVALIDCALL) fail_hr("B6_DXT1_updatesurf_unaligned_hr", hr, D3DERR_INVALIDCALL);
        else pass_check();

        IDirect3DDevice9_ColorFill(dev, rt_lvl0, NULL, MAGENTA_ARGB);
        hr = IDirect3DDevice9_StretchRect(dev, dxt1_dst_s, NULL, rt_lvl0, NULL, D3DTEXF_POINT);
        if (FAILED(hr) || FAILED(hr = readback_rt(dev, rt_lvl0, 64, 64, g_readbuf))) {
            fail_hr("B6_DXT1_updatesurf_unaligned_verify", hr, D3D_OK);
        } else {
            check_solid_buf("B6_DXT1_updatesurf_unaligned_unchanged", g_readbuf, 64, 64, sentinel_rgb);
        }
        IDirect3DSurface9_Release(dxt1_dst_s);
        IDirect3DTexture9_Release(dxt1_dst);
    }

    /* B7: UpdateSurface with a SYSTEMMEM destination */
    if (!has_x8) {
        skip_case("B7_X8R8G8B8_updatesurf_sysmem_dst", "X8R8G8B8 unsupported");
    } else {
        IDirect3DSurface9 *sys_dst = NULL;
        D3DLOCKED_RECT lr;
        hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, BASE_SIZE, BASE_SIZE,
                                                          D3DFMT_X8R8G8B8, D3DPOOL_SYSTEMMEM,
                                                          &sys_dst, NULL);
        if (FAILED(hr)) {
            fail_hr("B7_X8R8G8B8_create_dst", hr, D3D_OK);
        } else if (FAILED(hr = IDirect3DSurface9_LockRect(sys_dst, &lr, NULL, 0))) {
            fail_hr("B7_X8R8G8B8_fill_dst", hr, D3D_OK);
            IDirect3DSurface9_Release(sys_dst);
        } else {
            fill_locked_level(&lr, D3DFMT_X8R8G8B8, BASE_SIZE, 0, 1, SENTINEL_565);
            IDirect3DSurface9_UnlockRect(sys_dst);

            hr = IDirect3DDevice9_UpdateSurface(dev, x8_sys_s, NULL, sys_dst, NULL);
            if (hr != D3DERR_INVALIDCALL) fail_hr("B7_X8R8G8B8_updatesurf_sysmem_dst_hr", hr, D3DERR_INVALIDCALL);
            else pass_check();

            if (FAILED(hr = IDirect3DSurface9_LockRect(sys_dst, &lr, NULL, D3DLOCK_READONLY))) {
                fail_hr("B7_X8R8G8B8_updatesurf_sysmem_dst_verify", hr, D3D_OK);
            } else {
                int y;
                for (y = 0; y < 64; y++) {
                    const DWORD *row = (const DWORD *)((const BYTE *)lr.pBits + y * lr.Pitch);
                    memcpy(g_readbuf + y * 64, row, 64 * sizeof(DWORD));
                }
                IDirect3DSurface9_UnlockRect(sys_dst);
                check_solid_buf("B7_X8R8G8B8_updatesurf_sysmem_dst_unchanged",
                                g_readbuf, 64, 64, sentinel_rgb);
            }
            IDirect3DSurface9_Release(sys_dst);
        }
    }

    /* B8: UpdateSurface with a locked source */
    if (!has_x8) {
        skip_case("B8_X8R8G8B8_updatesurf_locked_src", "X8R8G8B8 unsupported");
    } else {
        D3DLOCKED_RECT lr;
        IDirect3DDevice9_ColorFill(dev, rt_lvl0, NULL, MAGENTA_ARGB);
        hr = IDirect3DSurface9_LockRect(x8_sys_s, &lr, NULL, 0);
        if (FAILED(hr)) {
            fail_hr("B8_X8R8G8B8_lock_src", hr, D3D_OK);
        } else {
            hr = IDirect3DDevice9_UpdateSurface(dev, x8_sys_s, NULL, rt_lvl0, NULL);
            if (hr != D3DERR_INVALIDCALL) fail_hr("B8_X8R8G8B8_updatesurf_locked_src_hr", hr, D3DERR_INVALIDCALL);
            else pass_check();

            IDirect3DSurface9_UnlockRect(x8_sys_s);
            if (FAILED(hr = readback_rt(dev, rt_lvl0, 64, 64, g_readbuf))) {
                fail_hr("B8_X8R8G8B8_updatesurf_locked_src_verify", hr, D3D_OK);
            } else {
                check_solid_buf("B8_X8R8G8B8_updatesurf_locked_src_unchanged",
                                g_readbuf, 64, 64, MAGENTA_RGB);
            }
        }
    }

    /* B9: UpdateSurface with a locked destination (off-screen plain DEFAULT) */
    if (!has_x8) {
        skip_case("B9_X8R8G8B8_updatesurf_locked_dst", "X8R8G8B8 unsupported");
    } else {
        IDirect3DSurface9 *off_def = NULL;
        D3DLOCKED_RECT lr;
        hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, BASE_SIZE, BASE_SIZE,
                                                          D3DFMT_X8R8G8B8, D3DPOOL_DEFAULT,
                                                          &off_def, NULL);
        if (FAILED(hr)) {
            fail_hr("B9_X8R8G8B8_create_dst", hr, D3D_OK);
        } else if (FAILED(hr = IDirect3DSurface9_LockRect(off_def, &lr, NULL, 0))) {
            fail_hr("B9_X8R8G8B8_fill_dst", hr, D3D_OK);
            IDirect3DSurface9_Release(off_def);
        } else {
            fill_locked_level(&lr, D3DFMT_X8R8G8B8, BASE_SIZE, 0, 1, SENTINEL_565);
            IDirect3DSurface9_UnlockRect(off_def);

            hr = IDirect3DSurface9_LockRect(off_def, &lr, NULL, D3DLOCK_READONLY);
            if (FAILED(hr)) {
                fail_hr("B9_X8R8G8B8_lock_dst", hr, D3D_OK);
            } else {
                hr = IDirect3DDevice9_UpdateSurface(dev, x8_sys_s, NULL, off_def, NULL);
                if (hr != D3DERR_INVALIDCALL) fail_hr("B9_X8R8G8B8_updatesurf_locked_dst_hr", hr, D3DERR_INVALIDCALL);
                else pass_check();

                IDirect3DSurface9_UnlockRect(off_def);
                if (FAILED(hr = IDirect3DSurface9_LockRect(off_def, &lr, NULL, D3DLOCK_READONLY))) {
                    fail_hr("B9_X8R8G8B8_updatesurf_locked_dst_verify", hr, D3D_OK);
                } else {
                    int y;
                    for (y = 0; y < 64; y++) {
                        const DWORD *row = (const DWORD *)((const BYTE *)lr.pBits + y * lr.Pitch);
                        memcpy(g_readbuf + y * 64, row, 64 * sizeof(DWORD));
                    }
                    IDirect3DSurface9_UnlockRect(off_def);
                    check_solid_buf("B9_X8R8G8B8_updatesurf_locked_dst_unchanged",
                                    g_readbuf, 64, 64, sentinel_rgb);
                }
            }
            IDirect3DSurface9_Release(off_def);
        }
    }

    if (dxt1_sys_s) IDirect3DSurface9_Release(dxt1_sys_s);
    if (dxt1_def_s) IDirect3DSurface9_Release(dxt1_def_s);
    if (dxt1_sys) IDirect3DTexture9_Release(dxt1_sys);
    if (dxt1_def) IDirect3DTexture9_Release(dxt1_def);
    if (x8_sys_s) IDirect3DSurface9_Release(x8_sys_s);
    if (x8_def_s) IDirect3DSurface9_Release(x8_def_s);
    if (x8_sys) IDirect3DTexture9_Release(x8_sys);
    if (x8_def) IDirect3DTexture9_Release(x8_def);
}

/* ============================================================================
 * Group C: UpdateSurface for DXT1..DXT5 + X8R8G8B8 (whole + aligned partial)
 * ============================================================================ */
static void group_c_update_surface(IDirect3D9 *d3d, IDirect3DDevice9 *dev,
                                   IDirect3DSurface9 *rt_lvl0)
{
    DWORD sentinel_rgb = rgb565_to_888(SENTINEL_565);
    unsigned fi;

    for (fi = 0; fi < sizeof(g_update_fmts) / sizeof(g_update_fmts[0]); fi++) {
        const FmtInfo *f = &g_update_fmts[fi];
        IDirect3DTexture9 *src_sys = NULL, *sent_sys = NULL, *dst_def = NULL;
        IDirect3DSurface9 *src_s = NULL, *dst_s = NULL;
        char tag[80];
        HRESULT hr;
        int x, y;

        if (!format_supported(d3d, f->fmt)) {
            snprintf(tag, sizeof(tag), "C_%s", f->name);
            skip_case(tag, "CheckDeviceFormat unsupported");
            continue;
        }

        hr = create_filled_tex(dev, BASE_SIZE, 1, f->fmt, 0, 0, &src_sys, NULL);
        if (FAILED(hr)) {
            snprintf(tag, sizeof(tag), "C_%s_create_src", f->name);
            fail_hr(tag, hr, D3D_OK);
            continue;
        }
        hr = create_filled_tex(dev, BASE_SIZE, 1, f->fmt, 1, SENTINEL_565, &sent_sys, &dst_def);
        if (FAILED(hr)) {
            snprintf(tag, sizeof(tag), "C_%s_create_dst", f->name);
            fail_hr(tag, hr, D3D_OK);
            IDirect3DTexture9_Release(src_sys);
            continue;
        }

        IDirect3DTexture9_GetSurfaceLevel(src_sys, 0, &src_s);
        IDirect3DTexture9_GetSurfaceLevel(dst_def, 0, &dst_s);

        /* C1: whole level 0 */
        snprintf(tag, sizeof(tag), "C1_%s_whole", f->name);
        hr = IDirect3DDevice9_UpdateSurface(dev, src_s, NULL, dst_s, NULL);
        if (FAILED(hr)) {
            fail_hr(tag, hr, D3D_OK);
        } else {
            IDirect3DDevice9_ColorFill(dev, rt_lvl0, NULL, MAGENTA_ARGB);
            hr = IDirect3DDevice9_StretchRect(dev, dst_s, NULL, rt_lvl0, NULL, D3DTEXF_POINT);
            if (FAILED(hr) || FAILED(hr = readback_rt(dev, rt_lvl0, 64, 64, g_readbuf))) {
                fail_hr(tag, hr, D3D_OK);
            } else {
                int bad = 0, fx = 0, fy = 0;
                DWORD fgot = 0, fwant = 0;
                for (y = 0; y < 64; y++) {
                    for (x = 0; x < 64; x++) {
                        DWORD want = pattern_888(0, x / 4, y / 4);
                        DWORD got = g_readbuf[y * 64 + x] & 0x00FFFFFFu;
                        if (!rgb_close(got, want, TOL)) {
                            if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                            bad++;
                        }
                    }
                }
                if (bad) fail_px(tag, fx, fy, fgot, fwant, bad, 64 * 64);
                else pass_check();
            }
        }

        /* C2: aligned partial (8,12,40,52) -> (4,0); rest keeps earlier sentinel content */
        {
            RECT sr = { 8, 12, 40, 52 };
            POINT dp = { 4, 0 };
            snprintf(tag, sizeof(tag), "C2_%s_partial", f->name);
            IDirect3DTexture9_AddDirtyRect(sent_sys, NULL);
            hr = IDirect3DDevice9_UpdateTexture(dev, (IDirect3DBaseTexture9 *)sent_sys,
                                                (IDirect3DBaseTexture9 *)dst_def);
            if (FAILED(hr)) {
                fail_hr(tag, hr, D3D_OK);
            } else if (FAILED(hr = IDirect3DDevice9_UpdateSurface(dev, src_s, &sr, dst_s, &dp))) {
                fail_hr(tag, hr, D3D_OK);
            } else {
                IDirect3DDevice9_ColorFill(dev, rt_lvl0, NULL, MAGENTA_ARGB);
                hr = IDirect3DDevice9_StretchRect(dev, dst_s, NULL, rt_lvl0, NULL, D3DTEXF_POINT);
                if (FAILED(hr) || FAILED(hr = readback_rt(dev, rt_lvl0, 64, 64, g_readbuf))) {
                    fail_hr(tag, hr, D3D_OK);
                } else {
                    int bad = 0, fx = 0, fy = 0;
                    DWORD fgot = 0, fwant = 0;
                    int dw = sr.right - sr.left;
                    int dh = sr.bottom - sr.top;
                    for (y = 0; y < 64; y++) {
                        for (x = 0; x < 64; x++) {
                            DWORD want;
                            DWORD got = g_readbuf[y * 64 + x] & 0x00FFFFFFu;
                            if (x >= dp.x && x < dp.x + dw && y >= dp.y && y < dp.y + dh) {
                                int sx = sr.left + (x - dp.x);
                                int sy = sr.top + (y - dp.y);
                                want = pattern_888(0, sx / 4, sy / 4);
                            } else {
                                want = sentinel_rgb;
                            }
                            if (!rgb_close(got, want, TOL)) {
                                if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                                bad++;
                            }
                        }
                    }
                    if (bad) fail_px(tag, fx, fy, fgot, fwant, bad, 64 * 64);
                    else pass_check();
                }
            }
        }

        IDirect3DSurface9_Release(src_s);
        IDirect3DSurface9_Release(dst_s);
        IDirect3DTexture9_Release(src_sys);
        IDirect3DTexture9_Release(sent_sys);
        IDirect3DTexture9_Release(dst_def);
    }
}

/* UpdateSurface from a system-memory surface nothing was written to: the copied area is black. */
static void group_c_fresh_source(IDirect3DDevice9 *dev)
{
    static const RECT r = { 0, 0, 32, 32 };
    static const POINT p = { 16, 16 };
    int i;

    for (i = 0; i < 2; i++) {
        const char *tag = i ? "C3_X8R8G8B8_fresh_src_rect" : "C3_X8R8G8B8_fresh_src_null";
        int at = i ? 16 : 0, x, y, bad = 0, fx = 0, fy = 0;
        DWORD fgot = 0, fwant = 0;
        IDirect3DSurface9 *src = NULL, *rt = NULL;
        HRESULT hr = IDirect3DDevice9_CreateRenderTarget(dev, 64, 64, D3DFMT_X8R8G8B8,
                                                         D3DMULTISAMPLE_NONE, 0, FALSE, &rt, NULL);
        if (FAILED(hr)) {
            fail_hr(tag, hr, D3D_OK);
            continue;
        }
        hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, 32, 32, D3DFMT_X8R8G8B8,
                                                                  D3DPOOL_SYSTEMMEM, &src, NULL);
        if (FAILED(hr)) {
            fail_hr(tag, hr, D3D_OK);
            IDirect3DSurface9_Release(rt);
            continue;
        }
        IDirect3DDevice9_ColorFill(dev, rt, NULL, MAGENTA_ARGB);
        hr = IDirect3DDevice9_UpdateSurface(dev, src, i ? &r : NULL, rt, i ? &p : NULL);
        if (FAILED(hr) || FAILED(hr = readback_rt(dev, rt, 64, 64, g_readbuf))) {
            fail_hr(tag, hr, D3D_OK);
        } else {
            for (y = 0; y < 64; y++) {
                for (x = 0; x < 64; x++) {
                    int in = x >= at && x < at + 32 && y >= at && y < at + 32;
                    DWORD want = in ? 0 : MAGENTA_RGB, got = g_readbuf[y * 64 + x] & 0x00FFFFFFu;
                    if (got != want) {
                        if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                        bad++;
                    }
                }
            }
            if (bad) fail_px(tag, fx, fy, fgot, fwant, bad, 64 * 64);
            else pass_check();
        }
        IDirect3DSurface9_Release(src);
        IDirect3DSurface9_Release(rt);
    }
}

/* UpdateSurface while a DC is out on level 1 of the source: level 0 copies, level 1 is refused. */
static void group_c_dc_on_other_level(IDirect3DDevice9 *dev)
{
    IDirect3DTexture9 *src = NULL, *dst = NULL;
    IDirect3DSurface9 *s0 = NULL, *s1 = NULL, *d0 = NULL, *d1 = NULL;
    HDC dc = NULL;
    HRESULT hr = create_filled_tex(dev, BASE_SIZE, 2, D3DFMT_X8R8G8B8, 0, 0, &src, &dst);

    if (FAILED(hr)) {
        fail_hr("C4_X8R8G8B8_dc_create", hr, D3D_OK);
        return;
    }
    IDirect3DTexture9_GetSurfaceLevel(src, 0, &s0);
    IDirect3DTexture9_GetSurfaceLevel(src, 1, &s1);
    IDirect3DTexture9_GetSurfaceLevel(dst, 0, &d0);
    IDirect3DTexture9_GetSurfaceLevel(dst, 1, &d1);
    if (FAILED(hr = IDirect3DSurface9_GetDC(s1, &dc))) {
        fail_hr("C4_X8R8G8B8_getdc", hr, D3D_OK);
    } else {
        hr = IDirect3DDevice9_UpdateSurface(dev, s0, NULL, d0, NULL);
        if (FAILED(hr)) fail_hr("C4_X8R8G8B8_dc_other_level", hr, D3D_OK);
        else pass_check();
        hr = IDirect3DDevice9_UpdateSurface(dev, s1, NULL, d1, NULL);
        if (hr != D3DERR_INVALIDCALL) fail_hr("C4_X8R8G8B8_dc_same_level", hr, D3DERR_INVALIDCALL);
        else pass_check();
        IDirect3DSurface9_ReleaseDC(s1, dc);
    }
    IDirect3DSurface9_Release(s0);
    IDirect3DSurface9_Release(s1);
    IDirect3DSurface9_Release(d0);
    IDirect3DSurface9_Release(d1);
    IDirect3DTexture9_Release(src);
    IDirect3DTexture9_Release(dst);
}

/* ============================================================================
 * Group G: Clear ordering against UpdateSurface on a bound render target
 * ============================================================================ */
static void group_g_clear_order(IDirect3DDevice9 *dev)
{
    static const RECT r = { 0, 0, 32, 32 };
    static const POINT p = { 16, 16 };
    IDirect3DSurface9 *rt = NULL, *src = NULL, *old_rt = NULL, *old_ds = NULL;
    D3DLOCKED_RECT lr;
    HRESULT hr;
    int x, y, i;

    hr = IDirect3DDevice9_CreateRenderTarget(dev, 64, 64, D3DFMT_X8R8G8B8,
                                             D3DMULTISAMPLE_NONE, 0, FALSE, &rt, NULL);
    if (FAILED(hr)) {
        fail_hr("G_create_rt", hr, D3D_OK);
        return;
    }
    hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, 32, 32, D3DFMT_X8R8G8B8,
                                                      D3DPOOL_SYSTEMMEM, &src, NULL);
    if (FAILED(hr)) {
        fail_hr("G_create_src", hr, D3D_OK);
        IDirect3DSurface9_Release(rt);
        return;
    }
    hr = IDirect3DSurface9_LockRect(src, &lr, NULL, 0);
    if (FAILED(hr)) {
        fail_hr("G_lock_src", hr, D3D_OK);
        IDirect3DSurface9_Release(src);
        IDirect3DSurface9_Release(rt);
        return;
    }
    for (y = 0; y < 32; y++) {
        DWORD *row = (DWORD *)((BYTE *)lr.pBits + y * lr.Pitch);
        for (x = 0; x < 32; x++) row[x] = GREEN_ARGB;
    }
    IDirect3DSurface9_UnlockRect(src);

    IDirect3DDevice9_GetRenderTarget(dev, 0, &old_rt);
    IDirect3DDevice9_GetDepthStencilSurface(dev, &old_ds);
    IDirect3DDevice9_SetDepthStencilSurface(dev, NULL);
    hr = IDirect3DDevice9_SetRenderTarget(dev, 0, rt);
    if (FAILED(hr)) {
        fail_hr("G_set_rt", hr, D3D_OK);
        goto cleanup;
    }

    for (i = 0; i < 3; i++) {
        static const char *const tags[3] = {
            "G1_X8R8G8B8_clear_update_null",
            "G2_X8R8G8B8_clear_update_rect",
            "G3_X8R8G8B8_clear_update_clear",
        };
        int bad = 0, fx = 0, fy = 0;
        DWORD fgot = 0, fwant = 0;

        hr = IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, MAGENTA_ARGB, 1.0f, 0);
        if (SUCCEEDED(hr)) {
            if (i == 1) hr = IDirect3DDevice9_UpdateSurface(dev, src, &r, rt, &p);
            else hr = IDirect3DDevice9_UpdateSurface(dev, src, NULL, rt, NULL);
        }
        if (SUCCEEDED(hr) && i == 2) {
            hr = IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, MAGENTA_ARGB, 1.0f, 0);
        }
        if (FAILED(hr) || FAILED(hr = readback_rt(dev, rt, 64, 64, g_readbuf))) {
            fail_hr(tags[i], hr, D3D_OK);
            continue;
        }
        for (y = 0; y < 64; y++) {
            for (x = 0; x < 64; x++) {
                int in = 0;
                DWORD want, got = g_readbuf[y * 64 + x] & 0x00FFFFFFu;
                if (i == 0) in = x < 32 && y < 32;
                else if (i == 1) in = x >= 16 && x < 48 && y >= 16 && y < 48;
                want = in ? GREEN_RGB : MAGENTA_RGB;
                if (got != want) {
                    if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                    bad++;
                }
            }
        }
        if (bad) fail_px(tags[i], fx, fy, fgot, fwant, bad, 64 * 64);
        else pass_check();
    }

cleanup:
    if (old_rt) {
        IDirect3DDevice9_SetRenderTarget(dev, 0, old_rt);
        IDirect3DSurface9_Release(old_rt);
    }
    if (old_ds) {
        IDirect3DDevice9_SetDepthStencilSurface(dev, old_ds);
        IDirect3DSurface9_Release(old_ds);
    }
    IDirect3DSurface9_Release(src);
    IDirect3DSurface9_Release(rt);
}

/* ============================================================================
 * Group D: GDI TextOutA over a copied plate (lockable RT + DYNAMIC texture)
 * ============================================================================ */
static void draw_gdi_label(HDC hdc)
{
    HFONT font = CreateFontA(16, 0, 0, 0, FW_NORMAL, FALSE, FALSE, FALSE,
                             ANSI_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
                             DEFAULT_QUALITY, DEFAULT_PITCH | FF_SWISS, "Arial");
    HFONT old_font = font ? (HFONT)SelectObject(hdc, font) : NULL;
    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, RGB(255, 255, 255));
    TextOutA(hdc, 4, 4, "GL-01", 5);
    if (old_font) SelectObject(hdc, old_font);
    if (font) DeleteObject(font);
}

static void verify_gdi_plate(const char *tag, const DWORD *buf)
{
    int x, y;
    int changed_in = 0, changed_out = 0;
    int ox = 0, oy = 0;
    DWORD ogot = 0, owant = 0;

    for (y = 0; y < 64; y++) {
        for (x = 0; x < 64; x++) {
            DWORD plate = pattern_888(0, x / 4, y / 4);
            DWORD got = buf[y * 64 + x] & 0x00FFFFFFu;
            if (!rgb_close(got, plate, TOL)) {
                if (y < 28) {
                    changed_in++;
                } else {
                    if (!changed_out) { ox = x; oy = y; ogot = got; owant = plate; }
                    changed_out++;
                }
            }
        }
    }

    if (changed_out > 0) {
        fail_px(tag, ox, oy, ogot, owant, changed_out, 64 * (64 - 28));
    } else if (changed_in < 20 || changed_in >= (64 * 28) / 2) {
        char got_str[64];
        snprintf(got_str, sizeof(got_str), "%d changed pixels in (0,0,64,28)", changed_in);
        fail_msg(tag, got_str, "20..895 changed pixels");
    } else {
        pass_check();
    }
}

static void group_d_gdi_text(IDirect3D9 *d3d, IDirect3DDevice9 *dev,
                             IDirect3DSurface9 *rt_lvl0)
{
    HRESULT hr;

    /* D1: lockable X8R8G8B8 render target, StretchRect from DXT1 L0, GetDC text */
    if (!format_supported(d3d, D3DFMT_DXT1)) {
        skip_case("D1_DXT1_gdi_lockable_rt", "DXT1 unsupported");
    } else {
        IDirect3DTexture9 *dxt1_def = NULL;
        IDirect3DSurface9 *dxt1_s = NULL, *lock_rt = NULL;
        HDC hdc = NULL;

        hr = create_filled_tex(dev, BASE_SIZE, 1, D3DFMT_DXT1, 0, 0, NULL, &dxt1_def);
        if (FAILED(hr)) {
            fail_hr("D1_DXT1_create_src", hr, D3D_OK);
        } else {
            IDirect3DTexture9_GetSurfaceLevel(dxt1_def, 0, &dxt1_s);
            hr = IDirect3DDevice9_CreateRenderTarget(dev, BASE_SIZE, BASE_SIZE, D3DFMT_X8R8G8B8,
                                                     D3DMULTISAMPLE_NONE, 0, TRUE, &lock_rt, NULL);
            if (FAILED(hr)) {
                fail_hr("D1_DXT1_create_lockable_rt", hr, D3D_OK);
            } else {
                hr = IDirect3DDevice9_StretchRect(dev, dxt1_s, NULL, lock_rt, NULL, D3DTEXF_POINT);
                if (FAILED(hr)) {
                    fail_hr("D1_DXT1_stretch_to_lockable", hr, D3D_OK);
                } else if (FAILED(hr = IDirect3DSurface9_GetDC(lock_rt, &hdc))) {
                    fail_hr("D1_DXT1_getdc", hr, D3D_OK);
                } else {
                    draw_gdi_label(hdc);
                    hr = IDirect3DSurface9_ReleaseDC(lock_rt, hdc);
                    if (FAILED(hr)) {
                        fail_hr("D1_DXT1_releasedc", hr, D3D_OK);
                    } else {
                        IDirect3DDevice9_ColorFill(dev, rt_lvl0, NULL, MAGENTA_ARGB);
                        hr = IDirect3DDevice9_StretchRect(dev, lock_rt, NULL, rt_lvl0, NULL, D3DTEXF_POINT);
                        if (FAILED(hr) || FAILED(hr = readback_rt(dev, rt_lvl0, 64, 64, g_readbuf))) {
                            fail_hr("D1_DXT1_gdi_lockable_rt", hr, D3D_OK);
                        } else {
                            verify_gdi_plate("D1_DXT1_gdi_lockable_rt", g_readbuf);
                        }
                    }
                }
                IDirect3DSurface9_Release(lock_rt);
            }
            IDirect3DSurface9_Release(dxt1_s);
            IDirect3DTexture9_Release(dxt1_def);
        }
    }

    /* D2: D3DUSAGE_DYNAMIC X8R8G8B8 texture level, LockRect plate, GetDC text */
    if (!format_supported(d3d, D3DFMT_X8R8G8B8)) {
        skip_case("D2_X8R8G8B8_gdi_dynamic_tex", "X8R8G8B8 unsupported");
    } else {
        IDirect3DTexture9 *dyn_tex = NULL;
        IDirect3DSurface9 *dyn_s = NULL;
        D3DLOCKED_RECT lr;
        HDC hdc = NULL;

        hr = IDirect3DDevice9_CreateTexture(dev, BASE_SIZE, BASE_SIZE, 1, D3DUSAGE_DYNAMIC,
                                            D3DFMT_X8R8G8B8, D3DPOOL_DEFAULT, &dyn_tex, NULL);
        if (FAILED(hr)) {
            fail_hr("D2_X8R8G8B8_create_dynamic", hr, D3D_OK);
        } else {
            IDirect3DTexture9_GetSurfaceLevel(dyn_tex, 0, &dyn_s);
            hr = IDirect3DSurface9_LockRect(dyn_s, &lr, NULL, 0);
            if (FAILED(hr)) {
                fail_hr("D2_X8R8G8B8_lock_dynamic", hr, D3D_OK);
            } else {
                fill_locked_level(&lr, D3DFMT_X8R8G8B8, BASE_SIZE, 0, 0, 0);
                IDirect3DSurface9_UnlockRect(dyn_s);
                if (FAILED(hr = IDirect3DSurface9_GetDC(dyn_s, &hdc))) {
                    fail_hr("D2_X8R8G8B8_getdc", hr, D3D_OK);
                } else {
                    draw_gdi_label(hdc);
                    hr = IDirect3DSurface9_ReleaseDC(dyn_s, hdc);
                    if (FAILED(hr)) {
                        fail_hr("D2_X8R8G8B8_releasedc", hr, D3D_OK);
                    } else {
                        IDirect3DDevice9_ColorFill(dev, rt_lvl0, NULL, MAGENTA_ARGB);
                        hr = IDirect3DDevice9_StretchRect(dev, dyn_s, NULL, rt_lvl0, NULL, D3DTEXF_POINT);
                        if (FAILED(hr) || FAILED(hr = readback_rt(dev, rt_lvl0, 64, 64, g_readbuf))) {
                            fail_hr("D2_X8R8G8B8_gdi_dynamic_tex", hr, D3D_OK);
                        } else {
                            verify_gdi_plate("D2_X8R8G8B8_gdi_dynamic_tex", g_readbuf);
                        }
                    }
                }
            }
            IDirect3DSurface9_Release(dyn_s);
            IDirect3DTexture9_Release(dyn_tex);
        }
    }
}

/* ============================================================================
 * Group E: D3DXLoadSurfaceFromSurface (via d3dx9_43.dll)
 * ============================================================================ */
static void group_e_d3dx_load_surface(IDirect3D9 *d3d, IDirect3DDevice9 *dev,
                                      IDirect3DSurface9 *rt_lvl0, HMODULE hD3dx)
{
    PFN_D3DXLoadSurfaceFromSurface pLoadSurf = NULL;
    FARPROC fp;
    IDirect3DTexture9 *dxt1_def = NULL;
    IDirect3DSurface9 *dxt1_s = NULL, *sys_dst = NULL;
    D3DLOCKED_RECT lr;
    HRESULT hr;
    int x, y;

    if (!hD3dx) {
        skip_case("E_DXT1_d3dx_load_surface", "d3dx9_43.dll not loaded");
        return;
    }
    fp = GetProcAddress(hD3dx, "D3DXLoadSurfaceFromSurface");
    if (!fp) {
        skip_case("E_DXT1_d3dx_load_surface", "D3DXLoadSurfaceFromSurface not found");
        return;
    }
    memcpy(&pLoadSurf, &fp, sizeof(pLoadSurf));

    if (!format_supported(d3d, D3DFMT_DXT1)) {
        skip_case("E_DXT1_d3dx_load_surface", "DXT1 unsupported");
        return;
    }

    hr = create_filled_tex(dev, BASE_SIZE, 1, D3DFMT_DXT1, 0, 0, NULL, &dxt1_def);
    if (FAILED(hr)) {
        fail_hr("E_DXT1_create_src", hr, D3D_OK);
        return;
    }
    IDirect3DTexture9_GetSurfaceLevel(dxt1_def, 0, &dxt1_s);

    /* E1: DXT1 DEFAULT L0 -> X8R8G8B8 RT L0 */
    IDirect3DDevice9_ColorFill(dev, rt_lvl0, NULL, MAGENTA_ARGB);
    hr = pLoadSurf(rt_lvl0, NULL, NULL, dxt1_s, NULL, NULL, D3DX_FILTER_NONE, 0);
    if (FAILED(hr)) {
        fail_hr("E1_DXT1_d3dx_to_rt", hr, D3D_OK);
    } else if (FAILED(hr = readback_rt(dev, rt_lvl0, 64, 64, g_readbuf))) {
        fail_hr("E1_DXT1_d3dx_to_rt", hr, D3D_OK);
    } else {
        int bad = 0, fx = 0, fy = 0;
        DWORD fgot = 0, fwant = 0;
        for (y = 0; y < 64; y++) {
            for (x = 0; x < 64; x++) {
                DWORD want = pattern_888(0, x / 4, y / 4);
                DWORD got = g_readbuf[y * 64 + x] & 0x00FFFFFFu;
                if (!rgb_close(got, want, TOL)) {
                    if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                    bad++;
                }
            }
        }
        if (bad) fail_px("E1_DXT1_d3dx_to_rt", fx, fy, fgot, fwant, bad, 64 * 64);
        else pass_check();
    }

    /* E2: DXT1 DEFAULT L0 -> SYSTEMMEM X8R8G8B8 surface */
    hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, BASE_SIZE, BASE_SIZE, D3DFMT_X8R8G8B8,
                                                      D3DPOOL_SYSTEMMEM, &sys_dst, NULL);
    if (FAILED(hr)) {
        fail_hr("E2_DXT1_create_sysmem", hr, D3D_OK);
    } else {
        if (SUCCEEDED(IDirect3DSurface9_LockRect(sys_dst, &lr, NULL, 0))) {
            for (y = 0; y < 64; y++) {
                DWORD *row = (DWORD *)((BYTE *)lr.pBits + y * lr.Pitch);
                for (x = 0; x < 64; x++) row[x] = MAGENTA_ARGB;
            }
            IDirect3DSurface9_UnlockRect(sys_dst);
        }
        hr = pLoadSurf(sys_dst, NULL, NULL, dxt1_s, NULL, NULL, D3DX_FILTER_NONE, 0);
        if (hr == D3DERR_INVALIDCALL || hr == D3DXERR_INVALIDDATA) {
            skip_case("E2_DXT1_d3dx_to_sysmem", "D3DX refused the unlockable video-memory source");
        } else if (FAILED(hr)) {
            fail_hr("E2_DXT1_d3dx_to_sysmem", hr, D3D_OK);
        } else if (FAILED(hr = IDirect3DSurface9_LockRect(sys_dst, &lr, NULL, D3DLOCK_READONLY))) {
            fail_hr("E2_DXT1_d3dx_to_sysmem_lock", hr, D3D_OK);
        } else {
            int bad = 0, fx = 0, fy = 0;
            DWORD fgot = 0, fwant = 0;
            for (y = 0; y < 64; y++) {
                const DWORD *row = (const DWORD *)((const BYTE *)lr.pBits + y * lr.Pitch);
                for (x = 0; x < 64; x++) {
                    DWORD want = pattern_888(0, x / 4, y / 4);
                    DWORD got = row[x] & 0x00FFFFFFu;
                    if (!rgb_close(got, want, TOL)) {
                        if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                        bad++;
                    }
                }
            }
            IDirect3DSurface9_UnlockRect(sys_dst);
            if (bad) fail_px("E2_DXT1_d3dx_to_sysmem", fx, fy, fgot, fwant, bad, 64 * 64);
            else pass_check();
        }
        IDirect3DSurface9_Release(sys_dst);
    }

    IDirect3DSurface9_Release(dxt1_s);
    IDirect3DTexture9_Release(dxt1_def);
}

/* ============================================================================
 * Group F: Orbiter 2024 Sketchpad.fx StretchRect exact reproduction
 * ============================================================================ */
static void make_identity(D3DMATRIX *m)
{
    memset(m, 0, sizeof(*m));
    m->m[0][0] = 1.0f;
    m->m[1][1] = 1.0f;
    m->m[2][2] = 1.0f;
    m->m[3][3] = 1.0f;
}

/* D3DXMatrixOrthoOffCenterLH(l, r, b, t, zn, zf) */
static void make_ortho_offcenter_lh(D3DMATRIX *m, float l, float r, float b, float t,
                                    float zn, float zf)
{
    memset(m, 0, sizeof(*m));
    m->m[0][0] = 2.0f / (r - l);
    m->m[1][1] = 2.0f / (t - b);
    m->m[2][2] = 1.0f / (zf - zn);
    m->m[3][0] = (l + r) / (l - r);
    m->m[3][1] = (t + b) / (b - t);
    m->m[3][2] = zn / (zn - zf);
    m->m[3][3] = 1.0f;
}

typedef struct SkpHandles {
    MY_D3DXHANDLE eSketch;
    MY_D3DXHANDLE eWVP, eVP, eW;
    MY_D3DXHANDLE eTex0, eNoiseTex;
    MY_D3DXHANDLE ePen, eKey, eGamma, eNoiseColor, eColorMatrix;
    MY_D3DXHANDLE eSize, eTarget, eWidth, eRandom;
    MY_D3DXHANDLE eDashEn, eTexEn, eFntEn, eKeyEn, eWide, eClipEn, eEffectsEn;
} SkpHandles;

static void skp_stretch_case(IDirect3DDevice9 *dev, MY_ID3DXEffect *fx, const SkpHandles *h,
                             IDirect3DVertexDeclaration9 *decl,
                             IDirect3DTexture9 *src_tex, int src_dim,
                             IDirect3DSurface9 *rt_surf, int tgt_dim,
                             const RECT *sr, const RECT *dr, const char *tag)
{
    static const WORD idx[6] = { 0, 1, 2, 0, 2, 3 };
    SkpVtx vtx[4];
    D3DMATRIX mO, mW;
    D3DVIEWPORT9 vp;
    MY_D3DXVECTOR4 vTarget, vSize, vPen, vKey, vGamma, vNoiseColor;
    MY_D3DXVECTOR3 vWidth;
    UINT numPasses = 0;
    HRESULT hr;
    int x, y;
    float zfar = (float)tgt_dim;
    int in_scene = 0, in_fx = 0, in_pass = 0;

    make_identity(&mW);
    make_ortho_offcenter_lh(&mO, 0.0f, (float)tgt_dim, (float)tgt_dim, 0.0f, 0.0f, zfar);

    vTarget.x = 2.0f / (float)tgt_dim;
    vTarget.y = 2.0f / (float)tgt_dim;
    vTarget.z = (float)tgt_dim;
    vTarget.w = (float)tgt_dim;

    vSize.x = 1.0f / (float)src_dim;
    vSize.y = 1.0f / (float)src_dim;
    vSize.z = 1.0f;
    vSize.w = 1.0f;

    /* Orbiter LoadDefaults() values */
    vPen.x = 0.0f; vPen.y = 1.0f; vPen.z = 0.0f; vPen.w = 1.0f;
    vKey.x = 0.0f; vKey.y = 0.0f; vKey.z = 0.0f; vKey.w = 0.0f;
    vGamma.x = 1.0f; vGamma.y = 1.0f; vGamma.z = 1.0f; vGamma.w = 1.0f;
    vNoiseColor.x = 0.0f; vNoiseColor.y = 0.0f; vNoiseColor.z = 0.0f; vNoiseColor.w = 0.0f;
    vWidth.x = 1.0f; vWidth.y = 0.13f; vWidth.z = 0.0f;

    /* PushRenderTarget + pre-fill magenta so dropped quads are clearly distinguishable */
    IDirect3DDevice9_ColorFill(dev, rt_surf, NULL, MAGENTA_ARGB);
    IDirect3DDevice9_SetDepthStencilSurface(dev, NULL);
    hr = IDirect3DDevice9_SetRenderTarget(dev, 0, rt_surf);
    if (FAILED(hr)) { fail_hr(tag, hr, D3D_OK); return; }

    vp.X = 0; vp.Y = 0; vp.Width = (DWORD)tgt_dim; vp.Height = (DWORD)tgt_dim;
    vp.MinZ = 0.0f; vp.MaxZ = 1.0f;
    IDirect3DDevice9_SetViewport(dev, &vp);

    /* SetupDevice (SKPCHG_ALL, vmode=ORTHO, tCurrent=TRIANGLE, gWide=TRUE) */
    fx->lpVtbl->SetMatrix(fx, h->eWVP, &mO);
    fx->lpVtbl->SetMatrix(fx, h->eVP, &mO);
    fx->lpVtbl->SetMatrix(fx, h->eW, &mW);
    fx->lpVtbl->SetBool(fx, h->eClipEn, FALSE);

    fx->lpVtbl->SetValue(fx, h->ePen, &vPen, sizeof(vPen));
    fx->lpVtbl->SetBool(fx, h->eDashEn, FALSE);
    fx->lpVtbl->SetValue(fx, h->eWidth, &vWidth, sizeof(vWidth));

    fx->lpVtbl->SetValue(fx, h->eNoiseColor, &vNoiseColor, sizeof(vNoiseColor));
    fx->lpVtbl->SetValue(fx, h->eGamma, &vGamma, sizeof(vGamma));
    fx->lpVtbl->SetTexture(fx, h->eNoiseTex, NULL);
    fx->lpVtbl->SetValue(fx, h->eColorMatrix, &mW, sizeof(mW));
    fx->lpVtbl->SetBool(fx, h->eEffectsEn, FALSE);

    IDirect3DDevice9_SetRenderState(dev, D3DRS_SCISSORTESTENABLE, FALSE);

    fx->lpVtbl->SetTexture(fx, h->eTex0, (IDirect3DBaseTexture9 *)src_tex);
    fx->lpVtbl->SetBool(fx, h->eKeyEn, FALSE);
    fx->lpVtbl->SetValue(fx, h->eKey, &vKey, sizeof(vKey));
    fx->lpVtbl->SetVector(fx, h->eSize, &vSize);
    fx->lpVtbl->SetBool(fx, h->eTexEn, TRUE);
    fx->lpVtbl->SetBool(fx, h->eFntEn, FALSE);
    fx->lpVtbl->SetBool(fx, h->eWide, TRUE);

    /* StretchRect vertices (SkpVtxII with px=0, py=0, l=0, clr=0) */
    memset(vtx, 0, sizeof(vtx));
    vtx[0].x = (float)dr->left - 0.5f;  vtx[0].y = (float)dr->top - 0.5f;
    vtx[0].nx = (float)sr->left;        vtx[0].ny = (float)sr->top;
    vtx[0].fnc = SKPSW_TEXTURE | SKPSW_CENTER;

    vtx[1].x = (float)dr->left - 0.5f;  vtx[1].y = (float)dr->bottom - 0.5f;
    vtx[1].nx = (float)sr->left;        vtx[1].ny = (float)sr->bottom;
    vtx[1].fnc = SKPSW_TEXTURE | SKPSW_CENTER;

    vtx[2].x = (float)dr->right - 0.5f; vtx[2].y = (float)dr->bottom - 0.5f;
    vtx[2].nx = (float)sr->right;       vtx[2].ny = (float)sr->bottom;
    vtx[2].fnc = SKPSW_TEXTURE | SKPSW_CENTER;

    vtx[3].x = (float)dr->right - 0.5f; vtx[3].y = (float)dr->top - 0.5f;
    vtx[3].nx = (float)sr->right;       vtx[3].ny = (float)sr->top;
    vtx[3].fnc = SKPSW_TEXTURE | SKPSW_CENTER;

    /* Flush() */
    hr = IDirect3DDevice9_BeginScene(dev);
    if (FAILED(hr)) { fail_hr(tag, hr, D3D_OK); return; }
    in_scene = 1;

    IDirect3DDevice9_SetRenderState(dev, D3DRS_CULLMODE, D3DCULL_NONE);
    IDirect3DDevice9_SetVertexDeclaration(dev, decl);

    fx->lpVtbl->SetFloat(fx, h->eRandom, 0.5f);
    fx->lpVtbl->SetVector(fx, h->eTarget, &vTarget);
    hr = fx->lpVtbl->SetTechnique(fx, h->eSketch);
    if (SUCCEEDED(hr)) {
        hr = fx->lpVtbl->Begin(fx, &numPasses, D3DXFX_DONOTSAVESTATE);
        if (SUCCEEDED(hr)) in_fx = 1;
    }
    if (SUCCEEDED(hr)) {
        hr = fx->lpVtbl->BeginPass(fx, 0);
        if (SUCCEEDED(hr)) in_pass = 1;
    }
    if (SUCCEEDED(hr)) {
        IDirect3DDevice9_SetRenderState(dev, D3DRS_COLORWRITEENABLE, 0x7);
        IDirect3DDevice9_SetRenderState(dev, D3DRS_ALPHABLENDENABLE, TRUE);
        IDirect3DDevice9_SetRenderState(dev, D3DRS_ZENABLE, FALSE);
        IDirect3DDevice9_SetRenderState(dev, D3DRS_ZWRITEENABLE, FALSE);
        hr = IDirect3DDevice9_DrawIndexedPrimitiveUP(dev, D3DPT_TRIANGLELIST, 0, 4, 2,
                                                     idx, D3DFMT_INDEX16, vtx, sizeof(SkpVtx));
    }

    if (in_pass) fx->lpVtbl->EndPass(fx);
    if (in_fx) fx->lpVtbl->End(fx);
    IDirect3DDevice9_SetRenderState(dev, D3DRS_COLORWRITEENABLE, 0xF);
    IDirect3DDevice9_SetRenderState(dev, D3DRS_SCISSORTESTENABLE, FALSE);
    if (in_scene) IDirect3DDevice9_EndScene(dev);

    if (FAILED(hr)) {
        fail_hr(tag, hr, D3D_OK);
        return;
    }

    hr = readback_rt(dev, rt_surf, tgt_dim, tgt_dim, g_readbuf);
    if (FAILED(hr)) {
        fail_hr(tag, hr, D3D_OK);
        return;
    }

    /* Verify pixels well inside 4x4 blocks (skip within 1 texel of a block edge or quad edge),
     * plus verify pixels clearly outside the target rect stayed magenta.
     */
    {
        int bad = 0, checked = 0, fx_bad = 0, fy_bad = 0;
        DWORD fgot = 0, fwant = 0;
        float sw = (float)(sr->right - sr->left);
        float sh = (float)(sr->bottom - sr->top);
        float dw = (float)(dr->right - dr->left);
        float dh = (float)(dr->bottom - dr->top);

        for (y = 0; y < tgt_dim; y++) {
            for (x = 0; x < tgt_dim; x++) {
                DWORD got = g_readbuf[y * tgt_dim + x] & 0x00FFFFFFu;
                DWORD want;
                if (x >= dr->left && x < dr->right && y >= dr->top && y < dr->bottom) {
                    float u_tex, v_tex, bx_f, by_f;
                    int bx, by;
                    if (x < dr->left + 1 || x >= dr->right - 1 ||
                        y < dr->top + 1 || y >= dr->bottom - 1) {
                        continue;
                    }
                    u_tex = (float)sr->left + ((float)(x - dr->left) + 0.5f) * sw / dw;
                    v_tex = (float)sr->top + ((float)(y - dr->top) + 0.5f) * sh / dh;
                    bx = (int)u_tex / 4;
                    by = (int)v_tex / 4;
                    bx_f = u_tex - (float)(bx * 4);
                    by_f = v_tex - (float)(by * 4);
                    if (bx_f <= 1.01f || bx_f >= 2.99f || by_f <= 1.01f || by_f >= 2.99f) {
                        continue;
                    }
                    want = pattern_888(0, bx, by);
                } else if (x < dr->left - 1 || x > dr->right ||
                           y < dr->top - 1 || y > dr->bottom) {
                    want = MAGENTA_RGB;
                } else {
                    continue;
                }
                checked++;
                if (!rgb_close(got, want, TOL)) {
                    if (!bad) { fx_bad = x; fy_bad = y; fgot = got; fwant = want; }
                    bad++;
                }
            }
        }
        if (bad) fail_px(tag, fx_bad, fy_bad, fgot, fwant, bad, checked);
        else pass_check();
    }
}

static void group_f_sketchpad(IDirect3D9 *d3d, IDirect3DDevice9 *dev,
                              IDirect3DSurface9 *orig_bb, HMODULE hD3dx, const char *fx_path)
{
    /* Exact SketchpadDecl from OVP/D3D9Client/D3D9Util.h */
    static const D3DVERTEXELEMENT9 sketchpad_decl[] = {
        { 0, 0,  D3DDECLTYPE_FLOAT3,   D3DDECLMETHOD_DEFAULT, D3DDECLUSAGE_POSITION, 0 },
        { 0, 12, D3DDECLTYPE_FLOAT4,   D3DDECLMETHOD_DEFAULT, D3DDECLUSAGE_TEXCOORD, 0 },
        { 0, 28, D3DDECLTYPE_D3DCOLOR, D3DDECLMETHOD_DEFAULT, D3DDECLUSAGE_COLOR,    0 },
        { 0, 32, D3DDECLTYPE_D3DCOLOR, D3DDECLMETHOD_DEFAULT, D3DDECLUSAGE_COLOR,    1 },
        D3DDECL_END()
    };
    static const int dims[2] = { 64, 256 };

    PFN_D3DXCreateEffectFromFileA pCreateFx = NULL;
    FARPROC fp;
    MY_ID3DXEffect *fx = NULL;
    MY_ID3DXBuffer *errs = NULL;
    IDirect3DVertexDeclaration9 *decl = NULL;
    SkpHandles h;
    HRESULT hr;
    int di;

    if (!fx_path) {
        skip_case("F_sketchpad", "no Sketchpad.fx path given");
        return;
    }
    if (!hD3dx) {
        skip_case("F_sketchpad", "d3dx9_43.dll not loaded");
        return;
    }
    fp = GetProcAddress(hD3dx, "D3DXCreateEffectFromFileA");
    if (!fp) {
        skip_case("F_sketchpad", "D3DXCreateEffectFromFileA not found");
        return;
    }
    memcpy(&pCreateFx, &fp, sizeof(pCreateFx));

    if (!format_supported(d3d, D3DFMT_X8R8G8B8)) {
        skip_case("F_sketchpad", "X8R8G8B8 unsupported");
        return;
    }

    hr = pCreateFx(dev, fx_path, NULL, NULL, 0, NULL, &fx, &errs);
    if (FAILED(hr) || !fx) {
        const char *msg = "(no compiler message)";
        char clean[512];
        if (errs) {
            const char *raw = (const char *)errs->lpVtbl->GetBufferPointer(errs);
            DWORD sz = errs->lpVtbl->GetBufferSize(errs);
            if (raw && sz > 0) {
                size_t n = sz < sizeof(clean) - 1 ? (size_t)sz : sizeof(clean) - 1;
                size_t i;
                memcpy(clean, raw, n);
                clean[n] = '\0';
                for (i = 0; clean[i]; i++) {
                    if (clean[i] == '\r' || clean[i] == '\n') clean[i] = ' ';
                }
                msg = clean;
            }
        }
        if (hr != E_NOTIMPL) {
            g_checks++;
            g_fails++;
        }
        printf("%s F_create_effect: got hr=0x%08lx (%s) want hr=0x00000000\n",
               hr == E_NOTIMPL ? "SKIP" : "FAIL", (unsigned long)(DWORD)hr, msg);
        fflush(stdout);
        if (errs) errs->lpVtbl->Release(errs);
        if (fx) fx->lpVtbl->Release(fx);
        return;
    }
    if (errs) errs->lpVtbl->Release(errs);

    hr = IDirect3DDevice9_CreateVertexDeclaration(dev, sketchpad_decl, &decl);
    if (FAILED(hr)) {
        fail_hr("F_create_vdecl", hr, D3D_OK);
        fx->lpVtbl->Release(fx);
        return;
    }

    h.eSketch      = fx->lpVtbl->GetTechniqueByName(fx, "SketchTech");
    h.eWVP         = fx->lpVtbl->GetParameterByName(fx, NULL, "gWVP");
    h.eVP          = fx->lpVtbl->GetParameterByName(fx, NULL, "gVP");
    h.eW           = fx->lpVtbl->GetParameterByName(fx, NULL, "gW");
    h.eTex0        = fx->lpVtbl->GetParameterByName(fx, NULL, "gTex0");
    h.eNoiseTex    = fx->lpVtbl->GetParameterByName(fx, NULL, "gNoiseTex");
    h.ePen         = fx->lpVtbl->GetParameterByName(fx, NULL, "gPen");
    h.eKey         = fx->lpVtbl->GetParameterByName(fx, NULL, "gKey");
    h.eGamma       = fx->lpVtbl->GetParameterByName(fx, NULL, "gGamma");
    h.eNoiseColor  = fx->lpVtbl->GetParameterByName(fx, NULL, "gNoiseColor");
    h.eColorMatrix = fx->lpVtbl->GetParameterByName(fx, NULL, "gColorMatrix");
    h.eSize        = fx->lpVtbl->GetParameterByName(fx, NULL, "gSize");
    h.eTarget      = fx->lpVtbl->GetParameterByName(fx, NULL, "gTarget");
    h.eWidth       = fx->lpVtbl->GetParameterByName(fx, NULL, "gWidth");
    h.eRandom      = fx->lpVtbl->GetParameterByName(fx, NULL, "gRandom");
    h.eDashEn      = fx->lpVtbl->GetParameterByName(fx, NULL, "gDashEn");
    h.eTexEn       = fx->lpVtbl->GetParameterByName(fx, NULL, "gTexEn");
    h.eFntEn       = fx->lpVtbl->GetParameterByName(fx, NULL, "gFntEn");
    h.eKeyEn       = fx->lpVtbl->GetParameterByName(fx, NULL, "gKeyEn");
    h.eWide        = fx->lpVtbl->GetParameterByName(fx, NULL, "gWide");
    h.eClipEn      = fx->lpVtbl->GetParameterByName(fx, NULL, "gClipEn");
    h.eEffectsEn   = fx->lpVtbl->GetParameterByName(fx, NULL, "gEffectsEn");

    for (di = 0; di < 2; di++) {
        int dim = dims[di];
        IDirect3DTexture9 *src_tex = NULL, *rt_tex = NULL;
        IDirect3DSurface9 *rt_surf = NULL;
        char tag[80];
        RECT r_whole = { 0, 0, dim, dim };
        RECT r_same  = { 8, 8, 40, 40 };
        RECT r_src32 = { 0, 0, 32, 32 };
        RECT r_dst32 = { 16, 16, 48, 48 };
        RECT r_half  = { 0, 0, dim / 2, dim / 2 };

        hr = create_filled_tex(dev, dim, BASE_LEVELS, D3DFMT_DXT1, 0, 0, NULL, &src_tex);
        if (FAILED(hr)) {
            snprintf(tag, sizeof(tag), "F_DXT1_%d_create_src", dim);
            fail_hr(tag, hr, D3D_OK);
            continue;
        }

        hr = IDirect3DDevice9_CreateTexture(dev, (UINT)dim, (UINT)dim, 0,
                                            D3DUSAGE_RENDERTARGET | D3DUSAGE_AUTOGENMIPMAP,
                                            D3DFMT_X8R8G8B8, D3DPOOL_DEFAULT, &rt_tex, NULL);
        if (FAILED(hr)) {
            snprintf(tag, sizeof(tag), "F_X8R8G8B8_%d_create_rt", dim);
            fail_hr(tag, hr, D3D_OK);
            IDirect3DTexture9_Release(src_tex);
            continue;
        }

        hr = IDirect3DTexture9_GetSurfaceLevel(rt_tex, 0, &rt_surf);
        if (FAILED(hr)) {
            snprintf(tag, sizeof(tag), "F_X8R8G8B8_%d_get_rt_surf", dim);
            fail_hr(tag, hr, D3D_OK);
            IDirect3DTexture9_Release(rt_tex);
            IDirect3DTexture9_Release(src_tex);
            continue;
        }

        snprintf(tag, sizeof(tag), "F1_DXT1_%d_whole", dim);
        skp_stretch_case(dev, fx, &h, decl, src_tex, dim, rt_surf, dim, &r_whole, &r_whole, tag);

        snprintf(tag, sizeof(tag), "F2_DXT1_%d_same_rect", dim);
        skp_stretch_case(dev, fx, &h, decl, src_tex, dim, rt_surf, dim, &r_same, &r_same, tag);

        snprintf(tag, sizeof(tag), "F3_DXT1_%d_shifted", dim);
        skp_stretch_case(dev, fx, &h, decl, src_tex, dim, rt_surf, dim, &r_src32, &r_dst32, tag);

        snprintf(tag, sizeof(tag), "F4_DXT1_%d_enlarge2x", dim);
        skp_stretch_case(dev, fx, &h, decl, src_tex, dim, rt_surf, dim, &r_half, &r_whole, tag);

        fx->lpVtbl->SetTexture(fx, h.eTex0, NULL);
        IDirect3DDevice9_SetTexture(dev, 0, NULL);
        if (orig_bb) IDirect3DDevice9_SetRenderTarget(dev, 0, orig_bb);
        IDirect3DSurface9_Release(rt_surf);
        IDirect3DTexture9_Release(rt_tex);
        IDirect3DTexture9_Release(src_tex);
    }

    IDirect3DDevice9_SetVertexDeclaration(dev, NULL);
    IDirect3DVertexDeclaration9_Release(decl);
    fx->lpVtbl->Release(fx);
}

int main(int argc, char **argv)
{
    IDirect3D9 *d3d;
    IDirect3DDevice9 *dev = NULL;
    IDirect3DSurface9 *orig_bb = NULL;
    IDirect3DTexture9 *rt_tex = NULL;
    IDirect3DSurface9 *rt_lvl0 = NULL;
    D3DPRESENT_PARAMETERS pp;
    HWND hwnd;
    HMODULE hD3dx = NULL;
    HRESULT hr;
    const char *fx_path = argc > 1 ? argv[1] : NULL;

    d3d = Direct3DCreate9(D3D_SDK_VERSION);
    if (!d3d) return 2;

    hwnd = CreateWindowA("static", "d3d9copy", WS_OVERLAPPEDWINDOW, 0, 0, BASE_SIZE, BASE_SIZE,
                         NULL, NULL, NULL, NULL);
    memset(&pp, 0, sizeof(pp));
    pp.Windowed = TRUE;
    pp.SwapEffect = D3DSWAPEFFECT_DISCARD;
    pp.BackBufferWidth = BASE_SIZE;
    pp.BackBufferHeight = BASE_SIZE;
    pp.BackBufferFormat = D3DFMT_X8R8G8B8;
    pp.hDeviceWindow = hwnd;

    hr = IDirect3D9_CreateDevice(d3d, D3DADAPTER_DEFAULT, D3DDEVTYPE_HAL, hwnd,
                                 D3DCREATE_HARDWARE_VERTEXPROCESSING, &pp, &dev);
    if (FAILED(hr)) {
        hr = IDirect3D9_CreateDevice(d3d, D3DADAPTER_DEFAULT, D3DDEVTYPE_HAL, hwnd,
                                     D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, &dev);
    }
    if (FAILED(hr) || !dev) {
        IDirect3D9_Release(d3d);
        if (hwnd) DestroyWindow(hwnd);
        return 3;
    }

    printf("D3D9: %s\n", GetModuleHandleA("vmmate_d3d.dll") ? "vmmate" : "other");
    IDirect3DDevice9_GetBackBuffer(dev, 0, 0, D3DBACKBUFFER_TYPE_MONO, &orig_bb);

    hr = IDirect3DDevice9_CreateTexture(dev, BASE_SIZE, BASE_SIZE, BASE_LEVELS,
                                        D3DUSAGE_RENDERTARGET, D3DFMT_X8R8G8B8,
                                        D3DPOOL_DEFAULT, &rt_tex, NULL);
    if (FAILED(hr)) {
        fail_hr("main_create_rt_tex", hr, D3D_OK);
    } else {
        hr = IDirect3DTexture9_GetSurfaceLevel(rt_tex, 0, &rt_lvl0);
        if (FAILED(hr)) {
            fail_hr("main_get_rt_lvl0", hr, D3D_OK);
        } else {
            hD3dx = LoadLibraryA("d3dx9_43.dll");
            group_a_stretch_rect(d3d, dev, rt_tex);
            group_b_refusals(d3d, dev, rt_lvl0);
            group_c_update_surface(d3d, dev, rt_lvl0);
            group_c_fresh_source(dev);
            group_c_dc_on_other_level(dev);
            group_g_clear_order(dev);
            group_d_gdi_text(d3d, dev, rt_lvl0);
            group_e_d3dx_load_surface(d3d, dev, rt_lvl0, hD3dx);
            group_f_sketchpad(d3d, dev, orig_bb, hD3dx, fx_path);
            if (hD3dx) FreeLibrary(hD3dx);
            IDirect3DSurface9_Release(rt_lvl0);
        }
        IDirect3DTexture9_Release(rt_tex);
    }

    if (orig_bb) {
        IDirect3DDevice9_SetRenderTarget(dev, 0, orig_bb);
        IDirect3DSurface9_Release(orig_bb);
    }
    IDirect3DDevice9_Release(dev);
    IDirect3D9_Release(d3d);
    if (hwnd) DestroyWindow(hwnd);

    printf("D3D9COPY %s checks=%d fails=%d\n", g_fails == 0 ? "PASS" : "FAIL", g_checks, g_fails);
    fflush(stdout);
    return g_fails == 0 ? 0 : 1;
}
