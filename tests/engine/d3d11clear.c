/* d3d11clear: pixel-checking probe of bound-render-target clear ordering in Direct3D 11.
 *
 * On a 64x64 DEFAULT R8G8B8A8_UNORM render target bound with OMSetRenderTargets and cleared
 * magenta, checks without any draw:
 *   1. UpdateSubresource whole (green)
 *   2. UpdateSubresource 32x32 box at (16,16) (green over magenta)
 *   3. CopyResource (green)
 *   4. CopySubresourceRegion 32x32 to (16,16) (green over magenta)
 *   5. ResolveSubresource from a 4x MSAA texture cleared green (skipped if unsupported)
 *   6. UpdateSubresource whole then a second ClearRenderTargetView magenta (all magenta)
 *   7. UpdateSubresource into another texture while the bound target's clear waits (both right)
 * Every case runs on the immediate context and again on a deferred context.
 *
 * Build:
 *   x86_64-w64-mingw32-gcc -O2 -Wall -static-libgcc -o d3d11clear.exe tests/engine/d3d11clear.c -ld3d11 -ldxguid
 * Exit: 0 pass, 1 fail, 3 no device.
 */
#define COBJMACROS
#include <windows.h>
#include <stdio.h>
#include <string.h>
#include <d3d11.h>

#define DIM 64
#define SUB 32
#define RGBA8(r, g, b, a) \
    ((DWORD)(r) | ((DWORD)(g) << 8) | ((DWORD)(b) << 16) | ((DWORD)(a) << 24))

#define MAGENTA_U32 RGBA8(255, 0, 255, 255)
#define GREEN_U32   RGBA8(0, 255, 0, 255)
#define BLUE_U32    RGBA8(0, 0, 255, 255)
#define BLACK_U32   RGBA8(0, 0, 0, 255)

static const float MAGENTA_F[4] = { 1.0f, 0.0f, 1.0f, 1.0f };
static const float GREEN_F[4]   = { 0.0f, 1.0f, 0.0f, 1.0f };
static const float BLACK_F[4]   = { 0.0f, 0.0f, 0.0f, 1.0f };

static int g_checks = 0;
static int g_fails = 0;
static DWORD g_readbuf[DIM * DIM];
static DWORD g_green64[DIM * DIM];
static DWORD g_green32[SUB * SUB];
static DWORD g_blue64[DIM * DIM];
static DWORD g_black64[DIM * DIM];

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
    printf("FAIL %s: got 0x%08lx want 0x%08lx at (%d,%d) (%d/%d bad)\n",
           tag, (unsigned long)got, (unsigned long)want, x, y, bad, total);
    fflush(stdout);
}

static void skip_case(const char *tag, const char *reason)
{
    printf("SKIP %s: %s\n", tag, reason);
    fflush(stdout);
}

static HRESULT readback(ID3D11DeviceContext *imm, ID3D11Texture2D *staging,
                        ID3D11Texture2D *src, DWORD *dst)
{
    D3D11_MAPPED_SUBRESOURCE map;
    HRESULT hr;
    int y;

    ID3D11DeviceContext_CopyResource(imm, (ID3D11Resource *)staging, (ID3D11Resource *)src);
    memset(&map, 0, sizeof(map));
    hr = ID3D11DeviceContext_Map(imm, (ID3D11Resource *)staging, 0, D3D11_MAP_READ, 0, &map);
    if (FAILED(hr)) return hr;
    for (y = 0; y < DIM; y++) {
        const BYTE *row = (const BYTE *)map.pData + (size_t)y * map.RowPitch;
        memcpy(dst + y * DIM, row, DIM * sizeof(DWORD));
    }
    ID3D11DeviceContext_Unmap(imm, (ID3D11Resource *)staging, 0);
    return S_OK;
}

