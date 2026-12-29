/* oprobe 1: the cases d3d9-tables-o.md (section O: resources, formats and locks) marks NEEDS-SOURCE; windows-probes-no.md
 * WP-45 to WP-49. Our own probe, written from Microsoft's documentation only: IDirect3D9::CheckDeviceFormat,
 * IDirect3D9::CheckDeviceFormatConversion, D3DFORMAT, D3DUSAGE, D3DUSAGE_QUERY, D3DPOOL, the IDirect3DDevice9::Create*
 * pages and their Ex forms, Feature Summary (Direct3D 9 for Windows Vista), IDirect3DSurface9::GetDC and ReleaseDC,
 * LockRect and UnlockRect of IDirect3DSurface9, IDirect3DTexture9 and IDirect3DCubeTexture9, IDirect3DVolume9::LockBox,
 * D3DLOCKED_RECT, AddDirtyRect and AddDirtyBox, IDirect3DResource9::SetPriority and GetPriority, SetClipPlane and
 * GetClipPlane, StretchRect, UpdateTexture, Clear, SetDepthStencilSurface, SetRenderTarget, GetRenderTargetData,
 * ColorFill, and (for the ATI and depth FOURCCs) AMD's "Advanced DX9 Capabilities for ATI Radeon Cards". Every other
 * call (device and resource plumbing such as GetBackBuffer, GetSurfaceLevel, DrawPrimitiveUP, CheckDeviceMultiSampleType,
 * CheckDepthStencilMatch, Direct3DCreate9Ex and CreateDeviceEx) and the structures D3DCAPS9 and D3DADAPTER_IDENTIFIER9
 * are used as the SDK header declares them; their pages were not read for this probe. Pattern of
 * probes/ff/ffprobe4.c: every case prints tagged lines, the probe runs itself as a child, and a case that crashes or
 * hangs is reported and skipped; the children write into a ring the parent copies to stdout, so a killed or crashed
 * child loses no output. Line tags: F1 to F4 = WP-45 steps 1 to 4, C1 to C8 = WP-46, L1 to L9 = WP-47, S1 to S4 = WP-48, P1 to P3 = WP-49; a tag with X in front is the
 * same step on a Direct3D 9Ex device. HRESULTs are 8 hex digits. */
#define COBJMACROS
#include <windows.h>
#include <d3d9.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define FCC(a, b, c, d) ((D3DFORMAT)MAKEFOURCC(a, b, c, d))
#define H(x) ((unsigned long)(x))
#define N(a) (sizeof(a) / sizeof((a)[0]))
#define XRGB D3DFMT_X8R8G8B8
#define ARGB D3DFMT_A8R8G8B8
#define USAGE_QUERY_VERTEXTEXTURE 0x00100000u
#define USAGE_QUERY_SRGBREAD 0x00010000u
#define USAGE_QUERY_SRGBWRITE 0x00040000u
#define USAGE_QUERY_FILTER 0x00020000u
#define USAGE_QUERY_PPSB 0x00080000u
#define USAGE_SOFTWAREPROCESSING 0x00000010u
#define USAGE_DMAP 0x00004000u
#define USAGE_QUERY_LEGACYBUMPMAP 0x00008000u
#define USAGE_QUERY_WRAPANDMIP 0x00200000u

static IDirect3D9 *d3d;
static IDirect3DDevice9 *dev;
static IDirect3DDevice9Ex *devex;
static const char *X = ""; /* "X" in the Direct3D 9Ex pass */

/* cases are numbered in print order; a child started from case n skips the cases before n. A child writes its output
 * into the ring of the block it shares with the parent, which copies whole lines to stdout and, after a kill or a
 * crash, the rest; ms[] holds each case's time for the last lines of the run. */
#define RING 0x40000u
#define MAXCASE 1024
struct progress {
    volatile LONG idx, reported, head, tail, children;
    DWORD t0, begin, spawn, startup;
    char tag[160], call[48];
    DWORD ms[MAXCASE];
    char tags[MAXCASE][48];
    char ring[RING];
};
static struct progress *prog;
static LONG ncase, from;

static void put(const char *s, ULONG n)
{
    while (n) {
        ULONG h = (ULONG)prog->head, k = RING - (h - (ULONG)prog->tail);
        if (!k) { Sleep(1); continue; }
        if (k > n) k = n;
        for (ULONG i = 0; i < k; i++) prog->ring[(h + i) % RING] = s[i];
        InterlockedExchange(&prog->head, (LONG)(h + k));
        s += k; n -= k;
    }
}
static int out(const char *fmt, ...)
{
    char b[4096];
    va_list a;
    int n;
    va_start(a, fmt);
    n = vsnprintf(b, sizeof(b), fmt, a);
    va_end(a);
    b[sizeof(b) - 1] = 0;
    if (n < 0 || n >= (int)sizeof(b)) n = (int)strlen(b);
    put(b, (ULONG)n);
    return n;
}
#define printf out
/* names the call a case is about to make, for the line of a child that is killed */
static void at(const char *call) { lstrcpynA(prog->call, call, sizeof(prog->call)); }

static int want(const char *tag)
{
    LONG i = ncase++;
    DWORD now = GetTickCount();
    if (i < from) return 0;
    if (i == from) prog->startup += now - prog->spawn;
    else if (prog->idx >= 0 && prog->idx < MAXCASE) prog->ms[prog->idx] = now - prog->t0;
    snprintf(prog->tag, sizeof(prog->tag), "%s%s", X, tag);
    if (i < MAXCASE) lstrcpynA(prog->tags[i], prog->tag, sizeof(prog->tags[i]));
    at("-");
    prog->t0 = now;
    prog->idx = i;
    return 1;
}

/* the last lines before "# oprobe done": each step's time and the ten slowest cases, in ms */
static void timing(void)
{
    DWORD now = GetTickCount(), sum = 0;
    LONG n = ncase < MAXCASE ? ncase : MAXCASE, top[10];
    char step[48] = "";
    if (prog->idx >= 0 && prog->idx < MAXCASE) prog->ms[prog->idx] = now - prog->t0;
    printf("# oprobe time total=%lu children=%ld startup=%lu steps:", H(now - prog->begin), (long)prog->children,
           H(prog->startup));
    for (LONG i = 0; i <= n; i++) {
        char s[48] = "", *sp;
        if (i < n) lstrcpynA(s, prog->tags[i], sizeof(s));
        if ((sp = strchr(s, ' '))) *sp = 0;
        if (i == n || strcmp(s, step)) {
            if (*step) printf(" %s=%lu", step, H(sum));
            lstrcpynA(step, s, sizeof(step));
            sum = 0;
        }
        if (i < n) sum += prog->ms[i];
    }
    printf("\n# oprobe time slowest:");
    for (int k = 0; k < 10; k++) top[k] = -1;
    for (LONG i = 0; i < n; i++) {
        int k = 10;
        while (k > 0 && (top[k - 1] < 0 || prog->ms[i] > prog->ms[top[k - 1]])) k--;
        if (k == 10) continue;
        memmove(&top[k + 1], &top[k], (9 - k) * sizeof(top[0]));
        top[k] = i;
    }
    for (int k = 0; k < 10 && top[k] >= 0; k++) printf("%s %s %lu", k ? ";" : "", prog->tags[top[k]], H(prog->ms[top[k]]));
    printf("\n");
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
    if (prog->idx >= 0 && prog->idx < MAXCASE) prog->ms[prog->idx] = GetTickCount() - prog->t0;
    if (prog->head && prog->ring[((ULONG)prog->head - 1) % RING] != '\n') printf("\n");
    printf("%s crashed code=%08lx at=%s+%lx\n", prog->tag, H(e->ExceptionRecord->ExceptionCode),
           base ? base + 1 : name, (unsigned long)((ULONG_PTR)a - (ULONG_PTR)m));
    prog->reported = 1;
    TerminateProcess(GetCurrentProcess(), e->ExceptionRecord->ExceptionCode);
    return EXCEPTION_EXECUTE_HANDLER;
}

static const struct { const char *n; D3DFORMAT f; } fmts[] = {
    {"UNKNOWN", D3DFMT_UNKNOWN}, {"R8G8B8", D3DFMT_R8G8B8}, {"A8R8G8B8", ARGB}, {"X8R8G8B8", XRGB},
    {"R5G6B5", D3DFMT_R5G6B5}, {"X1R5G5B5", D3DFMT_X1R5G5B5}, {"A1R5G5B5", D3DFMT_A1R5G5B5},
    {"A4R4G4B4", D3DFMT_A4R4G4B4}, {"R3G3B2", D3DFMT_R3G3B2}, {"A8", D3DFMT_A8}, {"A8R3G3B2", D3DFMT_A8R3G3B2},
    {"X4R4G4B4", D3DFMT_X4R4G4B4}, {"A2B10G10R10", D3DFMT_A2B10G10R10}, {"A8B8G8R8", D3DFMT_A8B8G8R8},
    {"X8B8G8R8", D3DFMT_X8B8G8R8}, {"G16R16", D3DFMT_G16R16}, {"A2R10G10B10", D3DFMT_A2R10G10B10},
    {"A16B16G16R16", D3DFMT_A16B16G16R16}, {"A8P8", D3DFMT_A8P8}, {"P8", D3DFMT_P8}, {"L8", D3DFMT_L8},
    {"A8L8", D3DFMT_A8L8}, {"A4L4", D3DFMT_A4L4}, {"V8U8", D3DFMT_V8U8}, {"L6V5U5", (D3DFORMAT)61},
    {"X8L8V8U8", (D3DFORMAT)62}, {"Q8W8V8U8", D3DFMT_Q8W8V8U8}, {"V16U16", D3DFMT_V16U16},
    {"A2W10V10U10", (D3DFORMAT)67}, {"UYVY", D3DFMT_UYVY}, {"R8G8_B8G8", FCC('R', 'G', 'B', 'G')},
    {"YUY2", D3DFMT_YUY2}, {"G8R8_G8B8", FCC('G', 'R', 'G', 'B')}, {"DXT1", D3DFMT_DXT1}, {"DXT2", D3DFMT_DXT2},
    {"DXT3", D3DFMT_DXT3}, {"DXT4", D3DFMT_DXT4}, {"DXT5", D3DFMT_DXT5}, {"D16_LOCKABLE", D3DFMT_D16_LOCKABLE},
    {"D32", D3DFMT_D32}, {"D15S1", D3DFMT_D15S1}, {"D24S8", D3DFMT_D24S8}, {"D24X8", D3DFMT_D24X8},
    {"D24X4S4", D3DFMT_D24X4S4}, {"D16", D3DFMT_D16}, {"D32F_LOCKABLE", D3DFMT_D32F_LOCKABLE},
    {"D24FS8", (D3DFORMAT)83}, {"D32_LOCKABLE", (D3DFORMAT)84}, {"S8_LOCKABLE", (D3DFORMAT)85},
    {"L16", D3DFMT_L16}, {"Q16W16V16U16", D3DFMT_Q16W16V16U16}, {"MULTI2_ARGB8", FCC('M', 'E', 'T', '1')},
    {"R16F", D3DFMT_R16F}, {"G16R16F", D3DFMT_G16R16F}, {"A16B16G16R16F", D3DFMT_A16B16G16R16F},
    {"R32F", D3DFMT_R32F}, {"G32R32F", D3DFMT_G32R32F}, {"A32B32G32R32F", D3DFMT_A32B32G32R32F},
    {"CxV8U8", (D3DFORMAT)117}, {"A1", (D3DFORMAT)118}, {"ATI1", FCC('A', 'T', 'I', '1')},
    {"ATI2", FCC('A', 'T', 'I', '2')}, {"INTZ", FCC('I', 'N', 'T', 'Z')}, {"DF16", FCC('D', 'F', '1', '6')},
    {"DF24", FCC('D', 'F', '2', '4')}, {"RESZ", FCC('R', 'E', 'S', 'Z')}, {"NULL", FCC('N', 'U', 'L', 'L')},
    {"XXXX", FCC('X', 'X', 'X', 'X')}, {"200", (D3DFORMAT)200},
};

static const char *fn(D3DFORMAT f)
{
    for (unsigned i = 0; i < N(fmts); i++) if (fmts[i].f == f) return fmts[i].n;
    return "?";
}
static D3DFORMAT ff(const char *n)
{
    for (unsigned i = 0; i < N(fmts); i++) if (!strcmp(fmts[i].n, n)) return fmts[i].f;
    return D3DFMT_UNKNOWN;
}
static const char *const pooln[] = {"default", "managed", "systemmem", "scratch", "pool4"};
static const char *pn(DWORD p) { return p < 5 ? pooln[p] : "poolbig"; }
static HRESULT chk(DWORD usage, D3DRESOURCETYPE t, D3DFORMAT f)
{
    at("CheckDeviceFormat");
    return IDirect3D9_CheckDeviceFormat(d3d, 0, D3DDEVTYPE_HAL, XRGB, usage, t, f);
}

/* ---------------------------------------------------------------- creation helper */
enum { K_TEX, K_CUBE, K_VOL, K_OFF, K_RT, K_DS, K_VB, K_IB };
static const char *const kn[] = {"tex", "cube", "vol", "off", "rt", "ds", "vb", "ib"};
static const char *const kcall[] = {"CreateTexture", "CreateCubeTexture", "CreateVolumeTexture",
    "CreateOffscreenPlainSurface", "CreateRenderTarget", "CreateDepthStencilSurface", "CreateVertexBuffer",
    "CreateIndexBuffer"};

/* creates one resource; *out receives it (the caller releases) or NULL. The out pointer starts as mk_init, and mk_raw
 * holds what the call left in it, so a case can tell whether a failing call wrote it */
#define SENT ((void *)(ULONG_PTR)0x5a5a5a5a)
static void *mk_init, *mk_raw;
static HRESULT mk(int k, UINT w, UINT h, UINT d, UINT levels, DWORD usage, D3DFORMAT f, DWORD pool, HANDLE *sh,
                  IUnknown **out)
{
    D3DPOOL p = (D3DPOOL)pool;
    void *o = mk_init;
    HRESULT hr = E_FAIL;
    at(kcall[k]);
    switch (k) {
    case K_TEX: hr = IDirect3DDevice9_CreateTexture(dev, w, h, levels, usage, f, p, (IDirect3DTexture9 **)&o, sh); break;
    case K_CUBE: hr = IDirect3DDevice9_CreateCubeTexture(dev, w, levels, usage, f, p, (IDirect3DCubeTexture9 **)&o, sh); break;
    case K_VOL: hr = IDirect3DDevice9_CreateVolumeTexture(dev, w, h, d, levels, usage, f, p, (IDirect3DVolumeTexture9 **)&o, sh); break;
    case K_OFF: hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, w, h, f, p, (IDirect3DSurface9 **)&o, sh); break;
    case K_RT: hr = IDirect3DDevice9_CreateRenderTarget(dev, w, h, f, D3DMULTISAMPLE_NONE, 0, FALSE, (IDirect3DSurface9 **)&o, sh); break;
    case K_DS: hr = IDirect3DDevice9_CreateDepthStencilSurface(dev, w, h, f, D3DMULTISAMPLE_NONE, 0, FALSE, (IDirect3DSurface9 **)&o, sh); break;
    case K_VB: hr = IDirect3DDevice9_CreateVertexBuffer(dev, 256, usage, 0, p, (IDirect3DVertexBuffer9 **)&o, sh); break;
    case K_IB: hr = IDirect3DDevice9_CreateIndexBuffer(dev, 256, usage, D3DFMT_INDEX16, p, (IDirect3DIndexBuffer9 **)&o, sh); break;
    }
    mk_raw = o;
    if (FAILED(hr) || o == SENT) o = NULL;
    if (out) *out = o;
    else if (o) IUnknown_Release((IUnknown *)o);
    return hr;
}
static HRESULT mk0(int k, UINT w, UINT h, DWORD usage, D3DFORMAT f, DWORD pool)
{
    return mk(k, w, h, 4, 1, usage, f, pool, NULL, NULL);
}
/* one creation, one line */
static void cr(const char *tag, int k, UINT w, UINT h, UINT d, UINT levels, DWORD usage, D3DFORMAT f, DWORD pool)
{
    printf("%s%s kind=%s pool=%s usage=%08lx fmt=%s size=%ux%ux%u levels=%u hr=%08lx\n", X, tag, kn[k], pn(pool),
           H(usage), fn(f), w, h, d, levels, H(mk(k, w, h, d, levels, usage, f, pool, NULL, NULL)));
}
static char gc(HRESULT hr) /* grid letter */
{
    return hr == D3D_OK ? 'C' : hr == D3DERR_INVALIDCALL ? 'I' : hr == D3DERR_NOTAVAILABLE ? 'N' : '?';
}
/* one pitch entry: the pitch of a whole read-only lock of level l, the letter of a failed creation, or lock:<hr> */
static void pitch1(int k, UINT w, UINT h, UINT levels, UINT l, D3DFORMAT f, DWORD pool)
{
    IUnknown *o = NULL;
    D3DLOCKED_RECT lr = {0, NULL};
    HRESULT hr = mk(k, w, h, 1, levels, 0, f, pool, NULL, &o);
    if (FAILED(hr) || !o) { printf("%c", gc(hr)); return; }
    at("LockRect");
    if (k == K_TEX) {
        hr = IDirect3DTexture9_LockRect((IDirect3DTexture9 *)o, l, &lr, NULL, D3DLOCK_READONLY);
        if (SUCCEEDED(hr)) IDirect3DTexture9_UnlockRect((IDirect3DTexture9 *)o, l);
    } else {
        hr = IDirect3DSurface9_LockRect((IDirect3DSurface9 *)o, &lr, NULL, D3DLOCK_READONLY);
        if (SUCCEEDED(hr)) IDirect3DSurface9_UnlockRect((IDirect3DSurface9 *)o);
    }
    if (SUCCEEDED(hr)) printf("%d", (int)lr.Pitch);
    else printf("lock:%08lx", H(hr));
    IUnknown_Release(o);
}

/* ---------------------------------------------------------------- WP-45: formats */
static void f1(void)
{
    static const char *const afs[] = {"UNKNOWN", "X8R8G8B8", "A8R8G8B8", "R5G6B5", "DXT1", "D24S8"};
    static const char *const more[] = {"A2R10G10B10", "X1R5G5B5", "A1R5G5B5", "200"};
    static const DWORD dts[] = {6, 7, 0x7FFFFFFFu, 0x80000000u};
    if (want("F1")) {
    for (UINT ad = 0; ad < 2; ad++)
        for (int dt = 0; dt <= 5; dt++)
            for (unsigned a = 0; a < N(afs); a++) {
                if (ad && a > 1) continue;
                printf("F1 adapter=%u devtype=%d af=%s usage=0 rtype=3 fmt=A8R8G8B8 hr=%08lx fmt=XXXX hr=%08lx\n", ad,
                       dt, afs[a], H(IDirect3D9_CheckDeviceFormat(d3d, ad, (D3DDEVTYPE)dt, ff(afs[a]), 0, D3DRTYPE_TEXTURE, ARGB)),
                       H(IDirect3D9_CheckDeviceFormat(d3d, ad, (D3DDEVTYPE)dt, ff(afs[a]), 0, D3DRTYPE_TEXTURE, ff("XXXX"))));
            }
    for (int t = 0; t <= 8; t++)
        printf("F1 adapter=0 devtype=1 af=X8R8G8B8 usage=0 rtype=%d fmt=A8R8G8B8 hr=%08lx\n", t,
               H(chk(0, (D3DRESOURCETYPE)t, ARGB)));
    for (int dt = 0; dt <= 5; dt++)
        for (unsigned a = 0; a < N(more); a++)
            printf("F1 adapter=0 devtype=%d af=%s usage=0 rtype=3 fmt=A8R8G8B8 hr=%08lx fmt=XXXX hr=%08lx\n", dt, more[a],
                   H(IDirect3D9_CheckDeviceFormat(d3d, 0, (D3DDEVTYPE)dt, ff(more[a]), 0, D3DRTYPE_TEXTURE, ARGB)),
                   H(IDirect3D9_CheckDeviceFormat(d3d, 0, (D3DDEVTYPE)dt, ff(more[a]), 0, D3DRTYPE_TEXTURE, ff("XXXX"))));
    }
    if (want("F1 devtypes")) /* device types that are no member of D3DDEVTYPE, D3DDEVTYPE_FORCE_DWORD among them */
        for (unsigned d = 0; d < N(dts); d++)
            for (unsigned a = 0; a < 2; a++)
                printf("F1 adapter=0 devtype=%lu af=%s usage=0 rtype=3 fmt=A8R8G8B8 hr=%08lx fmt=XXXX hr=%08lx\n", H(dts[d]),
                       afs[a], H(IDirect3D9_CheckDeviceFormat(d3d, 0, (D3DDEVTYPE)dts[d], ff(afs[a]), 0, D3DRTYPE_TEXTURE, ARGB)),
                       H(IDirect3D9_CheckDeviceFormat(d3d, 0, (D3DDEVTYPE)dts[d], ff(afs[a]), 0, D3DRTYPE_TEXTURE, ff("XXXX"))));
}

/* the further columns of WP-45 step 2, printed after more=: RENDERTARGET with each usage OF-2b (3) names for a surface
 * that the 18 columns never pair with it, and three bits Microsoft's headers do not define */
static const DWORD f2more[] = {D3DUSAGE_RENDERTARGET | D3DUSAGE_AUTOGENMIPMAP, D3DUSAGE_RENDERTARGET | USAGE_QUERY_SRGBREAD,
    D3DUSAGE_RENDERTARGET | USAGE_QUERY_VERTEXTEXTURE, D3DUSAGE_RENDERTARGET | USAGE_QUERY_FILTER, 0x4, 0x400000,
    0x80000000u};
