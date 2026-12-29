/* d3d11deferred: pixel-checking probe of Direct3D 11 deferred contexts and command lists.
 *
 * Build:
 *   i686-w64-mingw32-gcc -O2 -Wall -static-libgcc -o d3d11deferred.exe tests/engine/d3d11deferred.c -ld3d11 -ldxguid
 * Exit: 0 pass, 1 fail, 3 no device.
 */
#define COBJMACROS
#include <windows.h>
#include <stdio.h>
#include <string.h>
#include <d3d11.h>
#include <d3dcompiler.h>

#define DIM 64
#define NUM_THREADS 4
#define NUM_ITERS 50
#define THREAD_WAIT_MS 30000

#define RGBA8(r, g, b, a) \
    ((DWORD)(r) | ((DWORD)(g) << 8) | ((DWORD)(b) << 16) | ((DWORD)(a) << 24))

#define RED_U32    RGBA8(255, 0, 0, 255)
#define GREEN_U32  RGBA8(0, 255, 0, 255)
#define BLUE_U32   RGBA8(0, 0, 255, 255)
#define YELLOW_U32 RGBA8(255, 255, 0, 255)

static const float BLACK_F[4]   = { 0.0f, 0.0f, 0.0f, 1.0f };
static const float RED_F[4]     = { 1.0f, 0.0f, 0.0f, 1.0f };
static const float GREEN_F[4]   = { 0.0f, 1.0f, 0.0f, 1.0f };
static const float BLUE_F[4]    = { 0.0f, 0.0f, 1.0f, 1.0f };
static const float YELLOW_F[4]  = { 1.0f, 1.0f, 0.0f, 1.0f };
static const float MAGENTA_F[4] = { 1.0f, 0.0f, 1.0f, 1.0f };

static const D3D11_VIEWPORT VP_FULL = { 0.0f, 0.0f, (float)DIM, (float)DIM, 0.0f, 1.0f };

static const char g_hlsl[] =
    "cbuffer CB : register(b0) { float4 color; };\n"
    "float4 vs_main(float2 pos : POSITION) : SV_Position {\n"
    "    return float4(pos, 0.0, 1.0);\n"
    "}\n"
    "float4 ps_main() : SV_Target {\n"
    "    return color;\n"
    "}\n";

static int g_checks = 0;
static int g_fails = 0;
static DWORD g_readbuf[DIM * DIM];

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