static void check_solid(const char *tag, const DWORD *buf, DWORD want)
{
    int x, y, bad = 0, fx = 0, fy = 0;
    DWORD fgot = 0;

    for (y = 0; y < DIM; y++) {
        for (x = 0; x < DIM; x++) {
            DWORD got = buf[y * DIM + x];
            if (got != want) {
                if (!bad) { fx = x; fy = y; fgot = got; }
                bad++;
            }
        }
    }
    if (bad) fail_px(tag, fx, fy, fgot, want, bad, DIM * DIM);
    else pass_check();
}

static void check_box(const char *tag, const DWORD *buf, int bx, int by, int bw, int bh,
                      DWORD inside, DWORD outside)
{
    int x, y, bad = 0, fx = 0, fy = 0;
    DWORD fgot = 0, fwant = 0;

    for (y = 0; y < DIM; y++) {
        for (x = 0; x < DIM; x++) {
            int in = x >= bx && x < bx + bw && y >= by && y < by + bh;
            DWORD want = in ? inside : outside;
            DWORD got = buf[y * DIM + x];
            if (got != want) {
                if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                bad++;
            }
        }
    }
    if (bad) fail_px(tag, fx, fy, fgot, fwant, bad, DIM * DIM);
    else pass_check();
}

static int submit_if_deferred(ID3D11DeviceContext *imm, ID3D11DeviceContext *rec, const char *tag)
{
    ID3D11CommandList *cl = NULL;
    HRESULT hr;

    if (rec == imm) return 1;
    hr = ID3D11DeviceContext_FinishCommandList(rec, FALSE, &cl);
    if (FAILED(hr) || !cl) {
        fail_hr(tag, FAILED(hr) ? hr : E_FAIL, S_OK);
        return 0;
    }
    ID3D11DeviceContext_ExecuteCommandList(imm, cl, FALSE);
    ID3D11CommandList_Release(cl);
    return 1;
}

static void reset_targets(ID3D11DeviceContext *imm, ID3D11DeviceContext *rec,
                          ID3D11RenderTargetView *rtv, ID3D11Texture2D *other,
                          ID3D11RenderTargetView *msaa_rtv)
{
    ID3D11DeviceContext_OMSetRenderTargets(imm, 0, NULL, NULL);
    ID3D11DeviceContext_ClearRenderTargetView(imm, rtv, BLACK_F);
    if (other) {
        ID3D11DeviceContext_UpdateSubresource(imm, (ID3D11Resource *)other, 0, NULL,
                                              g_black64, DIM * sizeof(DWORD),
                                              DIM * DIM * sizeof(DWORD));
    }
    if (msaa_rtv) ID3D11DeviceContext_ClearRenderTargetView(imm, msaa_rtv, BLACK_F);
    if (rec != imm) ID3D11DeviceContext_ClearState(rec);
}

typedef struct SuiteRes {
    ID3D11Texture2D *rt;
    ID3D11RenderTargetView *rtv;
    ID3D11Texture2D *staging;
    ID3D11Texture2D *src_green;
    ID3D11Texture2D *other;
    ID3D11Texture2D *msaa;
    ID3D11RenderTargetView *msaa_rtv;
} SuiteRes;