static void f2line(const char *n, D3DFORMAT f, D3DRESOURCETYPE t, const DWORD *us, unsigned nu)
{
    printf("F2 fmt=%s rtype=%d hr=", n, (int)t);
    for (unsigned u = 0; u < nu; u++) printf("%s%08lx", u ? "," : "", H(chk(us[u], t, f)));
    printf(" more=");
    for (unsigned u = 0; u < N(f2more); u++) printf("%s%08lx", u ? "," : "", H(chk(f2more[u], t, f)));
    printf("\n");
}
static void f2(void)
{
    static const DWORD us[] = {0, D3DUSAGE_RENDERTARGET, D3DUSAGE_DEPTHSTENCIL, D3DUSAGE_AUTOGENMIPMAP, D3DUSAGE_DYNAMIC,
        USAGE_QUERY_SRGBREAD, USAGE_QUERY_SRGBWRITE, USAGE_QUERY_VERTEXTEXTURE, USAGE_QUERY_FILTER, USAGE_QUERY_PPSB,
        D3DUSAGE_DEPTHSTENCIL | D3DUSAGE_AUTOGENMIPMAP, D3DUSAGE_AUTOGENMIPMAP | D3DUSAGE_DYNAMIC, USAGE_DMAP,
        USAGE_SOFTWAREPROCESSING, USAGE_QUERY_LEGACYBUMPMAP, USAGE_QUERY_WRAPANDMIP, 0x04000000u,
        D3DUSAGE_RENDERTARGET | 0x04000000u};
    static const D3DRESOURCETYPE ts[] = {D3DRTYPE_SURFACE, D3DRTYPE_TEXTURE, D3DRTYPE_CUBETEXTURE, D3DRTYPE_VOLUMETEXTURE};
    static const DWORD nu[] = {D3DUSAGE_RENDERTARGET | USAGE_QUERY_PPSB, D3DUSAGE_RENDERTARGET | 0x04000000u,
        D3DUSAGE_RENDERTARGET | D3DUSAGE_DYNAMIC, D3DUSAGE_RENDERTARGET | USAGE_QUERY_SRGBWRITE};
    static const struct { const char *n; DWORD v; } more[] = {{"UNKNOWN", 0}, {"VERTEXDATA", 100}, {"INDEX16", 101},
        {"INDEX32", 102}, {"BINARYBUFFER", 199}, {"A2B10G10R10_XR_BIAS", 119}};
    static const D3DRESOURCETYPE ts5[] = {D3DRTYPE_SURFACE, D3DRTYPE_TEXTURE, D3DRTYPE_CUBETEXTURE, D3DRTYPE_VOLUMETEXTURE,
        D3DRTYPE_VOLUME};
    if (want("F2")) {
        printf("# F2 columns: usage 0, RENDERTARGET, DEPTHSTENCIL, AUTOGENMIPMAP, DYNAMIC, QUERY_SRGBREAD, QUERY_SRGBWRITE, "
               "QUERY_VERTEXTEXTURE, QUERY_FILTER, QUERY_POSTPIXELSHADER_BLENDING, DEPTHSTENCIL+AUTOGENMIPMAP, "
               "AUTOGENMIPMAP+DYNAMIC, DMAP, SOFTWAREPROCESSING, QUERY_LEGACYBUMPMAP, QUERY_WRAPANDMIP, 04000000, "
               "RENDERTARGET+04000000\n");
        printf("# F2 more columns: RENDERTARGET+AUTOGENMIPMAP, RENDERTARGET+QUERY_SRGBREAD, RENDERTARGET+QUERY_VERTEXTEXTURE, "
               "RENDERTARGET+QUERY_FILTER, 00000004, 00400000, 80000000\n");
        for (unsigned i = 1; i < N(fmts); i++)
            for (unsigned t = 0; t < N(ts); t++) f2line(fmts[i].n, fmts[i].f, ts[t], us, N(us));
        for (unsigned u = 0; u < N(nu); u++)
            printf("F2 fmt=NULL rtype=1 usage=%08lx hr=%08lx\n", H(nu[u]), H(chk(nu[u], D3DRTYPE_SURFACE, ff("NULL"))));
    }
    if (want("F2 rtype=2"))
        for (unsigned i = 1; i < N(fmts); i++) f2line(fmts[i].n, fmts[i].f, D3DRTYPE_VOLUME, us, N(us));
    if (want("F2 more-formats")) /* UNKNOWN and the five members the table leaves out, on the five resource types */
        for (unsigned i = 0; i < N(more); i++)
            for (unsigned t = 0; t < N(ts5); t++) f2line(more[i].n, (D3DFORMAT)more[i].v, ts5[t], us, N(us));
}

/* ---------------------------------------------------------------- drawing and read-back */
static IDirect3DSurface9 *rt64; /* 64 x 64 A8R8G8B8 render target the drawing cases use */
struct vtx { float x, y, z, rhw, u, v; };
#define TSS(s, k, v) IDirect3DDevice9_SetTextureStageState(dev, s, k, v)
#define RS(k, v) IDirect3DDevice9_SetRenderState(dev, k, v)
#define SS(s, k, v) IDirect3DDevice9_SetSamplerState(dev, s, k, v)

/* reads the A8R8G8B8 or X8R8G8B8 pixel (x, y) of a render target w x h into *v; the read-back's HRESULT */
static HRESULT pxh(IDirect3DSurface9 *rt, UINT w, UINT h, D3DFORMAT f, UINT x, UINT y, DWORD *v)
{
    IDirect3DSurface9 *s = NULL;
    D3DLOCKED_RECT lr;
    HRESULT hr;
    at("GetRenderTargetData");
    if (FAILED(hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, w, h, f, D3DPOOL_SYSTEMMEM, &s, NULL))) return hr;
    if (SUCCEEDED(hr = IDirect3DDevice9_GetRenderTargetData(dev, rt, s)) &&
        SUCCEEDED(hr = IDirect3DSurface9_LockRect(s, &lr, NULL, D3DLOCK_READONLY))) {
        memcpy(v, (BYTE *)lr.pBits + y * lr.Pitch + x * 4, 4);
        IDirect3DSurface9_UnlockRect(s);
    }
    IDirect3DSurface9_Release(s);
    return hr;
}
/* the pixel, or 0xdeadbeef */
static DWORD px(IDirect3DSurface9 *rt, UINT w, UINT h, D3DFORMAT f, UINT x, UINT y)
{
    DWORD v = 0xdeadbeef;
    pxh(rt, w, h, f, x, y, &v);
    return v;
}

/* a quad over (0, 0)-(w, h) at depth z, textured with stage 0's texture (colour and alpha from the texture) */
static HRESULT quad(float w, float h, float z)
{
    struct vtx v[4] = {{-0.5f, -0.5f, z, 1, 0, 0}, {w - 0.5f, -0.5f, z, 1, 1, 0}, {-0.5f, h - 0.5f, z, 1, 0, 1},
                       {w - 0.5f, h - 0.5f, z, 1, 1, 1}};
    HRESULT hr;
    at("DrawPrimitiveUP");
    IDirect3DDevice9_SetFVF(dev, D3DFVF_XYZRHW | D3DFVF_TEX1);
    IDirect3DDevice9_BeginScene(dev);
    hr = IDirect3DDevice9_DrawPrimitiveUP(dev, D3DPT_TRIANGLESTRIP, 2, v, sizeof(v[0]));
    IDirect3DDevice9_EndScene(dev);
    return hr;
}

static void draw_state(void)
{
    RS(D3DRS_LIGHTING, FALSE); RS(D3DRS_ZENABLE, FALSE); RS(D3DRS_CULLMODE, D3DCULL_NONE);
    RS(D3DRS_ALPHABLENDENABLE, FALSE); RS(D3DRS_ALPHATESTENABLE, FALSE); RS(D3DRS_FOGENABLE, FALSE);
    TSS(0, D3DTSS_COLOROP, D3DTOP_SELECTARG1); TSS(0, D3DTSS_COLORARG1, D3DTA_TEXTURE);
    TSS(0, D3DTSS_ALPHAOP, D3DTOP_SELECTARG1); TSS(0, D3DTSS_ALPHAARG1, D3DTA_TEXTURE);
    TSS(1, D3DTSS_COLOROP, D3DTOP_DISABLE); TSS(1, D3DTSS_ALPHAOP, D3DTOP_DISABLE);
    SS(0, D3DSAMP_MINFILTER, D3DTEXF_POINT); SS(0, D3DSAMP_MAGFILTER, D3DTEXF_POINT);
    SS(0, D3DSAMP_MIPFILTER, D3DTEXF_NONE); SS(0, D3DSAMP_MAXMIPLEVEL, 0);
}

/* WP-45 step 3: what the fixed-function stage reads from one texel of each format (A8R8G8B8 pixel, alpha first) */
static void f3(void)
{
    static const struct { const char *n; int len; BYTE b[16]; } t[] = {
        {"X8R8G8B8", 4, {0x60, 0x40, 0x20, 0x00}}, {"R5G6B5", 2, {0x00, 0xF8}}, {"A8", 1, {0x80}}, {"L8", 1, {0x80}},
        {"A8L8", 2, {0x40, 0x80}}, {"A4L4", 1, {0x84}}, {"L16", 2, {0x00, 0x80}},
        {"G16R16", 4, {0x00, 0x40, 0x00, 0x80}}, {"R16F", 2, {0x00, 0x34}}, {"G16R16F", 4, {0x00, 0x34, 0x00, 0x38}},
        {"R32F", 4, {0x00, 0x00, 0x80, 0x3E}}, {"G32R32F", 8, {0x00, 0x00, 0x80, 0x3E, 0x00, 0x00, 0x00, 0x3F}},
        {"V8U8", 2, {0x40, 0x20}}, {"X8L8V8U8", 4, {0x40, 0x20, 0xFF, 0x00}}, {"Q8W8V8U8", 4, {0x20, 0x40, 0x60, 0x7F}},
        {"ATI1", 8, {0x80, 0x80}}, {"ATI2", 16, {0x40, 0x40, 0, 0, 0, 0, 0, 0, 0xC0, 0xC0}},
    };
    static const char *const dz[] = {"INTZ", "DF16", "DF24"};
    char tag[40];
    for (unsigned i = 0; i < N(t); i++) {
        IDirect3DTexture9 *tex = NULL;
        D3DLOCKED_RECT lr;
        D3DFORMAT f = ff(t[i].n);
        HRESULT hr;
        snprintf(tag, sizeof(tag), "F3 fmt=%s", t[i].n);
        if (!want(tag)) continue;
        printf("%s check=%08lx", tag, H(chk(0, D3DRTYPE_TEXTURE, f)));
        hr = IDirect3DDevice9_CreateTexture(dev, 4, 4, 1, 0, f, D3DPOOL_MANAGED, &tex, NULL);
        printf(" create=%08lx", H(hr));
        if (FAILED(hr)) { printf("\n"); continue; }
        hr = IDirect3DTexture9_LockRect(tex, 0, &lr, NULL, 0);
        printf(" lock=%08lx", H(hr));
        if (SUCCEEDED(hr)) {
            int total = strncmp(t[i].n, "ATI", 3) ? lr.Pitch * 4 : t[i].len; /* ATI1, ATI2: the level is one block */
            char texel[40]; /* 16 hex digits, " pitch=" and up to 11 more characters */
            for (int o = 0; o + t[i].len <= total; o += t[i].len) memcpy((BYTE *)lr.pBits + o, t[i].b, t[i].len);
            IDirect3DTexture9_UnlockRect(tex, 0);
            hr = IDirect3DTexture9_LockRect(tex, 0, &lr, NULL, D3DLOCK_READONLY);
            if (SUCCEEDED(hr)) {
                for (int k = 0; k < 8; k++) snprintf(texel + 2 * k, 3, "%02x", ((BYTE *)lr.pBits)[k]);
                snprintf(texel + 16, sizeof(texel) - 16, " pitch=%d", (int)lr.Pitch);
                IDirect3DTexture9_UnlockRect(tex, 0);
            } else snprintf(texel, sizeof(texel), "lock:%08lx", H(hr));
            draw_state();
            IDirect3DDevice9_SetRenderTarget(dev, 0, rt64);
            IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0x12345678, 1.0f, 0);
            IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)tex);
            hr = quad(64, 64, 0.5f);
            printf(" draw=%08lx px=%08lx texel=%s", H(hr), H(px(rt64, 64, 64, ARGB, 32, 32)), texel);
            IDirect3DDevice9_SetTexture(dev, 0, NULL);
        }
        printf("\n");
        IDirect3DTexture9_Release(tex);
    }
    for (unsigned i = 0; i < N(dz); i++) { /* depth textures: cleared to 0.5 as the depth buffer, then sampled */
        IDirect3DTexture9 *tex = NULL;
        IDirect3DSurface9 *s = NULL;
        HRESULT hr;
        snprintf(tag, sizeof(tag), "F3 fmt=%s", dz[i]);
        if (!want(tag)) continue;
        printf("%s check-ds-tex=%08lx", tag, H(chk(D3DUSAGE_DEPTHSTENCIL, D3DRTYPE_TEXTURE, ff(dz[i]))));
        hr = IDirect3DDevice9_CreateTexture(dev, 64, 64, 1, D3DUSAGE_DEPTHSTENCIL, ff(dz[i]), D3DPOOL_DEFAULT, &tex, NULL);
        printf(" create=%08lx", H(hr));
        if (FAILED(hr)) { printf("\n"); continue; }
        IDirect3DTexture9_GetSurfaceLevel(tex, 0, &s);
        draw_state();
        IDirect3DDevice9_SetRenderTarget(dev, 0, rt64);
        hr = IDirect3DDevice9_SetDepthStencilSurface(dev, s);
        printf(" setds=%08lx clear=%08lx", H(hr), H(IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET | D3DCLEAR_ZBUFFER, 0x12345678, 0.5f, 0)));
        IDirect3DDevice9_SetDepthStencilSurface(dev, NULL);
        IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)tex);
        hr = quad(64, 64, 0.5f);
        printf(" draw=%08lx px=%08lx\n", H(hr), H(px(rt64, 64, 64, ARGB, 32, 32)));
        IDirect3DDevice9_SetTexture(dev, 0, NULL);
        if (s) IDirect3DSurface9_Release(s);
        IDirect3DTexture9_Release(tex);
    }
}

static void f4(void)
{
    static const char *const p[][2] = {{"L8", "L8"}, {"DXT1", "DXT1"}, {"YUY2", "YUY2"}, {"D24S8", "D24S8"},
        {"200", "200"}, {"XXXX", "XXXX"}, {"UNKNOWN", "UNKNOWN"}, {"X8R8G8B8", "X8R8G8B8"}, {"X8R8G8B8", "A8R8G8B8"},
        {"A8R8G8B8", "X8R8G8B8"}, {"R5G6B5", "X8R8G8B8"}, {"X8R8G8B8", "R5G6B5"}, {"L8", "X8R8G8B8"},
        {"X8R8G8B8", "L8"}, {"R32F", "R16F"}, {"YUY2", "X8R8G8B8"}, {"UYVY", "X8R8G8B8"}, {"DXT1", "X8R8G8B8"},
        {"D24S8", "X8R8G8B8"}, {"X8R8G8B8", "A8B8G8R8"}, {"A8R8G8B8", "A2R10G10B10"}, {"A16B16G16R16F", "X8R8G8B8"},
        {"X8R8G8B8", "A16B16G16R16F"}, {"NULL", "X8R8G8B8"}, {"UNKNOWN", "X8R8G8B8"}, {"X8R8G8B8", "UNKNOWN"}};
    static const DWORD dts[] = {6, 7, 0x7FFFFFFFu, 0x80000000u};
    if (want("F4")) {
    for (UINT ad = 0; ad < 2; ad++)
        for (unsigned i = 0; i < N(p); i++)
            printf("F4 adapter=%u src=%s dst=%s hr=%08lx\n", ad, p[i][0], p[i][1],
                   H(IDirect3D9_CheckDeviceFormatConversion(d3d, ad, D3DDEVTYPE_HAL, ff(p[i][0]), ff(p[i][1]))));
    printf("F4 adapter=0 devtype=3 src=X8R8G8B8 dst=A8R8G8B8 hr=%08lx\n",
           H(IDirect3D9_CheckDeviceFormatConversion(d3d, 0, D3DDEVTYPE_SW, XRGB, ARGB)));
    for (int dt = 0; dt <= 5; dt++)
        if (dt != 1 && dt != 3)
            printf("F4 adapter=0 devtype=%d src=X8R8G8B8 dst=A8R8G8B8 hr=%08lx\n", dt,
                   H(IDirect3D9_CheckDeviceFormatConversion(d3d, 0, (D3DDEVTYPE)dt, XRGB, ARGB)));
    }
    if (want("F4 devtypes"))
        for (unsigned d = 0; d < N(dts); d++)
            printf("F4 adapter=0 devtype=%lu src=X8R8G8B8 dst=A8R8G8B8 hr=%08lx\n", H(dts[d]),
                   H(IDirect3D9_CheckDeviceFormatConversion(d3d, 0, (D3DDEVTYPE)dts[d], XRGB, ARGB)));
}

/* ---------------------------------------------------------------- WP-46: creation */
static void c1(void)
{
    if (!want("C1")) return;
    for (int k = K_TEX; k <= K_OFF; k++) {
        cr("C1", k, 16, 16, 4, 1, 0, ARGB, 4);
        cr("C1", k, 16, 16, 4, 1, 0, ARGB, 0x7FFFFFFF);
        for (DWORD p = 0; p < 4; p++) {
            if (k == K_OFF && p == 1) continue;
            cr("C1", k, 0, 16, 4, 1, 0, ARGB, p);
            if (k != K_CUBE) cr("C1", k, 16, 0, 4, 1, 0, ARGB, p);
            if (k == K_VOL) cr("C1", k, 16, 16, 0, 1, 0, ARGB, p);
        }
    }
    cr("C1", K_RT, 0, 16, 1, 1, 0, ARGB, 0);
    cr("C1", K_DS, 0, 16, 1, 1, 0, D3DFMT_D24S8, 0);
}

static void c2(void)
{
    static const struct { int k; DWORD u; D3DFORMAT f; DWORD pool; UINT levels; } t[] = {
        {K_TEX, D3DUSAGE_WRITEONLY, ARGB, 1, 1}, {K_TEX, D3DUSAGE_WRITEONLY, ARGB, 0, 1},
        {K_TEX, D3DUSAGE_AUTOGENMIPMAP, ARGB, 0, 0}, {K_TEX, D3DUSAGE_AUTOGENMIPMAP, ARGB, 1, 0},
        {K_TEX, D3DUSAGE_AUTOGENMIPMAP, ARGB, 1, 1}, {K_TEX, D3DUSAGE_AUTOGENMIPMAP, ARGB, 1, 2},
        {K_TEX, D3DUSAGE_AUTOGENMIPMAP, ARGB, 2, 1}, {K_TEX, D3DUSAGE_AUTOGENMIPMAP, ARGB, 3, 1},
        {K_CUBE, D3DUSAGE_AUTOGENMIPMAP, ARGB, 1, 1}, {K_VOL, D3DUSAGE_AUTOGENMIPMAP, ARGB, 1, 1},
        {K_VOL, D3DUSAGE_AUTOGENMIPMAP, ARGB, 0, 1},
        {K_TEX, D3DUSAGE_AUTOGENMIPMAP | D3DUSAGE_DEPTHSTENCIL, D3DFMT_D24S8, 0, 1},
        {K_TEX, D3DUSAGE_DYNAMIC, ARGB, 0, 1}, {K_TEX, D3DUSAGE_DYNAMIC, ARGB, 1, 1}, {K_TEX, D3DUSAGE_DYNAMIC, ARGB, 2, 1},
        {K_TEX, D3DUSAGE_DYNAMIC, ARGB, 3, 1}, {K_VOL, D3DUSAGE_DYNAMIC, ARGB, 0, 1}, {K_VOL, D3DUSAGE_DYNAMIC, ARGB, 3, 1},
        {K_TEX, D3DUSAGE_RENDERTARGET, ARGB, 0, 1}, {K_TEX, D3DUSAGE_RENDERTARGET, ARGB, 1, 1},
        {K_TEX, D3DUSAGE_RENDERTARGET, ARGB, 2, 1}, {K_TEX, D3DUSAGE_RENDERTARGET, ARGB, 3, 1},
        {K_TEX, D3DUSAGE_RENDERTARGET | D3DUSAGE_DYNAMIC, ARGB, 0, 1},
        {K_TEX, D3DUSAGE_DEPTHSTENCIL, D3DFMT_D24S8, 0, 1}, {K_TEX, D3DUSAGE_DEPTHSTENCIL, D3DFMT_D24S8, 2, 1},
        {K_TEX, D3DUSAGE_DEPTHSTENCIL | D3DUSAGE_DYNAMIC, D3DFMT_D24S8, 0, 1},
        {K_TEX, D3DUSAGE_RENDERTARGET | D3DUSAGE_DEPTHSTENCIL, ARGB, 0, 1},
        {K_VOL, D3DUSAGE_RENDERTARGET, ARGB, 0, 1}, {K_VOL, D3DUSAGE_DEPTHSTENCIL, D3DFMT_D24S8, 0, 1},
        {K_CUBE, D3DUSAGE_RENDERTARGET, ARGB, 0, 1}, {K_CUBE, D3DUSAGE_DYNAMIC, ARGB, 3, 1},
    };
    if (!want("C2")) return;
    for (unsigned i = 0; i < N(t); i++) cr("C2", t[i].k, 16, 16, 4, t[i].levels, t[i].u, t[i].f, t[i].pool);
}

/* one line per format: CheckDeviceFormat beside the creations in each pool */
/* one format line of WP-46 step 3; with pitch, the scratch surface's and texture's pitch follow */
static void c3line(const char *n, D3DFORMAT f, int pitch)
{
    printf("C3 fmt=%s check-surface=%08lx check-texture=%08lx off:", n, H(chk(0, D3DRTYPE_SURFACE, f)),
           H(chk(0, D3DRTYPE_TEXTURE, f)));
    for (DWORD p = 0; p < 4; p++) if (p != 1) printf(" %s=%08lx", pn(p), H(mk0(K_OFF, 16, 16, 0, f, p)));
    printf(" tex:");
    for (DWORD p = 0; p < 4; p++) printf(" %s=%08lx", pn(p), H(mk0(K_TEX, 16, 16, 0, f, p)));
    printf(" cube-scratch=%08lx vol-scratch=%08lx", H(mk(K_CUBE, 16, 16, 1, 1, 0, f, 3, NULL, NULL)),
           H(mk(K_VOL, 16, 16, 4, 1, 0, f, 3, NULL, NULL)));
    if (pitch) {
        printf(" pitch: off-scratch=");
        pitch1(K_OFF, 16, 16, 1, 0, f, 3);
        printf(" tex-scratch=");
        pitch1(K_TEX, 16, 16, 1, 0, f, 3);
    }
    printf("\n");
}
static void c3(void)
{
    static const char *const fs[] = {"A8R8G8B8", "L8", "R8G8B8", "YUY2", "UYVY", "D24S8", "D16", "D15S1", "L6V5U5",
        "A2W10V10U10", "CxV8U8", "V16U16", "Q16W16V16U16", "G8R8_G8B8", "R8G8_B8G8", "MULTI2_ARGB8", "A1",
        "X8L8V8U8", "D32_LOCKABLE", "S8_LOCKABLE", "NULL", "INTZ", "RESZ", "XXXX", "200"};
    static const struct { const char *n; DWORD v; } more[] = {{"VERTEXDATA", 100}, {"INDEX16", 101}, {"INDEX32", 102},
        {"BINARYBUFFER", 199}, {"A2B10G10R10_XR_BIAS", 119}};
    if (want("C3")) {
        for (unsigned i = 0; i < N(fs); i++) c3line(fs[i], ff(fs[i]), 0);
        cr("C3", K_RT, 16, 16, 1, 1, 0, D3DFMT_D24S8, 0);
        cr("C3", K_RT, 16, 16, 1, 1, 0, D3DFMT_L8, 0);
        cr("C3", K_DS, 16, 16, 1, 1, 0, ARGB, 0);
        cr("C3", K_RT, 16, 16, 1, 1, 0, ff("NULL"), 0);
        cr("C3", K_TEX, 16, 16, 1, 1, D3DUSAGE_RENDERTARGET, ff("NULL"), 0);
        cr("C3", K_CUBE, 16, 16, 1, 1, D3DUSAGE_RENDERTARGET, ff("NULL"), 0);
    }
    if (want("C3 more-formats"))
        for (unsigned i = 0; i < N(more); i++) c3line(more[i].n, (D3DFORMAT)more[i].v, 1);
}