static void fail_msg(const char *tag, const char *msg)
{
    g_checks++;
    g_fails++;
    printf("FAIL %s: %s\n", tag, msg);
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

static void fill_quad_verts(float *v, float x0, float y0, float x1, float y1)
{
    v[0]  = x0; v[1]  = y1;
    v[2]  = x1; v[3]  = y1;
    v[4]  = x0; v[5]  = y0;
    v[6]  = x1; v[7]  = y1;
    v[8]  = x1; v[9]  = y0;
    v[10] = x0; v[11] = y0;
}

static DWORD thread_color_u32(int tid, int it)
{
    BYTE r = (BYTE)(32 + tid * 60);
    BYTE g = (BYTE)(20 + it * 4);
    BYTE b = (BYTE)(220 - tid * 32 - it * 2);
    return RGBA8(r, g, b, 255);
}

static void u32_to_float4(DWORD c, float out[4])
{
    out[0] = (float)(c & 0xff) / 255.0f;
    out[1] = (float)((c >> 8) & 0xff) / 255.0f;
    out[2] = (float)((c >> 16) & 0xff) / 255.0f;
    out[3] = (float)((c >> 24) & 0xff) / 255.0f;
}

static HRESULT create_rt(ID3D11Device *dev, ID3D11Texture2D **tex, ID3D11RenderTargetView **rtv)
{
    D3D11_TEXTURE2D_DESC td;
    HRESULT hr;

    *tex = NULL;
    *rtv = NULL;
    memset(&td, 0, sizeof(td));
    td.Width = DIM;
    td.Height = DIM;
    td.MipLevels = 1;
    td.ArraySize = 1;
    td.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    td.SampleDesc.Count = 1;
    td.Usage = D3D11_USAGE_DEFAULT;
    td.BindFlags = D3D11_BIND_RENDER_TARGET;
    hr = ID3D11Device_CreateTexture2D(dev, &td, NULL, tex);
    if (FAILED(hr)) return hr;
    hr = ID3D11Device_CreateRenderTargetView(dev, (ID3D11Resource *)*tex, NULL, rtv);
    if (FAILED(hr)) {
        ID3D11Texture2D_Release(*tex);
        *tex = NULL;
        return hr;
    }
    return S_OK;
}

static HRESULT create_staging(ID3D11Device *dev, ID3D11Texture2D **tex)
{
    D3D11_TEXTURE2D_DESC td;

    memset(&td, 0, sizeof(td));
    td.Width = DIM;
    td.Height = DIM;
    td.MipLevels = 1;
    td.ArraySize = 1;
    td.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    td.SampleDesc.Count = 1;
    td.Usage = D3D11_USAGE_STAGING;
    td.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    return ID3D11Device_CreateTexture2D(dev, &td, NULL, tex);
}

static HRESULT create_dyn_tex(ID3D11Device *dev, ID3D11Texture2D **tex)
{
    D3D11_TEXTURE2D_DESC td;

    memset(&td, 0, sizeof(td));
    td.Width = DIM;
    td.Height = DIM;
    td.MipLevels = 1;
    td.ArraySize = 1;
    td.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    td.SampleDesc.Count = 1;
    td.Usage = D3D11_USAGE_DYNAMIC;
    td.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    td.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
    return ID3D11Device_CreateTexture2D(dev, &td, NULL, tex);
}

static HRESULT create_vb(ID3D11Device *dev, const void *data, UINT byte_width, int dynamic,
                         ID3D11Buffer **buf)
{
    D3D11_BUFFER_DESC bd;
    D3D11_SUBRESOURCE_DATA init;

    memset(&bd, 0, sizeof(bd));
    bd.ByteWidth = byte_width;
    bd.Usage = dynamic ? D3D11_USAGE_DYNAMIC : D3D11_USAGE_DEFAULT;
    bd.BindFlags = D3D11_BIND_VERTEX_BUFFER;
    bd.CPUAccessFlags = dynamic ? D3D11_CPU_ACCESS_WRITE : 0;
    if (data) {
        memset(&init, 0, sizeof(init));
        init.pSysMem = data;
        return ID3D11Device_CreateBuffer(dev, &bd, &init, buf);
    }
    return ID3D11Device_CreateBuffer(dev, &bd, NULL, buf);
}

static HRESULT create_cb(ID3D11Device *dev, const float rgba[4], ID3D11Buffer **buf)
{
    D3D11_BUFFER_DESC bd;
    D3D11_SUBRESOURCE_DATA init;

    memset(&bd, 0, sizeof(bd));
    bd.ByteWidth = 16;
    bd.Usage = D3D11_USAGE_DYNAMIC;
    bd.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    bd.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
    if (rgba) {
        memset(&init, 0, sizeof(init));
        init.pSysMem = rgba;
        return ID3D11Device_CreateBuffer(dev, &bd, &init, buf);
    }
    return ID3D11Device_CreateBuffer(dev, &bd, NULL, buf);
}

static HRESULT set_cb_color(ID3D11DeviceContext *ctx, ID3D11Buffer *cb, const float rgba[4])
{
    D3D11_MAPPED_SUBRESOURCE map;
    HRESULT hr;

    memset(&map, 0, sizeof(map));
    hr = ID3D11DeviceContext_Map(ctx, (ID3D11Resource *)cb, 0, D3D11_MAP_WRITE_DISCARD, 0, &map);
    if (FAILED(hr)) return hr;
    memcpy(map.pData, rgba, 16);
    ID3D11DeviceContext_Unmap(ctx, (ID3D11Resource *)cb, 0);
    return S_OK;
}

static void bind_draw_state(ID3D11DeviceContext *ctx, ID3D11RenderTargetView *rtv,
                            const D3D11_VIEWPORT *vp, ID3D11InputLayout *il, ID3D11Buffer *vb,
                            ID3D11VertexShader *vs, ID3D11PixelShader *ps, ID3D11Buffer *cb)
{
    UINT stride = 2 * sizeof(float);
    UINT offset = 0;

    ID3D11DeviceContext_OMSetRenderTargets(ctx, 1, &rtv, NULL);
    ID3D11DeviceContext_RSSetViewports(ctx, 1, vp);
    ID3D11DeviceContext_IASetInputLayout(ctx, il);
    ID3D11DeviceContext_IASetVertexBuffers(ctx, 0, 1, &vb, &stride, &offset);
    ID3D11DeviceContext_IASetPrimitiveTopology(ctx, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    ID3D11DeviceContext_VSSetShader(ctx, vs, NULL, 0);
    ID3D11DeviceContext_PSSetShader(ctx, ps, NULL, 0);
    ID3D11DeviceContext_PSSetConstantBuffers(ctx, 0, 1, &cb);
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

static void check_halves(const char *tag, const DWORD *buf, DWORD left_c, DWORD right_c)
{
    int x, y, bad = 0, fx = 0, fy = 0;
    DWORD fgot = 0, fwant = 0;

    for (y = 0; y < DIM; y++) {
        for (x = 0; x < DIM; x++) {
            DWORD want = x < DIM / 2 ? left_c : right_c;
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

typedef struct Env {
    ID3D11Device *dev;
    ID3D11DeviceContext *imm;
    ID3D11Texture2D *rt;
    ID3D11RenderTargetView *rtv;
    ID3D11Texture2D *staging;
    ID3D11Buffer *vb_full;
    ID3D11Buffer *vb_halves;
    ID3D11Buffer *cb;
    ID3DBlob *vs_blob;
    ID3DBlob *ps_blob;
    ID3D11VertexShader *vs;
    ID3D11PixelShader *ps;
    ID3D11InputLayout *il;
    int has_shaders;
} Env;

static void case_draw_list(const Env *e)
{
    ID3D11DeviceContext *def = NULL;
    ID3D11CommandList *cl = NULL;
    HRESULT hr;

    if (!e->has_shaders) {
        skip_case("draw_list", "no d3dcompiler_47.dll");
        return;
    }
    ID3D11DeviceContext_ClearRenderTargetView(e->imm, e->rtv, BLACK_F);
    hr = ID3D11Device_CreateDeferredContext(e->dev, 0, &def);
    if (FAILED(hr) || !def) {
        fail_hr("draw_list_create_def", FAILED(hr) ? hr : E_FAIL, S_OK);
        return;
    }
    hr = set_cb_color(def, e->cb, GREEN_F);
    if (FAILED(hr)) { fail_hr("draw_list_map_cb", hr, S_OK); goto cleanup; }
    bind_draw_state(def, e->rtv, &VP_FULL, e->il, e->vb_full, e->vs, e->ps, e->cb);
    ID3D11DeviceContext_Draw(def, 6, 0);
    hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, &cl);
    if (FAILED(hr) || !cl) {
        fail_hr("draw_list_finish", FAILED(hr) ? hr : E_FAIL, S_OK);
        goto cleanup;
    }
    ID3D11DeviceContext_ExecuteCommandList(e->imm, cl, FALSE);
    hr = readback(e->imm, e->staging, e->rt, g_readbuf);
    if (FAILED(hr)) fail_hr("draw_list_readback", hr, S_OK);
    else check_solid("draw_list", g_readbuf, GREEN_U32);

cleanup:
    if (cl) ID3D11CommandList_Release(cl);
    if (def) ID3D11DeviceContext_Release(def);
}

typedef struct Worker {
    int tid;
    const Env *env;
    ID3D11DeviceContext *def;
    ID3D11Texture2D *rt;
    ID3D11RenderTargetView *rtv;
    ID3D11Buffer *cb;
    ID3D11RenderTargetView *shared_rtv;
    HANDLE ev_ready;
    HANDLE ev_taken;
    ID3D11CommandList *slot;
    HRESULT err;
    int timed_out;
    volatile LONG *abort_flag;
} Worker;

static DWORD WINAPI worker_proc(LPVOID arg)
{
    Worker *w = (Worker *)arg;
    const Env *e = w->env;
    D3D11_VIEWPORT vp_col;
    int it;

    vp_col.TopLeftX = (float)(w->tid * (DIM / NUM_THREADS));
    vp_col.TopLeftY = 0.0f;
    vp_col.Width = (float)(DIM / NUM_THREADS);
    vp_col.Height = (float)DIM;
    vp_col.MinDepth = 0.0f;
    vp_col.MaxDepth = 1.0f;

    for (it = 0; it < NUM_ITERS; it++) {
        ID3D11CommandList *cl = NULL;
        float col_f[4];
        HRESULT hr;
        DWORD wr;

        if (InterlockedCompareExchange(w->abort_flag, 0, 0) != 0)
            return 0;

        u32_to_float4(thread_color_u32(w->tid, it), col_f);
        ID3D11DeviceContext_ClearRenderTargetView(w->def, w->rtv, BLACK_F);
        hr = set_cb_color(w->def, w->cb, col_f);
        if (FAILED(hr)) {
            wr = WaitForSingleObject(w->ev_taken, THREAD_WAIT_MS);
            if (wr == WAIT_OBJECT_0) {
                w->err = hr;
                w->slot = NULL;
                SetEvent(w->ev_ready);
            } else {
                w->timed_out = 1;
            }
            return 0;
        }
        bind_draw_state(w->def, w->rtv, &VP_FULL, e->il, e->vb_full, e->vs, e->ps, w->cb);
        ID3D11DeviceContext_Draw(w->def, 6, 0);

        ID3D11DeviceContext_OMSetRenderTargets(w->def, 1, &w->shared_rtv, NULL);
        ID3D11DeviceContext_RSSetViewports(w->def, 1, &vp_col);
        ID3D11DeviceContext_Draw(w->def, 6, 0);

        hr = ID3D11DeviceContext_FinishCommandList(w->def, FALSE, &cl);
        wr = WaitForSingleObject(w->ev_taken, THREAD_WAIT_MS);
        if (wr != WAIT_OBJECT_0 || InterlockedCompareExchange(w->abort_flag, 0, 0) != 0) {
            if (cl) ID3D11CommandList_Release(cl);
            if (wr == WAIT_TIMEOUT) w->timed_out = 1;
            return 0;
        }
        if (FAILED(hr) || !cl) {
            if (cl) ID3D11CommandList_Release(cl);
            w->err = FAILED(hr) ? hr : E_FAIL;
            w->slot = NULL;
            SetEvent(w->ev_ready);
            return 0;
        }
        w->err = S_OK;
        w->slot = cl;
        SetEvent(w->ev_ready);
    }
    return 0;
}

static void case_threads(const Env *e)
{
    Worker workers[NUM_THREADS];
    HANDLE threads[NUM_THREADS];
    int done[NUM_THREADS];
    ID3D11Texture2D *shared_rt = NULL;
    ID3D11RenderTargetView *shared_rtv = NULL;
    volatile LONG abort_flag = 0;
    int t, started = 0, failed = 0, joined = 1;
    HRESULT hr;

    if (!e->has_shaders) {
        skip_case("threads", "no d3dcompiler_47.dll");
        return;
    }

    memset(workers, 0, sizeof(workers));
    memset(threads, 0, sizeof(threads));
    memset(done, 0, sizeof(done));

    hr = create_rt(e->dev, &shared_rt, &shared_rtv);
    if (FAILED(hr)) { fail_hr("threads_create_shared_rt", hr, S_OK); return; }
    ID3D11DeviceContext_ClearRenderTargetView(e->imm, shared_rtv, BLACK_F);

    for (t = 0; t < NUM_THREADS; t++) {
        workers[t].tid = t;
        workers[t].env = e;
        workers[t].shared_rtv = shared_rtv;
        workers[t].abort_flag = &abort_flag;
        hr = ID3D11Device_CreateDeferredContext(e->dev, 0, &workers[t].def);
        if (FAILED(hr) || !workers[t].def) {
            fail_hr("threads_create_def", FAILED(hr) ? hr : E_FAIL, S_OK);
            failed = 1;
            goto cleanup;
        }
        hr = create_rt(e->dev, &workers[t].rt, &workers[t].rtv);
        if (FAILED(hr)) { fail_hr("threads_create_rt", hr, S_OK); failed = 1; goto cleanup; }
        hr = create_cb(e->dev, BLACK_F, &workers[t].cb);
        if (FAILED(hr)) { fail_hr("threads_create_cb", hr, S_OK); failed = 1; goto cleanup; }
        workers[t].ev_ready = CreateEventA(NULL, FALSE, FALSE, NULL);
        workers[t].ev_taken = CreateEventA(NULL, FALSE, TRUE, NULL);
        if (!workers[t].ev_ready || !workers[t].ev_taken) {
            fail_msg("threads_create_event", "CreateEventA failed");
            failed = 1;
            goto cleanup;
        }
    }

    for (t = 0; t < NUM_THREADS; t++) {
        threads[t] = CreateThread(NULL, 0, worker_proc, &workers[t], 0, NULL);
        if (!threads[t]) {
            fail_msg("threads_create_thread", "CreateThread failed");
            InterlockedExchange(&abort_flag, 1);
            failed = 1;
            break;
        }
        started++;
    }

    if (!failed) {
        for (;;) {
            HANDLE waits[NUM_THREADS];
            int map_tid[NUM_THREADS];
            int n_active = 0;
            DWORD wr, idx;

            for (t = 0; t < NUM_THREADS; t++) {
                if (done[t] < NUM_ITERS) {
                    waits[n_active] = workers[t].ev_ready;
                    map_tid[n_active] = t;
                    n_active++;
                }
            }
            if (n_active == 0) break;

            wr = WaitForMultipleObjects((DWORD)n_active, waits, FALSE, THREAD_WAIT_MS);
            idx = wr - WAIT_OBJECT_0;
            if (wr == WAIT_TIMEOUT || idx >= (DWORD)n_active) {
                fail_msg("threads_wait",
                         wr == WAIT_TIMEOUT ? "timed out waiting for worker"
                                            : "WaitForMultipleObjects failed");
                InterlockedExchange(&abort_flag, 1);
                for (t = 0; t < NUM_THREADS; t++) SetEvent(workers[t].ev_taken);
                failed = 1;
                break;
            }
            {
                int tid = map_tid[idx];
                ID3D11CommandList *cl = workers[tid].slot;
                HRESULT werr = workers[tid].err;
                workers[tid].slot = NULL;
                SetEvent(workers[tid].ev_taken);

                if (FAILED(werr) || !cl) {
                    char tag[64];
                    snprintf(tag, sizeof(tag), "threads_worker_%d_iter_%d", tid, done[tid]);
                    fail_hr(tag, FAILED(werr) ? werr : E_FAIL, S_OK);
                    done[tid] = NUM_ITERS;
                    failed = 1;
                } else {
                    ID3D11DeviceContext_ExecuteCommandList(e->imm, cl, FALSE);
                    ID3D11CommandList_Release(cl);
                    done[tid]++;
                }
            }
        }
    }

    if (started > 0) {
        DWORD wr;
        if (failed) {
            InterlockedExchange(&abort_flag, 1);
            for (t = 0; t < started; t++) SetEvent(workers[t].ev_taken);
        }
        wr = WaitForMultipleObjects((DWORD)started, threads, TRUE, THREAD_WAIT_MS);
        if (wr != WAIT_OBJECT_0) {
            fail_msg("threads_join", "timed out joining worker threads");
            failed = 1;
            joined = 0;
        }
    }

    if (joined) {
        for (t = 0; t < started; t++) {
            if (workers[t].timed_out) {
                char tag[64];
                snprintf(tag, sizeof(tag), "threads_worker_%d_timeout", t);
                fail_msg(tag, "worker wait timed out");
                failed = 1;
            }
        }
    }

    if (!failed) {
        for (t = 0; t < NUM_THREADS; t++) {
            char tag[64];
            snprintf(tag, sizeof(tag), "threads_target_%d", t);
            hr = readback(e->imm, e->staging, workers[t].rt, g_readbuf);
            if (FAILED(hr)) fail_hr(tag, hr, S_OK);
            else check_solid(tag, g_readbuf, thread_color_u32(t, NUM_ITERS - 1));
        }

        hr = readback(e->imm, e->staging, shared_rt, g_readbuf);
        if (FAILED(hr)) {
            fail_hr("threads_shared_readback", hr, S_OK);
        } else {
            int x, y, bad = 0, fx = 0, fy = 0;
            DWORD fgot = 0, fwant = 0;
            for (y = 0; y < DIM; y++) {
                for (x = 0; x < DIM; x++) {
                    DWORD want = thread_color_u32(x / (DIM / NUM_THREADS), NUM_ITERS - 1);
                    DWORD got = g_readbuf[y * DIM + x];
                    if (got != want) {
                        if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                        bad++;
                    }
                }
            }
            if (bad) fail_px("threads_shared_columns", fx, fy, fgot, fwant, bad, DIM * DIM);
            else pass_check();
        }
    }

cleanup:
    if (joined) {
        for (t = 0; t < NUM_THREADS; t++) {
            if (workers[t].slot) ID3D11CommandList_Release(workers[t].slot);
            if (threads[t]) CloseHandle(threads[t]);
            if (workers[t].ev_ready) CloseHandle(workers[t].ev_ready);
            if (workers[t].ev_taken) CloseHandle(workers[t].ev_taken);
            if (workers[t].cb) ID3D11Buffer_Release(workers[t].cb);
            if (workers[t].rtv) ID3D11RenderTargetView_Release(workers[t].rtv);
            if (workers[t].rt) ID3D11Texture2D_Release(workers[t].rt);
            if (workers[t].def) ID3D11DeviceContext_Release(workers[t].def);
        }
        if (shared_rtv) ID3D11RenderTargetView_Release(shared_rtv);
        if (shared_rt) ID3D11Texture2D_Release(shared_rt);
    }
}

static void case_execute_restore(const Env *e)
{
    ID3D11DeviceContext *def = NULL;
    ID3D11CommandList *cl = NULL;
    ID3D11Texture2D *rt2 = NULL;
    ID3D11RenderTargetView *rtv2 = NULL;
    ID3D11Buffer *cb2 = NULL;
    ID3D11PixelShader *ps2 = NULL;
    D3D11_VIEWPORT vp_other = { 2.0f, 3.0f, 16.0f, 16.0f, 0.0f, 1.0f };
    ID3D11RenderTargetView *got_rtv = NULL;
    ID3D11DepthStencilView *got_dsv = NULL;
    D3D11_VIEWPORT got_vp;
    UINT nvp;
    D3D11_PRIMITIVE_TOPOLOGY got_topo;
    ID3D11PixelShader *got_ps = NULL;
    UINT nci = 0;
    ID3D11Buffer *got_cb = NULL;
    HRESULT hr;

    hr = create_rt(e->dev, &rt2, &rtv2);
    if (FAILED(hr)) { fail_hr("execute_restore_rt2", hr, S_OK); return; }
    hr = create_cb(e->dev, RED_F, &cb2);
    if (FAILED(hr)) { fail_hr("execute_restore_cb2", hr, S_OK); goto cleanup; }
    if (e->has_shaders) {
        hr = ID3D11Device_CreatePixelShader(e->dev,
                                            ID3D10Blob_GetBufferPointer(e->ps_blob),
                                            ID3D10Blob_GetBufferSize(e->ps_blob),
                                            NULL, &ps2);
        if (FAILED(hr)) { fail_hr("execute_restore_ps2", hr, S_OK); goto cleanup; }
    }
    hr = ID3D11Device_CreateDeferredContext(e->dev, 0, &def);
    if (FAILED(hr) || !def) {
        fail_hr("execute_restore_def", FAILED(hr) ? hr : E_FAIL, S_OK);
        goto cleanup;
    }

    ID3D11DeviceContext_OMSetRenderTargets(def, 1, &rtv2, NULL);
    ID3D11DeviceContext_RSSetViewports(def, 1, &vp_other);
    ID3D11DeviceContext_IASetPrimitiveTopology(def, D3D11_PRIMITIVE_TOPOLOGY_LINELIST);
    if (ps2) ID3D11DeviceContext_PSSetShader(def, ps2, NULL, 0);
    ID3D11DeviceContext_PSSetConstantBuffers(def, 0, 1, &cb2);
    ID3D11DeviceContext_ClearRenderTargetView(def, rtv2, RED_F);
    hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, &cl);
    if (FAILED(hr) || !cl) {
        fail_hr("execute_restore_finish", FAILED(hr) ? hr : E_FAIL, S_OK);
        goto cleanup;
    }

    ID3D11DeviceContext_ClearState(e->imm);
    ID3D11DeviceContext_ClearRenderTargetView(e->imm, e->rtv, BLACK_F);
    hr = set_cb_color(e->imm, e->cb, BLUE_F);
    if (FAILED(hr)) { fail_hr("execute_restore_map_cb", hr, S_OK); goto cleanup; }
    if (e->has_shaders) {
        bind_draw_state(e->imm, e->rtv, &VP_FULL, e->il, e->vb_full, e->vs, e->ps, e->cb);
    } else {
        ID3D11DeviceContext_OMSetRenderTargets(e->imm, 1, &e->rtv, NULL);
        ID3D11DeviceContext_RSSetViewports(e->imm, 1, &VP_FULL);
        ID3D11DeviceContext_IASetPrimitiveTopology(e->imm, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        ID3D11DeviceContext_PSSetConstantBuffers(e->imm, 0, 1, &e->cb);
    }

    ID3D11DeviceContext_ExecuteCommandList(e->imm, cl, TRUE);

    ID3D11DeviceContext_OMGetRenderTargets(e->imm, 1, &got_rtv, &got_dsv);
    if (got_rtv != e->rtv || got_dsv != NULL)
        fail_msg("execute_restore_true_rtv", "OMGetRenderTargets mismatch");
    else
        pass_check();
    if (got_rtv) { ID3D11RenderTargetView_Release(got_rtv); got_rtv = NULL; }
    if (got_dsv) { ID3D11DepthStencilView_Release(got_dsv); got_dsv = NULL; }

    nvp = 1;
    memset(&got_vp, 0, sizeof(got_vp));
    ID3D11DeviceContext_RSGetViewports(e->imm, &nvp, &got_vp);
    if (nvp != 1 || got_vp.TopLeftX != VP_FULL.TopLeftX || got_vp.TopLeftY != VP_FULL.TopLeftY ||
        got_vp.Width != VP_FULL.Width || got_vp.Height != VP_FULL.Height ||
        got_vp.MinDepth != VP_FULL.MinDepth || got_vp.MaxDepth != VP_FULL.MaxDepth)
        fail_msg("execute_restore_true_vp", "RSGetViewports mismatch");
    else
        pass_check();

    got_topo = D3D11_PRIMITIVE_TOPOLOGY_UNDEFINED;
    ID3D11DeviceContext_IAGetPrimitiveTopology(e->imm, &got_topo);
    if (got_topo != D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST)
        fail_msg("execute_restore_true_topo", "IAGetPrimitiveTopology mismatch");
    else
        pass_check();

    if (e->has_shaders) {
        nci = 0;
        ID3D11DeviceContext_PSGetShader(e->imm, &got_ps, NULL, &nci);
        if (got_ps != e->ps)
            fail_msg("execute_restore_true_ps", "PSGetShader mismatch");
        else
            pass_check();
        if (got_ps) { ID3D11PixelShader_Release(got_ps); got_ps = NULL; }
    } else {
        skip_case("execute_restore_true_ps", "no d3dcompiler_47.dll");
    }

    ID3D11DeviceContext_PSGetConstantBuffers(e->imm, 0, 1, &got_cb);
    if (got_cb != e->cb)
        fail_msg("execute_restore_true_cb", "PSGetConstantBuffers mismatch");
    else
        pass_check();
    if (got_cb) { ID3D11Buffer_Release(got_cb); got_cb = NULL; }

    if (e->has_shaders) {
        ID3D11DeviceContext_Draw(e->imm, 6, 0);
        hr = readback(e->imm, e->staging, e->rt, g_readbuf);
        if (FAILED(hr)) fail_hr("execute_restore_draw_readback", hr, S_OK);
        else check_solid("execute_restore_draw", g_readbuf, BLUE_U32);
    } else {
        skip_case("execute_restore_draw", "no d3dcompiler_47.dll");
    }

    ID3D11DeviceContext_ExecuteCommandList(e->imm, cl, FALSE);

    ID3D11DeviceContext_OMGetRenderTargets(e->imm, 1, &got_rtv, &got_dsv);
    if (got_rtv != NULL || got_dsv != NULL)
        fail_msg("execute_restore_false_rtv", "OMGetRenderTargets not cleared");
    else
        pass_check();
    if (got_rtv) { ID3D11RenderTargetView_Release(got_rtv); got_rtv = NULL; }
    if (got_dsv) { ID3D11DepthStencilView_Release(got_dsv); got_dsv = NULL; }

    nvp = 1;
    memset(&got_vp, 0, sizeof(got_vp));
    ID3D11DeviceContext_RSGetViewports(e->imm, &nvp, &got_vp);
    if (nvp != 0)
        fail_msg("execute_restore_false_vp", "RSGetViewports not cleared");
    else
        pass_check();

    got_topo = D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
    ID3D11DeviceContext_IAGetPrimitiveTopology(e->imm, &got_topo);
    if (got_topo != D3D11_PRIMITIVE_TOPOLOGY_UNDEFINED)
        fail_msg("execute_restore_false_topo", "IAGetPrimitiveTopology not cleared");
    else
        pass_check();

    nci = 0;
    ID3D11DeviceContext_PSGetShader(e->imm, &got_ps, NULL, &nci);
    if (got_ps != NULL)
        fail_msg("execute_restore_false_ps", "PSGetShader not cleared");
    else
        pass_check();
    if (got_ps) { ID3D11PixelShader_Release(got_ps); got_ps = NULL; }

    ID3D11DeviceContext_PSGetConstantBuffers(e->imm, 0, 1, &got_cb);
    if (got_cb != NULL)
        fail_msg("execute_restore_false_cb", "PSGetConstantBuffers not cleared");
    else
        pass_check();
    if (got_cb) { ID3D11Buffer_Release(got_cb); got_cb = NULL; }

cleanup:
    if (cl) ID3D11CommandList_Release(cl);
    if (def) ID3D11DeviceContext_Release(def);
    if (ps2) ID3D11PixelShader_Release(ps2);
    if (cb2) ID3D11Buffer_Release(cb2);
    if (rtv2) ID3D11RenderTargetView_Release(rtv2);
    if (rt2) ID3D11Texture2D_Release(rt2);
}

static void case_finish_restore(const Env *e)
{
    ID3D11DeviceContext *def = NULL;
    ID3D11CommandList *cl1 = NULL, *cl2 = NULL;
    ID3D11RenderTargetView *got_rtv = NULL;
    ID3D11DepthStencilView *got_dsv = NULL;
    HRESULT hr;

    hr = ID3D11Device_CreateDeferredContext(e->dev, 0, &def);
    if (FAILED(hr) || !def) {
        fail_hr("finish_restore_def", FAILED(hr) ? hr : E_FAIL, S_OK);
        return;
    }

    if (e->has_shaders) {
        hr = set_cb_color(e->imm, e->cb, GREEN_F);
        if (FAILED(hr)) { fail_hr("finish_restore_cb", hr, S_OK); goto cleanup; }
        bind_draw_state(def, e->rtv, &VP_FULL, e->il, e->vb_full, e->vs, e->ps, e->cb);
        ID3D11DeviceContext_Draw(def, 6, 0);
        hr = ID3D11DeviceContext_FinishCommandList(def, TRUE, &cl1);
        if (FAILED(hr) || !cl1) {
            fail_hr("finish_restore_true_finish1", FAILED(hr) ? hr : E_FAIL, S_OK);
            goto cleanup;
        }
        ID3D11DeviceContext_Draw(def, 6, 0);
        hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, &cl2);
        if (FAILED(hr) || !cl2) {
            fail_hr("finish_restore_true_finish2", FAILED(hr) ? hr : E_FAIL, S_OK);
            goto cleanup;
        }

        ID3D11DeviceContext_OMGetRenderTargets(def, 1, &got_rtv, &got_dsv);
        if (got_rtv != NULL || got_dsv != NULL)
            fail_msg("finish_restore_false_rtv", "OMGetRenderTargets not NULL");
        else
            pass_check();
        if (got_rtv) ID3D11RenderTargetView_Release(got_rtv);
        if (got_dsv) ID3D11DepthStencilView_Release(got_dsv);

        ID3D11DeviceContext_ClearRenderTargetView(e->imm, e->rtv, BLACK_F);
        ID3D11DeviceContext_ExecuteCommandList(e->imm, cl1, FALSE);
        ID3D11DeviceContext_ClearRenderTargetView(e->imm, e->rtv, BLACK_F);
        ID3D11DeviceContext_ExecuteCommandList(e->imm, cl2, FALSE);

        hr = readback(e->imm, e->staging, e->rt, g_readbuf);
        if (FAILED(hr)) fail_hr("finish_restore_true_readback", hr, S_OK);
        else check_solid("finish_restore_true_draw", g_readbuf, GREEN_U32);
    } else {
        skip_case("finish_restore_true_draw", "no d3dcompiler_47.dll");
        ID3D11DeviceContext_OMSetRenderTargets(def, 1, &e->rtv, NULL);
        hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, &cl2);
        if (FAILED(hr) || !cl2) {
            fail_hr("finish_restore_false_finish", FAILED(hr) ? hr : E_FAIL, S_OK);
            goto cleanup;
        }
        ID3D11DeviceContext_OMGetRenderTargets(def, 1, &got_rtv, &got_dsv);
        if (got_rtv != NULL || got_dsv != NULL)
            fail_msg("finish_restore_false_rtv", "OMGetRenderTargets not NULL");
        else
            pass_check();
        if (got_rtv) ID3D11RenderTargetView_Release(got_rtv);
        if (got_dsv) ID3D11DepthStencilView_Release(got_dsv);
    }

cleanup:
    if (cl2) ID3D11CommandList_Release(cl2);
    if (cl1) ID3D11CommandList_Release(cl1);
    if (def) ID3D11DeviceContext_Release(def);
}

static void case_map(const Env *e)
{
    ID3D11DeviceContext *def = NULL;
    ID3D11Buffer *dyn_vb = NULL;
    ID3D11Texture2D *dyn_tex = NULL;
    ID3D11CommandList *cl = NULL;
    D3D11_MAPPED_SUBRESOURCE map;
    HRESULT hr;

    hr = ID3D11Device_CreateDeferredContext(e->dev, 0, &def);
    if (FAILED(hr) || !def) {
        fail_hr("map_def", FAILED(hr) ? hr : E_FAIL, S_OK);
        return;
    }
    hr = create_vb(e->dev, NULL, 128, 1, &dyn_vb);
    if (FAILED(hr)) { fail_hr("map_create_dyn_vb", hr, S_OK); goto cleanup; }
    hr = create_dyn_tex(e->dev, &dyn_tex);
    if (FAILED(hr)) { fail_hr("map_create_dyn_tex", hr, S_OK); goto cleanup; }

    /* NO_OVERWRITE with no DISCARD earlier in the list must fail */
    memset(&map, 0, sizeof(map));
    hr = ID3D11DeviceContext_Map(def, (ID3D11Resource *)dyn_vb, 0,
                                 D3D11_MAP_WRITE_NO_OVERWRITE, 0, &map);
    if (SUCCEEDED(hr)) {
        ID3D11DeviceContext_Unmap(def, (ID3D11Resource *)dyn_vb, 0);
        fail_msg("map_no_overwrite_without_discard", "expected failure, got S_OK");
    } else {
        pass_check();
    }

    /* Map READ must fail on a deferred context */
    memset(&map, 0, sizeof(map));
    hr = ID3D11DeviceContext_Map(def, (ID3D11Resource *)e->staging, 0,
                                 D3D11_MAP_READ, 0, &map);
    if (SUCCEEDED(hr)) {
        ID3D11DeviceContext_Unmap(def, (ID3D11Resource *)e->staging, 0);
        fail_msg("map_read_fail", "expected failure, got S_OK");
    } else {
        pass_check();
    }

    /* WRITE_DISCARD then NO_OVERWRITE of a dynamic VB, two draws from its two halves */
    if (!e->has_shaders) {
        skip_case("map_vb_discard_no_overwrite", "no d3dcompiler_47.dll");
    } else {
        float left_v[12], right_v[12];
        fill_quad_verts(left_v, -1.0f, -1.0f, 0.0f, 1.0f);
        fill_quad_verts(right_v, 0.0f, -1.0f, 1.0f, 1.0f);

        ID3D11DeviceContext_ClearRenderTargetView(e->imm, e->rtv, BLACK_F);
        memset(&map, 0, sizeof(map));
        hr = ID3D11DeviceContext_Map(def, (ID3D11Resource *)dyn_vb, 0,
                                     D3D11_MAP_WRITE_DISCARD, 0, &map);
        if (FAILED(hr) || !map.pData) {
            fail_hr("map_vb_discard", FAILED(hr) ? hr : E_FAIL, S_OK);
        } else {
            memcpy(map.pData, left_v, sizeof(left_v));
            ID3D11DeviceContext_Unmap(def, (ID3D11Resource *)dyn_vb, 0);

            memset(&map, 0, sizeof(map));
            hr = ID3D11DeviceContext_Map(def, (ID3D11Resource *)dyn_vb, 0,
                                         D3D11_MAP_WRITE_NO_OVERWRITE, 0, &map);
            if (FAILED(hr) || !map.pData) {
                fail_hr("map_vb_no_overwrite", FAILED(hr) ? hr : E_FAIL, S_OK);
            } else {
                memcpy((BYTE *)map.pData + 64, right_v, sizeof(right_v));
                ID3D11DeviceContext_Unmap(def, (ID3D11Resource *)dyn_vb, 0);

                bind_draw_state(def, e->rtv, &VP_FULL, e->il, dyn_vb, e->vs, e->ps, e->cb);
                hr = set_cb_color(def, e->cb, GREEN_F);
                if (FAILED(hr)) {
                    fail_hr("map_vb_cb_green", hr, S_OK);
                } else {
                    ID3D11DeviceContext_Draw(def, 6, 0);
                    hr = set_cb_color(def, e->cb, BLUE_F);
                    if (FAILED(hr)) {
                        fail_hr("map_vb_cb_blue", hr, S_OK);
                    } else {
                        ID3D11DeviceContext_Draw(def, 6, 8);
                        hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, &cl);
                        if (FAILED(hr) || !cl) {
                            fail_hr("map_vb_finish", FAILED(hr) ? hr : E_FAIL, S_OK);
                        } else {
                            ID3D11DeviceContext_ExecuteCommandList(e->imm, cl, FALSE);
                            ID3D11CommandList_Release(cl);
                            cl = NULL;
                            hr = readback(e->imm, e->staging, e->rt, g_readbuf);
                            if (FAILED(hr)) fail_hr("map_vb_readback", hr, S_OK);
                            else check_halves("map_vb_discard_no_overwrite",
                                              g_readbuf, GREEN_U32, BLUE_U32);
                        }
                    }
                }
            }
        }
    }

    /* WRITE_DISCARD of a dynamic 64x64 texture copied to target with CopyResource */
    ID3D11DeviceContext_ClearRenderTargetView(e->imm, e->rtv, BLACK_F);
    memset(&map, 0, sizeof(map));
    hr = ID3D11DeviceContext_Map(def, (ID3D11Resource *)dyn_tex, 0,
                                 D3D11_MAP_WRITE_DISCARD, 0, &map);
    if (FAILED(hr) || !map.pData) {
        fail_hr("map_dyn_tex_map", FAILED(hr) ? hr : E_FAIL, S_OK);
    } else {
        int x, y;
        for (y = 0; y < DIM; y++) {
            DWORD *row = (DWORD *)((BYTE *)map.pData + (size_t)y * map.RowPitch);
            for (x = 0; x < DIM; x++) {
                row[x] = RGBA8(x * 4, y * 4, 128, 255);
            }
        }
        ID3D11DeviceContext_Unmap(def, (ID3D11Resource *)dyn_tex, 0);
        ID3D11DeviceContext_CopyResource(def, (ID3D11Resource *)e->rt, (ID3D11Resource *)dyn_tex);
        hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, &cl);
        if (FAILED(hr) || !cl) {
            fail_hr("map_dyn_tex_finish", FAILED(hr) ? hr : E_FAIL, S_OK);
        } else {
            ID3D11DeviceContext_ExecuteCommandList(e->imm, cl, FALSE);
            ID3D11CommandList_Release(cl);
            cl = NULL;
            hr = readback(e->imm, e->staging, e->rt, g_readbuf);
            if (FAILED(hr)) {
                fail_hr("map_dyn_tex_readback", hr, S_OK);
            } else {
                int bad = 0, fx = 0, fy = 0;
                DWORD fgot = 0, fwant = 0;
                for (y = 0; y < DIM; y++) {
                    for (x = 0; x < DIM; x++) {
                        DWORD want = RGBA8(x * 4, y * 4, 128, 255);
                        DWORD got = g_readbuf[y * DIM + x];
                        if (got != want) {
                            if (!bad) { fx = x; fy = y; fgot = got; fwant = want; }
                            bad++;
                        }
                    }
                }
                if (bad) fail_px("map_dyn_tex_copy", fx, fy, fgot, fwant, bad, DIM * DIM);
                else pass_check();
            }
        }
    }

    /* Two DISCARDs of one constant buffer in one list with a draw after each */
    if (!e->has_shaders) {
        skip_case("map_cb_two_discards", "no d3dcompiler_47.dll");
    } else {
        ID3D11DeviceContext_ClearRenderTargetView(e->imm, e->rtv, BLACK_F);
        bind_draw_state(def, e->rtv, &VP_FULL, e->il, e->vb_halves, e->vs, e->ps, e->cb);
        hr = set_cb_color(def, e->cb, RED_F);
        if (FAILED(hr)) {
            fail_hr("map_cb_two_first", hr, S_OK);
        } else {
            ID3D11DeviceContext_Draw(def, 6, 0);
            hr = set_cb_color(def, e->cb, YELLOW_F);
            if (FAILED(hr)) {
                fail_hr("map_cb_two_second", hr, S_OK);
            } else {
                ID3D11DeviceContext_Draw(def, 6, 6);
                hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, &cl);
                if (FAILED(hr) || !cl) {
                    fail_hr("map_cb_two_finish", FAILED(hr) ? hr : E_FAIL, S_OK);
                } else {
                    ID3D11DeviceContext_ExecuteCommandList(e->imm, cl, FALSE);
                    ID3D11CommandList_Release(cl);
                    cl = NULL;
                    hr = readback(e->imm, e->staging, e->rt, g_readbuf);
                    if (FAILED(hr)) fail_hr("map_cb_two_readback", hr, S_OK);
                    else check_halves("map_cb_two_discards", g_readbuf, RED_U32, YELLOW_U32);
                }
            }
        }
    }

cleanup:
    if (cl) ID3D11CommandList_Release(cl);
    if (dyn_tex) ID3D11Texture2D_Release(dyn_tex);
    if (dyn_vb) ID3D11Buffer_Release(dyn_vb);
    if (def) ID3D11DeviceContext_Release(def);
}