static void run_suite(ID3D11DeviceContext *imm, ID3D11DeviceContext *rec,
                      const SuiteRes *res, const char *mode)
{
    char tag[80];
    HRESULT hr;

    /* 1. UpdateSubresource whole */
    snprintf(tag, sizeof(tag), "%s_update_whole", mode);
    reset_targets(imm, rec, res->rtv, NULL, NULL);
    ID3D11DeviceContext_OMSetRenderTargets(rec, 1, &res->rtv, NULL);
    ID3D11DeviceContext_ClearRenderTargetView(rec, res->rtv, MAGENTA_F);
    ID3D11DeviceContext_UpdateSubresource(rec, (ID3D11Resource *)res->rt, 0, NULL,
                                          g_green64, DIM * sizeof(DWORD),
                                          DIM * DIM * sizeof(DWORD));
    if (submit_if_deferred(imm, rec, tag)) {
        hr = readback(imm, res->staging, res->rt, g_readbuf);
        if (FAILED(hr)) fail_hr(tag, hr, S_OK);
        else check_solid(tag, g_readbuf, GREEN_U32);
    }

    /* 2. UpdateSubresource 32x32 box at (16,16) */
    {
        D3D11_BOX box = { 16, 16, 0, 48, 48, 1 };
        snprintf(tag, sizeof(tag), "%s_update_box", mode);
        reset_targets(imm, rec, res->rtv, NULL, NULL);
        ID3D11DeviceContext_OMSetRenderTargets(rec, 1, &res->rtv, NULL);
        ID3D11DeviceContext_ClearRenderTargetView(rec, res->rtv, MAGENTA_F);
        ID3D11DeviceContext_UpdateSubresource(rec, (ID3D11Resource *)res->rt, 0, &box,
                                              g_green32, SUB * sizeof(DWORD),
                                              SUB * SUB * sizeof(DWORD));
        if (submit_if_deferred(imm, rec, tag)) {
            hr = readback(imm, res->staging, res->rt, g_readbuf);
            if (FAILED(hr)) fail_hr(tag, hr, S_OK);
            else check_box(tag, g_readbuf, 16, 16, SUB, SUB, GREEN_U32, MAGENTA_U32);
        }
    }

    /* 3. CopyResource */
    snprintf(tag, sizeof(tag), "%s_copy_resource", mode);
    reset_targets(imm, rec, res->rtv, NULL, NULL);
    ID3D11DeviceContext_OMSetRenderTargets(rec, 1, &res->rtv, NULL);
    ID3D11DeviceContext_ClearRenderTargetView(rec, res->rtv, MAGENTA_F);
    ID3D11DeviceContext_CopyResource(rec, (ID3D11Resource *)res->rt,
                                     (ID3D11Resource *)res->src_green);
    if (submit_if_deferred(imm, rec, tag)) {
        hr = readback(imm, res->staging, res->rt, g_readbuf);
        if (FAILED(hr)) fail_hr(tag, hr, S_OK);
        else check_solid(tag, g_readbuf, GREEN_U32);
    }

    /* 4. CopySubresourceRegion to (16,16) */
    {
        D3D11_BOX box = { 0, 0, 0, SUB, SUB, 1 };
        snprintf(tag, sizeof(tag), "%s_copy_subresource_region", mode);
        reset_targets(imm, rec, res->rtv, NULL, NULL);
        ID3D11DeviceContext_OMSetRenderTargets(rec, 1, &res->rtv, NULL);
        ID3D11DeviceContext_ClearRenderTargetView(rec, res->rtv, MAGENTA_F);
        ID3D11DeviceContext_CopySubresourceRegion(rec, (ID3D11Resource *)res->rt, 0, 16, 16, 0,
                                                  (ID3D11Resource *)res->src_green, 0, &box);
        if (submit_if_deferred(imm, rec, tag)) {
            hr = readback(imm, res->staging, res->rt, g_readbuf);
            if (FAILED(hr)) fail_hr(tag, hr, S_OK);
            else check_box(tag, g_readbuf, 16, 16, SUB, SUB, GREEN_U32, MAGENTA_U32);
        }
    }

    /* 5. ResolveSubresource from 4x MSAA cleared green */
    snprintf(tag, sizeof(tag), "%s_resolve_subresource", mode);
    if (!res->msaa || !res->msaa_rtv) {
        skip_case(tag, "4x MSAA unsupported");
    } else {
        reset_targets(imm, rec, res->rtv, NULL, res->msaa_rtv);
        ID3D11DeviceContext_ClearRenderTargetView(rec, res->msaa_rtv, GREEN_F);
        ID3D11DeviceContext_OMSetRenderTargets(rec, 1, &res->rtv, NULL);
        ID3D11DeviceContext_ClearRenderTargetView(rec, res->rtv, MAGENTA_F);
        ID3D11DeviceContext_ResolveSubresource(rec, (ID3D11Resource *)res->rt, 0,
                                               (ID3D11Resource *)res->msaa, 0,
                                               DXGI_FORMAT_R8G8B8A8_UNORM);
        if (submit_if_deferred(imm, rec, tag)) {
            hr = readback(imm, res->staging, res->rt, g_readbuf);
            if (FAILED(hr)) fail_hr(tag, hr, S_OK);
            else check_solid(tag, g_readbuf, GREEN_U32);
        }
    }

    /* 6. Second clear after UpdateSubresource (all magenta) */
    snprintf(tag, sizeof(tag), "%s_update_then_clear", mode);
    reset_targets(imm, rec, res->rtv, NULL, NULL);
    ID3D11DeviceContext_OMSetRenderTargets(rec, 1, &res->rtv, NULL);
    ID3D11DeviceContext_ClearRenderTargetView(rec, res->rtv, MAGENTA_F);
    ID3D11DeviceContext_UpdateSubresource(rec, (ID3D11Resource *)res->rt, 0, NULL,
                                          g_green64, DIM * sizeof(DWORD),
                                          DIM * DIM * sizeof(DWORD));
    ID3D11DeviceContext_ClearRenderTargetView(rec, res->rtv, MAGENTA_F);
    if (submit_if_deferred(imm, rec, tag)) {
        hr = readback(imm, res->staging, res->rt, g_readbuf);
        if (FAILED(hr)) fail_hr(tag, hr, S_OK);
        else check_solid(tag, g_readbuf, MAGENTA_U32);
    }

    /* 7. UpdateSubresource into another texture while the clear waits */
    snprintf(tag, sizeof(tag), "%s_other_tex", mode);
    reset_targets(imm, rec, res->rtv, res->other, NULL);
    ID3D11DeviceContext_OMSetRenderTargets(rec, 1, &res->rtv, NULL);
    ID3D11DeviceContext_ClearRenderTargetView(rec, res->rtv, MAGENTA_F);
    ID3D11DeviceContext_UpdateSubresource(rec, (ID3D11Resource *)res->other, 0, NULL,
                                          g_blue64, DIM * sizeof(DWORD),
                                          DIM * DIM * sizeof(DWORD));
    if (submit_if_deferred(imm, rec, tag)) {
        char tag_rt[80], tag_other[80];
        snprintf(tag_rt, sizeof(tag_rt), "%s_other_tex_rt", mode);
        snprintf(tag_other, sizeof(tag_other), "%s_other_tex_dst", mode);
        hr = readback(imm, res->staging, res->rt, g_readbuf);
        if (FAILED(hr)) fail_hr(tag_rt, hr, S_OK);
        else check_solid(tag_rt, g_readbuf, MAGENTA_U32);

        hr = readback(imm, res->staging, res->other, g_readbuf);
        if (FAILED(hr)) fail_hr(tag_other, hr, S_OK);
        else check_solid(tag_other, g_readbuf, BLUE_U32);
    }
}

