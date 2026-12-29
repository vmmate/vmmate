/* fixedframes: a fixed-frame D3D11 test with its own expected image (decided 11-12, item 4).
 * Every frame f of a fixed count renders, into a 256x256 R8G8B8A8_UNORM target with no window and no present:
 * - top half (appcons): cs_spawn appends 16 + (5f & 31) particle ids through an append counter, CopyStructureCount
 *   writes that count n, cs_args turns it into indirect arguments on the GPU, cs_consume (DispatchIndirect, n groups
 *   of one thread, no guard) consumes one id per group and appends it to a second buffer, and DrawInstancedIndirect
 *   (StartVertex 8, StartInstance 5) draws one square per id from that buffer. The counts are checked every frame:
 *   the first buffer's count n, the second's exactly n (fewer or more groups than n give less or more) and the
 *   first's 0 after the consume;
 * - bottom half (indirect): DrawIndexedInstancedIndirect with GPU-written arguments (StartIndex 3 into a padded index
 *   buffer, BaseVertex 4, StartInstance 5), 1 + (3f & 15) squares, no append/consume.
 * The start and base fields act where D3D applies them, in the input assembler: the vertex shaders take each corner
 * (slot 0, per vertex) and instance number (slot 1, per instance) from vertex buffers padded with 77 before and after
 * the elements those fields select, so a dropped or misapplied field draws a different image.
 * The shaders (shaders.h, hand-assembled DXBC, see crates/vmmate-dxbc/tests/fixedframes.rs) place every corner on a
 * pixel edge and every colour at k / 255, so the expected frame is exact; it is computed here on the CPU and each
 * GPU frame is compared with it (a channel off by more than 1 is a wrong pixel). Frame time plays no part: frame f
 * is the same image in every run, on every machine.
 * Usage: fixedframes.exe [frames=120] [outdir] [all]. With outdir: frame 0, the last frame and the first 8 wrong
 * frames go there as BMP (all: every frame). Output: one "frame" line per frame (with an FNV-1a sum of the image),
 * "FIXEDFRAMES appcons PASS|FAIL ...", "FIXEDFRAMES indirect PASS|FAIL ...", "FIXEDFRAMES PASS|FAIL".
 * Attach: fixedframes.exe --attach draw|refuse x64|i686|native | draw mixed | refuse adapter
 * (x64: x86_64; i686|native|mixed|adapter: i386; draw mixed requires VMMATE_D3D_ASYNC=0).
 * Direct vmmate_d3d.dll probe (2x NULL-out validate + real create/QI check); draw renders 2 bottom-half frames.
 * At the end every object and the device are released, so vmmate-d3d logs its device-release lines (the per-route
 * "indirect calls:" counts on stderr and in VMMATE_D3D_LOG); "FIXEDFRAMES release device refs <n>" (0: released).
 * Exit 0 both parts exact, 1 a part wrong, 2 setup failed.
 * Build: tests/d3d11/fixedframes/build.sh <outdir> (the pinned llvm-mingw; x86_64 and aarch64). */
#define COBJMACROS
#include <windows.h>
#include <d3d11.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "shaders.h"

#define W 256
#define H 256
#define MAXP 64

static ID3D11Device *dev;
static ID3D11DeviceContext *ctx;

static void fail(const char *what, HRESULT hr)
{
    printf("FIXEDFRAMES SETUP FAIL %s: hr %#lx\n", what, (unsigned long)hr);
    fflush(stdout);
    exit(2);
}

static ID3D11Buffer *buffer(UINT size, UINT bind, UINT misc, UINT stride, D3D11_USAGE usage, UINT cpu, const void *init)
{
    D3D11_BUFFER_DESC d = {size, usage, bind, cpu, misc, stride};
    D3D11_SUBRESOURCE_DATA s = {init, 0, 0};
    ID3D11Buffer *b = NULL;
    HRESULT hr = ID3D11Device_CreateBuffer(dev, &d, init ? &s : NULL, &b);
    if (FAILED(hr)) fail("CreateBuffer", hr);
    return b;
}

static ID3D11UnorderedAccessView *uav(ID3D11Buffer *b, DXGI_FORMAT fmt, UINT n, UINT flags)
{
    D3D11_UNORDERED_ACCESS_VIEW_DESC d;
    ID3D11UnorderedAccessView *v = NULL;
    HRESULT hr;
    memset(&d, 0, sizeof(d));
    d.Format = fmt;
    d.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
    d.Buffer.NumElements = n;
    d.Buffer.Flags = flags;
    hr = ID3D11Device_CreateUnorderedAccessView(dev, (ID3D11Resource *)b, &d, &v);
    if (FAILED(hr)) fail("CreateUnorderedAccessView", hr);
    return v;
}