static void case_after_failure(const Env *e)
{
    ID3D11DeviceContext *def = NULL;
    ID3D11CommandList *cl = NULL;
    HRESULT hr;

    hr = ID3D11Device_CreateDeferredContext(e->dev, 0, &def);
    if (FAILED(hr) || !def) {
        fail_hr("after_failure_def", FAILED(hr) ? hr : E_FAIL, S_OK);
    } else {
        ID3D11DeviceContext_OMSetRenderTargets(def, 1, &e->rtv, NULL);
        ID3D11DeviceContext_ClearRenderTargetView(def, e->rtv, RED_F);
        if (e->has_shaders) {
            if (SUCCEEDED(set_cb_color(def, e->cb, RED_F))) {
                bind_draw_state(def, e->rtv, &VP_FULL, e->il, e->vb_full, e->vs, e->ps, e->cb);
                ID3D11DeviceContext_Draw(def, 6, 0);
            }
        }
        hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, NULL);
        printf("INFO after_failure_null_out: hr=0x%08lx\n", (unsigned long)(DWORD)hr);
        fflush(stdout);

        ID3D11DeviceContext_ClearRenderTargetView(e->imm, e->rtv, BLACK_F);
        if (e->has_shaders) {
            hr = set_cb_color(def, e->cb, GREEN_F);
            if (FAILED(hr)) {
                fail_hr("after_failure_cb", hr, S_OK);
            } else {
                bind_draw_state(def, e->rtv, &VP_FULL, e->il, e->vb_full, e->vs, e->ps, e->cb);
                ID3D11DeviceContext_Draw(def, 6, 0);
                hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, &cl);
                if (hr != S_OK || !cl) {
                    fail_hr("after_failure_next_finish", hr != S_OK ? hr : E_FAIL, S_OK);
                } else {
                    pass_check();
                    ID3D11DeviceContext_ExecuteCommandList(e->imm, cl, FALSE);
                    ID3D11CommandList_Release(cl);
                    cl = NULL;
                    hr = readback(e->imm, e->staging, e->rt, g_readbuf);
                    if (FAILED(hr)) fail_hr("after_failure_readback", hr, S_OK);
                    else check_solid("after_failure_draw", g_readbuf, GREEN_U32);
                }
            }
        } else {
            skip_case("after_failure_draw", "no d3dcompiler_47.dll");
            ID3D11DeviceContext_OMSetRenderTargets(def, 1, &e->rtv, NULL);
            ID3D11DeviceContext_ClearRenderTargetView(def, e->rtv, GREEN_F);
            hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, &cl);
            if (hr != S_OK || !cl) {
                fail_hr("after_failure_next_finish", hr != S_OK ? hr : E_FAIL, S_OK);
            } else {
                pass_check();
                ID3D11DeviceContext_ExecuteCommandList(e->imm, cl, FALSE);
                ID3D11CommandList_Release(cl);
                cl = NULL;
                hr = readback(e->imm, e->staging, e->rt, g_readbuf);
                if (FAILED(hr)) fail_hr("after_failure_readback", hr, S_OK);
                else check_solid("after_failure_clear", g_readbuf, GREEN_U32);
            }
        }
        ID3D11DeviceContext_Release(def);
    }

    cl = NULL;
    hr = ID3D11DeviceContext_FinishCommandList(e->imm, FALSE, &cl);
    if (hr != DXGI_ERROR_INVALID_CALL) {
        if (cl) ID3D11CommandList_Release(cl);
        fail_hr("after_failure_imm_finish", hr, DXGI_ERROR_INVALID_CALL);
    } else if (cl != NULL) {
        ID3D11CommandList_Release(cl);
        fail_msg("after_failure_imm_finish", "returned non-NULL command list");
    } else {
        pass_check();
    }
}