/* block sizes: an 8 x 8 grid per format, kind and pool; rows are heights 1 to 8, columns widths 1 to 8 */
static void c4(void)
{
    static const char *const fs[] = {"DXT1", "DXT2", "DXT3", "DXT4", "DXT5", "YUY2", "UYVY", "ATI1", "ATI2"};
    static const UINT vs[][3] = {{1, 1, 1}, {2, 3, 5}, {4, 4, 3}, {8, 8, 8}, {4, 8, 7}, {24, 8, 8}};
    char tag[40];
    for (unsigned i = 0; i < N(fs); i++) {
        D3DFORMAT f = ff(fs[i]);
        snprintf(tag, sizeof(tag), "C4 fmt=%s", fs[i]);
        if (!want(tag)) continue;
        printf("# C4 grids: C created, I D3DERR_INVALIDCALL, N D3DERR_NOTAVAILABLE, ? other\n");
        for (int k = K_TEX; k <= K_OFF; k++) {
            if (k == K_VOL) continue;
            for (DWORD p = 0; p < 4; p++) {
                if (k == K_OFF && p == 1) continue;
                printf("%s kind=%s pool=%s grid=", tag, kn[k], pn(p));
                for (UINT h = 1; h <= 8; h++) {
                    if (k == K_CUBE) { printf("%c", gc(mk0(k, h, h, 0, f, p))); continue; }
                    for (UINT w = 1; w <= 8; w++) printf("%c", gc(mk0(k, w, h, 0, f, p)));
                    if (h < 8) printf("/");
                }
                printf("\n");
            }
        }
        printf("%s check-volumetexture=%08lx\n", tag, H(chk(0, D3DRTYPE_VOLUMETEXTURE, f)));
        for (unsigned v = 0; v < N(vs); v++) {
            printf("%s kind=vol size=%ux%ux%u", tag, vs[v][0], vs[v][1], vs[v][2]);
            for (DWORD p = 0; p < 4; p++)
                printf(" %s=%08lx", pn(p), H(mk(K_VOL, vs[v][0], vs[v][1], vs[v][2], 1, 0, f, p, NULL, NULL)));
            printf("\n");
        }
    }
}

/* textures and cube textures of a colour and a depth format in every pool with six usages (also on Direct3D 9Ex) */
static void c5(void)
{
    static const DWORD us[] = {0, D3DUSAGE_RENDERTARGET, D3DUSAGE_DEPTHSTENCIL, D3DUSAGE_DYNAMIC,
        D3DUSAGE_DYNAMIC | D3DUSAGE_RENDERTARGET, D3DUSAGE_DYNAMIC | D3DUSAGE_DEPTHSTENCIL};
    static const char *const fs[] = {"X8R8G8B8", "D24S8", "D16", "D16_LOCKABLE", "D32", "D24X8", "INTZ", "DF16",
        "DF24"};
    if (!want("C5")) return;
    printf("# %sC5 columns: usage 0, RENDERTARGET, DEPTHSTENCIL, DYNAMIC, DYNAMIC+RENDERTARGET, DYNAMIC+DEPTHSTENCIL\n", X);
    for (unsigned i = 0; i < N(fs); i++) {
        D3DFORMAT f = ff(fs[i]);
        printf("%sC5 fmt=%s check-texture=%08lx check-ds-texture=%08lx check-cube=%08lx check-surface=%08lx\n", X, fs[i],
               H(chk(0, D3DRTYPE_TEXTURE, f)), H(chk(D3DUSAGE_DEPTHSTENCIL, D3DRTYPE_TEXTURE, f)),
               H(chk(0, D3DRTYPE_CUBETEXTURE, f)), H(chk(0, D3DRTYPE_SURFACE, f)));
        for (int k = K_TEX; k <= K_VOL; k++)
            for (DWORD p = 0; p < 4; p++) {
                printf("%sC5 fmt=%s kind=%s pool=%s hr=", X, fs[i], kn[k], pn(p));
                for (unsigned u = 0; u < N(us); u++) printf("%s%08lx", u ? "," : "", H(mk0(k, 16, 16, us[u], f, p)));
                printf("\n");
            }
        printf("%sC5 fmt=%s off:", X, fs[i]);
        for (DWORD p = 0; p < 4; p++) printf(" %s=%08lx", pn(p), H(mk0(K_OFF, 16, 16, 0, f, p)));
        printf(" rt=%08lx ds=%08lx\n", H(mk0(K_RT, 16, 16, 0, f, 0)), H(mk0(K_DS, 16, 16, 0, f, 0)));
    }
}

/* Direct3D 9Ex only: the Usage argument of the three Ex surface methods */
static void c6(void)
{
    static const DWORD us[] = {0, D3DUSAGE_RENDERTARGET, D3DUSAGE_DEPTHSTENCIL, D3DUSAGE_DYNAMIC, D3DUSAGE_WRITEONLY,
        D3DUSAGE_AUTOGENMIPMAP, 0x800, 0x4, 0x400000, 0x4000000, 0x80000000u};
    if (!devex || !want("C6")) return;
    for (unsigned u = 0; u < N(us); u++) {
        IDirect3DSurface9 *a = NULL, *b = NULL, *c = NULL;
        HRESULT h1 = IDirect3DDevice9Ex_CreateRenderTargetEx(devex, 16, 16, XRGB, D3DMULTISAMPLE_NONE, 0, FALSE, &a, NULL, us[u]);
        HRESULT h2 = IDirect3DDevice9Ex_CreateDepthStencilSurfaceEx(devex, 16, 16, D3DFMT_D24S8, D3DMULTISAMPLE_NONE, 0, FALSE, &b, NULL, us[u]);
        HRESULT h3 = IDirect3DDevice9Ex_CreateOffscreenPlainSurfaceEx(devex, 16, 16, XRGB, D3DPOOL_DEFAULT, &c, NULL, us[u]);
        D3DSURFACE_DESC d;
        printf("XC6 usage=%08lx rt-ex=%08lx ds-ex=%08lx off-ex=%08lx", H(us[u]), H(h1), H(h2), H(h3));
        if (SUCCEEDED(h1) && a) { IDirect3DSurface9_GetDesc(a, &d); printf(" rt-desc-usage=%08lx", H(d.Usage)); IDirect3DSurface9_Release(a); }
        if (SUCCEEDED(h2) && b) { IDirect3DSurface9_GetDesc(b, &d); printf(" ds-desc-usage=%08lx", H(d.Usage)); IDirect3DSurface9_Release(b); }
        if (SUCCEEDED(h3) && c) { IDirect3DSurface9_GetDesc(c, &d); printf(" off-desc-usage=%08lx", H(d.Usage)); IDirect3DSurface9_Release(c); }
        printf("\n");
    }
}

static void c7(void)
{
    static const DWORD us[] = {0, D3DUSAGE_DYNAMIC, D3DUSAGE_WRITEONLY, D3DUSAGE_DYNAMIC | D3DUSAGE_WRITEONLY,
        D3DUSAGE_RENDERTARGET, D3DUSAGE_DEPTHSTENCIL};
    if (!want("C7")) return;
    printf("# %sC7 columns: usage 0, DYNAMIC, WRITEONLY, DYNAMIC+WRITEONLY, RENDERTARGET, DEPTHSTENCIL\n", X);
    for (int k = K_VB; k <= K_IB; k++)
        for (DWORD p = 0; p <= 4; p++) {
            printf("%sC7 kind=%s pool=%s hr=", X, kn[k], pn(p));
            for (unsigned u = 0; u < N(us); u++) printf("%s%08lx", u ? "," : "", H(mk0(k, 0, 0, us[u], ARGB, p)));
            printf("\n");
        }
}

/* the first touch of each guard page of the block at gbase: bit 0 a read, bit 1 a write; the page then loses its guard
 * and the access is made again */
static BYTE *volatile gbase;
static volatile LONG gtouch;
static LONG WINAPI guardh(EXCEPTION_POINTERS *e)
{
    EXCEPTION_RECORD *r = e->ExceptionRecord;
    BYTE *a;
    if (r->ExceptionCode != STATUS_GUARD_PAGE_VIOLATION || !gbase || r->NumberParameters < 2)
        return EXCEPTION_CONTINUE_SEARCH;
    a = (BYTE *)r->ExceptionInformation[1];
    if (a < gbase || a >= gbase + 65536) return EXCEPTION_CONTINUE_SEARCH;
    InterlockedOr(&gtouch, r->ExceptionInformation[0] == 1 ? 2 : 1);
    return EXCEPTION_CONTINUE_EXECUTION;
}
/* the format a C8 line names: buffers have none, index buffers are INDEX16 */
static const char *c8fmt(int k, D3DFORMAT f) { return k == K_VB ? "-" : k == K_IB ? "INDEX16" : fn(f); }
/* pSharedHandle pointing at a NULL handle, at memory, and (Direct3D 9Ex) at a shared resource's handle */
#define REL(p) do { if (p) IUnknown_Release((IUnknown *)(p)); } while (0)
static void c8(void)
{
    char tag[40];
    for (int k = K_TEX; k <= K_IB; k++) {
        snprintf(tag, sizeof(tag), "C8 kind=%s", kn[k]);
        if (!want(tag)) continue;
        for (DWORD p = 0; p <= 4; p++) {
            static const UINT lv[] = {1, 0, 2};
            if ((k == K_RT || k == K_DS) && p) continue;
            for (unsigned l = 0; l < (k <= K_VOL ? 3u : 1u); l++) {
                HANDLE h = NULL;
                IUnknown *o = NULL;
                D3DFORMAT f = k == K_DS ? D3DFMT_D24S8 : XRGB;
                HRESULT hr = mk(k, 16, 16, 4, lv[l], 0, f, p, &h, &o);
                printf("%s%s pool=%s levels=%u hr=%08lx handle=%s fmt=%s size=16x16x4\n", X, tag, pn(p), lv[l], H(hr),
                       h ? "set" : "null", c8fmt(k, f));
                if (o) IUnknown_Release(o);
            }
        }
        if (k == K_TEX) {
            HANDLE h = NULL;
            printf("%s%s pool=default width=0 hr=%08lx fmt=X8R8G8B8 size=0x16x1\n", X, tag,
                   H(mk(k, 0, 16, 1, 1, 0, XRGB, 0, &h, NULL)));
        }
    }
    for (int k = K_TEX; k <= K_IB; k++) { /* *pSharedHandle holds the address of a 64 KiB block */
        static BYTE blk[65536];
        snprintf(tag, sizeof(tag), "C8 memory kind=%s", kn[k]);
        if (!want(tag)) continue;
        for (DWORD p = 0; p <= 4; p++) {
            static const UINT lv[] = {1, 0, 2};
            if ((k == K_RT || k == K_DS) && p) continue;
            for (unsigned l = 0; l < (k <= K_VOL ? 3u : 1u); l++) {
                HANDLE h = blk;
                IUnknown *o = NULL;
                D3DFORMAT f = k == K_DS ? D3DFMT_D24S8 : XRGB;
                HRESULT hr;
                int clean = 1;
                memset(blk, 0xa5, sizeof(blk));
                mk_init = SENT;
                hr = mk(k, 16, 16, 4, lv[l], 0, f, p, &h, &o);
                mk_init = NULL;
                for (unsigned b = 0; b < sizeof(blk); b++) if (blk[b] != 0xa5) clean = 0;
                printf("%s%s pool=%s levels=%u hr=%08lx handle=%s fmt=%s size=16x16x4 out=%s block=%s\n", X, tag, pn(p),
                       lv[l], H(hr), h == blk ? "kept" : h ? "changed" : "null", c8fmt(k, f),
                       mk_raw == SENT ? "untouched" : mk_raw ? "set" : "null", clean ? "untouched" : "changed");
                if (o) IUnknown_Release(o);
            }
        }
    }
    for (int k = K_TEX; k <= K_IB; k++) { /* the same, Levels 1, default and system-memory pool, on guard pages */
        snprintf(tag, sizeof(tag), "C8 memory-guard kind=%s", kn[k]);
        if (!want(tag)) continue;
        for (DWORD p = 0; p <= 2; p += 2) {
            HANDLE h;
            IUnknown *o = NULL;
            D3DFORMAT f = k == K_DS ? D3DFMT_D24S8 : XRGB;
            DWORD old;
            HRESULT hr;
            int clean = 1;
            void *vh;
            BYTE *m;
            if ((k == K_RT || k == K_DS) && p) continue;
            if (!(m = VirtualAlloc(NULL, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE))) continue;
            memset(m, 0xa5, 65536);
            h = m;
            gbase = m; gtouch = 0;
            vh = AddVectoredExceptionHandler(1, guardh);
            VirtualProtect(m, 65536, PAGE_READWRITE | PAGE_GUARD, &old);
            mk_init = SENT;
            hr = mk(k, 16, 16, 4, 1, 0, f, p, &h, &o);
            mk_init = NULL;
            VirtualProtect(m, 65536, PAGE_READWRITE, &old);
            if (vh) RemoveVectoredExceptionHandler(vh);
            gbase = NULL;
            for (unsigned b = 0; b < 65536; b++) if (m[b] != 0xa5) clean = 0;
            printf("%s%s pool=%s levels=1 hr=%08lx handle=%s fmt=%s size=16x16x4 touched=%s out=%s block=%s\n", X, tag,
                   pn(p), H(hr), h == (HANDLE)m ? "kept" : h ? "changed" : "null", c8fmt(k, f),
                   gtouch == 3 ? "read+write" : gtouch == 2 ? "write" : gtouch ? "read" : "none",
                   mk_raw == SENT ? "untouched" : mk_raw ? "set" : "null", clean ? "untouched" : "changed");
            if (o) IUnknown_Release(o);
            VirtualFree(m, 0, MEM_RELEASE);
        }
    }
    for (int k = K_TEX; k <= K_IB; k++) { /* Direct3D 9Ex: a default-pool resource opened by the handle of a first one */
        HANDLE h = NULL, h2;
        IUnknown *a = NULL, *b = NULL;
        D3DFORMAT f = k == K_DS ? D3DFMT_D24S8 : XRGB, g = k == K_DS ? D3DFMT_D16 : ARGB;
        HRESULT hr;
        snprintf(tag, sizeof(tag), "C8 open kind=%s", kn[k]);
        if (!devex || !want(tag)) continue;
        hr = mk(k, 16, 16, 4, 1, 0, f, 0, &h, &a);
        printf("%s%s first=%08lx handle=%s", X, tag, H(hr), h ? "set" : "null");
        if (a && h) {
            h2 = h;
            printf(" same=%08lx", H(mk(k, 16, 16, 4, 1, 0, f, 0, &h2, &b)));
            REL(b);
            if (k < K_VB) {
                h2 = h;
                printf(" size-8x8x2=%08lx", H(mk(k, 8, 8, 2, 1, 0, f, 0, &h2, &b)));
                REL(b);
                h2 = h;
                printf(" fmt-%s=%08lx", fn(g), H(mk(k, 16, 16, 4, 1, 0, g, 0, &h2, &b)));
                REL(b);
            }
        }
        printf(" fmt=%s size=16x16x4\n", c8fmt(k, f));
        REL(a);
    }
}

/* ---------------------------------------------------------------- WP-47: locks, GetDC, dirty regions, memory */
#define NODC ((HDC)(ULONG_PTR)0x5a5a5a5a)
static const struct { DWORD pool, usage; const char *n; } pus[] = {{1, 0, "managed"}, {2, 0, "systemmem"},
    {3, 0, "scratch"}, {0, D3DUSAGE_DYNAMIC, "default-dynamic"}, {0, 0, "default"}};

static IDirect3DTexture9 *tex(UINT w, UINT h, UINT levels, DWORD usage, D3DFORMAT f, DWORD pool)
{
    IUnknown *o = NULL;
    mk(K_TEX, w, h, 1, levels, usage, f, pool, NULL, &o);
    return (IDirect3DTexture9 *)o;
}
static IDirect3DCubeTexture9 *cube(UINT e, UINT levels, DWORD usage, D3DFORMAT f, DWORD pool)
{
    IUnknown *o = NULL;
    mk(K_CUBE, e, e, 1, levels, usage, f, pool, NULL, &o);
    return (IDirect3DCubeTexture9 *)o;
}
static IDirect3DVolumeTexture9 *vol(UINT w, UINT h, UINT d, UINT levels, DWORD usage, D3DFORMAT f, DWORD pool)
{
    IUnknown *o = NULL;
    mk(K_VOL, w, h, d, levels, usage, f, pool, NULL, &o);
    return (IDirect3DVolumeTexture9 *)o;
}
static IDirect3DSurface9 *surf(int k, UINT w, UINT h, D3DFORMAT f, DWORD pool)
{
    IUnknown *o = NULL;
    mk(k, w, h, 1, 1, 0, f, pool, NULL, &o);
    return (IDirect3DSurface9 *)o;
}
static IDirect3DSurface9 *lvl(IDirect3DTexture9 *t, UINT l)
{
    IDirect3DSurface9 *s = NULL;
    if (t && FAILED(IDirect3DTexture9_GetSurfaceLevel(t, l, &s))) s = NULL;
    return s;
}
static IDirect3DSurface9 *fce(IDirect3DCubeTexture9 *t, UINT f, UINT l)
{
    IDirect3DSurface9 *s = NULL;
    if (t && FAILED(IDirect3DCubeTexture9_GetCubeMapSurface(t, (D3DCUBEMAP_FACES)f, l, &s))) s = NULL;
    return s;
}
static IDirect3DSurface9 *rtx(UINT w, UINT h, D3DFORMAT f, D3DMULTISAMPLE_TYPE ms, BOOL lockable)
{
    IDirect3DSurface9 *s = NULL;
    if (FAILED(IDirect3DDevice9_CreateRenderTarget(dev, w, h, f, ms, 0, lockable, &s, NULL))) s = NULL;
    return s;
}
static IDirect3DSurface9 *dsx(UINT w, UINT h, D3DFORMAT f, D3DMULTISAMPLE_TYPE ms)
{
    IDirect3DSurface9 *s = NULL;
    if (FAILED(IDirect3DDevice9_CreateDepthStencilSurface(dev, w, h, f, ms, 0, FALSE, &s, NULL))) s = NULL;
    return s;
}
static long off(const void *p, const void *base)
{
    INT_PTR d = (const BYTE *)p - (const BYTE *)base;
    return d > 0x3fffffff || d < -0x3fffffff ? 0x7fffffff : (long)d; /* 2147483647 = not in one block */
}

/* WP-47 step 1: unlock, lock, lock, unlock, unlock, unlock */
#define SEQ(U, L) do { HRESULT q0 = U, q1 = L, q2 = L, q3 = U, q4 = U, q5 = U; \
    printf(" unlock=%08lx lock=%08lx lock=%08lx unlock=%08lx unlock=%08lx unlock=%08lx\n", H(q0), H(q1), H(q2), \
           H(q3), H(q4), H(q5)); } while (0)

static void l1surf(const char *obj, const char *pool, IDirect3DSurface9 *s)
{
    D3DLOCKED_RECT lr;
    printf("L1 obj=%s pool=%s via=surface", obj, pool);
    if (!s) { printf(" none\n"); return; }
    SEQ(IDirect3DSurface9_UnlockRect(s), IDirect3DSurface9_LockRect(s, &lr, NULL, 0));
    IDirect3DSurface9_Release(s);
}

static void l1(void)
{
    D3DLOCKED_RECT lr;
    D3DLOCKED_BOX lb;
    char tag[48];
    for (unsigned i = 0; i < N(pus); i++) {
        IDirect3DTexture9 *t;
        IDirect3DCubeTexture9 *c;
        IDirect3DVolumeTexture9 *v;
        IDirect3DVolume9 *vv = NULL;
        const char *n = pus[i].n;
        snprintf(tag, sizeof(tag), "L1 pool=%s", n);
        if (!want(tag)) continue;
        t = tex(16, 16, 2, pus[i].usage, ARGB, pus[i].pool);
        c = cube(16, 2, pus[i].usage, ARGB, pus[i].pool);
        v = vol(8, 8, 4, 2, pus[i].usage, ARGB, pus[i].pool);
        printf("L1 obj=tex-level pool=%s via=texture", n);
        if (t) SEQ(IDirect3DTexture9_UnlockRect(t, 0), IDirect3DTexture9_LockRect(t, 0, &lr, NULL, 0));
        else printf(" none\n");
        printf("L1 obj=tex-level1 pool=%s via=texture", n);
        if (t) SEQ(IDirect3DTexture9_UnlockRect(t, 1), IDirect3DTexture9_LockRect(t, 1, &lr, NULL, 0));
        else printf(" none\n");
        l1surf("tex-level", n, lvl(t, 0));
        printf("L1 obj=cube-face pool=%s via=cube", n);
        if (c) SEQ(IDirect3DCubeTexture9_UnlockRect(c, D3DCUBEMAP_FACE_POSITIVE_Y, 0),
                   IDirect3DCubeTexture9_LockRect(c, D3DCUBEMAP_FACE_POSITIVE_Y, 0, &lr, NULL, 0));
        else printf(" none\n");
        l1surf("cube-face", n, fce(c, 2, 0));
        printf("L1 obj=volume-level pool=%s via=volumetexture", n);
        if (v) SEQ(IDirect3DVolumeTexture9_UnlockBox(v, 0), IDirect3DVolumeTexture9_LockBox(v, 0, &lb, NULL, 0));
        else printf(" none\n");
        printf("L1 obj=volume-level pool=%s via=volume", n);
        if (v && SUCCEEDED(IDirect3DVolumeTexture9_GetVolumeLevel(v, 0, &vv)) && vv) {
            SEQ(IDirect3DVolume9_UnlockBox(vv), IDirect3DVolume9_LockBox(vv, &lb, NULL, 0));
            IDirect3DVolume9_Release(vv);
        } else printf(" none\n");
        if (pus[i].pool != 1 && !pus[i].usage) l1surf("off", n, surf(K_OFF, 16, 16, ARGB, pus[i].pool));
        REL(t); REL(c); REL(v);
    }
    if (want("L1 standalone")) {
        IDirect3DSurface9 *bb = NULL;
        l1surf("rt-lockable", "default", rtx(16, 16, XRGB, D3DMULTISAMPLE_NONE, TRUE));
        l1surf("rt", "default", rtx(16, 16, XRGB, D3DMULTISAMPLE_NONE, FALSE));
        l1surf("ds-D16_LOCKABLE", "default", dsx(16, 16, D3DFMT_D16_LOCKABLE, D3DMULTISAMPLE_NONE));
        l1surf("ds-D24S8", "default", dsx(16, 16, D3DFMT_D24S8, D3DMULTISAMPLE_NONE));
        IDirect3DDevice9_GetBackBuffer(dev, 0, 0, D3DBACKBUFFER_TYPE_MONO, &bb);
        l1surf("backbuffer", "default", bb);
    }
}

