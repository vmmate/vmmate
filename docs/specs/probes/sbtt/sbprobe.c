/* sbprobe 2: world, view, projection and texture matrices in Direct3D 9 state blocks (d3d9-tables.md
 * SB-5, SB-7, SB-9, SB-10, SB-14; windows-probes.md WP-26). Our own probe, written from Microsoft's
 * documentation. Prints one line per case: which value a Get returns after the case's last call. */
#include <windows.h>
#include <d3d9.h>
#include <stdio.h>
#include <string.h>

static IDirect3DDevice9 *dev;

static void mat(D3DMATRIX *m, float base)
{
    for (int i = 0; i < 16; i++) (&m->_11)[i] = base + (float)i / 16.0f;
}

static const char *which(D3DTRANSFORMSTATETYPE t, float a, float b, float c)
{
    D3DMATRIX g, ma, mb, mc;
    static char buf[64];
    if (FAILED(IDirect3DDevice9_GetTransform(dev, t, &g))) return "get-failed";
    mat(&ma, a); mat(&mb, b); mat(&mc, c);
    if (!memcmp(&g, &ma, sizeof g)) return "A";
    if (!memcmp(&g, &mb, sizeof g)) return "B";
    if (!memcmp(&g, &mc, sizeof g)) return "C";
    {
        D3DMATRIX id = {{{1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1}}};
        if (!memcmp(&g, &id, sizeof g)) return "identity";
    }
    snprintf(buf, sizeof buf, "other(%g,%g)", g._11, g._44);
    return buf;
}

static void set(D3DTRANSFORMSTATETYPE t, float base)
{
    D3DMATRIX m;
    mat(&m, base);
    IDirect3DDevice9_SetTransform(dev, t, &m);
}