static void case_free_pending(const Env *e)
{
    ID3D11DeviceContext *def = NULL;
    ID3D11CommandList *cl = NULL;
    HRESULT hr;

    /* 7a: release deferred context with recorded work and an open Map, never finished */
    {
        ID3D11Buffer *tmp_buf = NULL;
        D3D11_MAPPED_SUBRESOURCE map;

        hr = ID3D11Device_CreateDeferredContext(e->dev, 0, &def);
        if (FAILED(hr) || !def) {
            fail_hr("free_pending_open_map_def", FAILED(hr) ? hr : E_FAIL, S_OK);
        } else {
            hr = create_vb(e->dev, NULL, 256, 1, &tmp_buf);
            if (FAILED(hr)) {
                fail_hr("free_pending_open_map_buf", hr, S_OK);
            } else {
                ID3D11DeviceContext_OMSetRenderTargets(def, 1, &e->rtv, NULL);
                ID3D11DeviceContext_ClearRenderTargetView(def, e->rtv, RED_F);
                memset(&map, 0, sizeof(map));
                hr = ID3D11DeviceContext_Map(def, (ID3D11Resource *)tmp_buf, 0,
                                             D3D11_MAP_WRITE_DISCARD, 0, &map);
                if (FAILED(hr) || !map.pData) {
                    fail_hr("free_pending_open_map", FAILED(hr) ? hr : E_FAIL, S_OK);
                } else {
                    memset(map.pData, 0x5a, 64);
                    pass_check();
                }
                ID3D11Buffer_Release(tmp_buf);
            }
            ID3D11DeviceContext_Release(def);
            def = NULL;
        }
    }

    /* 7b: release context after FinishCommandList and execute list afterwards */
    {
        ID3D11DeviceContext_ClearRenderTargetView(e->imm, e->rtv, BLACK_F);
        hr = ID3D11Device_CreateDeferredContext(e->dev, 0, &def);
        if (FAILED(hr) || !def) {
            fail_hr("free_pending_rel_ctx_def", FAILED(hr) ? hr : E_FAIL, S_OK);
        } else {
            if (e->has_shaders) {
                hr = set_cb_color(def, e->cb, GREEN_F);
                if (FAILED(hr)) {
                    fail_hr("free_pending_rel_ctx_cb", hr, S_OK);
                    ID3D11DeviceContext_Release(def);
                    def = NULL;
                } else {
                    bind_draw_state(def, e->rtv, &VP_FULL, e->il, e->vb_full, e->vs, e->ps, e->cb);
                    ID3D11DeviceContext_Draw(def, 6, 0);
                }
            } else {
                skip_case("free_pending_rel_ctx_draw", "no d3dcompiler_47.dll");
                ID3D11DeviceContext_OMSetRenderTargets(def, 1, &e->rtv, NULL);
                ID3D11DeviceContext_ClearRenderTargetView(def, e->rtv, GREEN_F);
            }
            if (def) {
                hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, &cl);
                ID3D11DeviceContext_Release(def);
                def = NULL;
                if (FAILED(hr) || !cl) {
                    fail_hr("free_pending_rel_ctx_finish", FAILED(hr) ? hr : E_FAIL, S_OK);
                } else {
                    ID3D11DeviceContext_ExecuteCommandList(e->imm, cl, FALSE);
                    ID3D11CommandList_Release(cl);
                    cl = NULL;
                    hr = readback(e->imm, e->staging, e->rt, g_readbuf);
                    if (FAILED(hr)) fail_hr("free_pending_rel_ctx_readback", hr, S_OK);
                    else check_solid("free_pending_rel_ctx", g_readbuf, GREEN_U32);
                }
            }
        }
    }

    /* 7c: release every app reference to target, buffers and shaders before executing */
    if (!e->has_shaders) {
        skip_case("free_pending_release_all_resources", "no d3dcompiler_47.dll");
    } else {
        ID3D11Texture2D *t_rt = NULL;
        ID3D11RenderTargetView *t_rtv = NULL;
        ID3D11Buffer *t_vb = NULL, *t_cb = NULL;
        ID3D11VertexShader *t_vs = NULL;
        ID3D11PixelShader *t_ps = NULL;
        ID3D11InputLayout *t_il = NULL;
        ID3D11CommandList *cl1 = NULL, *cl2 = NULL;
        D3D11_INPUT_ELEMENT_DESC elem = {
            "POSITION", 0, DXGI_FORMAT_R32G32_FLOAT, 0, 0, D3D11_INPUT_PER_VERTEX_DATA, 0
        };
        float quad[12];
        fill_quad_verts(quad, -1.0f, -1.0f, 1.0f, 1.0f);

        hr = create_rt(e->dev, &t_rt, &t_rtv);
        if (SUCCEEDED(hr)) hr = create_vb(e->dev, quad, sizeof(quad), 0, &t_vb);
        if (SUCCEEDED(hr)) hr = create_cb(e->dev, BLACK_F, &t_cb);
        if (SUCCEEDED(hr)) {
            hr = ID3D11Device_CreateVertexShader(e->dev,
                                                 ID3D10Blob_GetBufferPointer(e->vs_blob),
                                                 ID3D10Blob_GetBufferSize(e->vs_blob),
                                                 NULL, &t_vs);
        }
        if (SUCCEEDED(hr)) {
            hr = ID3D11Device_CreatePixelShader(e->dev,
                                                ID3D10Blob_GetBufferPointer(e->ps_blob),
                                                ID3D10Blob_GetBufferSize(e->ps_blob),
                                                NULL, &t_ps);
        }
        if (SUCCEEDED(hr)) {
            hr = ID3D11Device_CreateInputLayout(e->dev, &elem, 1,
                                                ID3D10Blob_GetBufferPointer(e->vs_blob),
                                                ID3D10Blob_GetBufferSize(e->vs_blob),
                                                &t_il);
        }
        if (SUCCEEDED(hr)) hr = ID3D11Device_CreateDeferredContext(e->dev, 0, &def);
        if (FAILED(hr) || !def) {
            fail_hr("free_pending_all_setup", FAILED(hr) ? hr : E_FAIL, S_OK);
        } else {
            ID3D11DeviceContext_ClearRenderTargetView(e->imm, t_rtv, BLACK_F);
            hr = set_cb_color(def, t_cb, GREEN_F);
            if (SUCCEEDED(hr)) {
                bind_draw_state(def, t_rtv, &VP_FULL, t_il, t_vb, t_vs, t_ps, t_cb);
                ID3D11DeviceContext_Draw(def, 6, 0);
                hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, &cl1);
            }
            if (SUCCEEDED(hr) && cl1) {
                ID3D11DeviceContext_CopyResource(def, (ID3D11Resource *)e->rt,
                                                 (ID3D11Resource *)t_rt);
                hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, &cl2);
            }
            if (FAILED(hr) || !cl1 || !cl2) {
                fail_hr("free_pending_all_finish", FAILED(hr) ? hr : E_FAIL, S_OK);
            } else {
                ID3D11DeviceContext_Release(def); def = NULL;
                ID3D11InputLayout_Release(t_il); t_il = NULL;
                ID3D11PixelShader_Release(t_ps); t_ps = NULL;
                ID3D11VertexShader_Release(t_vs); t_vs = NULL;
                ID3D11Buffer_Release(t_cb); t_cb = NULL;
                ID3D11Buffer_Release(t_vb); t_vb = NULL;
                ID3D11RenderTargetView_Release(t_rtv); t_rtv = NULL;
                ID3D11Texture2D_Release(t_rt); t_rt = NULL;

                ID3D11DeviceContext_ClearRenderTargetView(e->imm, e->rtv, BLACK_F);
                ID3D11DeviceContext_ExecuteCommandList(e->imm, cl1, FALSE);
                ID3D11DeviceContext_ExecuteCommandList(e->imm, cl2, FALSE);
                ID3D11CommandList_Release(cl1); cl1 = NULL;
                ID3D11CommandList_Release(cl2); cl2 = NULL;

                hr = readback(e->imm, e->staging, e->rt, g_readbuf);
                if (FAILED(hr)) fail_hr("free_pending_all_readback", hr, S_OK);
                else check_solid("free_pending_release_all_resources", g_readbuf, GREEN_U32);
            }
        }
        if (cl2) ID3D11CommandList_Release(cl2);
        if (cl1) ID3D11CommandList_Release(cl1);
        if (def) { ID3D11DeviceContext_Release(def); def = NULL; }
        if (t_il) ID3D11InputLayout_Release(t_il);
        if (t_ps) ID3D11PixelShader_Release(t_ps);
        if (t_vs) ID3D11VertexShader_Release(t_vs);
        if (t_cb) ID3D11Buffer_Release(t_cb);
        if (t_vb) ID3D11Buffer_Release(t_vb);
        if (t_rtv) ID3D11RenderTargetView_Release(t_rtv);
        if (t_rt) ID3D11Texture2D_Release(t_rt);
    }

    /* 7d: execute one list twice */
    {
        hr = ID3D11Device_CreateDeferredContext(e->dev, 0, &def);
        if (FAILED(hr) || !def) {
            fail_hr("free_pending_twice_def", FAILED(hr) ? hr : E_FAIL, S_OK);
        } else {
            if (e->has_shaders) {
                hr = set_cb_color(def, e->cb, GREEN_F);
                if (FAILED(hr)) {
                    fail_hr("free_pending_twice_cb", hr, S_OK);
                    ID3D11DeviceContext_Release(def);
                    def = NULL;
                } else {
                    bind_draw_state(def, e->rtv, &VP_FULL, e->il, e->vb_full, e->vs, e->ps, e->cb);
                    ID3D11DeviceContext_Draw(def, 6, 0);
                }
            } else {
                ID3D11DeviceContext_OMSetRenderTargets(def, 1, &e->rtv, NULL);
                ID3D11DeviceContext_ClearRenderTargetView(def, e->rtv, GREEN_F);
            }
            if (def) {
                hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, &cl);
                ID3D11DeviceContext_Release(def);
                def = NULL;
                if (FAILED(hr) || !cl) {
                    fail_hr("free_pending_twice_finish", FAILED(hr) ? hr : E_FAIL, S_OK);
                } else {
                    ID3D11DeviceContext_ClearRenderTargetView(e->imm, e->rtv, BLACK_F);
                    ID3D11DeviceContext_ExecuteCommandList(e->imm, cl, FALSE);
                    hr = readback(e->imm, e->staging, e->rt, g_readbuf);
                    if (FAILED(hr)) fail_hr("free_pending_twice_rb1", hr, S_OK);
                    else check_solid("free_pending_execute_twice_1", g_readbuf, GREEN_U32);

                    ID3D11DeviceContext_ClearRenderTargetView(e->imm, e->rtv, MAGENTA_F);
                    ID3D11DeviceContext_ExecuteCommandList(e->imm, cl, FALSE);
                    hr = readback(e->imm, e->staging, e->rt, g_readbuf);
                    if (FAILED(hr)) fail_hr("free_pending_twice_rb2", hr, S_OK);
                    else check_solid("free_pending_execute_twice_2", g_readbuf, GREEN_U32);

                    ID3D11CommandList_Release(cl);
                    cl = NULL;
                }
            }
        }
    }

    /* 7e: 200 rounds of create context, record, finish, execute, release */
    {
        int i, ok = 1;
        DWORD last_c = 0;

        for (i = 0; i < 200; i++) {
            float col_f[4];
            last_c = RGBA8(30 + (i % 10) * 20, 40 + ((i / 10) % 10) * 20,
                           100 + (i / 100) * 80, 255);
            u32_to_float4(last_c, col_f);

            hr = ID3D11Device_CreateDeferredContext(e->dev, 0, &def);
            if (FAILED(hr) || !def) {
                fail_hr("free_pending_200_create", FAILED(hr) ? hr : E_FAIL, S_OK);
                ok = 0;
                break;
            }
            if (e->has_shaders) {
                ID3D11DeviceContext_ClearRenderTargetView(def, e->rtv, BLACK_F);
                hr = set_cb_color(def, e->cb, col_f);
                if (FAILED(hr)) {
                    fail_hr("free_pending_200_cb", hr, S_OK);
                    ID3D11DeviceContext_Release(def);
                    def = NULL;
                    ok = 0;
                    break;
                }
                bind_draw_state(def, e->rtv, &VP_FULL, e->il, e->vb_full, e->vs, e->ps, e->cb);
                ID3D11DeviceContext_Draw(def, 6, 0);
            } else {
                ID3D11DeviceContext_OMSetRenderTargets(def, 1, &e->rtv, NULL);
                ID3D11DeviceContext_ClearRenderTargetView(def, e->rtv, col_f);
            }
            hr = ID3D11DeviceContext_FinishCommandList(def, FALSE, &cl);
            if (FAILED(hr) || !cl) {
                fail_hr("free_pending_200_finish", FAILED(hr) ? hr : E_FAIL, S_OK);
                ID3D11DeviceContext_Release(def);
                def = NULL;
                ok = 0;
                break;
            }
            ID3D11DeviceContext_ExecuteCommandList(e->imm, cl, FALSE);
            ID3D11CommandList_Release(cl);
            cl = NULL;
            ID3D11DeviceContext_Release(def);
            def = NULL;
        }
        if (ok) {
            hr = readback(e->imm, e->staging, e->rt, g_readbuf);
            if (FAILED(hr)) fail_hr("free_pending_200_readback", hr, S_OK);
            else check_solid("free_pending_200_rounds", g_readbuf, last_c);
        }
    }
}