int main(void)
{
    static const D3D_FEATURE_LEVEL levels[] = {
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    };
    ID3D11Device *dev = NULL;
    ID3D11DeviceContext *imm = NULL, *def = NULL;
    D3D_FEATURE_LEVEL fl = 0;
    D3D11_TEXTURE2D_DESC td;
    D3D11_SUBRESOURCE_DATA init;
    SuiteRes res;
    UINT msaa_q = 0;
    HRESULT hr;
    int i;

    for (i = 0; i < DIM * DIM; i++) {
        g_green64[i] = GREEN_U32;
        g_blue64[i] = BLUE_U32;
        g_black64[i] = BLACK_U32;
    }
    for (i = 0; i < SUB * SUB; i++) g_green32[i] = GREEN_U32;

    hr = D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0,
                           levels, (UINT)(sizeof(levels) / sizeof(levels[0])),
                           D3D11_SDK_VERSION, &dev, &fl, &imm);
    if (FAILED(hr) || !dev || !imm) {
        if (imm) ID3D11DeviceContext_Release(imm);
        if (dev) ID3D11Device_Release(dev);
        return 3;
    }

    printf("D3D11: %s\n", GetModuleHandleA("vmmate_d3d.dll") ? "vmmate" : "other");
    memset(&res, 0, sizeof(res));

    memset(&td, 0, sizeof(td));
    td.Width = DIM;
    td.Height = DIM;
    td.MipLevels = 1;
    td.ArraySize = 1;
    td.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    td.SampleDesc.Count = 1;
    td.Usage = D3D11_USAGE_DEFAULT;
    td.BindFlags = D3D11_BIND_RENDER_TARGET;
    hr = ID3D11Device_CreateTexture2D(dev, &td, NULL, &res.rt);
    if (FAILED(hr)) { fail_hr("setup_create_rt", hr, S_OK); goto cleanup; }

    hr = ID3D11Device_CreateRenderTargetView(dev, (ID3D11Resource *)res.rt, NULL, &res.rtv);
    if (FAILED(hr)) { fail_hr("setup_create_rtv", hr, S_OK); goto cleanup; }

    td.Usage = D3D11_USAGE_STAGING;
    td.BindFlags = 0;
    td.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    hr = ID3D11Device_CreateTexture2D(dev, &td, NULL, &res.staging);
    if (FAILED(hr)) { fail_hr("setup_create_staging", hr, S_OK); goto cleanup; }

    td.Usage = D3D11_USAGE_DEFAULT;
    td.BindFlags = 0;
    td.CPUAccessFlags = 0;
    memset(&init, 0, sizeof(init));
    init.pSysMem = g_green64;
    init.SysMemPitch = DIM * sizeof(DWORD);
    init.SysMemSlicePitch = DIM * DIM * sizeof(DWORD);
    hr = ID3D11Device_CreateTexture2D(dev, &td, &init, &res.src_green);
    if (FAILED(hr)) { fail_hr("setup_create_src_green", hr, S_OK); goto cleanup; }

    hr = ID3D11Device_CreateTexture2D(dev, &td, NULL, &res.other);
    if (FAILED(hr)) { fail_hr("setup_create_other", hr, S_OK); goto cleanup; }

    hr = ID3D11Device_CheckMultisampleQualityLevels(dev, DXGI_FORMAT_R8G8B8A8_UNORM, 4, &msaa_q);
    if (SUCCEEDED(hr) && msaa_q > 0) {
        td.SampleDesc.Count = 4;
        td.BindFlags = D3D11_BIND_RENDER_TARGET;
        hr = ID3D11Device_CreateTexture2D(dev, &td, NULL, &res.msaa);
        if (FAILED(hr)) {
            fail_hr("setup_create_msaa", hr, S_OK);
        } else {
            hr = ID3D11Device_CreateRenderTargetView(dev, (ID3D11Resource *)res.msaa, NULL,
                                                     &res.msaa_rtv);
            if (FAILED(hr)) {
                fail_hr("setup_create_msaa_rtv", hr, S_OK);
                ID3D11Texture2D_Release(res.msaa);
                res.msaa = NULL;
            }
        }
    }

    run_suite(imm, imm, &res, "imm");

    hr = ID3D11Device_CreateDeferredContext(dev, 0, &def);
    if (FAILED(hr) || !def) {
        fail_hr("setup_create_deferred", FAILED(hr) ? hr : E_FAIL, S_OK);
    } else {
        run_suite(imm, def, &res, "def");
    }

cleanup:
    if (def) ID3D11DeviceContext_Release(def);
    if (res.msaa_rtv) ID3D11RenderTargetView_Release(res.msaa_rtv);
    if (res.msaa) ID3D11Texture2D_Release(res.msaa);
    if (res.other) ID3D11Texture2D_Release(res.other);
    if (res.src_green) ID3D11Texture2D_Release(res.src_green);
    if (res.staging) ID3D11Texture2D_Release(res.staging);
    if (res.rtv) ID3D11RenderTargetView_Release(res.rtv);
    if (res.rt) ID3D11Texture2D_Release(res.rt);
    ID3D11DeviceContext_Release(imm);
    ID3D11Device_Release(dev);

    printf("d3d11clear: %d checks, %d failed\n", g_checks, g_fails);
    fflush(stdout);
    return g_fails == 0 ? 0 : 1;
}