static ID3D11ShaderResourceView *srv(ID3D11Buffer *b, DXGI_FORMAT fmt, UINT n, UINT flags)
{
    D3D11_SHADER_RESOURCE_VIEW_DESC d;
    ID3D11ShaderResourceView *v = NULL;
    HRESULT hr;
    memset(&d, 0, sizeof(d));
    d.Format = fmt;
    d.ViewDimension = D3D11_SRV_DIMENSION_BUFFEREX;
    d.BufferEx.NumElements = n;
    d.BufferEx.Flags = flags;
    hr = ID3D11Device_CreateShaderResourceView(dev, (ID3D11Resource *)b, &d, &v);
    if (FAILED(hr)) fail("CreateShaderResourceView", hr);
    return v;
}

static void fill(uint8_t *img, int x0, int y0, int w, int h, uint8_t r, uint8_t g, uint8_t b)
{
    for (int y = y0; y < y0 + h; y++)
        for (int x = x0; x < x0 + w; x++) {
            uint8_t *p = img + 4 * (y * W + x);
            p[0] = r; p[1] = g; p[2] = b; p[3] = 255;
        }
}

static unsigned expected(uint8_t *img, unsigned f, unsigned *m)
{
    unsigned n = 16 + ((5 * f) & 31);
    for (int i = 0; i < W * H; i++) {
        img[4 * i] = img[4 * i + 1] = img[4 * i + 2] = 0;
        img[4 * i + 3] = 255;
    }
    for (unsigned id = 0; id < n; id++)
        fill(img, 32 * (id & 7) + 4, 16 * (id >> 3) + 2, 24, 12, (37 * id + 11 * f) & 255, (91 * id) & 255, (29 * f + 64) & 255);
    *m = 1 + ((3 * f) & 15);
    for (unsigned j = 0; j < *m; j++)
        fill(img, 32 * (j & 7) + 6, 128 + 32 * (j >> 3) + 6 + 2 * (f & 3), 20, 20, (53 * j + 7 * f) & 255, 200, (17 * j) & 255);
    return n;
}

static void write_bmp(const char *dir, unsigned f, const uint8_t *img)
{
    char path[MAX_PATH];
    uint8_t hdr[54] = {'B', 'M'};
    uint32_t size = 54 + 4 * W * H;
    int32_t ww = W, hh = -H;
    FILE *o;
    snprintf(path, sizeof(path), "%s\\frame-%03u.bmp", dir, f);
    if (!(o = fopen(path, "wb"))) { printf("cannot write %s\n", path); return; }
    memcpy(hdr + 2, &size, 4);
    hdr[10] = 54; hdr[14] = 40;
    memcpy(hdr + 18, &ww, 4);
    memcpy(hdr + 22, &hh, 4);
    hdr[26] = 1; hdr[28] = 32;
    fwrite(hdr, 1, 54, o);
    for (int i = 0; i < W * H; i++) {
        uint8_t bgra[4] = {img[4 * i + 2], img[4 * i + 1], img[4 * i], img[4 * i + 3]};
        fwrite(bgra, 1, 4, o);
    }
    fclose(o);
}

static uint32_t fnv(const uint8_t *p, size_t n)
{
    uint32_t h = 2166136261u;
    while (n--) h = (h ^ *p++) * 16777619u;
    return h;
}

static unsigned wrong(const uint8_t *a, const uint8_t *b, int y0, int y1, int *maxd)
{
    unsigned bad = 0;
    for (int y = y0; y < y1; y++)
        for (int x = 0; x < W; x++) {
            const uint8_t *p = a + 4 * (y * W + x), *q = b + 4 * (y * W + x);
            int d = 0;
            for (int k = 0; k < 4; k++) d = abs(p[k] - q[k]) > d ? abs(p[k] - q[k]) : d;
            if (d > *maxd) *maxd = d;
            if (d > 1) bad++;
        }
    return bad;
}