static void case_nested(const Env *e)
{
    ID3D11DeviceContext *def1 = NULL, *def2 = NULL;
    ID3D11CommandList *cl_inner = NULL, *cl_outer = NULL;
    HRESULT hr;

    ID3D11DeviceContext_ClearRenderTargetView(e->imm, e->rtv, BLACK_F);
    hr = ID3D11Device_CreateDeferredContext(e->dev, 0, &def1);
    if (FAILED(hr) || !def1) {
        fail_hr("nested_def1", FAILED(hr) ? hr : E_FAIL, S_OK);
        return;
    }
    hr = ID3D11Device_CreateDeferredContext(e->dev, 0, &def2);
    if (FAILED(hr) || !def2) {
        fail_hr("nested_def2", FAILED(hr) ? hr : E_FAIL, S_OK);
        goto cleanup;
    }

    if (e->has_shaders) {
        hr = set_cb_color(def1, e->cb, GREEN_F);
        if (FAILED(hr)) { fail_hr("nested_inner_cb", hr, S_OK); goto cleanup; }
        bind_draw_state(def1, e->rtv, &VP_FULL, e->il, e->vb_halves, e->vs, e->ps, e->cb);
        ID3D11DeviceContext_Draw(def1, 6, 0);
    } else {
        skip_case("nested_draw", "no d3dcompiler_47.dll");
        ID3D11DeviceContext_OMSetRenderTargets(def1, 1, &e->rtv, NULL);
        ID3D11DeviceContext_ClearRenderTargetView(def1, e->rtv, GREEN_F);
    }
    hr = ID3D11DeviceContext_FinishCommandList(def1, FALSE, &cl_inner);
    if (FAILED(hr) || !cl_inner) {
        fail_hr("nested_inner_finish", FAILED(hr) ? hr : E_FAIL, S_OK);
        goto cleanup;
    }

    ID3D11DeviceContext_ClearRenderTargetView(def2, e->rtv, MAGENTA_F);
    ID3D11DeviceContext_ExecuteCommandList(def2, cl_inner, FALSE);
    if (e->has_shaders) {
        hr = set_cb_color(def2, e->cb, BLUE_F);
        if (FAILED(hr)) { fail_hr("nested_outer_cb", hr, S_OK); goto cleanup; }
        bind_draw_state(def2, e->rtv, &VP_FULL, e->il, e->vb_halves, e->vs, e->ps, e->cb);
        ID3D11DeviceContext_Draw(def2, 6, 6);
    }
    hr = ID3D11DeviceContext_FinishCommandList(def2, FALSE, &cl_outer);
    if (FAILED(hr) || !cl_outer) {
        fail_hr("nested_outer_finish", FAILED(hr) ? hr : E_FAIL, S_OK);
        goto cleanup;
    }

    ID3D11CommandList_Release(cl_inner); cl_inner = NULL;
    ID3D11DeviceContext_Release(def1); def1 = NULL;
    ID3D11DeviceContext_Release(def2); def2 = NULL;

    ID3D11DeviceContext_ExecuteCommandList(e->imm, cl_outer, FALSE);
    hr = readback(e->imm, e->staging, e->rt, g_readbuf);
    if (FAILED(hr)) {
        fail_hr("nested_readback", hr, S_OK);
    } else if (e->has_shaders) {
        check_halves("nested", g_readbuf, GREEN_U32, BLUE_U32);
    } else {
        check_solid("nested_clear", g_readbuf, GREEN_U32);
    }

cleanup:
    if (cl_outer) ID3D11CommandList_Release(cl_outer);
    if (cl_inner) ID3D11CommandList_Release(cl_inner);
    if (def2) ID3D11DeviceContext_Release(def2);
    if (def1) ID3D11DeviceContext_Release(def1);
}