/* WP-47 step 2 */
static const char *dcs(HDC dc) { return dc == NODC ? "untouched" : dc ? "set" : "null"; }

/* GetDC and, where it succeeded, ReleaseDC; releases the surface and its owner */
static void gd(const char *label, IDirect3DSurface9 *s, void *owner)
{
    HDC dc = NODC;
    HRESULT hr;
    if (!s) { printf(" %s=none", label); REL(owner); return; }
    hr = IDirect3DSurface9_GetDC(s, &dc);
    printf(" %s=getdc:%08lx,dc:%s", label, H(hr), dcs(dc));
    if (SUCCEEDED(hr)) printf(",release:%08lx", H(IDirect3DSurface9_ReleaseDC(s, dc)));
    REL(s); REL(owner);
}
/* one refusal case on a surface the caller keeps */
static void g1(const char *name, IDirect3DSurface9 *s)
{
    HDC dc = NODC;
    HRESULT hr;
    printf("L2 case=%s", name);
    if (!s) { printf(" none\n"); return; }
    hr = IDirect3DSurface9_GetDC(s, &dc);
    printf(" getdc=%08lx dc=%s", H(hr), dcs(dc));
    if (SUCCEEDED(hr)) printf(" release=%08lx", H(IDirect3DSurface9_ReleaseDC(s, dc)));
    printf("\n");
}
/* what the lock and unlock methods answer while a context is out on s; other is another level or face */
static void dcout(const char *what, IDirect3DSurface9 *s, IDirect3DSurface9 *other)
{
    HDC dc = NODC;
    D3DLOCKED_RECT lr;
    HRESULT hr;
    printf("L2 case=dc-out obj=%s", what);
    if (!s) { printf(" none\n"); return; }
    hr = IDirect3DSurface9_GetDC(s, &dc);
    printf(" getdc=%08lx", H(hr));
    if (FAILED(hr)) { printf("\n"); return; }
    printf(" lock=%08lx", H(IDirect3DSurface9_LockRect(s, &lr, NULL, 0)));
    printf(" unlock=%08lx", H(IDirect3DSurface9_UnlockRect(s)));
    printf(" unlock=%08lx", H(IDirect3DSurface9_UnlockRect(s)));
    if (other) {
        printf(" other-via=surface other-lock=%08lx", H(IDirect3DSurface9_LockRect(other, &lr, NULL, 0)));
        printf(" other-unlock=%08lx", H(IDirect3DSurface9_UnlockRect(other)));
        printf(" other-lock=%08lx", H(IDirect3DSurface9_LockRect(other, &lr, NULL, 0)));
        printf(" other-unlock=%08lx", H(IDirect3DSurface9_UnlockRect(other)));
        printf(" other-unlock=%08lx", H(IDirect3DSurface9_UnlockRect(other)));
    }
    printf(" gdi=%s", SetPixel(dc, 1, 1, RGB(0x10, 0x20, 0x30)) != CLR_INVALID ? "ok" : "failed");
    printf(" release=%08lx", H(IDirect3DSurface9_ReleaseDC(s, dc)));
    printf(" release=%08lx", H(IDirect3DSurface9_ReleaseDC(s, dc)));
    hr = IDirect3DSurface9_LockRect(s, &lr, NULL, D3DLOCK_READONLY);
    printf(" lock=%08lx", H(hr));
    if (SUCCEEDED(hr)) {
        DWORD v;
        memcpy(&v, (BYTE *)lr.pBits + lr.Pitch + 4, 4);
        printf(" px11=%08lx unlock=%08lx", H(v), H(IDirect3DSurface9_UnlockRect(s)));
    }
    printf("\n");
}

/* LockRect (lock != 0, whole, flags 0) or UnlockRect: of level or face idx through t or c if one is given, else of s */
static HRESULT lk(IDirect3DSurface9 *s, IDirect3DTexture9 *t, IDirect3DCubeTexture9 *c, UINT idx, int lock)
{
    D3DLOCKED_RECT lr;
    at(lock ? "LockRect" : "UnlockRect");
    if (t) return lock ? IDirect3DTexture9_LockRect(t, idx, &lr, NULL, 0) : IDirect3DTexture9_UnlockRect(t, idx);
    if (c)
        return lock ? IDirect3DCubeTexture9_LockRect(c, (D3DCUBEMAP_FACES)idx, 0, &lr, NULL, 0)
                    : IDirect3DCubeTexture9_UnlockRect(c, (D3DCUBEMAP_FACES)idx, 0);
    return lock ? IDirect3DSurface9_LockRect(s, &lr, NULL, 0) : IDirect3DSurface9_UnlockRect(s);
}
/* while a context is out on s (level 0 or face +X): the other level or face (level 1, face -X) through its surface o
 * or through the texture t or cube texture c, then the first surface's own lock, through the same interface and,
 * with t or c, through s as well */
static void dcmore(const char *what, const char *via, IDirect3DSurface9 *s, IDirect3DSurface9 *o, IDirect3DTexture9 *t,
                   IDirect3DCubeTexture9 *c)
{
    HDC dc = NODC;
    HRESULT hr;
    printf("L2 case=dc-out-more obj=%s via=%s", what, via);
    if (!s || (!o && !t && !c)) { printf(" none\n"); return; }
    hr = IDirect3DSurface9_GetDC(s, &dc);
    printf(" getdc=%08lx", H(hr));
    if (FAILED(hr)) { printf("\n"); return; }
    printf(" other-lock=%08lx", H(lk(o, t, c, 1, 1)));
    printf(" other-unlock=%08lx", H(lk(o, t, c, 1, 0)));
    printf(" other-lock=%08lx", H(lk(o, t, c, 1, 1)));
    printf(" other-unlock=%08lx", H(lk(o, t, c, 1, 0)));
    printf(" other-unlock=%08lx", H(lk(o, t, c, 1, 0)));
    hr = lk(s, t, c, 0, 1);
    printf(" first-lock=%08lx", H(hr));
    if (SUCCEEDED(hr)) printf(" first-unlock=%08lx", H(lk(s, t, c, 0, 0)));
    if (t || c) {
        hr = lk(s, NULL, NULL, 0, 1);
        printf(" first-lock-via-surface=%08lx", H(hr));
        if (SUCCEEDED(hr)) printf(" first-unlock-via-surface=%08lx", H(lk(s, NULL, NULL, 0, 0)));
    }
    printf(" gdi=%s", SetPixel(dc, 1, 1, RGB(0x10, 0x20, 0x30)) != CLR_INVALID ? "ok" : "failed");
    printf(" release=%08lx\n", H(IDirect3DSurface9_ReleaseDC(s, dc)));
}

static void l2(void)
{
    static const char *const fs[] = {"R5G6B5", "X1R5G5B5", "R8G8B8", "X8R8G8B8", "A8R8G8B8", "A1R5G5B5", "A4R4G4B4",
        "X4R4G4B4", "A2R10G10B10", "A2B10G10R10", "A8B8G8R8", "X8B8G8R8", "R3G3B2", "A8R3G3B2", "P8", "L8", "A8L8", "A8",
        "L16", "V8U8", "Q8W8V8U8", "G16R16", "A16B16G16R16", "R32F", "DXT1", "DXT5", "YUY2", "D16_LOCKABLE"};
    D3DLOCKED_RECT lr;
    IDirect3DSurface9 *s, *o;
    IDirect3DTexture9 *t;
    IDirect3DCubeTexture9 *c;
    HDC dc;
    if (want("L2 formats"))
        for (unsigned i = 0; i < N(fs); i++) {
            D3DFORMAT f = ff(fs[i]);
            printf("L2 fmt=%s", fs[i]);
            gd("off-systemmem", surf(K_OFF, 16, 16, f, 2), NULL);
            gd("off-default", surf(K_OFF, 16, 16, f, 0), NULL);
            gd("off-scratch", surf(K_OFF, 16, 16, f, 3), NULL);
            t = tex(16, 16, 1, 0, f, 1); gd("tex-managed", lvl(t, 0), t);
            t = tex(16, 16, 1, 0, f, 2); gd("tex-systemmem", lvl(t, 0), t);
            t = tex(16, 16, 1, 0, f, 3); gd("tex-scratch", lvl(t, 0), t);
            printf("\n");
        }
    if (want("L2 case=null-phdc")) {
        s = surf(K_OFF, 16, 16, XRGB, 2);
        if (s) printf("L2 case=null-phdc getdc=%08lx\n", H(IDirect3DSurface9_GetDC(s, NULL)));
        REL(s);
    }
    if (want("L2 refusals")) {
        D3DMULTISAMPLE_TYPE ms[] = {D3DMULTISAMPLE_2_SAMPLES, D3DMULTISAMPLE_4_SAMPLES};
        s = surf(K_OFF, 16, 16, XRGB, 2);
        if (s && SUCCEEDED(IDirect3DSurface9_LockRect(s, &lr, NULL, 0))) { g1("locked", s); IDirect3DSurface9_UnlockRect(s); }
        if (s) {
            dc = NODC;
            if (SUCCEEDED(IDirect3DSurface9_GetDC(s, &dc))) {
                g1("second-getdc", s);
                printf("L2 case=second-getdc first-release=%08lx\n", H(IDirect3DSurface9_ReleaseDC(s, dc)));
            }
        }
        REL(s);
        t = tex(16, 16, 2, 0, XRGB, 1); s = lvl(t, 0); o = lvl(t, 1);
        if (t && SUCCEEDED(IDirect3DTexture9_LockRect(t, 1, &lr, NULL, 0))) {
            g1("other-level-locked", s);
            IDirect3DTexture9_UnlockRect(t, 1);
        }
        dc = NODC;
        if (s && o && SUCCEEDED(IDirect3DSurface9_GetDC(s, &dc))) {
            g1("other-level-has-dc", o);
            printf("L2 case=other-level-has-dc first-release=%08lx\n", H(IDirect3DSurface9_ReleaseDC(s, dc)));
        }
        REL(s); REL(o); REL(t);
        c = cube(16, 1, 0, XRGB, 1); s = fce(c, 0, 0);
        if (c && SUCCEEDED(IDirect3DCubeTexture9_LockRect(c, D3DCUBEMAP_FACE_NEGATIVE_X, 0, &lr, NULL, 0))) {
            g1("other-face-locked", s);
            IDirect3DCubeTexture9_UnlockRect(c, D3DCUBEMAP_FACE_NEGATIVE_X, 0);
        }
        REL(s); REL(c);
        t = tex(16, 16, 1, 0, XRGB, 0); s = lvl(t, 0); g1("default-tex-level", s); REL(s); REL(t);
        t = tex(16, 16, 1, D3DUSAGE_DYNAMIC, XRGB, 0); s = lvl(t, 0); g1("default-dynamic-tex-level", s); REL(s); REL(t);
        t = tex(16, 16, 1, D3DUSAGE_RENDERTARGET, XRGB, 0); s = lvl(t, 0); g1("rt-texture-level", s); REL(s); REL(t);
        s = rtx(16, 16, XRGB, D3DMULTISAMPLE_NONE, FALSE); g1("rt-not-lockable", s); REL(s);
        s = rtx(16, 16, XRGB, D3DMULTISAMPLE_NONE, TRUE); g1("rt-lockable", s); REL(s);
        for (unsigned i = 0; i < N(ms); i++) {
            char name[40];
            snprintf(name, sizeof(name), "rt-%d-samples", (int)ms[i]);
            s = rtx(16, 16, XRGB, ms[i], FALSE); g1(name, s); REL(s);
        }
        s = dsx(16, 16, D3DFMT_D24S8, D3DMULTISAMPLE_NONE); g1("ds-D24S8", s); REL(s);
        s = dsx(16, 16, D3DFMT_D16_LOCKABLE, D3DMULTISAMPLE_NONE); g1("ds-D16_LOCKABLE", s); REL(s);
        s = NULL; IDirect3DDevice9_GetBackBuffer(dev, 0, 0, D3DBACKBUFFER_TYPE_MONO, &s); g1("backbuffer", s); REL(s);
    }
    if (want("L2 dc-out")) {
        s = surf(K_OFF, 16, 16, XRGB, 2); dcout("off-systemmem", s, NULL); REL(s);
        s = surf(K_OFF, 16, 16, XRGB, 0); dcout("off-default", s, NULL); REL(s);
        s = surf(K_OFF, 16, 16, XRGB, 3); dcout("off-scratch", s, NULL); REL(s);
        t = tex(16, 16, 2, 0, XRGB, 1); s = lvl(t, 0); o = lvl(t, 1); dcout("tex-managed", s, o); REL(s); REL(o); REL(t);
        t = tex(16, 16, 2, 0, XRGB, 2); s = lvl(t, 0); o = lvl(t, 1); dcout("tex-systemmem", s, o); REL(s); REL(o); REL(t);
        c = cube(16, 1, 0, XRGB, 1); s = fce(c, 0, 0); o = fce(c, 1, 0); dcout("cube-managed", s, o); REL(s); REL(o); REL(c);
    }
    if (want("L2 dc-out-more")) {
        for (DWORD p = 1; p <= 2; p++) {
            const char *n = p == 1 ? "tex-managed" : "tex-systemmem";
            t = tex(16, 16, 2, 0, XRGB, p); s = lvl(t, 0); o = lvl(t, 1);
            dcmore(n, "surface", s, o, NULL, NULL); REL(s); REL(o); REL(t);
            t = tex(16, 16, 2, 0, XRGB, p); s = lvl(t, 0);
            dcmore(n, "texture", s, NULL, t, NULL); REL(s); REL(t);
        }
        c = cube(16, 1, 0, XRGB, 1); s = fce(c, 0, 0); o = fce(c, 1, 0);
        dcmore("cube-managed", "surface", s, o, NULL, NULL); REL(s); REL(o); REL(c);
        c = cube(16, 1, 0, XRGB, 1); s = fce(c, 0, 0);
        dcmore("cube-managed", "cube", s, NULL, NULL, c); REL(s); REL(c);
    }
    if (want("L2 releasedc")) {
        HDC screen = GetDC(NULL);
        s = surf(K_OFF, 16, 16, XRGB, 2); o = surf(K_OFF, 16, 16, XRGB, 2);
        dc = NODC;
        if (s && o && SUCCEEDED(IDirect3DSurface9_GetDC(s, &dc))) {
            printf("L2 case=releasedc other-surface=%08lx", H(IDirect3DSurface9_ReleaseDC(o, dc)));
            printf(" null-handle=%08lx", H(IDirect3DSurface9_ReleaseDC(s, NULL)));
            printf(" screen-handle=%08lx", H(IDirect3DSurface9_ReleaseDC(s, screen)));
            printf(" own=%08lx", H(IDirect3DSurface9_ReleaseDC(s, dc)));
            printf(" own-again=%08lx", H(IDirect3DSurface9_ReleaseDC(s, dc)));
            printf(" never-out=%08lx\n", H(IDirect3DSurface9_ReleaseDC(o, screen)));
        }
        REL(s); REL(o);
        if (screen) ReleaseDC(NULL, screen);
        t = tex(16, 16, 2, 0, XRGB, 1); s = lvl(t, 0); o = lvl(t, 1);
        dc = NODC;
        if (s && o && SUCCEEDED(IDirect3DSurface9_GetDC(s, &dc))) {
            printf("L2 case=releasedc-levels other-level=%08lx", H(IDirect3DSurface9_ReleaseDC(o, dc)));
            printf(" own=%08lx\n", H(IDirect3DSurface9_ReleaseDC(s, dc)));
        }
        REL(s); REL(o); REL(t);
    }
}

/* WP-47 step 3 */
static void l3(void)
{
    static const RECT rs[] = {{0, 0, 16, 8}, {0, 0, 1, 1}, {0, 0, 8, 4}, {15, 7, 16, 8}, {4, 4, 4, 8}, {0, 0, 0, 0},
        {8, 2, 4, 6}, {4, 6, 8, 2}, {-1, 0, 4, 4}, {0, -1, 4, 4}, {-4, -4, 0, 0}, {0, 0, 17, 8}, {0, 0, 16, 9},
        {12, 6, 20, 10}, {16, 8, 20, 12}, {100, 100, 200, 200}};
    static const RECT cs[] = {{0, 0, 16, 16}, {0, 0, 17, 16}, {4, 4, 4, 8}, {-1, 0, 4, 4}};
    static const D3DBOX bs[] = {{0, 0, 8, 8, 0, 4}, {0, 0, 1, 1, 0, 1}, {2, 2, 2, 2, 1, 1}, {4, 0, 2, 8, 0, 4},
        {0, 0, 8, 8, 3, 1}, {0, 0, 9, 8, 0, 4}, {0, 0, 8, 8, 0, 5}, {100, 100, 200, 200, 10, 20},
        {0xffffffffu, 0, 4, 4, 0, 4}};
    static const DWORD faces[] = {0, 1, 5, 6, 7, 0x7fffffff};
    if (want("L3")) {
        printf("# L3 tex columns: NULL");
        for (unsigned r = 0; r < N(rs); r++) printf(", %ld %ld %ld %ld", rs[r].left, rs[r].top, rs[r].right, rs[r].bottom);
        printf(" (left top right bottom; the texture is 16 x 8 with 2 levels)\n");
        printf("# L3 vol columns: NULL");
        for (unsigned r = 0; r < N(bs); r++)
            printf(", %u %u %u %u %u %u", bs[r].Left, bs[r].Top, bs[r].Right, bs[r].Bottom, bs[r].Front, bs[r].Back);
        printf(" (left top right bottom front back; the volume texture is 8 x 8 x 4 with 2 levels)\n");
        for (unsigned i = 0; i < N(pus); i++) {
            IDirect3DTexture9 *t = tex(16, 8, 2, pus[i].usage, ARGB, pus[i].pool);
            IDirect3DVolumeTexture9 *v = vol(8, 8, 4, 2, pus[i].usage, ARGB, pus[i].pool);
            D3DLOCKED_RECT lr;
            printf("L3 kind=tex pool=%s hr=", pus[i].n);
            if (t) {
                printf("%08lx", H(IDirect3DTexture9_AddDirtyRect(t, NULL)));
                for (unsigned r = 0; r < N(rs); r++) printf(",%08lx", H(IDirect3DTexture9_AddDirtyRect(t, &rs[r])));
                if (SUCCEEDED(IDirect3DTexture9_LockRect(t, 0, &lr, NULL, 0))) {
                    printf(" locked: inside=%08lx", H(IDirect3DTexture9_AddDirtyRect(t, &rs[0])));
                    printf(" past=%08lx", H(IDirect3DTexture9_AddDirtyRect(t, &rs[11])));
                    IDirect3DTexture9_UnlockRect(t, 0);
                }
                printf("\n");
            } else printf("none\n");
            printf("L3 kind=vol pool=%s hr=", pus[i].n);
            if (v) {
                printf("%08lx", H(IDirect3DVolumeTexture9_AddDirtyBox(v, NULL)));
                for (unsigned r = 0; r < N(bs); r++) printf(",%08lx", H(IDirect3DVolumeTexture9_AddDirtyBox(v, &bs[r])));
                printf("\n");
            } else printf("none\n");
            REL(t); REL(v);
        }
    }
    for (unsigned i = 0; i < N(pus); i++)
        for (unsigned f = 0; f < N(faces); f++) {
            IDirect3DCubeTexture9 *c;
            char tag[64];
            snprintf(tag, sizeof(tag), "L3 kind=cube pool=%s face=%lu", pus[i].n, H(faces[f]));
            if (!want(tag)) continue;
            c = cube(16, 2, pus[i].usage, ARGB, pus[i].pool);
            if (!c) { printf("%s none\n", tag); continue; }
            printf("%s null=%08lx", tag, H(IDirect3DCubeTexture9_AddDirtyRect(c, (D3DCUBEMAP_FACES)faces[f], NULL)));
            for (unsigned r = 0; r < N(cs); r++)
                printf(" rect(%ld,%ld,%ld,%ld)=%08lx", cs[r].left, cs[r].top, cs[r].right, cs[r].bottom,
                       H(IDirect3DCubeTexture9_AddDirtyRect(c, (D3DCUBEMAP_FACES)faces[f], &cs[r])));
            printf("\n");
            REL(c);
        }
}

