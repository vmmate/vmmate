/* zbprobe8 (WP-25): the Direct3D 8 z-bias unit for d3d9-tables.md ZB-2 and ZB-3. Our own probe, written from
 * Microsoft's DirectX 8 documentation and SDK headers (Direct3DCreate8, IDirect3D8::CreateDevice,
 * CheckDepthStencilMatch, D3DRS_ZBIAS, D3DPRESENTFLAG_LOCKABLE_BACKBUFFER, DrawPrimitiveUP).
 * Two full-target D3DFVF_XYZRHW quads per frame: red at z0 with ZBIAS 0, then green at z0 + d with ZBIAS n, ZFUNC
 * LESS. Green at the centre pixel means the biased quad passed. A bisection (24 steps, d in 0 to 0.01) finds the
 * largest d that still passes: the bias of n units in depth units. The sign case draws red with ZBIAS 16 and green
 * with 0 at z0 - d and finds the smallest d that passes.
 * d3d8.dll is loaded at run time; a 64-bit process gets no IDirect3D8 on Windows, so the oracle runs it on x86.
 * Build: $arch-w64-mingw32-gcc -O1 -Wall -static -D__USE_MINGW_ANSI_STDIO=1 zbprobe8.c -luser32 -lgdi32 */
#include <windows.h>
#include <d3d8.h>
#include <stdio.h>
#include <string.h>

#define W 256
#define FVF (D3DFVF_XYZRHW | D3DFVF_DIFFUSE)

struct v { float x, y, z, rhw; DWORD c; };

static IDirect3DDevice8 *dev;

static void quad(float z, DWORD c)
{
    struct v q[4] = {{0, 0, z, 1, c}, {W, 0, z, 1, c}, {0, W, z, 1, c}, {W, W, z, 1, c}};
    IDirect3DDevice8_DrawPrimitiveUP(dev, D3DPT_TRIANGLESTRIP, 2, q, sizeof(q[0]));
}

/* draws the frame and returns the centre pixel (RGB), or 0xFFFFFFFF when it cannot be read */
static DWORD frame(float zr, DWORD nr, float zg, DWORD ng)
{
    IDirect3DSurface8 *bb = NULL;
    D3DLOCKED_RECT lr;
    DWORD px = 0xFFFFFFFF;
    IDirect3DDevice8_Clear(dev, 0, NULL, D3DCLEAR_TARGET | D3DCLEAR_ZBUFFER, 0, 1.0f, 0);
    IDirect3DDevice8_BeginScene(dev);
    IDirect3DDevice8_SetRenderState(dev, D3DRS_ZBIAS, nr);
    quad(zr, 0xFFFF0000);
    IDirect3DDevice8_SetRenderState(dev, D3DRS_ZBIAS, ng);
    quad(zg, 0xFF00FF00);
    IDirect3DDevice8_EndScene(dev);
    if (SUCCEEDED(IDirect3DDevice8_GetBackBuffer(dev, 0, D3DBACKBUFFER_TYPE_MONO, &bb))) {
        if (SUCCEEDED(IDirect3DSurface8_LockRect(bb, &lr, NULL, D3DLOCK_READONLY))) {
            px = ((DWORD *)((BYTE *)lr.pBits + (W / 2) * lr.Pitch))[W / 2] & 0x00FFFFFF;
            IDirect3DSurface8_UnlockRect(bb);
        }
        IDirect3DSurface8_Release(bb);
    }
    return px;
}

static int green(DWORD px) { return px == 0x0000FF00; }