static void case_after_everything(const Env *e)
{
    HRESULT hr;

    if (!e->has_shaders) {
        skip_case("after_everything_imm_draw", "no d3dcompiler_47.dll");
    } else {
        ID3D11DeviceContext_ClearState(e->imm);
        ID3D11DeviceContext_ClearRenderTargetView(e->imm, e->rtv, BLACK_F);
        hr = set_cb_color(e->imm, e->cb, GREEN_F);
        if (FAILED(hr)) {
            fail_hr("after_everything_cb", hr, S_OK);
        } else {
            bind_draw_state(e->imm, e->rtv, &VP_FULL, e->il, e->vb_full, e->vs, e->ps, e->cb);
            ID3D11DeviceContext_Draw(e->imm, 6, 0);
            hr = readback(e->imm, e->staging, e->rt, g_readbuf);
            if (FAILED(hr)) fail_hr("after_everything_readback", hr, S_OK);
            else check_solid("after_everything_imm_draw", g_readbuf, GREEN_U32);
        }
    }

    hr = ID3D11Device_GetDeviceRemovedReason(e->dev);
    if (hr != S_OK) fail_hr("after_everything_device_removed", hr, S_OK);
    else pass_check();
}

static void load_shaders(Env *e, HMODULE *out_mod)
{
    HMODULE mod;
    pD3DCompile compile_fn;
    ID3DBlob *err = NULL;
    D3D11_INPUT_ELEMENT_DESC elem = {
        "POSITION", 0, DXGI_FORMAT_R32G32_FLOAT, 0, 0, D3D11_INPUT_PER_VERTEX_DATA, 0
    };
    HRESULT hr;

    *out_mod = NULL;
    mod = LoadLibraryA("d3dcompiler_47.dll");
    if (!mod) return;
    compile_fn = (pD3DCompile)(void *)GetProcAddress(mod, "D3DCompile");
    if (!compile_fn) {
        FreeLibrary(mod);
        return;
    }
    *out_mod = mod;

    hr = compile_fn(g_hlsl, strlen(g_hlsl), "d3d11deferred.hlsl", NULL, NULL,
                    "vs_main", "vs_4_0", 0, 0, &e->vs_blob, &err);
    if (err) { ID3D10Blob_Release(err); err = NULL; }
    if (FAILED(hr) || !e->vs_blob) {
        fail_hr("setup_compile_vs", FAILED(hr) ? hr : E_FAIL, S_OK);
        return;
    }

    hr = compile_fn(g_hlsl, strlen(g_hlsl), "d3d11deferred.hlsl", NULL, NULL,
                    "ps_main", "ps_4_0", 0, 0, &e->ps_blob, &err);
    if (err) { ID3D10Blob_Release(err); err = NULL; }
    if (FAILED(hr) || !e->ps_blob) {
        fail_hr("setup_compile_ps", FAILED(hr) ? hr : E_FAIL, S_OK);
        return;
    }

    hr = ID3D11Device_CreateVertexShader(e->dev,
                                         ID3D10Blob_GetBufferPointer(e->vs_blob),
                                         ID3D10Blob_GetBufferSize(e->vs_blob),
                                         NULL, &e->vs);
    if (FAILED(hr)) { fail_hr("setup_create_vs", hr, S_OK); return; }

    hr = ID3D11Device_CreatePixelShader(e->dev,
                                        ID3D10Blob_GetBufferPointer(e->ps_blob),
                                        ID3D10Blob_GetBufferSize(e->ps_blob),
                                        NULL, &e->ps);
    if (FAILED(hr)) { fail_hr("setup_create_ps", hr, S_OK); return; }

    hr = ID3D11Device_CreateInputLayout(e->dev, &elem, 1,
                                        ID3D10Blob_GetBufferPointer(e->vs_blob),
                                        ID3D10Blob_GetBufferSize(e->vs_blob),
                                        &e->il);
    if (FAILED(hr)) { fail_hr("setup_create_il", hr, S_OK); return; }

    e->has_shaders = 1;
}