/* WP-47 step 4: the pitch of level 0 for nine widths (height 4); a letter where the creation failed */
struct l4v { const char *f; UINT w, h, d; };
static void l4vol(const struct l4v *vs, unsigned nv);
static void l4(void)
{
    static const UINT ws[] = {1, 2, 3, 4, 5, 8, 12, 13, 16};
    static const struct { int k; DWORD pool; } ks[] = {{K_TEX, 1}, {K_TEX, 2}, {K_TEX, 3}, {K_OFF, 2}, {K_OFF, 3}};
    static const struct l4v vs[] = {{"R5G6B5", 5, 3, 2}, {"L8", 5, 3, 2}, {"R8G8B8", 5, 3, 2},
        {"A8R8G8B8", 5, 3, 2}, {"DXT1", 8, 8, 4}, {"DXT5", 8, 8, 4}};
    char tag[48];
    for (unsigned i = 1; i < N(fmts); i++) {
        snprintf(tag, sizeof(tag), "L4 fmt=%s", fmts[i].n);
        if (!want(tag)) continue;
        if (i == 1) printf("# L4 pitch columns: widths 1, 2, 3, 4, 5, 8, 12, 13, 16; height 4\n");
        for (unsigned k = 0; k < N(ks); k++) {
            printf("%s kind=%s pool=%s pitch=", tag, kn[ks[k].k], pn(ks[k].pool));
            for (unsigned w = 0; w < N(ws); w++) {
                if (w) printf(",");
                pitch1(ks[k].k, ws[w], 4, 1, 0, fmts[i].f, ks[k].pool);
            }
            printf("\n");
        }
    }
    if (want("L4 fmt=BINARYBUFFER"))
        for (unsigned k = 0; k < N(ks); k++) {
            printf("L4 fmt=BINARYBUFFER kind=%s pool=%s pitch=", kn[ks[k].k], pn(ks[k].pool));
            for (unsigned w = 0; w < N(ws); w++) {
                if (w) printf(",");
                pitch1(ks[k].k, ws[w], 4, 1, 0, (D3DFORMAT)199, ks[k].pool);
            }
            printf("\n");
        }
    if (want("L4 wide fmt=A1")) {
        static const UINT wide[] = {17, 32, 33, 64, 2048};
        for (int k = K_TEX; k <= K_OFF; k += K_OFF - K_TEX) {
            printf("L4 wide fmt=A1 kind=%s pool=scratch widths=17,32,33,64,2048 pitch=", kn[k]);
            for (unsigned w = 0; w < N(wide); w++) {
                if (w) printf(",");
                pitch1(k, wide[w], 4, 1, 0, (D3DFORMAT)118, 3);
            }
            printf("\n");
        }
    }
    if (want("L4 vol")) l4vol(vs, N(vs));
    if (want("L4 fmt=D15S1 kind=off pool=default")) {
        printf("L4 fmt=D15S1 kind=off pool=default check=%08lx pitch=", H(chk(0, D3DRTYPE_SURFACE, D3DFMT_D15S1)));
        for (unsigned w = 0; w < N(ws); w++) {
            if (w) printf(",");
            pitch1(K_OFF, ws[w], 4, 1, 0, D3DFMT_D15S1, 0);
        }
        printf("\n");
    }
    if (want("L4 fmt=DXT1 size=52x4 level=2"))
        for (DWORD p = 1; p < 4; p++) {
            printf("L4 fmt=DXT1 kind=tex pool=%s size=52x4 levels=3 level=2 pitch=", pn(p));
            pitch1(K_TEX, 52, 4, 3, 2, D3DFMT_DXT1, p);
            printf("\n");
        }
}
static void l4vol(const struct l4v *vs, unsigned nv)
{
    for (unsigned i = 0; i < nv; i++)
        for (DWORD p = 1; p < 4; p++) {
            IDirect3DVolumeTexture9 *v = vol(vs[i].w, vs[i].h, vs[i].d, 1, 0, ff(vs[i].f), p);
            D3DLOCKED_BOX lb;
            HRESULT hr;
            printf("L4 kind=vol fmt=%s pool=%s size=%ux%ux%u", vs[i].f, pn(p), vs[i].w, vs[i].h, vs[i].d);
            if (!v) { printf(" none\n"); continue; }
            hr = IDirect3DVolumeTexture9_LockBox(v, 0, &lb, NULL, D3DLOCK_READONLY);
            printf(" lock=%08lx", H(hr));
            if (SUCCEEDED(hr)) {
                printf(" rowpitch=%d slicepitch=%d", (int)lb.RowPitch, (int)lb.SlicePitch);
                IDirect3DVolumeTexture9_UnlockBox(v, 0);
            }
            printf("\n");
            IDirect3DVolumeTexture9_Release(v);
        }
}

/* WP-47 step 5: where the levels and faces lie, and what a fresh level holds */
static void l5(void)
{
    static const struct { const char *f; UINT w, h, levels; } t[] = {{"A8R8G8B8", 8, 8, 4}, {"L8", 4, 4, 3},
        {"R5G6B5", 16, 4, 0}, {"R8G8B8", 5, 3, 0}, {"DXT1", 16, 16, 0}, {"DXT5", 8, 8, 0}, {"A8R8G8B8", 64, 64, 0}};
    static const struct { const char *f; UINT e, levels; } cu[] = {{"L8", 4, 3}, {"A8R8G8B8", 8, 4}, {"DXT1", 8, 0}};
    static const struct { const char *f; UINT w, h, d, levels; } vo[] = {{"L8", 4, 4, 4, 3}, {"A8R8G8B8", 8, 8, 2, 0}};
    char tag[48];
    for (unsigned p = 0; p < 4; p++) {
        snprintf(tag, sizeof(tag), "L5 pool=%s", pus[p].n);
        if (!want(tag)) continue;
        for (unsigned i = 0; i < N(t); i++) {
            IDirect3DTexture9 *x = tex(t[i].w, t[i].h, t[i].levels, pus[p].usage, ff(t[i].f), pus[p].pool);
            void *b[16] = {0};
            int stable = 1;
            DWORD n;
            printf("%s kind=tex fmt=%s size=%ux%u", tag, t[i].f, t[i].w, t[i].h);
            if (!x) { printf(" none\n"); continue; }
            n = IDirect3DTexture9_GetLevelCount(x);
            printf(" levels=%lu", H(n));
            for (DWORD l = 0; l < n && l < 16; l++) {
                D3DLOCKED_RECT lr;
                HRESULT hr = IDirect3DTexture9_LockRect(x, l, &lr, NULL, D3DLOCK_READONLY);
                if (FAILED(hr)) { printf(" l%lu=lock:%08lx", H(l), H(hr)); continue; }
                b[l] = lr.pBits;
                printf(" l%lu=off:%ld,pitch:%d,first:", H(l), off(lr.pBits, b[0]), (int)lr.Pitch);
                for (int k = 0; k < 4 && k < lr.Pitch; k++) printf("%02x", ((BYTE *)lr.pBits)[k]);
                IDirect3DTexture9_UnlockRect(x, l);
            }
            for (DWORD l = 0; l < n && l < 16; l++) {
                D3DLOCKED_RECT lr;
                if (FAILED(IDirect3DTexture9_LockRect(x, l, &lr, NULL, D3DLOCK_READONLY))) continue;
                if (lr.pBits != b[l]) stable = 0;
                IDirect3DTexture9_UnlockRect(x, l);
            }
            printf(" stable=%d\n", stable);
            IDirect3DTexture9_Release(x);
        }
        for (unsigned i = 0; i < N(cu); i++) {
            IDirect3DCubeTexture9 *x = cube(cu[i].e, cu[i].levels, pus[p].usage, ff(cu[i].f), pus[p].pool);
            void *b0 = NULL;
            DWORD n;
            if (!x) { printf("%s kind=cube fmt=%s edge=%u none\n", tag, cu[i].f, cu[i].e); continue; }
            n = IDirect3DCubeTexture9_GetLevelCount(x);
            for (UINT f = 0; f < 6; f++) {
                void *b[16] = {0};
                int stable = 1;
                printf("%s kind=cube fmt=%s edge=%u levels=%lu face=%u", tag, cu[i].f, cu[i].e, H(n), f);
                for (DWORD l = 0; l < n && l < 16; l++) {
                    D3DLOCKED_RECT lr;
                    HRESULT hr = IDirect3DCubeTexture9_LockRect(x, (D3DCUBEMAP_FACES)f, l, &lr, NULL, D3DLOCK_READONLY);
                    if (FAILED(hr)) { printf(" l%lu=lock:%08lx", H(l), H(hr)); continue; }
                    if (!b0) b0 = lr.pBits;
                    b[l] = lr.pBits;
                    printf(" l%lu=off:%ld,pitch:%d", H(l), off(lr.pBits, b0), (int)lr.Pitch);
                    IDirect3DCubeTexture9_UnlockRect(x, (D3DCUBEMAP_FACES)f, l);
                }
                for (DWORD l = 0; l < n && l < 16; l++) {
                    D3DLOCKED_RECT lr;
                    if (FAILED(IDirect3DCubeTexture9_LockRect(x, (D3DCUBEMAP_FACES)f, l, &lr, NULL, D3DLOCK_READONLY))) continue;
                    if (lr.pBits != b[l]) stable = 0;
                    IDirect3DCubeTexture9_UnlockRect(x, (D3DCUBEMAP_FACES)f, l);
                }
                printf(" stable=%d\n", stable);
            }
            IDirect3DCubeTexture9_Release(x);
        }
        for (unsigned i = 0; i < N(vo); i++) {
            IDirect3DVolumeTexture9 *x = vol(vo[i].w, vo[i].h, vo[i].d, vo[i].levels, pus[p].usage, ff(vo[i].f), pus[p].pool);
            void *b0 = NULL, *b[16] = {0};
            int stable = 1;
            DWORD n;
            printf("%s kind=vol fmt=%s size=%ux%ux%u", tag, vo[i].f, vo[i].w, vo[i].h, vo[i].d);
            if (!x) { printf(" none\n"); continue; }
            n = IDirect3DVolumeTexture9_GetLevelCount(x);
            printf(" levels=%lu", H(n));
            for (DWORD l = 0; l < n && l < 16; l++) {
                D3DLOCKED_BOX lb;
                HRESULT hr = IDirect3DVolumeTexture9_LockBox(x, l, &lb, NULL, D3DLOCK_READONLY);
                if (FAILED(hr)) { printf(" l%lu=lock:%08lx", H(l), H(hr)); continue; }
                if (!b0) b0 = lb.pBits;
                b[l] = lb.pBits;
                printf(" l%lu=off:%ld,rowpitch:%d,slicepitch:%d,first:%02x", H(l), off(lb.pBits, b0), (int)lb.RowPitch,
                       (int)lb.SlicePitch, ((BYTE *)lb.pBits)[0]);
                IDirect3DVolumeTexture9_UnlockBox(x, l);
            }
            for (DWORD l = 0; l < n && l < 16; l++) {
                D3DLOCKED_BOX lb;
                if (FAILED(IDirect3DVolumeTexture9_LockBox(x, l, &lb, NULL, D3DLOCK_READONLY))) continue;
                if (lb.pBits != b[l]) stable = 0;
                IDirect3DVolumeTexture9_UnlockBox(x, l);
            }
            printf(" stable=%d\n", stable);
            IDirect3DVolumeTexture9_Release(x);
        }
    }
}

/* fills level l of an A8R8G8B8 texture w texels wide and h high through its own lock */
static HRESULT fill32(IDirect3DTexture9 *t, UINT l, UINT w, UINT h, DWORD colour, DWORD flags)
{
    D3DLOCKED_RECT lr;
    HRESULT hr;
    at("LockRect");
    if (FAILED(hr = IDirect3DTexture9_LockRect(t, l, &lr, NULL, flags))) return hr;
    for (UINT y = 0; y < h; y++)
        for (UINT x = 0; x < w; x++) memcpy((BYTE *)lr.pBits + y * lr.Pitch + x * 4, &colour, 4);
    return IDirect3DTexture9_UnlockRect(t, l);
}
/* pixel (x, y) of a 64 x 64 quad that samples level "level" of t and smaller ones */
static DWORD tpx(IDirect3DTexture9 *t, DWORD level, UINT x, UINT y)
{
    DWORD v;
    draw_state();
    SS(0, D3DSAMP_MIPFILTER, D3DTEXF_POINT); SS(0, D3DSAMP_MAXMIPLEVEL, level);
    IDirect3DDevice9_SetRenderTarget(dev, 0, rt64);
    IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0x12345678, 1.0f, 0);
    IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)t);
    quad(64, 64, 0.5f);
    v = px(rt64, 64, 64, ARGB, x, y);
    IDirect3DDevice9_SetTexture(dev, 0, NULL);
    SS(0, D3DSAMP_MIPFILTER, D3DTEXF_NONE); SS(0, D3DSAMP_MAXMIPLEVEL, 0);
    return v;
}
/* the centre pixel */
static DWORD sample(IDirect3DTexture9 *t, DWORD level) { return tpx(t, level, 32, 32); }

/* WP-47 step 6: level 1 written through level 0's pointer. Nothing is written unless level 1's own lock has just shown
 * that it lies at that address, so the probe never writes memory it was not handed. */
static void l6(void)
{
    char tag[48];
    for (DWORD p = 1; p <= 2; p++) {
        IDirect3DTexture9 *t;
        D3DLOCKED_RECT l0, l1;
        RECT one = {0, 0, 1, 1};
        DWORD v = 0, green = 0xff00ff00, white = 0xffffffff;
        snprintf(tag, sizeof(tag), "L6 pool=%s", pn(p));
        if (!want(tag)) continue;
        t = tex(8, 8, 4, 0, ARGB, p);
        if (!t) { printf("%s none\n", tag); continue; }
        if (FAILED(IDirect3DTexture9_LockRect(t, 0, &l0, NULL, 0))) { printf("%s lock failed\n", tag); continue; }
        IDirect3DTexture9_UnlockRect(t, 0);
        if (FAILED(IDirect3DTexture9_LockRect(t, 1, &l1, NULL, 0))) { printf("%s lock failed\n", tag); continue; }
        IDirect3DTexture9_UnlockRect(t, 1);
        printf("%s l1-l0=%ld pitch0=%d pitch1=%d", tag, off(l1.pBits, l0.pBits), (int)l0.Pitch, (int)l1.Pitch);
        if ((BYTE *)l1.pBits != (BYTE *)l0.pBits + 8 * l0.Pitch || l1.Pitch != 16) {
            printf(" level 1 does not follow level 0: nothing written\n");
            IDirect3DTexture9_Release(t);
            continue;
        }
        fill32(t, 0, 8, 8, 0xffff0000, 0); fill32(t, 1, 4, 4, 0xff0000ff, 0);
        fill32(t, 2, 2, 2, 0xff0000ff, 0); fill32(t, 3, 1, 1, 0xff0000ff, 0);
        if (p == 1) printf(" own-locks: sample-l0=%08lx sample-l1=%08lx", H(sample(t, 0)), H(sample(t, 1)));
        if (SUCCEEDED(IDirect3DTexture9_LockRect(t, 0, &l0, NULL, 0))) {
            for (int k = 0; k < 16; k++) memcpy((BYTE *)l0.pBits + 8 * l0.Pitch + k * 4, &green, 4);
            IDirect3DTexture9_UnlockRect(t, 0);
        }
        if (SUCCEEDED(IDirect3DTexture9_LockRect(t, 1, &l1, NULL, D3DLOCK_READONLY))) {
            memcpy(&v, l1.pBits, 4);
            IDirect3DTexture9_UnlockRect(t, 1);
        }
        printf(" through-whole-lock: l1-reads=%08lx", H(v));
        if (p == 1) printf(" sample-l1=%08lx", H(sample(t, 1)));
        if (SUCCEEDED(IDirect3DTexture9_LockRect(t, 0, &l0, &one, 0))) {
            for (int k = 0; k < 16; k++) memcpy((BYTE *)l0.pBits + 8 * l0.Pitch + k * 4, &white, 4);
            IDirect3DTexture9_UnlockRect(t, 0);
        }
        if (SUCCEEDED(IDirect3DTexture9_LockRect(t, 1, &l1, NULL, D3DLOCK_READONLY))) {
            memcpy(&v, l1.pBits, 4);
            IDirect3DTexture9_UnlockRect(t, 1);
        }
        printf(" through-rect-lock: l1-reads=%08lx", H(v));
        if (p == 1) printf(" sample-l1=%08lx sample-l0=%08lx", H(sample(t, 1)), H(sample(t, 0)));
        printf("\n");
        IDirect3DTexture9_Release(t);
    }
}

/* WP-47 step 8: a managed level's lock pointer after the device has drawn from the texture and after
 * EvictManagedResources. Pointers of earlier locks are compared, never read or written through. */
static void l8(void)
{
    static const struct { const char *f; UINT e, levels; } t[] = {{"A8R8G8B8", 8, 4}, {"A8R8G8B8", 256, 0},
        {"DXT1", 64, 0}, {"L8", 256, 1}, {"A8R8G8B8", 1024, 1}};
    static const char *const when[] = {"after-draw", "after-second-draw", "after-evict"};
    char tag[48];
    for (unsigned i = 0; i < N(t); i++) {
        IDirect3DTexture9 *x;
        void *b[16] = {0};
        DWORD n;
        snprintf(tag, sizeof(tag), "L8 fmt=%s size=%u levels=%u", t[i].f, t[i].e, t[i].levels);
        if (!want(tag)) continue;
        x = tex(t[i].e, t[i].e, t[i].levels, 0, ff(t[i].f), D3DPOOL_MANAGED);
        if (!x) { printf("%s none\n", tag); continue; }
        n = IDirect3DTexture9_GetLevelCount(x);
        if (n > 16) n = 16;
        for (DWORD l = 0; l < n; l++) {
            D3DLOCKED_RECT lr;
            if (FAILED(IDirect3DTexture9_LockRect(x, l, &lr, NULL, 0))) continue;
            for (int k = 0; k < 4 && k < lr.Pitch; k++) ((BYTE *)lr.pBits)[k] = (BYTE)(0x40 + l);
            b[l] = lr.pBits;
            IDirect3DTexture9_UnlockRect(x, l);
        }
        printf("%s count=%lu", tag, H(n));
        for (unsigned r = 0; r < N(when); r++) {
            int locked = 0, same = 0, bytes = 0;
            if (r == 2) IDirect3DDevice9_EvictManagedResources(dev);
            else { sample(x, 0); sample(x, n - 1); }
            for (DWORD l = 0; l < n; l++) {
                D3DLOCKED_RECT lr;
                int ok = 1;
                if (FAILED(IDirect3DTexture9_LockRect(x, l, &lr, NULL, r == 1 ? D3DLOCK_READONLY : 0))) continue;
                locked++;
                if (lr.pBits == b[l]) same++;
                for (int k = 0; k < 4 && k < lr.Pitch; k++) if (((BYTE *)lr.pBits)[k] != (BYTE)(0x40 + l)) ok = 0;
                bytes += ok;
                IDirect3DTexture9_UnlockRect(x, l);
            }
            printf(" %s: locked=%d same-pointer=%d same-bytes=%d", when[r], locked, same, bytes);
        }
        printf("\n");
        IDirect3DTexture9_Release(x);
    }
}

/* WP-47 step 9: the other levels read through a locked level's pointer, and level 2 written through level 1's. Nothing
 * is read or written unless the levels' own locks have just shown them 256, 320 and 336 bytes after level 0. */
static void l9(void)
{
    static const long lo[] = {0, 256, 320, 336};
    char tag[32];
    for (DWORD p = 1; p <= 2; p++) {
        IDirect3DTexture9 *t;
        D3DLOCKED_RECT lr;
        BYTE *b[4] = {0};
        DWORD v[3], pre = 0;
        HRESULT hr;
        int ok = 1, wrote = 0;
        snprintf(tag, sizeof(tag), "L9 pool=%s", pn(p));
        if (!want(tag)) continue;
        t = tex(8, 8, 4, 0, ARGB, p);
        if (!t) { printf("%s none\n", tag); continue; }
        for (UINT l = 0; l < 4; l++) fill32(t, l, 8 >> l, 8 >> l, 0x40404040u + 0x10101010u * l, 0);
        if (p == 1) {
            sample(t, 0); sample(t, 3);
            at("EvictManagedResources");
            IDirect3DDevice9_EvictManagedResources(dev);
            pre = sample(t, 2); /* level 2 is on the device again before level 1 is locked */
        }
        at("LockRect");
        for (UINT l = 0; l < 4; l++) {
            if (FAILED(IDirect3DTexture9_LockRect(t, l, &lr, NULL, D3DLOCK_READONLY))) continue;
            b[l] = lr.pBits;
            IDirect3DTexture9_UnlockRect(t, l);
        }
        for (UINT l = 0; l < 4; l++) if (!b[l] || b[l] != b[0] + lo[l]) ok = 0;
        printf("%s", tag);
        if (!ok) {
            printf(" layout=");
            for (UINT l = 1; l < 4; l++)
                if (b[0] && b[l]) printf("%s%ld", l > 1 ? "," : "", off(b[l], b[0]));
                else printf("%s-", l > 1 ? "," : "");
            printf(" differs: nothing read or written\n");
            IDirect3DTexture9_Release(t);
            continue;
        }
        hr = IDirect3DTexture9_LockRect(t, 0, &lr, NULL, D3DLOCK_READONLY);
        if (SUCCEEDED(hr) && (BYTE *)lr.pBits == b[0]) {
            for (int k = 0; k < 3; k++) memcpy(&v[k], (BYTE *)lr.pBits + lo[k + 1], 4);
            printf(" ro-l0: l1=%08lx l2=%08lx l3=%08lx", H(v[0]), H(v[1]), H(v[2]));
        } else if (SUCCEEDED(hr)) printf(" ro-l0: moved");
        else printf(" ro-l0: lock=%08lx", H(hr));
        if (SUCCEEDED(hr)) IDirect3DTexture9_UnlockRect(t, 0);
        hr = IDirect3DTexture9_LockRect(t, 1, &lr, NULL, 0);
        if (SUCCEEDED(hr) && (BYTE *)lr.pBits == b[1]) {
            BYTE *q = lr.pBits;
            memcpy(&v[0], q - 256, 4); memcpy(&v[1], q + 64, 4); memcpy(&v[2], q + 80, 4);
            printf(" through-l1: l0=%08lx l2=%08lx l3=%08lx", H(v[0]), H(v[1]), H(v[2]));
            memset(q + 64, 0xff, 16);
            wrote = 1;
        } else if (SUCCEEDED(hr)) printf(" through-l1: moved");
        else printf(" through-l1: lock=%08lx", H(hr));
        if (SUCCEEDED(hr)) IDirect3DTexture9_UnlockRect(t, 1);
        if (wrote) {
            v[0] = 0;
            if (SUCCEEDED(hr = IDirect3DTexture9_LockRect(t, 2, &lr, NULL, D3DLOCK_READONLY))) {
                memcpy(&v[0], lr.pBits, 4);
                IDirect3DTexture9_UnlockRect(t, 2);
                printf(" l2-after-write: own-lock=%08lx", H(v[0]));
            } else printf(" l2-after-write: own-lock=lock:%08lx", H(hr));
            if (p == 1) printf(" sample-l2=%08lx", H(sample(t, 2)));
            else printf(" sample-l2=na");
        }
        if (p == 1) printf(" pre-sample-l2=%08lx", H(pre));
        else printf(" pre-sample-l2=na");
        printf("\n");
        IDirect3DTexture9_Release(t);
    }
}

/* WP-47 step 9, continued, managed only: a write at level 0's offset through a whole lock of level 1, and at level 2's
 * offset through a lock of level 1's rectangle (0, 0, 1, 1). Each case draws the level it writes after the eviction
 * and before the lock, so the draw after the unlock shows whether the unlock carried the bytes to the device */