static void read_pixels(ID3D11Texture2D *rt_read, uint8_t *dst, int y0, int y1)
{
    D3D11_MAPPED_SUBRESOURCE mp;
    memset(&mp, 0, sizeof(mp));
    HRESULT hr = ID3D11DeviceContext_Map(ctx, (ID3D11Resource *)rt_read, 0, D3D11_MAP_READ, 0, &mp);
    if (FAILED(hr)) fail("Map target", hr);
    if (!mp.pData || mp.RowPitch < (UINT)(4 * W)) {
        ID3D11DeviceContext_Unmap(ctx, (ID3D11Resource *)rt_read, 0);
        fail("Map target pitch", E_FAIL);
    }
    for (int y = y0; y < y1; y++)
        memcpy(dst + 4 * W * y, (const uint8_t *)mp.pData + (size_t)mp.RowPitch * y, 4 * W);
    ID3D11DeviceContext_Unmap(ctx, (ID3D11Resource *)rt_read, 0);
}

static void begin_draw(ID3D11RenderTargetView *rtv, ID3D11RasterizerState *rs, const D3D11_VIEWPORT *vp,
                       ID3D11InputLayout *il, ID3D11Buffer *const *vbs, const UINT *strides, const UINT *offsets,
                       ID3D11PixelShader *ps, ID3D11Buffer *cb)
{
    const float black[4] = {0.0f, 0.0f, 0.0f, 1.0f};
    ID3D11DeviceContext_ClearRenderTargetView(ctx, rtv, black);
    ID3D11DeviceContext_OMSetRenderTargets(ctx, 1, &rtv, NULL);
    ID3D11DeviceContext_RSSetState(ctx, rs);
    ID3D11DeviceContext_RSSetViewports(ctx, 1, vp);
    ID3D11DeviceContext_IASetInputLayout(ctx, il);
    ID3D11DeviceContext_IASetVertexBuffers(ctx, 0, 2, vbs, strides, offsets);
    ID3D11DeviceContext_IASetPrimitiveTopology(ctx, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    ID3D11DeviceContext_PSSetShader(ctx, ps, NULL, 0);
    ID3D11DeviceContext_VSSetConstantBuffers(ctx, 0, 1, &cb);
}

static void attach_create(int argc, char **argv)
{
    static const char *usage = "attach usage: --attach draw|refuse x64|i686|native | draw mixed | refuse adapter";
    if (argc != 4) fail(usage, E_INVALIDARG);
    const char *act = argv[2], *rt = argv[3];
    int draw = !strcmp(act, "draw"), refuse = !strcmp(act, "refuse");
    int x64 = !strcmp(rt, "x64"), i686 = !strcmp(rt, "i686"), native = !strcmp(rt, "native");
    int mixed = !strcmp(rt, "mixed"), adp = !strcmp(rt, "adapter"), arch_ok;
    if (!((draw && (x64 || i686 || native || mixed)) || (refuse && (x64 || i686 || native || adp))))
        fail(usage, E_INVALIDARG);
#if defined(__x86_64__)
    arch_ok = x64;
#elif defined(__i386__)
    arch_ok = !x64;
#else
    arch_ok = 0;
#endif
    if (!arch_ok) fail("attach arch/route mismatch", E_INVALIDARG);
    if (mixed) {
        char env[4];
        if (GetEnvironmentVariableA("VMMATE_D3D_ASYNC", env, (DWORD)sizeof(env)) != 1u || env[0] != '0')
            fail("attach mixed requires VMMATE_D3D_ASYNC=0", E_INVALIDARG);
    }

    HMODULE dll = LoadLibraryA("vmmate_d3d.dll");
    if (!dll) fail("LoadLibraryA vmmate_d3d.dll", HRESULT_FROM_WIN32(GetLastError()));
    PFN_D3D11_CREATE_DEVICE create = (PFN_D3D11_CREATE_DEVICE)GetProcAddress(dll, "D3D11CreateDevice");
    void *qi_exp = x64 ? NULL : (void *)(uintptr_t)GetProcAddress(dll, "vmm_w64_IUnknown_QueryInterface");
    if (!create || (!x64 && !qi_exp)) fail("GetProcAddress vmmate_d3d.dll", HRESULT_FROM_WIN32(GetLastError()));

    D3D_FEATURE_LEVEL fl = D3D_FEATURE_LEVEL_11_0, sent = (D3D_FEATURE_LEVEL)0x1234, got;
    HRESULT hr;
    IDXGIFactory1 *fac = NULL;
    IDXGIAdapter1 *adp1 = NULL;
    IDXGIAdapter *adp_arg = NULL;
    D3D_DRIVER_TYPE drv = D3D_DRIVER_TYPE_HARDWARE;
    if (adp) {
        typedef HRESULT (WINAPI *pfn_create_dxgi_factory1)(REFIID, void **);
        static const IID iid_factory1 = {0x770aae78u, 0xf26fu, 0x4dbau, {0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87}};
        pfn_create_dxgi_factory1 create_fac = (pfn_create_dxgi_factory1)GetProcAddress(dll, "CreateDXGIFactory1");
        if (!create_fac) fail("GetProcAddress CreateDXGIFactory1", HRESULT_FROM_WIN32(GetLastError()));
        void *fp = NULL;
        hr = create_fac(&iid_factory1, &fp);
        if (FAILED(hr) || !fp) fail("attach CreateDXGIFactory1", FAILED(hr) ? hr : E_FAIL);
        fac = (IDXGIFactory1 *)fp;
        hr = IDXGIFactory1_EnumAdapters1(fac, 0, &adp1);
        if (FAILED(hr) || !adp1) fail("attach EnumAdapters1", FAILED(hr) ? hr : E_FAIL);
        void *aqi = adp1->lpVtbl ? (void *)(uintptr_t)adp1->lpVtbl->QueryInterface : NULL;
        printf("attach adapter: QI %p == %p\n", aqi, qi_exp);
        if (!aqi || aqi != qi_exp) fail("attach adapter route", E_FAIL);
        adp_arg = (IDXGIAdapter *)adp1;
        drv = D3D_DRIVER_TYPE_UNKNOWN;
    }

    int w64_probe = native || mixed || adp;
    for (int i = 1; i <= 2; i++) {
        HRESULT want_hr = draw ? (w64_probe ? S_FALSE : S_OK) : DXGI_ERROR_UNSUPPORTED;
        D3D_FEATURE_LEVEL want_fl = draw ? fl : (w64_probe ? (D3D_FEATURE_LEVEL)0 : sent);
        got = sent;
        hr = create(adp_arg, drv, NULL, 0, &fl, 1, D3D11_SDK_VERSION, NULL, &got, NULL);
        printf("attach validate %d: hr %#lx (want %#lx) level %#x (want %#x)\n",
               i, (unsigned long)hr, (unsigned long)want_hr, (unsigned)got, (unsigned)want_fl);
        if (hr != want_hr || got != want_fl) fail("attach validate", hr);
    }
    if (!draw) {
        static uintptr_t dg, cg;
        HRESULT want_hr = adp ? E_INVALIDARG : DXGI_ERROR_UNSUPPORTED;
        dev = (ID3D11Device *)(void *)&dg; ctx = (ID3D11DeviceContext *)(void *)&cg; got = sent;
        hr = create(adp_arg, drv, NULL, 0, &fl, 1, D3D11_SDK_VERSION, &dev, &got, &ctx);
        printf("attach refuse: hr %#lx dev %p ctx %p level %#x\n", (unsigned long)hr, (void *)dev, (void *)ctx, (unsigned)got);
        int fl_ok = adp || (native ? (got == sent || got == (D3D_FEATURE_LEVEL)0) : got == sent);
        if (hr != want_hr || dev || ctx || !fl_ok) fail("attach refuse", hr);
        if (adp1) IDXGIAdapter1_Release(adp1);
        if (fac) IDXGIFactory1_Release(fac);
        printf("FIXEDFRAMES ATTACH %s %s PASS\n", act, rt);
        fflush(stdout);
        exit(0);
    }
    dev = NULL; ctx = NULL; got = sent;
    hr = create(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, &fl, 1, D3D11_SDK_VERSION, &dev, &got, &ctx);
    if (hr != S_OK || !dev || !ctx || got != fl) {
        printf("attach create: hr %#lx dev %p ctx %p level %#x\n", (unsigned long)hr, (void *)dev, (void *)ctx, (unsigned)got);
        fail("attach create", hr);
    }
    if (!x64) {
        void *qi = dev->lpVtbl ? (void *)(uintptr_t)dev->lpVtbl->QueryInterface : NULL;
        printf("attach route %s: dev QI %p %s %p\n", rt, qi, native ? "==" : "!=", qi_exp);
        if (!qi || (native ? qi != qi_exp : qi == qi_exp)) fail("attach route", E_FAIL);
    }
    printf("fixedframes attach: %s %s level %#x\n", act, rt, (unsigned)got);
}

int main(int argc, char **argv)
{
    int attach = argc > 1 && !strcmp(argv[1], "--attach");
    unsigned frames = !attach && argc > 1 ? (unsigned)atoi(argv[1]) : 120, ok_a = 0, ok_i = 0, ok_n = 0, dumped = 0;
    const char *out = !attach && argc > 2 ? argv[2] : NULL;
    int all = !attach && argc > 3 && !strcmp(argv[3], "all");
    D3D_FEATURE_LEVEL fl = D3D_FEATURE_LEVEL_11_0, got = 0;
    static const uint16_t idx[9] = {9, 9, 9, 0, 1, 2, 2, 1, 3};
    static const uint32_t corners[16] = {77, 77, 77, 77, 0, 1, 2, 3, 0, 1, 2, 2, 1, 3, 77, 77};
    static uint32_t insts[5 + MAXP];
    static const D3D11_INPUT_ELEMENT_DESC layout[2] = {
        {"CORNER", 0, DXGI_FORMAT_R32_UINT, 0, 0, D3D11_INPUT_PER_VERTEX_DATA, 0},
        {"INST", 0, DXGI_FORMAT_R32_UINT, 1, 0, D3D11_INPUT_PER_INSTANCE_DATA, 1},
    };
    ID3D11InputLayout *il;
    static uint8_t gpu[4 * W * H], cpu[4 * W * H];
    ID3D11ComputeShader *cs_spawn, *cs_args, *cs_consume;
    ID3D11VertexShader *vs_particle, *vs_grid;
    ID3D11PixelShader *ps;
    ID3D11RasterizerState *rs;
    D3D11_RASTERIZER_DESC rd = {D3D11_FILL_SOLID, D3D11_CULL_NONE, FALSE, 0, 0.0f, 0.0f, TRUE, FALSE, FALSE, FALSE};
    D3D11_TEXTURE2D_DESC td = {W, H, 1, 1, DXGI_FORMAT_R8G8B8A8_UNORM, {1, 0}, D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET, 0, 0};
    D3D11_VIEWPORT vp = {0.0f, 0.0f, (float)W, (float)H, 0.0f, 1.0f};
    ID3D11Texture2D *rt, *rt_read;
    ID3D11RenderTargetView *rtv;
    HRESULT hr;

    if (frames < 1 || frames > 100000) frames = 120;
    if (out) CreateDirectoryA(out, NULL);
    if (attach) attach_create(argc, argv);
    else {
        hr = D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, &fl, 1, D3D11_SDK_VERSION, &dev, &got, &ctx);
        if (FAILED(hr)) fail("D3D11CreateDevice", hr);
    }
#define SH(kind, name, var) do { hr = ID3D11Device_Create##kind##Shader(dev, name, sizeof(name), NULL, &var); if (FAILED(hr)) fail("Create" #kind "Shader " #name, hr); } while (0)
    SH(Vertex, ff_vs_grid, vs_grid);
    SH(Pixel, ff_ps_color, ps);
    ID3D11Buffer *cb = buffer(16, D3D11_BIND_CONSTANT_BUFFER, 0, 0, D3D11_USAGE_DEFAULT, 0, NULL);
    for (unsigned i = 0; i < 5 + MAXP; i++) insts[i] = i < 5 ? 77 : i - 5;
    ID3D11Buffer *vbs[2] = {buffer(sizeof(corners), D3D11_BIND_VERTEX_BUFFER, 0, 0, D3D11_USAGE_IMMUTABLE, 0, corners),
                            buffer(sizeof(insts), D3D11_BIND_VERTEX_BUFFER, 0, 0, D3D11_USAGE_IMMUTABLE, 0, insts)};
    UINT vb_strides[2] = {4, 4}, vb_offsets[2] = {0, 0};
    hr = ID3D11Device_CreateTexture2D(dev, &td, NULL, &rt);
    if (FAILED(hr)) fail("CreateTexture2D", hr);
    td.Usage = D3D11_USAGE_STAGING; td.BindFlags = 0; td.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    hr = ID3D11Device_CreateTexture2D(dev, &td, NULL, &rt_read);
    if (FAILED(hr)) fail("CreateTexture2D staging", hr);
    hr = ID3D11Device_CreateRenderTargetView(dev, (ID3D11Resource *)rt, NULL, &rtv);
    if (FAILED(hr)) fail("CreateRenderTargetView", hr);
    hr = ID3D11Device_CreateRasterizerState(dev, &rd, &rs);
    if (FAILED(hr)) fail("CreateRasterizerState", hr);
    hr = ID3D11Device_CreateInputLayout(dev, layout, 2, attach ? ff_vs_grid : ff_vs_particle,
                                        attach ? sizeof(ff_vs_grid) : sizeof(ff_vs_particle), &il);
    if (FAILED(hr)) fail("CreateInputLayout", hr);

    if (attach) {
        for (unsigned f = 0; f < 2; f++) {
            uint32_t c[4] = {f, 0, 0, 0};
            unsigned m, bad;
            int max_i = 0;
            expected(cpu, f, &m);
            ID3D11DeviceContext_UpdateSubresource(ctx, (ID3D11Resource *)cb, 0, NULL, c, 0, 0);
            begin_draw(rtv, rs, &vp, il, vbs, vb_strides, vb_offsets, ps, cb);
            ID3D11DeviceContext_VSSetShader(ctx, vs_grid, NULL, 0);
            ID3D11DeviceContext_DrawInstanced(ctx, 6, m, 8, 5);
            ID3D11DeviceContext_OMSetRenderTargets(ctx, 0, NULL, NULL);
            ID3D11DeviceContext_CopyResource(ctx, (ID3D11Resource *)rt_read, (ID3D11Resource *)rt);
            read_pixels(rt_read, gpu, H / 2, H);
            bad = wrong(gpu, cpu, H / 2, H, &max_i);
            ok_i += bad == 0;
            printf("attach frame %u: m %u wrong %u px (max %d), sum %08x\n",
                   f, m, bad, max_i, (unsigned)fnv(gpu + 4 * W * (H / 2), 4 * W * (H / 2)));
        }
        ID3D11DeviceContext_ClearState(ctx);
        ID3D11DeviceContext_Flush(ctx);
        IUnknown *objs[] = {(IUnknown *)vs_grid, (IUnknown *)ps, (IUnknown *)rtv, (IUnknown *)rs, (IUnknown *)il,
                            (IUnknown *)cb, (IUnknown *)vbs[0], (IUnknown *)vbs[1], (IUnknown *)rt, (IUnknown *)rt_read, (IUnknown *)ctx};
        for (size_t i = 0; i < sizeof(objs) / sizeof(objs[0]); i++) IUnknown_Release(objs[i]);
        ULONG refs = ID3D11Device_Release(dev);
        int rc = refs != 0 ? 2 : (ok_i != 2 ? 1 : 0);
        printf("FIXEDFRAMES release device refs %lu\n", (unsigned long)refs);
        printf("FIXEDFRAMES ATTACH %s %s %s\n", argv[2], argv[3], rc == 0 ? "PASS" : "FAIL");
        fflush(stdout);
        return rc;
    }

    SH(Compute, ff_cs_spawn, cs_spawn);
    SH(Compute, ff_cs_args, cs_args);
    SH(Compute, ff_cs_consume, cs_consume);
    SH(Vertex, ff_vs_particle, vs_particle);
    ID3D11Buffer *a = buffer(4 * MAXP, D3D11_BIND_UNORDERED_ACCESS, D3D11_RESOURCE_MISC_BUFFER_STRUCTURED, 4, D3D11_USAGE_DEFAULT, 0, NULL);
    ID3D11Buffer *b = buffer(4 * MAXP, D3D11_BIND_UNORDERED_ACCESS | D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_BUFFER_STRUCTURED, 4, D3D11_USAGE_DEFAULT, 0, NULL);
    ID3D11Buffer *cnt = buffer(16, D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS, 0, D3D11_USAGE_DEFAULT, 0, NULL);
    ID3D11Buffer *cnt_b = buffer(16, 0, 0, 0, D3D11_USAGE_DEFAULT, 0, NULL);
    ID3D11Buffer *args = buffer(64, D3D11_BIND_UNORDERED_ACCESS, D3D11_RESOURCE_MISC_DRAWINDIRECT_ARGS | D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS, 0, D3D11_USAGE_DEFAULT, 0, NULL);
    ID3D11Buffer *ib = buffer(sizeof(idx), D3D11_BIND_INDEX_BUFFER, 0, 0, D3D11_USAGE_IMMUTABLE, 0, idx);
    ID3D11Buffer *cnt_read = buffer(16, 0, 0, 0, D3D11_USAGE_STAGING, D3D11_CPU_ACCESS_READ, NULL);
    ID3D11Buffer *cnt_b_read = buffer(16, 0, 0, 0, D3D11_USAGE_STAGING, D3D11_CPU_ACCESS_READ, NULL);
    ID3D11UnorderedAccessView *uav_a = uav(a, DXGI_FORMAT_UNKNOWN, MAXP, D3D11_BUFFER_UAV_FLAG_APPEND);
    ID3D11UnorderedAccessView *uav_b = uav(b, DXGI_FORMAT_UNKNOWN, MAXP, D3D11_BUFFER_UAV_FLAG_APPEND);
    ID3D11UnorderedAccessView *uav_args = uav(args, DXGI_FORMAT_R32_TYPELESS, 16, D3D11_BUFFER_UAV_FLAG_RAW);
    ID3D11ShaderResourceView *srv_cnt = srv(cnt, DXGI_FORMAT_R32_TYPELESS, 4, D3D11_BUFFEREX_SRV_FLAG_RAW);
    ID3D11ShaderResourceView *srv_b = srv(b, DXGI_FORMAT_UNKNOWN, MAXP, 0);
    ID3D11UnorderedAccessView *none[2] = {NULL, NULL};
    ID3D11ShaderResourceView *no_srv = NULL;
    printf("fixedframes: feature level %#x, %u frames, %ux%u\n", (unsigned)got, frames, W, H);

    for (unsigned f = 0; f < frames; f++) {
        uint32_t c[4] = {f, 0, 0, 0};
        UINT zero = 0, keep = (UINT)-1, counts[2] = {(UINT)-1, 0};
        ID3D11UnorderedAccessView *ab[2] = {uav_a, uav_b};
        D3D11_MAPPED_SUBRESOURCE mp;
        unsigned m, n = expected(cpu, f, &m), got_n = 0, got_b = 0, left_a = ~0u;
        int max_a = 0, max_i = 0;

        ID3D11DeviceContext_UpdateSubresource(ctx, (ID3D11Resource *)cb, 0, NULL, c, 0, 0);
        ID3D11DeviceContext_CSSetConstantBuffers(ctx, 0, 1, &cb);
        ID3D11DeviceContext_CSSetShader(ctx, cs_spawn, NULL, 0);
        ID3D11DeviceContext_CSSetUnorderedAccessViews(ctx, 0, 1, &uav_a, &zero);
        ID3D11DeviceContext_Dispatch(ctx, 1, 1, 1);
        ID3D11DeviceContext_CopyStructureCount(ctx, cnt, 0, uav_a);
        ID3D11DeviceContext_CSSetShader(ctx, cs_args, NULL, 0);
        ID3D11DeviceContext_CSSetShaderResources(ctx, 0, 1, &srv_cnt);
        ID3D11DeviceContext_CSSetUnorderedAccessViews(ctx, 0, 1, &uav_args, &keep);
        ID3D11DeviceContext_Dispatch(ctx, 1, 1, 1);
        ID3D11DeviceContext_CSSetShader(ctx, cs_consume, NULL, 0);
        ID3D11DeviceContext_CSSetUnorderedAccessViews(ctx, 0, 2, ab, counts);
        ID3D11DeviceContext_DispatchIndirect(ctx, args, 0);
        ID3D11DeviceContext_CSSetUnorderedAccessViews(ctx, 0, 2, none, NULL);
        ID3D11DeviceContext_CSSetShaderResources(ctx, 0, 1, &no_srv);
        ID3D11DeviceContext_CopyStructureCount(ctx, cnt_b, 0, uav_b);
        ID3D11DeviceContext_CopyStructureCount(ctx, cnt_b, 4, uav_a);

        begin_draw(rtv, rs, &vp, il, vbs, vb_strides, vb_offsets, ps, cb);
        ID3D11DeviceContext_VSSetShader(ctx, vs_particle, NULL, 0);
        ID3D11DeviceContext_VSSetShaderResources(ctx, 0, 1, &srv_b);
        ID3D11DeviceContext_DrawInstancedIndirect(ctx, args, 16);
        ID3D11DeviceContext_VSSetShaderResources(ctx, 0, 1, &no_srv);
        ID3D11DeviceContext_VSSetShader(ctx, vs_grid, NULL, 0);
        ID3D11DeviceContext_IASetIndexBuffer(ctx, ib, DXGI_FORMAT_R16_UINT, 0);
        ID3D11DeviceContext_DrawIndexedInstancedIndirect(ctx, args, 32);
        ID3D11DeviceContext_OMSetRenderTargets(ctx, 0, NULL, NULL);

        ID3D11DeviceContext_CopyResource(ctx, (ID3D11Resource *)rt_read, (ID3D11Resource *)rt);
        ID3D11DeviceContext_CopyResource(ctx, (ID3D11Resource *)cnt_read, (ID3D11Resource *)cnt);
        ID3D11DeviceContext_CopyResource(ctx, (ID3D11Resource *)cnt_b_read, (ID3D11Resource *)cnt_b);
        read_pixels(rt_read, gpu, 0, H);
        if (SUCCEEDED(ID3D11DeviceContext_Map(ctx, (ID3D11Resource *)cnt_read, 0, D3D11_MAP_READ, 0, &mp))) {
            got_n = *(const uint32_t *)mp.pData;
            ID3D11DeviceContext_Unmap(ctx, (ID3D11Resource *)cnt_read, 0);
        }
        if (SUCCEEDED(ID3D11DeviceContext_Map(ctx, (ID3D11Resource *)cnt_b_read, 0, D3D11_MAP_READ, 0, &mp))) {
            got_b = ((const uint32_t *)mp.pData)[0];
            left_a = ((const uint32_t *)mp.pData)[1];
            ID3D11DeviceContext_Unmap(ctx, (ID3D11Resource *)cnt_b_read, 0);
        }
        unsigned bad_a = wrong(gpu, cpu, 0, H / 2, &max_a), bad_i = wrong(gpu, cpu, H / 2, H, &max_i);
        int counts_ok = got_n == n && got_b == n && left_a == 0;
        ok_a += bad_a == 0;
        ok_i += bad_i == 0;
        ok_n += counts_ok;
        printf("frame %u: appcons n %u/%u B %u A left %u wrong %u px (max %d), indirect m %u wrong %u px (max %d), sum %08x\n",
               f, got_n, n, got_b, left_a, bad_a, max_a, m, bad_i, max_i, (unsigned)fnv(gpu, sizeof(gpu)));
        if (out && (all || f == 0 || f + 1 == frames || ((bad_a || bad_i) && dumped < 8))) {
            write_bmp(out, f, gpu);
            dumped += (bad_a || bad_i);
        }
    }
    printf("FIXEDFRAMES appcons %s %u/%u frames exact, counts right %u/%u\n", ok_a == frames && ok_n == frames ? "PASS" : "FAIL",
           ok_a, frames, ok_n, frames);
    printf("FIXEDFRAMES indirect %s %u/%u frames exact\n", ok_i == frames ? "PASS" : "FAIL", ok_i, frames);
    printf("FIXEDFRAMES %s\n", ok_a == frames && ok_n == frames && ok_i == frames ? "PASS" : "FAIL");
    fflush(stdout);

    ID3D11DeviceContext_ClearState(ctx);
    ID3D11DeviceContext_Flush(ctx);
    IUnknown *objs[] = {(IUnknown *)cs_spawn, (IUnknown *)cs_args, (IUnknown *)cs_consume, (IUnknown *)vs_particle,
                        (IUnknown *)vs_grid, (IUnknown *)ps, (IUnknown *)uav_a, (IUnknown *)uav_b, (IUnknown *)uav_args,
                        (IUnknown *)srv_cnt, (IUnknown *)srv_b, (IUnknown *)rtv, (IUnknown *)rs, (IUnknown *)il, (IUnknown *)cb,
                        (IUnknown *)a, (IUnknown *)b, (IUnknown *)cnt, (IUnknown *)cnt_b, (IUnknown *)args, (IUnknown *)ib, (IUnknown *)vbs[0], (IUnknown *)vbs[1],
                        (IUnknown *)cnt_read, (IUnknown *)cnt_b_read, (IUnknown *)rt, (IUnknown *)rt_read, (IUnknown *)ctx};
    for (size_t i = 0; i < sizeof(objs) / sizeof(objs[0]); i++) IUnknown_Release(objs[i]);
    printf("FIXEDFRAMES release device refs %lu\n", (unsigned long)ID3D11Device_Release(dev));
    fflush(stdout);
    return ok_a == frames && ok_n == frames && ok_i == frames ? 0 : 1;
}