int main(void)
{
    static const D3D_FEATURE_LEVEL levels[] = {
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    };
    Env env;
    D3D_FEATURE_LEVEL fl = 0;
    HMODULE compiler_mod = NULL;
    float full_verts[12];
    float halves_verts[24];
    HRESULT hr;

    memset(&env, 0, sizeof(env));
    hr = D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0,
                           levels, (UINT)(sizeof(levels) / sizeof(levels[0])),
                           D3D11_SDK_VERSION, &env.dev, &fl, &env.imm);
    if (FAILED(hr) || !env.dev || !env.imm) {
        if (env.imm) ID3D11DeviceContext_Release(env.imm);
        if (env.dev) ID3D11Device_Release(env.dev);
        return 3;
    }

    printf("D3D11: %s\n", GetModuleHandleA("vmmate_d3d.dll") ? "vmmate" : "other");
    fflush(stdout);

    hr = create_rt(env.dev, &env.rt, &env.rtv);
    if (FAILED(hr)) { fail_hr("setup_create_rt", hr, S_OK); goto cleanup; }

    hr = create_staging(env.dev, &env.staging);
    if (FAILED(hr)) { fail_hr("setup_create_staging", hr, S_OK); goto cleanup; }

    fill_quad_verts(full_verts, -1.0f, -1.0f, 1.0f, 1.0f);
    hr = create_vb(env.dev, full_verts, sizeof(full_verts), 0, &env.vb_full);
    if (FAILED(hr)) { fail_hr("setup_create_vb_full", hr, S_OK); goto cleanup; }

    fill_quad_verts(halves_verts, -1.0f, -1.0f, 0.0f, 1.0f);
    fill_quad_verts(halves_verts + 12, 0.0f, -1.0f, 1.0f, 1.0f);
    hr = create_vb(env.dev, halves_verts, sizeof(halves_verts), 0, &env.vb_halves);
    if (FAILED(hr)) { fail_hr("setup_create_vb_halves", hr, S_OK); goto cleanup; }

    hr = create_cb(env.dev, GREEN_F, &env.cb);
    if (FAILED(hr)) { fail_hr("setup_create_cb", hr, S_OK); goto cleanup; }

    load_shaders(&env, &compiler_mod);

    case_draw_list(&env);
    case_threads(&env);
    case_execute_restore(&env);
    case_finish_restore(&env);
    case_map(&env);
    case_after_failure(&env);
    case_free_pending(&env);
    case_nested(&env);
    case_after_everything(&env);

cleanup:
    if (env.il) ID3D11InputLayout_Release(env.il);
    if (env.ps) ID3D11PixelShader_Release(env.ps);
    if (env.vs) ID3D11VertexShader_Release(env.vs);
    if (env.ps_blob) ID3D10Blob_Release(env.ps_blob);
    if (env.vs_blob) ID3D10Blob_Release(env.vs_blob);
    if (env.cb) ID3D11Buffer_Release(env.cb);
    if (env.vb_halves) ID3D11Buffer_Release(env.vb_halves);
    if (env.vb_full) ID3D11Buffer_Release(env.vb_full);
    if (env.staging) ID3D11Texture2D_Release(env.staging);
    if (env.rtv) ID3D11RenderTargetView_Release(env.rtv);
    if (env.rt) ID3D11Texture2D_Release(env.rt);
    ID3D11DeviceContext_Release(env.imm);
    ID3D11Device_Release(env.dev);
    if (compiler_mod) FreeLibrary(compiler_mod);

    printf("d3d11deferred: %d checks, %d failed\n", g_checks, g_fails);
    fflush(stdout);
    return g_fails == 0 ? 0 : 1;
}