static void l9b(void)
{
    static const long lo[] = {0, 256, 320, 336};
    static const RECT r1 = {0, 0, 1, 1};
    static const char *const cs[] = {"l0-through-l1", "l2-through-rect-l1"};
    char tag[48];
    for (int c = 0; c < 2; c++) {
        IDirect3DTexture9 *t;
        D3DLOCKED_RECT lr;
        BYTE *b[4] = {0};
        DWORD v = 0, pre;
        HRESULT hr;
        int ok = 1, lv = c ? 2 : 0;
        snprintf(tag, sizeof(tag), "L9 pool=managed case=%s", cs[c]);
        if (!want(tag)) continue;
        t = tex(8, 8, 4, 0, ARGB, 1);
        if (!t) { printf("%s none\n", tag); continue; }
        for (UINT l = 0; l < 4; l++) fill32(t, l, 8 >> l, 8 >> l, 0x40404040u + 0x10101010u * l, 0);
        sample(t, 0); sample(t, 3);
        at("EvictManagedResources");
        IDirect3DDevice9_EvictManagedResources(dev);
        pre = sample(t, lv);
        at("LockRect");
        for (UINT l = 0; l < 4; l++) {
            if (FAILED(IDirect3DTexture9_LockRect(t, l, &lr, NULL, D3DLOCK_READONLY))) continue;
            b[l] = lr.pBits;
            IDirect3DTexture9_UnlockRect(t, l);
        }
        for (UINT l = 0; l < 4; l++) if (!b[l] || b[l] != b[0] + lo[l]) ok = 0;
        printf("%s pre-sample-l%d=%08lx", tag, lv, H(pre));
        if (!ok) {
            printf(" layout differs: nothing written\n");
            IDirect3DTexture9_Release(t);
            continue;
        }
        hr = IDirect3DTexture9_LockRect(t, 1, &lr, c ? &r1 : NULL, 0);
        if (SUCCEEDED(hr) && (BYTE *)lr.pBits == b[1]) {
            if (c) memset((BYTE *)lr.pBits + 64, 0xff, 16); /* the whole 2 x 2 level 2 */
            else memset((BYTE *)lr.pBits - 256, 0xee, 256); /* the whole 8 x 8 level 0 */
            IDirect3DTexture9_UnlockRect(t, 1);
            printf(" lock=00000000");
            if (SUCCEEDED(hr = IDirect3DTexture9_LockRect(t, lv, &lr, NULL, D3DLOCK_READONLY))) {
                memcpy(&v, (BYTE *)lr.pBits + (c ? 12 : 144), 4); /* the texel the draw's centre pixel samples */
                IDirect3DTexture9_UnlockRect(t, lv);
                printf(" own-lock=%08lx", H(v));
            } else printf(" own-lock=lock:%08lx", H(hr));
            printf(" sample-l%d=%08lx", lv, H(sample(t, lv)));
        } else if (SUCCEEDED(hr)) {
            printf(" lock=moved");
            IDirect3DTexture9_UnlockRect(t, 1);
        } else printf(" lock=%08lx", H(hr));
        printf("\n");
        IDirect3DTexture9_Release(t);
    }
}

/* WP-47 step 7: a texture or an offscreen plain surface on the application's memory */
static void l7(void)
{
    static const struct { const char *f; UINT w, h; } t[] = {{"R5G6B5", 5, 4}, {"X8R8G8B8", 16, 16}, {"L8", 3, 3},
        {"R8G8B8", 5, 4}, {"DXT1", 8, 8}};
    static const char *const kinds[] = {"tex", "off", "off-ex"};
    char tag[64];
    for (unsigned k = 0; k < N(kinds); k++)
        for (unsigned i = 0; i < N(t); i++) {
            IDirect3DTexture9 *x = NULL;
            IDirect3DSurface9 *s = NULL;
            D3DLOCKED_RECT lr;
            RECT r11 = {1, 1, 2, 2};
            BYTE *mem;
            HANDLE h;
            HRESULT hr;
            int clean = 1;
            if (k == 2 && !devex) continue;
            snprintf(tag, sizeof(tag), "L7 kind=%s fmt=%s size=%ux%u", kinds[k], t[i].f, t[i].w, t[i].h);
            if (!want(tag)) continue;
            mem = VirtualAlloc(NULL, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
            if (!mem) continue;
            memset(mem, 0xA5, 65536);
            h = (HANDLE)mem;
            if (k == 0) {
                hr = IDirect3DDevice9_CreateTexture(dev, t[i].w, t[i].h, 1, 0, ff(t[i].f), D3DPOOL_SYSTEMMEM, &x, &h);
                if (SUCCEEDED(hr) && x) s = lvl(x, 0);
            } else if (k == 1)
                hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, t[i].w, t[i].h, ff(t[i].f), D3DPOOL_SYSTEMMEM, &s, &h);
            else
                hr = IDirect3DDevice9Ex_CreateOffscreenPlainSurfaceEx(devex, t[i].w, t[i].h, ff(t[i].f), D3DPOOL_SYSTEMMEM, &s, &h, 0);
            printf("%s%s create=%08lx handle=%s", X, tag, H(hr), h == (HANDLE)mem ? "kept" : h ? "changed" : "null");
            if (FAILED(hr) || !s) { printf("\n"); VirtualFree(mem, 0, MEM_RELEASE); continue; }
            for (int b = 0; b < 4096; b++) if (mem[b] != 0xA5) clean = 0;
            printf(" memory-after-create=%s", clean ? "untouched" : "written");
            hr = IDirect3DSurface9_LockRect(s, &lr, NULL, 0);
            printf(" lock=%08lx", H(hr));
            if (SUCCEEDED(hr)) {
                BYTE *b = lr.pBits;
                int in = b >= mem && b < mem + 65536;
                printf(" pitch=%d bits=", (int)lr.Pitch);
                if (in) printf("app+%ld", (long)(b - mem));
                else printf("own");
                printf(" first=%02x", b[0]);
                b[0] = 0x11;
                IDirect3DSurface9_UnlockRect(s);
                printf(" app-sees-lock-write=%d", mem[0] == 0x11);
                mem[1] = 0x22;
                if (SUCCEEDED(IDirect3DSurface9_LockRect(s, &lr, NULL, D3DLOCK_READONLY))) {
                    printf(" lock-sees-app-write=%d", ((BYTE *)lr.pBits)[1] == 0x22);
                    IDirect3DSurface9_UnlockRect(s);
                }
                hr = IDirect3DSurface9_LockRect(s, &lr, &r11, D3DLOCK_READONLY);
                if (SUCCEEDED(hr)) {
                    printf(" rect(1,1)=%s%ld", in ? "app+" : "own+", off(lr.pBits, in ? mem : b));
                    IDirect3DSurface9_UnlockRect(s);
                } else printf(" rect(1,1)=lock:%08lx", H(hr));
            }
            IDirect3DSurface9_Release(s);
            REL(x);
            printf(" after-release: byte0=%02x byte1=%02x byte4095=%02x\n", mem[0], mem[1], mem[4095]);
            VirtualFree(mem, 0, MEM_RELEASE);
        }
    if (want("L7 levels")) {
        static const UINT lv[] = {0, 2};
        for (unsigned l = 0; l < N(lv); l++) {
            IDirect3DTexture9 *x = NULL;
            BYTE *mem = VirtualAlloc(NULL, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
            HANDLE h = (HANDLE)mem;
            HRESULT hr;
            if (!mem) continue;
            hr = IDirect3DDevice9_CreateTexture(dev, 16, 16, lv[l], 0, XRGB, D3DPOOL_SYSTEMMEM, &x, &h);
            printf("%sL7 kind=tex fmt=X8R8G8B8 size=16x16 levels=%u create=%08lx\n", X, lv[l], H(hr));
            if (SUCCEEDED(hr)) REL(x);
            VirtualFree(mem, 0, MEM_RELEASE);
        }
    }
}

/* ---------------------------------------------------------------- WP-48: StretchRect and UpdateTexture */
static HRESULT sr(IDirect3DSurface9 *s, const RECT *sr_, IDirect3DSurface9 *d, const RECT *dr, DWORD filter)
{
    at("StretchRect");
    return IDirect3DDevice9_StretchRect(dev, s, sr_, d, dr, (D3DTEXTUREFILTERTYPE)filter);
}
static void hrc(const char *label, IDirect3DSurface9 *s, const RECT *a, IDirect3DSurface9 *d, const RECT *b, DWORD filter)
{
    if (s && d) printf(" %s=%08lx", label, H(sr(s, a, d, b, filter)));
    else printf(" %s=-", label);
}

/* WP-48 step 1: which kinds of surface StretchRect copies between */
static void s1(void)
{
    enum { T, RT, RTT, OP, DS, DT, BB, CRT, NK };
    static const char *const sn[] = {"T", "RT", "RTT", "OP", "DS", "DT", "BB", "CRT"};
    static const RECT q0 = {0, 0, 16, 16}, q1 = {16, 16, 32, 32}, full = {0, 0, 32, 32}, big = {0, 0, 64, 64};
    static const struct { const char *n; const RECT *s, *d; DWORD filter; } m[] = {{"copy", NULL, NULL, D3DTEXF_NONE},
        {"copy-part", &q0, &q1, D3DTEXF_NONE}, {"stretch", &q0, &full, D3DTEXF_POINT}, {"stretch-linear", &q0, &full, D3DTEXF_LINEAR}};
    IDirect3DSurface9 *a[NK] = {0}, *b[NK] = {0}, *x, *y;
    IUnknown *own[12] = {0};
    D3DCAPS9 caps;
    if (!want("S1")) return;
    memset(&caps, 0, sizeof(caps));
    IDirect3DDevice9_GetDeviceCaps(dev, &caps);
    printf("# S1 DevCaps2=%08lx (CAN_STRETCHRECT_FROM_TEXTURES=%d); T texture level, RT render target, RTT render-target "
           "texture level, OP offscreen plain, DS depth buffer, DT depth texture level, BB back buffer, CRT render-target "
           "cube face; all default pool, 32 x 32, X8R8G8B8 or D24S8; - = not created\n", H(caps.DevCaps2),
           (caps.DevCaps2 & D3DDEVCAPS2_CAN_STRETCHRECT_FROM_TEXTURES) != 0);
    for (int k = 0; k < 2; k++) {
        IDirect3DSurface9 **v = k ? b : a;
        IDirect3DTexture9 *t;
        IDirect3DCubeTexture9 *c;
        own[k * 6 + 0] = (IUnknown *)(t = tex(32, 32, 1, 0, XRGB, 0)); v[T] = lvl(t, 0);
        own[k * 6 + 1] = (IUnknown *)(t = tex(32, 32, 1, D3DUSAGE_RENDERTARGET, XRGB, 0)); v[RTT] = lvl(t, 0);
        own[k * 6 + 2] = (IUnknown *)(t = tex(32, 32, 1, D3DUSAGE_DEPTHSTENCIL, D3DFMT_D24S8, 0)); v[DT] = lvl(t, 0);
        own[k * 6 + 3] = (IUnknown *)(c = cube(32, 1, D3DUSAGE_RENDERTARGET, XRGB, 0)); v[CRT] = fce(c, 0, 0);
        v[RT] = rtx(32, 32, XRGB, D3DMULTISAMPLE_NONE, FALSE);
        v[OP] = surf(K_OFF, 32, 32, XRGB, 0);
        v[DS] = dsx(32, 32, D3DFMT_D24S8, D3DMULTISAMPLE_NONE);
        if (FAILED(IDirect3DDevice9_GetBackBuffer(dev, 0, k, D3DBACKBUFFER_TYPE_MONO, &v[BB]))) v[BB] = NULL;
    }
    for (unsigned i = 0; i < N(m); i++)
        for (int s = 0; s < NK; s++) {
            printf("S1 mode=%s src=%s dst:", m[i].n, sn[s]);
            for (int d = 0; d < NK; d++) {
                const RECT *r0 = m[i].s, *r1 = m[i].d;
                if (i == 2 || i == 3) { if (d == BB) r1 = &big; } /* the back buffers are 64 x 64 */
                hrc(sn[d], a[s], r0, b[d], r1, m[i].filter);
            }
            printf("\n");
        }
    /* the restrictions Microsoft's page lists (OS-1a) */
    printf("S1 same-surface kind=RT"); hrc("copy-apart", a[RT], &q0, a[RT], &q1, 0); hrc("stretch-apart", a[RT], &q0, a[RT], &q1, 2);
    hrc("whole", a[RT], NULL, a[RT], NULL, 0); printf("\n");
    printf("S1 same-surface kind=OP"); hrc("copy-apart", a[OP], &q0, a[OP], &q1, 0); hrc("whole", a[OP], NULL, a[OP], NULL, 0); printf("\n");
    IDirect3DDevice9_BeginScene(dev);
    printf("S1 in-scene"); hrc("RT-RT", a[RT], NULL, b[RT], NULL, 0); hrc("DS-DS", a[DS], NULL, b[DS], NULL, 0); printf("\n");
    IDirect3DDevice9_EndScene(dev);
    printf("S1 depth"); hrc("whole", a[DS], NULL, b[DS], NULL, 0); hrc("part", a[DS], &q0, b[DS], &q0, 0);
    hrc("stretch", a[DS], &q0, b[DS], &full, 1);
    x = dsx(64, 64, D3DFMT_D24S8, D3DMULTISAMPLE_NONE); hrc("to-64x64", a[DS], NULL, x, NULL, 0); REL(x);
    x = dsx(32, 32, D3DFMT_D16, D3DMULTISAMPLE_NONE); hrc("to-D16", a[DS], NULL, x, NULL, 0); REL(x);
    hrc("to-RT", a[DS], NULL, b[RT], NULL, 0); hrc("from-RT", a[RT], NULL, b[DS], NULL, 0);
    printf("\n");
    x = surf(K_OFF, 32, 32, D3DFMT_DXT1, 0); y = surf(K_OFF, 32, 32, D3DFMT_DXT1, 0);
    printf("S1 compressed fmt=DXT1"); hrc("OP-OP-copy", x, NULL, y, NULL, 0); hrc("OP-OP-part", x, &q0, y, &q1, 0);
    hrc("OP-OP-stretch", x, &q0, y, &full, 1); hrc("OP-RT-copy", x, NULL, b[RT], NULL, 0); hrc("OP-RT-stretch", x, &q0, b[RT], &full, 1);
    hrc("RT-OP-copy", a[RT], NULL, y, NULL, 0); printf("\n");
    REL(x); REL(y);
    {
        static const char *const cf[][2] = {{"R5G6B5", "X8R8G8B8"}, {"A8R8G8B8", "X8R8G8B8"}, {"X8R8G8B8", "A8R8G8B8"},
            {"X8R8G8B8", "R5G6B5"}, {"A2R10G10B10", "X8R8G8B8"}, {"L8", "X8R8G8B8"}, {"YUY2", "X8R8G8B8"},
            {"UYVY", "X8R8G8B8"}, {"A16B16G16R16F", "X8R8G8B8"}};
        for (unsigned i = 0; i < N(cf); i++) {
            x = surf(K_OFF, 32, 32, ff(cf[i][0]), 0); y = rtx(32, 32, ff(cf[i][1]), D3DMULTISAMPLE_NONE, FALSE);
            printf("S1 formats src=OP:%s dst=RT:%s", cf[i][0], cf[i][1]);
            hrc("copy", x, NULL, y, NULL, 0); hrc("stretch", x, &q0, y, &full, 2); printf("\n");
            REL(x);
            x = rtx(32, 32, ff(cf[i][0]), D3DMULTISAMPLE_NONE, FALSE);
            printf("S1 formats src=RT:%s dst=RT:%s", cf[i][0], cf[i][1]);
            hrc("copy", x, NULL, y, NULL, 0); hrc("stretch", x, &q0, y, &full, 2); printf("\n");
            REL(x); REL(y);
        }
    }
    {
        IDirect3DTexture9 *t = tex(32, 32, 1, 0, XRGB, 1);
        printf("S1 pools");
        x = surf(K_OFF, 32, 32, XRGB, 2); hrc("OP-systemmem-to-RT", x, NULL, b[RT], NULL, 0); hrc("RT-to-OP-systemmem", a[RT], NULL, x, NULL, 0);
        hrc("OP-systemmem-to-OP", x, NULL, b[OP], NULL, 0); REL(x);
        x = surf(K_OFF, 32, 32, XRGB, 3); hrc("OP-scratch-to-RT", x, NULL, b[RT], NULL, 0); REL(x);
        x = lvl(t, 0); hrc("T-managed-to-RT", x, NULL, b[RT], NULL, 0); hrc("RT-to-T-managed", a[RT], NULL, x, NULL, 0); REL(x); REL(t);
        printf("\n");
    }
    for (int k = 0; k < NK; k++) { REL(a[k]); REL(b[k]); }
    for (unsigned k = 0; k < N(own); k++) REL(own[k]);
}

/* WP-48 step 2: the filter and the rectangles */
static void s2(void)
{
    static const struct { const char *n; RECT r; } rc[] = {{"inside", {4, 4, 20, 20}}, {"empty", {4, 4, 4, 20}},
        {"empty-both", {4, 4, 4, 4}}, {"inverted-x", {20, 4, 4, 20}}, {"inverted-y", {4, 20, 20, 4}},
        {"past-right", {16, 0, 33, 16}}, {"past-bottom", {0, 16, 16, 33}}, {"outside", {40, 40, 56, 56}},
        {"negative-left", {-8, 0, 8, 16}}, {"negative-top", {0, -8, 16, 8}}, {"negative-both", {-8, -8, 8, 8}},
        {"all-negative", {-16, -16, 0, 0}}};
    static const RECT q = {0, 0, 16, 16}, left = {0, 0, 16, 32}, right = {16, 0, 32, 32}, nl = {-8, 0, 8, 16};
    IDirect3DSurface9 *r0, *r1, *o0, *o1;
    if (!want("S2")) return;
    r0 = rtx(32, 32, XRGB, D3DMULTISAMPLE_NONE, FALSE); r1 = rtx(32, 32, XRGB, D3DMULTISAMPLE_NONE, FALSE);
    o0 = surf(K_OFF, 32, 32, XRGB, 0); o1 = surf(K_OFF, 32, 32, XRGB, 0);
    if (!r0 || !r1 || !o0 || !o1) { printf("S2 none\n"); return; }
    for (DWORD f = 0; f <= 9; f++) {
        printf("S2 filter=%lu", H(f));
        hrc("RT-RT-copy", r0, NULL, r1, NULL, f); hrc("RT-RT-stretch", r0, &q, r1, NULL, f);
        hrc("OP-OP-copy", o0, NULL, o1, NULL, f); hrc("OP-RT-stretch", o0, &q, r1, NULL, f); printf("\n");
    }
    for (unsigned i = 0; i < N(rc); i++) {
        printf("S2 rect=%s (%ld,%ld,%ld,%ld)", rc[i].n, rc[i].r.left, rc[i].r.top, rc[i].r.right, rc[i].r.bottom);
        hrc("RT-RT-src", r0, &rc[i].r, r1, &q, 0); hrc("RT-RT-dst", r0, &q, r1, &rc[i].r, 0);
        hrc("RT-RT-both", r0, &rc[i].r, r1, &rc[i].r, 0);
        hrc("OP-OP-src", o0, &rc[i].r, o1, &q, 0); hrc("OP-OP-dst", o0, &q, o1, &rc[i].r, 0);
        hrc("OP-RT-src", o0, &rc[i].r, r1, &q, 0); printf("\n");
    }
    /* which texels a negative left edge takes: the source is red on the left half and blue on the right */
    IDirect3DDevice9_ColorFill(dev, r0, &left, 0xffff0000); IDirect3DDevice9_ColorFill(dev, r0, &right, 0xff0000ff);
    IDirect3DDevice9_ColorFill(dev, r1, NULL, 0xff00ff00);
    printf("S2 negative-left pixels: hr=%08lx", H(sr(r0, &nl, r1, &q, 0)));
    printf(" x0=%08lx x7=%08lx x8=%08lx x15=%08lx x16=%08lx\n", H(px(r1, 32, 32, XRGB, 0, 4)), H(px(r1, 32, 32, XRGB, 7, 4)),
           H(px(r1, 32, 32, XRGB, 8, 4)), H(px(r1, 32, 32, XRGB, 15, 4)), H(px(r1, 32, 32, XRGB, 16, 4)));
    REL(r0); REL(r1); REL(o0); REL(o1);
}

/* WP-48 step 3: multisampled sources and destinations */
/* ",px:<centre>,seam:<x = e/2 - 1>,<x = e/2>" on row e/2 of an e x e X8R8G8B8 render target */
static void seam(IDirect3DSurface9 *s, UINT e)
{
    printf(",px:%08lx,seam:%08lx,%08lx", H(px(s, e, e, XRGB, e / 2, e / 2)), H(px(s, e, e, XRGB, e / 2 - 1, e / 2)),
           H(px(s, e, e, XRGB, e / 2, e / 2)));
}
static void s3(void)
{
    static const RECT q = {0, 0, 16, 16};
    static const D3DRECT lh = {0, 0, 16, 32}, rh = {16, 0, 32, 32};
    char tag[32];
    for (int ms = 2; ms <= 8; ms *= 2) {
        IDirect3DSurface9 *m0, *m1, *r32, *r16, *r25, *r565, *o32, *d0, *d1, *dm0, *dm1;
        IDirect3DTexture9 *t;
        DWORD ql = 0;
        HRESULT hr;
        snprintf(tag, sizeof(tag), "S3 samples=%d", ms);
        if (!want(tag)) continue;
        hr = IDirect3D9_CheckDeviceMultiSampleType(d3d, 0, D3DDEVTYPE_HAL, XRGB, TRUE, (D3DMULTISAMPLE_TYPE)ms, &ql);
        printf("%s check-X8R8G8B8=%08lx levels=%lu", tag, H(hr), H(ql));
        hr = IDirect3D9_CheckDeviceMultiSampleType(d3d, 0, D3DDEVTYPE_HAL, D3DFMT_D24S8, TRUE, (D3DMULTISAMPLE_TYPE)ms, &ql);
        printf(" check-D24S8=%08lx\n", H(hr));
        m0 = rtx(32, 32, XRGB, (D3DMULTISAMPLE_TYPE)ms, FALSE); m1 = rtx(32, 32, XRGB, (D3DMULTISAMPLE_TYPE)ms, FALSE);
        r32 = rtx(32, 32, XRGB, D3DMULTISAMPLE_NONE, FALSE); r16 = rtx(16, 16, XRGB, D3DMULTISAMPLE_NONE, FALSE);
        r25 = rtx(25, 25, XRGB, D3DMULTISAMPLE_NONE, FALSE);
        r565 = rtx(32, 32, D3DFMT_R5G6B5, D3DMULTISAMPLE_NONE, FALSE); o32 = surf(K_OFF, 32, 32, XRGB, 0);
        t = tex(32, 32, 1, D3DUSAGE_RENDERTARGET, XRGB, 0);
        d0 = dsx(32, 32, D3DFMT_D24S8, D3DMULTISAMPLE_NONE); d1 = dsx(32, 32, D3DFMT_D24S8, D3DMULTISAMPLE_NONE);
        dm0 = dsx(32, 32, D3DFMT_D24S8, (D3DMULTISAMPLE_TYPE)ms); dm1 = dsx(32, 32, D3DFMT_D24S8, (D3DMULTISAMPLE_TYPE)ms);
        if (m0 && r32 && r16) {
            IDirect3DSurface9 *tl = lvl(t, 0);
            IDirect3DDevice9_SetRenderTarget(dev, 0, m0);
            IDirect3DDevice9_Clear(dev, 1, &lh, D3DCLEAR_TARGET, 0xffff0000, 1.0f, 0);
            IDirect3DDevice9_Clear(dev, 1, &rh, D3DCLEAR_TARGET, 0xff00ff00, 1.0f, 0);
            IDirect3DDevice9_SetRenderTarget(dev, 0, rt64);
            IDirect3DDevice9_ColorFill(dev, r32, NULL, 0xff0000ff); IDirect3DDevice9_ColorFill(dev, r16, NULL, 0xff0000ff);
            printf("%s source: ms (red|green) to", tag);
            hrc("RT-copy", m0, NULL, r32, NULL, 0); seam(r32, 32);
            hrc("RT-part", m0, &q, r32, &q, 0);
            hrc("RT-half-size-none", m0, NULL, r16, NULL, 0); seam(r16, 16);
            IDirect3DDevice9_ColorFill(dev, r16, NULL, 0xff0000ff);
            hrc("RT-half-size-linear", m0, NULL, r16, NULL, 2); seam(r16, 16);
            hrc("RT-R5G6B5", m0, NULL, r565, NULL, 0);
            hrc("RTT", m0, NULL, tl, NULL, 0);
            hrc("OP", m0, NULL, o32, NULL, 0);
            hrc("ms", m0, NULL, m1, NULL, 0); hrc("ms-part", m0, &q, m1, &q, 0); hrc("ms-stretch", m0, &q, m1, NULL, 1);
            for (DWORD fl = 0; fl <= 2; fl += 2) { /* 32 to 25: the seam falls inside pixel 12 of row 12 */
                if (r25) IDirect3DDevice9_ColorFill(dev, r25, NULL, 0xff0000ff);
                hrc(fl ? "RT-25-linear" : "RT-25-none", m0, NULL, r25, NULL, fl);
                if (r25) seam(r25, 25);
            }
            printf("\n");
            IDirect3DDevice9_ColorFill(dev, r32, NULL, 0xff0000ff);
            printf("%s destination: ms from", tag);
            hrc("RT-copy", r32, NULL, m1, NULL, 0); hrc("RT-stretch", r16, NULL, m1, NULL, 1);
            hrc("OP-copy", o32, NULL, m1, NULL, 0); hrc("back-to-RT", m1, NULL, r32, NULL, 0);
            printf("\n");
            REL(tl);
        } else printf("%s no multisampled render target\n", tag);
        printf("%s depth:", tag);
        hrc("DS-DS", d0, NULL, d1, NULL, 0); hrc("ms-to-DS", dm0, NULL, d0, NULL, 0); hrc("DS-to-ms", d0, NULL, dm0, NULL, 0);
        hrc("ms-to-ms", dm0, NULL, dm1, NULL, 0); printf("\n");
        REL(m0); REL(m1); REL(r32); REL(r16); REL(r25); REL(r565); REL(o32); REL(t); REL(d0); REL(d1); REL(dm0); REL(dm1);
    }
}

/* WP-48 step 4: UpdateTexture by pool, and what it copies when nothing or only a part is dirty */
static void s4(void)
{
    static const RECT q = {0, 0, 4, 4};
    IDirect3DTexture9 *s, *d;
    if (!want("S4")) return;
    for (DWORD sp = 0; sp < 4; sp++) {
        printf("%sS4 src=%s dst:", X, pn(sp));
        for (DWORD dp = 0; dp < 4; dp++) {
            s = tex(8, 8, 1, 0, ARGB, sp); d = tex(8, 8, 1, 0, ARGB, dp);
            if (s && d) printf(" %s=%08lx", pn(dp), H(IDirect3DDevice9_UpdateTexture(dev, (IDirect3DBaseTexture9 *)s, (IDirect3DBaseTexture9 *)d)));
            else printf(" %s=-", pn(dp));
            REL(s); REL(d);
        }
        printf("\n");
    }
    s = tex(8, 8, 1, 0, ARGB, 2); d = tex(8, 8, 1, 0, ARGB, 0);
    if (s && d) {
#define UPD (at("UpdateTexture"), H(IDirect3DDevice9_UpdateTexture(dev, (IDirect3DBaseTexture9 *)s, (IDirect3DBaseTexture9 *)d)))
        fill32(s, 0, 8, 8, 0xffff0000, 0);
        printf("%sS4 dirty: red-locked update=%08lx", X, UPD); printf(" px=%08lx", H(sample(d, 0)));
        printf(" clean update=%08lx", UPD); printf(" px=%08lx", H(sample(d, 0)));
        fill32(s, 0, 8, 8, 0xff0000ff, D3DLOCK_NO_DIRTY_UPDATE);
        printf(" blue-locked-no-dirty-update update=%08lx", UPD); printf(" px=%08lx", H(sample(d, 0)));
        printf(" adddirty(0,0,4,4)=%08lx", H(IDirect3DTexture9_AddDirtyRect(s, &q)));
        printf(" update=%08lx", UPD);
        draw_state();
        IDirect3DDevice9_SetRenderTarget(dev, 0, rt64);
        IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)d);
        quad(64, 64, 0.5f);
        IDirect3DDevice9_SetTexture(dev, 0, NULL);
        printf(" px-inside=%08lx px-outside=%08lx", H(px(rt64, 64, 64, ARGB, 12, 12)), H(px(rt64, 64, 64, ARGB, 52, 52)));
        printf(" adddirty(null)=%08lx", H(IDirect3DTexture9_AddDirtyRect(s, NULL)));
        printf(" update=%08lx", UPD); printf(" px=%08lx\n", H(sample(d, 0)));
#undef UPD
    }
    REL(s); REL(d);
}