static const char *tname(D3DTRANSFORMSTATETYPE t)
{
    static char b[32];
    if (t == D3DTS_VIEW) return "VIEW";
    if (t == D3DTS_PROJECTION) return "PROJECTION";
    if (t >= D3DTS_TEXTURE0 && t <= D3DTS_TEXTURE7) { snprintf(b, sizeof b, "TEXTURE%d", t - D3DTS_TEXTURE0); return b; }
    snprintf(b, sizeof b, "WORLD%d", (int)t - 256);
    return b;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    static const D3DSTATEBLOCKTYPE types[3] = {D3DSBT_ALL, D3DSBT_PIXELSTATE, D3DSBT_VERTEXSTATE};
    static const char *tn[3] = {"ALL", "PIXEL", "VERTEX"};
    D3DTRANSFORMSTATETYPE ts[] = {D3DTS_VIEW, D3DTS_PROJECTION, D3DTS_TEXTURE0, D3DTS_TEXTURE7,
                                  (D3DTRANSFORMSTATETYPE)256, (D3DTRANSFORMSTATETYPE)257,
                                  (D3DTRANSFORMSTATETYPE)511};
    IDirect3D9 *d3d = Direct3DCreate9(D3D_SDK_VERSION);
    D3DPRESENT_PARAMETERS pp = {0};
    D3DCAPS9 caps;
    HWND w = CreateWindowA("static", "sbprobe", WS_OVERLAPPEDWINDOW, 0, 0, 64, 64, 0, 0, 0, 0);
    HRESULT hr;
    pp.Windowed = TRUE; pp.SwapEffect = D3DSWAPEFFECT_DISCARD; pp.BackBufferWidth = 64;
    pp.BackBufferHeight = 64; pp.BackBufferFormat = D3DFMT_A8R8G8B8; pp.hDeviceWindow = w;
    if (!d3d) { printf("sbprobe no-d3d9\n"); return 1; }
    printf("# sbprobe 2\n");
    for (int vp = 0; vp < 2; vp++) {
    DWORD bf = vp ? D3DCREATE_HARDWARE_VERTEXPROCESSING : D3DCREATE_SOFTWARE_VERTEXPROCESSING;
    const char *vpn = vp ? "hwvp" : "swvp";
    hr = IDirect3D9_CreateDevice(d3d, 0, D3DDEVTYPE_HAL, w, bf, &pp, &dev);
    if (FAILED(hr)) { printf("%s createdevice=%08lx\n", vpn, (unsigned long)hr); continue; }
    IDirect3DDevice9_GetDeviceCaps(dev, &caps);
    printf("%s MaxVertexBlendMatrixIndex=%lu MaxVertexBlendMatrices=%lu\n", vpn,
           (unsigned long)caps.MaxVertexBlendMatrixIndex, (unsigned long)caps.MaxVertexBlendMatrices);
    {
        D3DMATRIX m;
        mat(&m, 5);
        printf("%s settransform-world255=%08lx\n", vpn,
               (unsigned long)IDirect3DDevice9_SetTransform(dev, (D3DTRANSFORMSTATETYPE)511, &m));
    }
    for (unsigned x = 0; x < sizeof ts / sizeof ts[0]; x++) {
        D3DTRANSFORMSTATETYPE t = ts[x];
        float a = (float)(10 * (x + 1)), b = a + 1, c = a + 2;
        for (int k = 0; k < 3; k++) {
            IDirect3DStateBlock9 *sbk = NULL;
            /* s1: set A, create, set B, apply */
            set(t, a);
            IDirect3DDevice9_CreateStateBlock(dev, types[k], &sbk);
            set(t, b);
            IDirect3DStateBlock9_Apply(sbk);
            printf("%s s1-create-apply %s %s %s\n", vpn, tn[k], tname(t), which(t, a, b, c));
            /* s2: set C, capture, set B, apply */
            set(t, c);
            IDirect3DStateBlock9_Capture(sbk);
            set(t, b);
            IDirect3DStateBlock9_Apply(sbk);
            printf("%s s2-capture-apply %s %s %s\n", vpn, tn[k], tname(t), which(t, a, b, c));
            IDirect3DStateBlock9_Release(sbk);
        }
        {
            IDirect3DStateBlock9 *rb = NULL;
            /* r1: record SetTransform(A), set B, apply */
            set(t, c);
            IDirect3DDevice9_BeginStateBlock(dev);
            set(t, a);
            printf("%s r0-get-while-recording %s %s\n", vpn, tname(t), which(t, a, b, c));
            IDirect3DDevice9_EndStateBlock(dev, &rb);
            printf("%s r0-get-after-end %s %s\n", vpn, tname(t), which(t, a, b, c));
            set(t, b);
            IDirect3DStateBlock9_Apply(rb);
            printf("%s r1-record-apply %s %s\n", vpn, tname(t), which(t, a, b, c));
            /* r2: set C, capture, set B, apply */
            set(t, c);
            IDirect3DStateBlock9_Capture(rb);
            set(t, b);
            IDirect3DStateBlock9_Apply(rb);
            printf("%s r2-capture-apply %s %s\n", vpn, tname(t), which(t, a, b, c));
            IDirect3DStateBlock9_Release(rb);
            /* r3: a block recorded with another state only does not hold t */
            IDirect3DDevice9_BeginStateBlock(dev);
            IDirect3DDevice9_SetRenderState(dev, D3DRS_ZENABLE, D3DZB_TRUE);
            IDirect3DDevice9_EndStateBlock(dev, &rb);
            set(t, c);
            IDirect3DStateBlock9_Capture(rb);
            set(t, b);
            IDirect3DStateBlock9_Apply(rb);
            printf("%s r3-other-state %s %s\n", vpn, tname(t), which(t, a, b, c));
            IDirect3DStateBlock9_Release(rb);
            /* r4: two recorded blocks in a row: the second holds t, the first does not */
            {
                IDirect3DStateBlock9 *r1 = NULL, *r2 = NULL;
                IDirect3DDevice9_BeginStateBlock(dev);
                IDirect3DDevice9_SetRenderState(dev, D3DRS_ZENABLE, D3DZB_FALSE);
                IDirect3DDevice9_EndStateBlock(dev, &r1);
                IDirect3DDevice9_BeginStateBlock(dev);
                set(t, a);
                IDirect3DDevice9_EndStateBlock(dev, &r2);
                set(t, b);
                IDirect3DStateBlock9_Apply(r1);
                printf("%s r4-first-of-two %s %s\n", vpn, tname(t), which(t, a, b, c));
                IDirect3DStateBlock9_Apply(r2);
                printf("%s r4-second-of-two %s %s\n", vpn, tname(t), which(t, a, b, c));
                IDirect3DStateBlock9_Release(r1);
                IDirect3DStateBlock9_Release(r2);
            }
            /* m1: MultiplyTransform while recording (SB-14): Get after it, after End, and after Apply */
            {
                D3DMATRIX id = {{{1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1}}}, two = id, g;
                two._11 = 2; two._22 = 2; two._33 = 2;
                IDirect3DDevice9_SetTransform(dev, t, &id);
                IDirect3DDevice9_BeginStateBlock(dev);
                IDirect3DDevice9_MultiplyTransform(dev, t, &two);
                IDirect3DDevice9_GetTransform(dev, t, &g);
                printf("%s m1-multiply-while-recording %s _11=%g\n", vpn, tname(t), g._11);
                IDirect3DDevice9_EndStateBlock(dev, &rb);
                IDirect3DDevice9_GetTransform(dev, t, &g);
                printf("%s m1-after-end %s _11=%g\n", vpn, tname(t), g._11);
                IDirect3DDevice9_SetTransform(dev, t, &id);
                IDirect3DStateBlock9_Apply(rb);
                IDirect3DDevice9_GetTransform(dev, t, &g);
                printf("%s m1-after-apply %s _11=%g\n", vpn, tname(t), g._11);
                IDirect3DStateBlock9_Release(rb);
            }
        }
    }
    /* w0: D3DTS_WORLD and D3DTS_WORLDMATRIX(0) are one state */
    set((D3DTRANSFORMSTATETYPE)256, 90);
    printf("%s w0-world-is-worldmatrix0 %s\n", vpn, which(D3DTS_WORLD, 90, 91, 92));
    IDirect3DDevice9_Release(dev);
    }
    IDirect3D9_Release(d3d);
    printf("# sbprobe done\n");
    return 0;
}