int main(void)
{
    static const struct { D3DFORMAT f; const char *n; } fmts[] = {{D3DFMT_D24S8, "D24S8"}, {D3DFMT_D16, "D16"}};
    static const float z0s[3] = {0.25f, 0.5f, 0.75f};
    static const DWORD ns[5] = {1, 2, 4, 8, 16};
    HMODULE m = LoadLibraryA("d3d8.dll");
    IDirect3D8 *(WINAPI *create)(UINT) =
        m ? (IDirect3D8 *(WINAPI *)(UINT))(void *)GetProcAddress(m, "Direct3DCreate8") : NULL;
    IDirect3D8 *d8 = create ? create(D3D_SDK_VERSION) : NULL;
    RECT rc = {0, 0, W, W};
    HWND w;
    D3DDISPLAYMODE dm;
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("# zbprobe8 1, %d-bit\n", (int)(sizeof(void *) * 8));
    if (!d8) {
        printf("zbprobe8 no-d3d8 %s\n", !m ? "load" : !create ? "export" : "create");
        printf("# zbprobe8 done\n");
        return 0;
    }
    AdjustWindowRect(&rc, WS_OVERLAPPEDWINDOW, FALSE);
    w = CreateWindowA("static", "zbprobe8", WS_OVERLAPPEDWINDOW, 0, 0, rc.right - rc.left, rc.bottom - rc.top, 0, 0,
                      0, 0);
    IDirect3D8_GetAdapterDisplayMode(d8, 0, &dm);
    for (unsigned fi = 0; fi < 2; fi++) {
        D3DPRESENT_PARAMETERS pp;
        D3DDEVTYPE type = D3DDEVTYPE_HAL;
        HRESULT hr = IDirect3D8_CheckDepthStencilMatch(d8, 0, type, dm.Format, D3DFMT_X8R8G8B8, fmts[fi].f);
        printf("ZB %s match-hal=%08lx", fmts[fi].n, (unsigned long)hr);
        if (FAILED(hr)) {
            type = D3DDEVTYPE_REF;
            hr = IDirect3D8_CheckDepthStencilMatch(d8, 0, type, dm.Format, D3DFMT_X8R8G8B8, fmts[fi].f);
            printf(" match-ref=%08lx", (unsigned long)hr);
        }
        if (FAILED(hr)) { printf(" skipped\n"); continue; }
        memset(&pp, 0, sizeof(pp));
        pp.Windowed = TRUE;
        pp.SwapEffect = D3DSWAPEFFECT_COPY;
        pp.BackBufferWidth = W;
        pp.BackBufferHeight = W;
        pp.BackBufferFormat = D3DFMT_X8R8G8B8;
        pp.BackBufferCount = 1;
        pp.EnableAutoDepthStencil = TRUE;
        pp.AutoDepthStencilFormat = fmts[fi].f;
        pp.Flags = D3DPRESENTFLAG_LOCKABLE_BACKBUFFER;
        pp.hDeviceWindow = w;
        hr = IDirect3D8_CreateDevice(d8, 0, type, w, D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, &dev);
        printf(" device=%s create=%08lx\n", type == D3DDEVTYPE_HAL ? "hal" : "ref", (unsigned long)hr);
        if (FAILED(hr)) { dev = NULL; continue; }
        IDirect3DDevice8_SetVertexShader(dev, FVF);
        IDirect3DDevice8_SetRenderState(dev, D3DRS_LIGHTING, FALSE);
        IDirect3DDevice8_SetRenderState(dev, D3DRS_CULLMODE, D3DCULL_NONE);
        IDirect3DDevice8_SetRenderState(dev, D3DRS_ZENABLE, D3DZB_TRUE);
        IDirect3DDevice8_SetRenderState(dev, D3DRS_ZWRITEENABLE, TRUE);
        IDirect3DDevice8_SetRenderState(dev, D3DRS_ZFUNC, D3DCMP_LESS);
        printf("ZB %s control d=0 n=0 px=%06lx\n", fmts[fi].n, (unsigned long)frame(0.5f, 0, 0.5f, 0));
        for (unsigned zi = 0; zi < 3; zi++)
            for (unsigned ni = 0; ni < 5; ni++) {
                float z0 = z0s[zi], lo = 0, hi = 0.01f;
                DWORD get = 0xdeadbeef, n = ns[ni];
                int at0 = green(frame(z0, 0, z0, n)), athi = green(frame(z0, 0, z0 + hi, n));
                IDirect3DDevice8_GetRenderState(dev, D3DRS_ZBIAS, &get);
                if (at0 && !athi)
                    for (int s = 0; s < 24; s++) {
                        float mid = (lo + hi) / 2;
                        if (green(frame(z0, 0, z0 + mid, n))) lo = mid; else hi = mid;
                    }
                printf("ZB %s z0=%.2f n=%lu pass-at-0=%d pass-at-0.01=%d offset=%.9g get=%lu\n", fmts[fi].n, z0,
                       (unsigned long)n, at0, athi, at0 && !athi ? lo : -1.0f, (unsigned long)get);
            }
        {
            float lo = 0, hi = 0.01f;
            int at0 = green(frame(0.5f, 16, 0.5f, 0)), athi = green(frame(0.5f, 16, 0.5f - hi, 0));
            if (!at0 && athi)
                for (int s = 0; s < 24; s++) {
                    float mid = (lo + hi) / 2;
                    if (green(frame(0.5f, 16, 0.5f - mid, 0))) hi = mid; else lo = mid;
                }
            printf("ZB %s sign red-n=16 green-n=0 z0=0.50 pass-at-0=%d pass-at-0.01=%d smallest-passing=%.9g\n",
                   fmts[fi].n, at0, athi, !at0 && athi ? hi : -1.0f);
        }
        {
            DWORD get = 0xdeadbeef;
            HRESULT hs, hg;
            IDirect3DDevice8_SetRenderState(dev, D3DRS_ZBIAS, 5);
            hs = IDirect3DDevice8_SetRenderState(dev, D3DRS_ZBIAS, 17);
            hg = IDirect3DDevice8_GetRenderState(dev, D3DRS_ZBIAS, &get);
            printf("ZB %s range set17=%08lx get=%08lx,%lu\n", fmts[fi].n, (unsigned long)hs, (unsigned long)hg,
                   (unsigned long)get);
            hs = IDirect3DDevice8_SetRenderState(dev, D3DRS_ZBIAS, 0xFFFFFFFF);
            hg = IDirect3DDevice8_GetRenderState(dev, D3DRS_ZBIAS, &get);
            printf("ZB %s range set-1=%08lx get=%08lx,%lu\n", fmts[fi].n, (unsigned long)hs, (unsigned long)hg,
                   (unsigned long)get);
        }
        IDirect3DDevice8_Release(dev);
        dev = NULL;
    }
    IDirect3D8_Release(d8);
    DestroyWindow(w);
    printf("# zbprobe8 done\n");
    return 0;
}