/* WP-48 step 4, continued: a second level, a lock of a rectangle, and two dirty rectangles */
static void s4b(void)
{
    static const RECT q = {0, 0, 4, 4}, q2 = {4, 4, 8, 8};
    const DWORD red = 0xffff0000, blue = 0xff0000ff, green = 0xff00ff00;
    IDirect3DTexture9 *s, *d;
    if (!want("S4 parts")) return;
#define UPD (at("UpdateTexture"), H(IDirect3DDevice9_UpdateTexture(dev, (IDirect3DBaseTexture9 *)s, (IDirect3DBaseTexture9 *)d)))
    s = tex(8, 8, 2, 0, ARGB, 2); d = tex(8, 8, 2, 0, ARGB, 0);
    printf("%sS4 two-levels:", X);
    if (s && d) {
        fill32(s, 0, 8, 8, red, 0); fill32(s, 1, 4, 4, red, 0);
        printf(" red-locked update=%08lx", UPD);
        fill32(s, 0, 8, 8, blue, D3DLOCK_NO_DIRTY_UPDATE); fill32(s, 1, 4, 4, blue, D3DLOCK_NO_DIRTY_UPDATE);
        printf(" adddirty(0,0,4,4)=%08lx", H(IDirect3DTexture9_AddDirtyRect(s, &q)));
        printf(" update=%08lx", UPD);
        printf(" l0-inside=%08lx l0-outside=%08lx", H(tpx(d, 0, 12, 12)), H(tpx(d, 0, 52, 52)));
        printf(" l1-inside=%08lx l1-outside=%08lx", H(tpx(d, 1, 12, 12)), H(tpx(d, 1, 52, 52)));
    } else printf(" -");
    printf("\n");
    REL(s); REL(d);
    s = tex(8, 8, 1, 0, ARGB, 2); d = tex(8, 8, 1, 0, ARGB, 0);
    printf("%sS4 rect-lock:", X);
    if (s && d) {
        D3DLOCKED_RECT lr;
        HRESULT hr;
        fill32(s, 0, 8, 8, red, 0);
        printf(" red-locked update=%08lx", UPD);
        fill32(s, 0, 8, 8, blue, D3DLOCK_NO_DIRTY_UPDATE);
        hr = IDirect3DTexture9_LockRect(s, 0, &lr, &q2, 0);
        printf(" lock(4,4,8,8)=%08lx", H(hr));
        if (SUCCEEDED(hr)) {
            for (int y = 0; y < 4; y++)
                for (int x = 0; x < 4; x++) memcpy((BYTE *)lr.pBits + y * lr.Pitch + x * 4, &green, 4);
            IDirect3DTexture9_UnlockRect(s, 0);
        }
        printf(" update=%08lx", UPD);
        printf(" inside=%08lx outside=%08lx", H(tpx(d, 0, 52, 52)), H(tpx(d, 0, 12, 12)));
    } else printf(" -");
    printf("\n");
    REL(s); REL(d);
    s = tex(8, 8, 1, 0, ARGB, 2); d = tex(8, 8, 1, 0, ARGB, 0);
    printf("%sS4 two-rects:", X);
    if (s && d) {
        fill32(s, 0, 8, 8, red, 0);
        printf(" red-locked update=%08lx", UPD);
        fill32(s, 0, 8, 8, blue, D3DLOCK_NO_DIRTY_UPDATE);
        printf(" adddirty(0,0,4,4)=%08lx", H(IDirect3DTexture9_AddDirtyRect(s, &q)));
        printf(" adddirty(4,4,8,8)=%08lx", H(IDirect3DTexture9_AddDirtyRect(s, &q2)));
        printf(" update=%08lx", UPD);
        printf(" first=%08lx second=%08lx between=%08lx,%08lx", H(tpx(d, 0, 12, 12)), H(tpx(d, 0, 52, 52)),
               H(tpx(d, 0, 52, 12)), H(tpx(d, 0, 12, 52)));
    } else printf(" -");
    printf("\n");
    REL(s); REL(d);
#undef UPD
}

/* WP-48 step 4, continued: what a source holds before its first UpdateTexture, what a lock of level 1 alone makes dirty,
 * and (Direct3D 9Ex) a source on the application's memory written outside a lock */
static void s4c(void)
{
    static const RECT q1 = {2, 2, 4, 4};
    const DWORD red = 0xffff0000, blue = 0xff0000ff;
    IDirect3DTexture9 *s0, *s, *d;
#define UPD (at("UpdateTexture"), H(IDirect3DDevice9_UpdateTexture(dev, (IDirect3DBaseTexture9 *)s, (IDirect3DBaseTexture9 *)d)))
    if (want("S4 new-source")) {
        s0 = tex(8, 8, 1, 0, ARGB, 2); s = tex(8, 8, 1, 0, ARGB, 2); d = tex(8, 8, 1, 0, ARGB, 0);
        printf("%sS4 new-source:", X);
        if (s0 && s && d) {
            fill32(s0, 0, 8, 8, red, 0);
            at("UpdateTexture");
            printf(" other-red update=%08lx", H(IDirect3DDevice9_UpdateTexture(dev, (IDirect3DBaseTexture9 *)s0, (IDirect3DBaseTexture9 *)d)));
            printf(" px=%08lx", H(sample(d, 0)));
            fill32(s, 0, 8, 8, blue, D3DLOCK_NO_DIRTY_UPDATE);
            printf(" first-lock-blue-no-dirty-update update=%08lx", UPD);
            printf(" px=%08lx", H(sample(d, 0)));
        } else printf(" -");
        printf("\n");
        REL(s0); REL(s); REL(d);
    }
    if (want("S4 level1-only"))
        for (int r = 0; r < 2; r++) {
            s = tex(8, 8, 2, 0, ARGB, 2); d = tex(8, 8, 2, 0, ARGB, 0);
            printf("%sS4 level1-only lock=%s:", X, r ? "(2,2,4,4)" : "whole");
            if (s && d) {
                D3DLOCKED_RECT lr;
                HRESULT hr;
                fill32(s, 0, 8, 8, red, 0); fill32(s, 1, 4, 4, red, 0);
                printf(" red-locked update=%08lx", UPD);
                fill32(s, 0, 8, 8, blue, D3DLOCK_NO_DIRTY_UPDATE); fill32(s, 1, 4, 4, blue, D3DLOCK_NO_DIRTY_UPDATE);
                at("LockRect");
                hr = IDirect3DTexture9_LockRect(s, 1, &lr, r ? &q1 : NULL, 0); /* nothing written: the level is blue */
                printf(" lock-l1=%08lx", H(hr));
                if (SUCCEEDED(hr)) IDirect3DTexture9_UnlockRect(s, 1);
                printf(" update=%08lx", UPD);
                printf(" l0-inside=%08lx l0-outside=%08lx", H(tpx(d, 0, 52, 52)), H(tpx(d, 0, 12, 12)));
                printf(" l1-inside=%08lx l1-outside=%08lx", H(tpx(d, 1, 52, 52)), H(tpx(d, 1, 12, 12)));
            } else printf(" -");
            printf("\n");
            REL(s); REL(d);
        }
    if (devex && want("S4 app-memory")) {
        BYTE *mem = VirtualAlloc(NULL, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        HANDLE h = mem;
        HRESULT hr = E_FAIL;
        s = NULL; d = tex(16, 16, 1, 0, XRGB, 0);
        if (mem) {
            memset(mem, 0xa5, 65536);
            at("CreateTexture");
            hr = IDirect3DDevice9_CreateTexture(dev, 16, 16, 1, 0, XRGB, D3DPOOL_SYSTEMMEM, &s, &h);
        }
        printf("%sS4 app-memory: create=%08lx", X, H(hr));
        if (SUCCEEDED(hr) && s && d) {
            D3DLOCKED_RECT lr;
            int in = 0;
            fill32(s, 0, 16, 16, red, 0);
            printf(" red-locked update=%08lx", UPD);
            printf(" px=%08lx", H(sample(d, 0)));
            if (SUCCEEDED(IDirect3DTexture9_LockRect(s, 0, &lr, NULL, D3DLOCK_READONLY))) {
                in = (BYTE *)lr.pBits == mem && lr.Pitch == 64;
                IDirect3DTexture9_UnlockRect(s, 0);
            }
            if (in) { /* only where the lock showed the level at the block's start with a pitch of 64 */
                for (int i = 0; i < 256; i++) memcpy(mem + 4 * i, &blue, 4);
                printf(" app-write-blue update=%08lx", UPD);
                printf(" px=%08lx", H(sample(d, 0)));
                printf(" adddirty(null)=%08lx", H(IDirect3DTexture9_AddDirtyRect(s, NULL)));
                printf(" update=%08lx", UPD);
                printf(" px=%08lx", H(sample(d, 0)));
            } else printf(" level not at the block's start with pitch 64: nothing written");
        }
        printf("\n");
        REL(s); REL(d);
        if (mem) VirtualFree(mem, 0, MEM_RELEASE);
    }
#undef UPD
}

/* WP-48 step 4, continued: n single-texel dirty rectangles at (2i, 2j), row by row, on a 64 x 64 source written blue
 * under D3DLOCK_NO_DIRTY_UPDATE after a red copy, so source and destination differ on every texel. The rectangles are
 * made one at a time; nothing is allocated per rectangle. The destination is drawn 1:1 and read whole, before and after
 * a second UpdateTexture. */
static DWORD mr_a[64 * 64], mr_b[64 * 64];
static HRESULT grab64(IDirect3DTexture9 *t, DWORD *v)
{
    IDirect3DSurface9 *s = NULL;
    D3DLOCKED_RECT lr;
    HRESULT hr;
    draw_state();
    IDirect3DDevice9_SetRenderTarget(dev, 0, rt64);
    IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET, 0x12345678, 1.0f, 0);
    IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)t);
    quad(64, 64, 0.5f);
    IDirect3DDevice9_SetTexture(dev, 0, NULL);
    at("GetRenderTargetData");
    if (FAILED(hr = IDirect3DDevice9_CreateOffscreenPlainSurface(dev, 64, 64, ARGB, D3DPOOL_SYSTEMMEM, &s, NULL))) return hr;
    if (SUCCEEDED(hr = IDirect3DDevice9_GetRenderTargetData(dev, rt64, s)) &&
        SUCCEEDED(hr = IDirect3DSurface9_LockRect(s, &lr, NULL, D3DLOCK_READONLY))) {
        for (int y = 0; y < 64; y++) memcpy(v + 64 * y, (BYTE *)lr.pBits + y * lr.Pitch, 256);
        IDirect3DSurface9_UnlockRect(s);
    }
    IDirect3DSurface9_Release(s);
    return hr;
}
static void s4d(void)
{
    static const int ns[] = {1, 32, 64, 65, 128, 256, 1024};
    const DWORD red = 0xffff0000, blue = 0xff0000ff;
    IDirect3DTexture9 *s, *d;
    char tg[32];
#define UPD (at("UpdateTexture"), H(IDirect3DDevice9_UpdateTexture(dev, (IDirect3DBaseTexture9 *)s, (IDirect3DBaseTexture9 *)d)))
    for (int k = 0; k < (int)(sizeof(ns) / sizeof(ns[0])); k++) {
        int n = ns[k], fail = -1, in = 0, bt = 0, bb = 0, ot = 0, ob = 0, ch = 0;
        int bx = n >= 32 ? 63 : 2 * (n - 1) + 1, by = 2 * ((n - 1) / 32) + 1; /* the rectangles' bounding box */
        HRESULT hr, fhr = S_OK;
        snprintf(tg, sizeof(tg), "S4 many-rects n=%d", n);
        if (!want(tg)) continue;
        s = tex(64, 64, 1, 0, ARGB, 2); d = tex(64, 64, 1, 0, ARGB, 0);
        printf("%sS4 many-rects n=%d:", X, n);
        if (s && d) {
            fill32(s, 0, 64, 64, red, 0);
            printf(" red-locked update=%08lx", UPD);
            fill32(s, 0, 64, 64, blue, D3DLOCK_NO_DIRTY_UPDATE);
            at("AddDirtyRect");
            for (int i = 0; i < n; i++) {
                RECT r = {2 * (i % 32), 2 * (i / 32), 2 * (i % 32) + 1, 2 * (i / 32) + 1};
                hr = IDirect3DTexture9_AddDirtyRect(s, &r);
                if (FAILED(hr) && fail < 0) { fail = i; fhr = hr; }
            }
            if (fail < 0) printf(" adddirty-first-fail=none");
            else printf(" adddirty-first-fail=%d:%08lx", fail, H(fhr));
            printf(" update=%08lx", UPD);
            if (FAILED(hr = grab64(d, mr_a))) printf(" read=%08lx", H(hr));
            else {
                for (int y = 0; y < 64; y++)
                    for (int x = 0; x < 64; x++) {
                        int b = mr_a[64 * y + x] == blue;
                        if (!(x & 1) && !(y & 1) && (y / 2) * 32 + x / 2 < n) in += b;
                        else if (x < bx && y < by) { bt++; bb += b; }
                        else { ot++; ob += b; }
                    }
                printf(" inside-blue=%d/%d between-blue=%d/%d outside-box-blue=%d/%d", in, n, bb, bt, ob, ot);
                printf(" second-update=%08lx", UPD);
                if (FAILED(hr = grab64(d, mr_b))) printf(" read=%08lx", H(hr));
                else {
                    for (int i = 0; i < 64 * 64; i++) ch += mr_a[i] != mr_b[i];
                    printf(" changed-after-second=%d", ch);
                }
            }
        } else printf(" -");
        printf("\n");
        REL(s); REL(d);
    }
#undef UPD
}

/* ---------------------------------------------------------------- WP-49: priority, clip planes, depth and Clear */
static void pr(const char *obj, const char *pool, void *res)
{
    IDirect3DResource9 *r = res;
    DWORD g0, s5, g1, sm, g2;
    printf("%sP1 obj=%s pool=%s", X, obj, pool);
    if (!r) { printf(" none\n"); return; }
    g0 = IDirect3DResource9_GetPriority(r); s5 = IDirect3DResource9_SetPriority(r, 5);
    g1 = IDirect3DResource9_GetPriority(r); sm = IDirect3DResource9_SetPriority(r, 0xFFFFFFFF);
    g2 = IDirect3DResource9_GetPriority(r);
    printf(" get=%lu set(5)=%lu get=%lu set(4294967295)=%lu get=%lu\n", H(g0), H(s5), H(g1), H(sm), H(g2));
    IDirect3DResource9_Release(r);
}

static void p1(void)
{
    IDirect3DSurface9 *s = NULL;
    if (!want("P1")) return;
    for (unsigned i = 0; i < N(pus); i++) {
        IDirect3DTexture9 *t = tex(16, 16, 2, pus[i].usage, ARGB, pus[i].pool);
        IUnknown *o;
        pr("tex", pus[i].n, tex(16, 16, 2, pus[i].usage, ARGB, pus[i].pool));
        pr("cube", pus[i].n, cube(16, 2, pus[i].usage, ARGB, pus[i].pool));
        pr("vol", pus[i].n, vol(8, 8, 4, 2, pus[i].usage, ARGB, pus[i].pool));
        o = NULL; mk(K_VB, 0, 0, 0, 0, pus[i].usage, ARGB, pus[i].pool, NULL, &o); pr("vb", pus[i].n, o);
        o = NULL; mk(K_IB, 0, 0, 0, 0, pus[i].usage, ARGB, pus[i].pool, NULL, &o); pr("ib", pus[i].n, o);
        if (t) {
            DWORD ts = IDirect3DTexture9_SetPriority(t, 3), tg;
            pr("tex-level-of-priority-3", pus[i].n, lvl(t, 0));
            tg = IDirect3DTexture9_GetPriority(t);
            printf("%sP1 obj=tex pool=%s set(3)=%lu level-set get=%lu\n", X, pus[i].n, H(ts), H(tg));
            IDirect3DTexture9_Release(t);
        }
        if (pus[i].pool != 1 && !pus[i].usage) pr("off", pus[i].n, surf(K_OFF, 16, 16, ARGB, pus[i].pool));
    }
    pr("rt", "default", rtx(16, 16, XRGB, D3DMULTISAMPLE_NONE, FALSE));
    pr("ds", "default", dsx(16, 16, D3DFMT_D24S8, D3DMULTISAMPLE_NONE));
    IDirect3DDevice9_GetBackBuffer(dev, 0, 0, D3DBACKBUFFER_TYPE_MONO, &s);
    pr("backbuffer", "default", s);
}

/* WP-49 step 2. The indices past the device's limit come last and one per case: Microsoft says they fail, and a
 * runtime that took them could write outside its array. */
static void p2(void)
{
    D3DCAPS9 caps;
    DWORD idx[16], m;
    unsigned n = 0;
    char tag[40];
    memset(&caps, 0, sizeof(caps));
    IDirect3DDevice9_GetDeviceCaps(dev, &caps);
    m = caps.MaxUserClipPlanes;
    for (DWORD i = 0; i < 8; i++) idx[n++] = i;
    if (m > 8) idx[n++] = m - 1;
    if (m >= 8) idx[n++] = m;
    if (m >= 7 && m + 1 != 31 && m + 1 != 32) idx[n++] = m + 1;
    if (m != 31 && m != 30) idx[n++] = 31;
    if (m != 32 && m != 31) idx[n++] = 32;
    idx[n++] = 0xFFFFFFFF;
    if (want("P2 caps")) printf("P2 MaxUserClipPlanes=%lu\n", H(m));
    for (unsigned i = 0; i < n; i++) {
        float p[4] = {(float)(i + 1), 0.0f, 0.0f, 100.0f}, g[4];
        snprintf(tag, sizeof(tag), "P2 index=%lu", H(idx[i]));
        if (!want(tag)) continue;
        printf("%s set(%u,0,0,100)=%08lx", tag, i + 1, H(IDirect3DDevice9_SetClipPlane(dev, idx[i], p)));
        printf(" then get:");
        for (unsigned k = 0; k <= i; k++) {
            g[0] = g[1] = g[2] = g[3] = -1.0f;
            printf(" %lu=%08lx,%g,%g", H(idx[k]), H(IDirect3DDevice9_GetClipPlane(dev, idx[k], g)), g[0], g[3]);
        }
        printf("\n");
    }
    if (want("P2 other-gets")) {
        static const DWORD gi[] = {40, 0x7fffffff};
        for (unsigned k = 0; k < N(gi); k++) {
            float g[4] = {-1.0f, -1.0f, -1.0f, -1.0f};
            HRESULT hr = IDirect3DDevice9_GetClipPlane(dev, gi[k], g);
            printf("P2 get index=%lu hr=%08lx plane=%g,%g,%g,%g\n", H(gi[k]), H(hr), g[0], g[1], g[2], g[3]);
        }
    }
    if (want("P2 set index=0 plane=NULL")) printf("P2 set index=0 plane=NULL hr=%08lx\n", H(IDirect3DDevice9_SetClipPlane(dev, 0, NULL)));
    if (want("P2 get index=0 plane=NULL")) printf("P2 get index=0 plane=NULL hr=%08lx\n", H(IDirect3DDevice9_GetClipPlane(dev, 0, NULL)));
}

/* fills (init) or prints a lockable depth buffer w x h of 16-bit or 32-bit texels */
static void depth(IDirect3DSurface9 *ds, UINT w, UINT h, int bytes, int init)
{
    D3DLOCKED_RECT lr;
    HRESULT hr = IDirect3DSurface9_LockRect(ds, &lr, NULL, init ? 0 : D3DLOCK_READONLY);
    if (FAILED(hr)) { if (!init) printf(" lock=%08lx", H(hr)); return; }
    if (!init) printf(" pitch=%d texels=", (int)lr.Pitch);
    for (UINT y = 0; y < h; y++)
        for (UINT x = 0; x < w; x++) {
            BYTE *p = (BYTE *)lr.pBits + y * lr.Pitch + x * bytes;
            DWORD v = 0;
            if (init) { memset(p, 0x11, bytes); continue; }
            memcpy(&v, p, bytes);
            printf(bytes == 2 ? "%s%04lx" : "%s%08lx", x ? "," : y ? "/" : "", H(v));
        }
    IDirect3DSurface9_UnlockRect(ds);
}

/* WP-49 step 3 */
static void p3(void)
{
    static const struct { const char *n; int bytes; } lf[] = {{"D16_LOCKABLE", 2}, {"D32F_LOCKABLE", 4}};
    static const char *const dfs[] = {"none", "D16", "D24X8", "D32", "D16_LOCKABLE", "D32F_LOCKABLE", "D15S1", "D24S8",
        "D24X4S4", "D24FS8"};
    static const DWORD fl[] = {0, 1, 2, 4, 6, 3, 5, 7, 8, 9};
    static const float zs[] = {0.5f, 0.3f, 0.1f, 1.0f, 0.0f};
    static const D3DRECT mid = {1, 1, 3, 3};
    static const D3DVIEWPORT9 vp2 = {0, 0, 2, 2, 0.0f, 1.0f};
    char tag[40];
    for (unsigned i = 0; i < N(lf); i++) {
        D3DFORMAT f = ff(lf[i].n);
        IDirect3DSurface9 *ds, *rt1, *rt4;
        HRESULT hr;
        snprintf(tag, sizeof(tag), "P3 fmt=%s", lf[i].n);
        if (!want(tag)) continue;
        printf("%s check=%08lx match=%08lx", tag, H(chk(D3DUSAGE_DEPTHSTENCIL, D3DRTYPE_SURFACE, f)),
               H(IDirect3D9_CheckDepthStencilMatch(d3d, 0, D3DDEVTYPE_HAL, XRGB, XRGB, f)));
        ds = dsx(4, 4, f, D3DMULTISAMPLE_NONE);
        rt1 = rtx(1, 1, XRGB, D3DMULTISAMPLE_NONE, FALSE); rt4 = rtx(4, 4, XRGB, D3DMULTISAMPLE_NONE, FALSE);
        printf(" created=%d\n", ds != NULL);
        if (!ds || !rt1 || !rt4) { REL(ds); REL(rt1); REL(rt4); continue; }
        draw_state();
        depth(ds, 4, 4, lf[i].bytes, 1);
        IDirect3DDevice9_SetRenderTarget(dev, 0, rt1);
        hr = IDirect3DDevice9_SetDepthStencilSurface(dev, ds);
        printf("%s rt=1x1 ds=4x4 preset=11.. setds=%08lx clear(z=0.5)=%08lx", tag, H(hr),
               H(IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_ZBUFFER, 0, 0.5f, 0)));
        depth(ds, 4, 4, lf[i].bytes, 0); printf("\n");
        RS(D3DRS_ZENABLE, D3DZB_TRUE); RS(D3DRS_ZWRITEENABLE, TRUE); RS(D3DRS_ZFUNC, D3DCMP_ALWAYS);
        IDirect3DDevice9_SetTexture(dev, 0, NULL);
        printf("%s rt=1x1 ds=4x4 draw(z=0.25)=%08lx", tag, H(quad(64, 64, 0.25f)));
        depth(ds, 4, 4, lf[i].bytes, 0); printf("\n");
        RS(D3DRS_ZENABLE, D3DZB_FALSE);
        IDirect3DDevice9_SetRenderTarget(dev, 0, rt4);
        for (unsigned z = 0; z < N(zs); z++) {
            printf("%s rt=4x4 ds=4x4 clear(z=%g)=%08lx", tag, zs[z], H(IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_ZBUFFER, 0, zs[z], 0)));
            depth(ds, 4, 4, lf[i].bytes, 0); printf("\n");
        }
        depth(ds, 4, 4, lf[i].bytes, 1);
        printf("%s rt=4x4 ds=4x4 preset=11.. clear(rect 1,1,3,3 z=0.5)=%08lx", tag,
               H(IDirect3DDevice9_Clear(dev, 1, &mid, D3DCLEAR_ZBUFFER, 0, 0.5f, 0)));
        depth(ds, 4, 4, lf[i].bytes, 0); printf("\n");
        depth(ds, 4, 4, lf[i].bytes, 1);
        printf("%s rt=4x4 ds=4x4 preset=11.. viewport(0,0,2,2)=%08lx", tag, H(IDirect3DDevice9_SetViewport(dev, &vp2)));
        printf(" clear(z=0.5)=%08lx", H(IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_ZBUFFER, 0, 0.5f, 0)));
        depth(ds, 4, 4, lf[i].bytes, 0); printf("\n");
        IDirect3DDevice9_SetDepthStencilSurface(dev, NULL);
        IDirect3DDevice9_SetRenderTarget(dev, 0, rt64);
        REL(ds); REL(rt1); REL(rt4);
    }
    for (unsigned i = 0; i < N(dfs); i++) {
        IDirect3DSurface9 *ds = NULL;
        D3DLOCKED_RECT lr;
        int zb = 0; /* bytes of a texel of the two lockable formats, read after each call */
        snprintf(tag, sizeof(tag), "P3 clear ds=%s", dfs[i]);
        if (!want(tag)) continue;
        IDirect3DDevice9_SetRenderTarget(dev, 0, rt64);
        if (i) {
            ds = dsx(64, 64, ff(dfs[i]), D3DMULTISAMPLE_NONE);
            if (!ds) { printf("%s none\n", tag); continue; }
            zb = !strcmp(dfs[i], "D16_LOCKABLE") ? 2 : !strcmp(dfs[i], "D32F_LOCKABLE") ? 4 : 0;
            printf("%s lock=%08lx", tag, H(IDirect3DSurface9_LockRect(ds, &lr, NULL, D3DLOCK_READONLY)));
            printf(" unlock=%08lx\n", H(IDirect3DSurface9_UnlockRect(ds)));
        }
        printf("%s setds=%08lx; flags: hr, then the target's pixel (00101010 = not cleared)\n", tag,
               H(IDirect3DDevice9_SetDepthStencilSurface(dev, ds)));
        printf("%s", tag);
        for (unsigned k = 0; k < N(fl); k++) {
            HRESULT hr, rh;
            DWORD v = 0;
            at("Clear");
            IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET | (zb ? D3DCLEAR_ZBUFFER : 0), 0x00101010, 1.0f, 0);
            hr = IDirect3DDevice9_Clear(dev, 0, NULL, fl[k], 0x00a0b0c0, 0.5f, 1);
            rh = pxh(rt64, 64, 64, ARGB, 32, 32, &v);
            if (SUCCEEDED(rh)) printf(" %lu=%08lx,%08lx", H(fl[k]), H(hr), H(v & 0xffffff));
            else printf(" %lu=%08lx,read:%08lx", H(fl[k]), H(hr), H(rh));
            if (zb) {
                v = 0;
                if (SUCCEEDED(rh = IDirect3DSurface9_LockRect(ds, &lr, NULL, D3DLOCK_READONLY))) {
                    memcpy(&v, (BYTE *)lr.pBits + 32 * lr.Pitch + 32 * zb, zb);
                    IDirect3DSurface9_UnlockRect(ds);
                    printf(zb == 2 ? ",z=%04lx" : ",z=%08lx", H(v));
                } else printf(",z=lock:%08lx", H(rh));
            }
        }
        printf("\n");
        IDirect3DDevice9_SetDepthStencilSurface(dev, NULL);
        REL(ds);
    }
    if (want("P3 smaller-ds")) {
        IDirect3DSurface9 *ds = dsx(32, 32, D3DFMT_D24S8, D3DMULTISAMPLE_NONE);
        if (ds) {
            draw_state();
            IDirect3DDevice9_SetRenderTarget(dev, 0, rt64);
            printf("P3 rt=64x64 ds=32x32 setds=%08lx", H(IDirect3DDevice9_SetDepthStencilSurface(dev, ds)));
            printf(" clear=%08lx", H(IDirect3DDevice9_Clear(dev, 0, NULL, D3DCLEAR_TARGET | D3DCLEAR_ZBUFFER, 0, 1.0f, 0)));
            RS(D3DRS_ZENABLE, D3DZB_TRUE);
            printf(" draw=%08lx\n", H(quad(64, 64, 0.5f)));
            RS(D3DRS_ZENABLE, D3DZB_FALSE);
            IDirect3DDevice9_SetDepthStencilSurface(dev, NULL);
            IDirect3DSurface9_Release(ds);
        }
    }
}

/* ---------------------------------------------------------------- the two devices and the harness */
static HWND wnd;

static void header(void)
{
    typedef LONG (WINAPI *rgv)(OSVERSIONINFOW *);
    OSVERSIONINFOW vi = {sizeof(vi)};
    D3DADAPTER_IDENTIFIER9 id;
    D3DDISPLAYMODE dm = {0};
    D3DCAPS9 caps;
    char path[MAX_PATH] = "";
    DWORD ubr = 0, sz = sizeof(ubr), dummy, len;
    HMODULE nt = GetModuleHandleA("ntdll.dll"), m = GetModuleHandleA("d3d9.dll");
    FARPROC f = nt ? GetProcAddress(nt, "RtlGetVersion") : NULL;
    HKEY key;
    if (f) ((rgv)(void *)f)(&vi);
    if (!RegOpenKeyExA(HKEY_LOCAL_MACHINE, "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion", 0, KEY_READ, &key)) {
        RegQueryValueExA(key, "UBR", NULL, NULL, (BYTE *)&ubr, &sz);
        RegCloseKey(key);
    }
    printf("# oprobe 1 os=%lu.%lu.%lu.%lu process=%d-bit\n", H(vi.dwMajorVersion), H(vi.dwMinorVersion),
           H(vi.dwBuildNumber), H(ubr), (int)sizeof(void *) * 8);
    if (m && GetModuleFileNameA(m, path, sizeof(path)) && (len = GetFileVersionInfoSizeA(path, &dummy))) {
        void *buf = malloc(len);
        VS_FIXEDFILEINFO *fi = NULL;
        UINT fl = 0;
        if (buf && GetFileVersionInfoA(path, 0, len, buf) && VerQueryValueA(buf, "\\", (void **)&fi, &fl) && fi) {
            char fp[MAX_PATH] = "?";
            HANDLE fh = CreateFileA(path, 0, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL, OPEN_EXISTING, 0, NULL);
            if (fh != INVALID_HANDLE_VALUE) {
                DWORD n = GetFinalPathNameByHandleA(fh, fp, sizeof(fp), 0);
                if (!n || n >= sizeof(fp)) strcpy(fp, "?");
                CloseHandle(fh);
            }
            printf("# d3d9.dll=%u.%u.%u.%u path=%s product=%u.%u.%u.%u final=%s\n", HIWORD(fi->dwFileVersionMS),
                   LOWORD(fi->dwFileVersionMS), HIWORD(fi->dwFileVersionLS), LOWORD(fi->dwFileVersionLS), path,
                   HIWORD(fi->dwProductVersionMS), LOWORD(fi->dwProductVersionMS), HIWORD(fi->dwProductVersionLS),
                   LOWORD(fi->dwProductVersionLS), fp);
        }
        free(buf);
    } else printf("# d3d9.dll=unknown path=%s\n", path);
    memset(&id, 0, sizeof(id));
    if (SUCCEEDED(IDirect3D9_GetAdapterIdentifier(d3d, 0, 0, &id)))
        printf("# adapter driver=\"%s\" description=\"%s\" vendor=%04lx device=%04lx version=%u.%u.%u.%u\n", id.Driver,
               id.Description, H(id.VendorId), H(id.DeviceId), HIWORD(id.DriverVersion.HighPart),
               LOWORD(id.DriverVersion.HighPart), HIWORD(id.DriverVersion.LowPart), LOWORD(id.DriverVersion.LowPart));
    IDirect3D9_GetAdapterDisplayMode(d3d, 0, &dm);
    memset(&caps, 0, sizeof(caps));
    IDirect3DDevice9_GetDeviceCaps(dev, &caps);
    printf("# adapters=%u mode=%ux%u format=%s DevCaps2=%08lx Caps2=%08lx TextureCaps=%08lx MaxUserClipPlanes=%lu "
           "MaxTextureWidth=%lu\n", IDirect3D9_GetAdapterCount(d3d), dm.Width, dm.Height, fn(dm.Format), H(caps.DevCaps2),
           H(caps.Caps2), H(caps.TextureCaps), H(caps.MaxUserClipPlanes), H(caps.MaxTextureWidth));
}

static void params(D3DPRESENT_PARAMETERS *pp)
{
    memset(pp, 0, sizeof(*pp));
    pp->Windowed = TRUE; pp->SwapEffect = D3DSWAPEFFECT_DISCARD; pp->BackBufferWidth = 64; pp->BackBufferHeight = 64;
    pp->BackBufferFormat = XRGB; pp->BackBufferCount = 2; pp->hDeviceWindow = wnd;
}

static void done(void)
{
    timing();
    printf("# oprobe done\n");
}

static int probe(void)
{
    D3DPRESENT_PARAMETERS pp;
    IDirect3D9Ex *d3dex = NULL;
    HRESULT hr;
    wnd = CreateWindowA("static", "oprobe", WS_OVERLAPPEDWINDOW, 0, 0, 64, 64, 0, 0, 0, 0);
    d3d = Direct3DCreate9(D3D_SDK_VERSION);
    if (!d3d) { printf("oprobe no-d3d9\n"); return 1; }
    params(&pp);
    hr = IDirect3D9_CreateDevice(d3d, 0, D3DDEVTYPE_HAL, wnd, D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, &dev);
    if (FAILED(hr)) { printf("oprobe createdevice=%08lx\n", H(hr)); return 1; }
    if (!from) header();
    rt64 = rtx(64, 64, ARGB, D3DMULTISAMPLE_NONE, FALSE);
    if (!rt64) { printf("oprobe no render target\n"); return 1; }
    f1(); f2(); f3(); f4();
    c1(); c2(); c3(); c4(); c5(); c7(); c8();
    l1(); l2(); l3(); l4(); l5(); l6(); l7(); l8(); l9(); l9b();
    s1(); s2(); s3(); s4(); s4b(); s4c(); s4d();
    p1(); p3(); p2();
    IDirect3DDevice9_SetRenderTarget(dev, 0, NULL);
    IDirect3DSurface9_Release(rt64); rt64 = NULL;
    IDirect3DDevice9_Release(dev); dev = NULL;
    IDirect3D9_Release(d3d); d3d = NULL;

    X = "X";
    hr = Direct3DCreate9Ex(D3D_SDK_VERSION, &d3dex);
    if (FAILED(hr) || !d3dex) { printf("# oprobe no Direct3D 9Ex: create=%08lx\n", H(hr)); done(); return 0; }
    params(&pp);
    hr = IDirect3D9Ex_CreateDeviceEx(d3dex, 0, D3DDEVTYPE_HAL, wnd, D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, NULL, &devex);
    if (FAILED(hr) || !devex) { printf("# oprobe no Direct3D 9Ex device: create=%08lx\n", H(hr)); done(); return 0; }
    d3d = (IDirect3D9 *)d3dex; dev = (IDirect3DDevice9 *)devex;
    rt64 = rtx(64, 64, ARGB, D3DMULTISAMPLE_NONE, FALSE);
    if (!rt64) { printf("oprobe no render target (Direct3D 9Ex)\n"); return 1; }
    c2(); c5(); c6(); c7(); c8(); l7(); s4(); s4b(); s4c(); s4d(); p1();
    done();
    return 0;
}

/* the parent copies the ring to stdout: whole lines while the child runs, everything once it has ended */
static int nl = 1; /* the last byte copied was a newline */
static void drain(int all)
{
    ULONG t = (ULONG)prog->tail, h = (ULONG)prog->head, e = h;
    if (!all && h - t < RING) while (e != t && prog->ring[(e - 1) % RING] != '\n') e--;
    for (ULONG i = t; i != e;) {
        ULONG s = i % RING, k = e - i;
        if (k > RING - s) k = RING - s;
        fwrite(prog->ring + s, 1, k, stdout);
        i += k;
    }
    if (e != t) nl = prog->ring[(e - 1) % RING] == '\n';
    InterlockedExchange(&prog->tail, (LONG)e);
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
        fprintf(stdout, "# oprobe parent setup error=%lu\n", H(GetLastError()));
        return 1;
    }
    prog->begin = GetTickCount();
    for (int k = 0; k < 3; k++) SetHandleInformation(h[k], HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
    for (int run = 0; run < 24; run++) {
        STARTUPINFOA si = {0};
        PROCESS_INFORMATION pi;
        DWORD code = 0, w, start, ran = 0;
        prog->idx = -1; prog->reported = 0; prog->tag[0] = 0;
        si.cb = sizeof(si);
        si.dwFlags = STARTF_USESTDHANDLES;
        si.hStdInput = h[0]; si.hStdOutput = h[1]; si.hStdError = h[2];
        snprintf(cmd, sizeof(cmd), "\"%s\" --child %ld %lu", self, (long)next, (unsigned long)(ULONG_PTR)map);
        prog->spawn = start = GetTickCount();
        prog->children++;
        if (!CreateProcessA(NULL, cmd, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi)) {
            fprintf(stdout, "%s# oprobe child create error=%lu\n", nl ? "" : "\n", H(GetLastError()));
            return 1;
        }
        while ((w = WaitForSingleObject(pi.hProcess, 100)) == WAIT_TIMEOUT && GetTickCount() - start < 40000) drain(0);
        if (w == WAIT_TIMEOUT) {
            ran = GetTickCount() - prog->t0;
            TerminateProcess(pi.hProcess, 1);
            WaitForSingleObject(pi.hProcess, 5000);
        }
        drain(1);
        GetExitCodeProcess(pi.hProcess, &code);
        CloseHandle(pi.hThread); CloseHandle(pi.hProcess);
        if (w != WAIT_TIMEOUT && code <= 1) return (int)code;
        if (!nl) fputs("\n", stdout);
        nl = 1;
        if (prog->idx < next) {
            fprintf(stdout, "# oprobe %s outside a case code=%08lx\n", w == WAIT_TIMEOUT ? "hung" : "crashed", H(code));
            return 1;
        }
        if (w == WAIT_TIMEOUT) {
            if (prog->idx < MAXCASE) prog->ms[prog->idx] = ran;
            fprintf(stdout, "%s hung (killed after 40 s; the case ran %lu ms; last call: %s)\n", prog->tag, H(ran),
                    prog->call);
        } else if (!prog->reported) fprintf(stdout, "%s crashed code=%08lx at=unknown\n", prog->tag, H(code));
        next = prog->idx + 1;
    }
    fprintf(stdout, "# oprobe stopped after 24 restarts\n");
    return 1;
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc != 4 || strcmp(argv[1], "--child")) return parent();
    from = strtol(argv[2], NULL, 10);
    prog = MapViewOfFile((HANDLE)(ULONG_PTR)strtoul(argv[3], NULL, 10), FILE_MAP_WRITE, 0, 0, sizeof(*prog));
    if (!prog) return 1;
    if (from) printf("# oprobe restarted at case %ld\n", (long)from);
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    SetUnhandledExceptionFilter(crashed);
    return probe();
}
