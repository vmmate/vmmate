/* d3d9oracle: what real Windows answers for Direct3D 9 rules our specifications mark NEEDS-SOURCE
 * (docs/specs/d3d9-tables.md), and what display adapter a hosted runner exposes
 * (scripts/win-oracle.py). Written from Microsoft's public API documentation and headers only; it
 * prints observations, one per line, "<section> <key> <values>":
 *   env      session, desktop, screen, display devices, DXGI adapters and a D3D11 device's feature level
 *   adapter  IDirect3D9 adapter identifier, display mode, HAL caps, which device types and flags create
 *   fs       FS-3: window style, extended style, rectangle and topmost after each step of a fullscreen
 *            device's life (CreateDevice, Reset to windowed and back, a style the app sets while fullscreen,
 *            Release), for two window styles, with and without D3DCREATE_NOWINDOWCHANGES, and with
 *            IDirect3D9Ex::CreateDeviceEx / ResetEx
 *   sb       state-block membership: for every render state, stage-0 texture stage state and sampler state, set a
 *            value, capture a block of type ALL, PIXELSTATE or VERTEXSTATE, set another value, Apply the block
 *            and read the state back (the captured value = the state is in that block type); a state whose
 *            set value does not read back (tried def^1, 0, 1, 2) is printed "not-stored", not as a membership
 *   d3d9oracle.exe [env|adapter|fs|sb|all]   (default all); exit 0, 2 = no IDirect3D9 */
#define COBJMACROS
#define INITGUID
#include <windows.h>
#include <stdio.h>
#include <string.h>
#include <d3d9.h>
#include <dxgi.h>
#include <d3d11.h>

static HINSTANCE inst;

static void pump(void)
{
    MSG m;
    DWORD end = GetTickCount() + 60;
    do
    {
        while (PeekMessageW(&m, NULL, 0, 0, PM_REMOVE))
        {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        Sleep(10);
    } while ((LONG)(GetTickCount() - end) < 0);
}

static void env(void)
{
    DWORD sid = 0, i;
    WCHAR desk[128] = L"?";
    DISPLAY_DEVICEW dd;
    IDXGIFactory1 *f = NULL;
    HRESULT hr;
    ProcessIdToSessionId(GetCurrentProcessId(), &sid);
    GetUserObjectInformationW(GetThreadDesktop(GetCurrentThreadId()), UOI_NAME, desk, sizeof(desk), NULL);
    printf("env session %lu desktop %ls screen %dx%d remote %d monitors %d\n", sid, desk,
           GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN), GetSystemMetrics(SM_REMOTESESSION),
           GetSystemMetrics(SM_CMONITORS));
    for (i = 0; i < 16; i++)
    {
        memset(&dd, 0, sizeof(dd));
        dd.cb = sizeof(dd);
        if (!EnumDisplayDevicesW(NULL, i, &dd, 0)) break;
        printf("env display %lu name %ls string \"%ls\" flags %08lx\n", i, dd.DeviceName, dd.DeviceString, dd.StateFlags);
    }
    hr = CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&f);
    printf("env dxgi_factory %08lx\n", (unsigned long)hr);
    for (i = 0; f && i < 16; i++)
    {
        IDXGIAdapter1 *a;
        DXGI_ADAPTER_DESC1 d;
        if (FAILED(IDXGIFactory1_EnumAdapters1(f, i, &a))) break;
        IDXGIAdapter1_GetDesc1(a, &d);
        printf("env dxgi_adapter %lu \"%ls\" vendor %04x device %04x flags %x vram %llu shared %llu\n", i, d.Description,
               d.VendorId, d.DeviceId, d.Flags, (unsigned long long)d.DedicatedVideoMemory,
               (unsigned long long)d.SharedSystemMemory);
        IDXGIAdapter1_Release(a);
    }
    if (f) IDXGIFactory1_Release(f);
    {
        static const D3D_DRIVER_TYPE T[] = { D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP };
        static const char *const N[] = { "hardware", "warp" };
        for (i = 0; i < 2; i++)
        {
            ID3D11Device *dev = NULL;
            D3D_FEATURE_LEVEL fl = 0;
            hr = D3D11CreateDevice(NULL, T[i], NULL, 0, NULL, 0, D3D11_SDK_VERSION, &dev, &fl, NULL);
            printf("env d3d11 %s %08lx level %x\n", N[i], (unsigned long)hr, (unsigned)fl);
            if (dev) ID3D11Device_Release(dev);
        }
    }
}

static HWND mkwin(DWORD style, DWORD ex)
{
    HWND w = CreateWindowExW(ex, L"wo1d3d9", L"wo1", style, 100, 80, 400, 300, NULL, NULL, inst, NULL);
    ShowWindow(w, SW_SHOWNORMAL);
    UpdateWindow(w);
    if (!SetForegroundWindow(w))
    {
        INPUT k[2] = {{0}};
        k[0].type = k[1].type = INPUT_KEYBOARD;
        k[0].ki.wVk = k[1].ki.wVk = VK_MENU;
        k[1].ki.dwFlags = KEYEVENTF_KEYUP;
        SendInput(2, k, sizeof(INPUT));
        SetForegroundWindow(w);
    }
    pump();
    return w;
}

static void adapter(IDirect3D9 *d3d)
{
    D3DADAPTER_IDENTIFIER9 id;
    D3DDISPLAYMODE m;
    D3DCAPS9 caps;
    HRESULT hr;
    UINT n = IDirect3D9_GetAdapterCount(d3d), a;
    printf("adapter count %u\n", n);
    for (a = 0; a < n; a++)
    {
        memset(&id, 0, sizeof(id));
        hr = IDirect3D9_GetAdapterIdentifier(d3d, a, 0, &id);
        printf("adapter %u identifier %08lx driver \"%s\" description \"%s\" vendor %04lx device %04lx version %u.%u.%u.%u whql %lu\n",
               a, (unsigned long)hr, id.Driver, id.Description, id.VendorId, id.DeviceId,
               HIWORD(id.DriverVersion.HighPart), LOWORD(id.DriverVersion.HighPart),
               HIWORD(id.DriverVersion.LowPart), LOWORD(id.DriverVersion.LowPart), id.WHQLLevel);
        hr = IDirect3D9_GetAdapterDisplayMode(d3d, a, &m);
        printf("adapter %u mode %08lx %ux%u %uHz fmt %u modes_x8r8g8b8 %u\n", a, (unsigned long)hr, m.Width, m.Height,
               m.RefreshRate, m.Format, IDirect3D9_GetAdapterModeCount(d3d, a, D3DFMT_X8R8G8B8));
        for (int t = 1; t <= 4; t++)
        {
            memset(&caps, 0, sizeof(caps));
            hr = IDirect3D9_GetDeviceCaps(d3d, a, (D3DDEVTYPE)t, &caps);
            printf("adapter %u caps type %d %08lx devcaps %08lx vs %08lx ps %08lx maxtex %lux%lu\n", a, t,
                   (unsigned long)hr, caps.DevCaps, caps.VertexShaderVersion, caps.PixelShaderVersion,
                   caps.MaxTextureWidth, caps.MaxTextureHeight);
        }
    }
    {
        HWND w = mkwin(WS_OVERLAPPEDWINDOW, 0);
        static const DWORD F[] = { D3DCREATE_HARDWARE_VERTEXPROCESSING, D3DCREATE_SOFTWARE_VERTEXPROCESSING,
                                   D3DCREATE_MIXED_VERTEXPROCESSING };
        static const char *const FN[] = { "hwvp", "swvp", "mixed" };
        for (int t = 1; t <= 4; t++)
            for (int f = 0; f < 3; f++)
            {
                D3DPRESENT_PARAMETERS pp = {0};
                IDirect3DDevice9 *dev = NULL;
                pp.Windowed = TRUE;
                pp.SwapEffect = D3DSWAPEFFECT_DISCARD;
                pp.hDeviceWindow = w;
                hr = IDirect3D9_CreateDevice(d3d, 0, (D3DDEVTYPE)t, w, F[f], &pp, &dev);
                printf("adapter createdevice windowed type %d %s %08lx\n", t, FN[f], (unsigned long)hr);
                if (dev) IDirect3DDevice9_Release(dev);
            }
        DestroyWindow(w);
    }
}

static void show(const char *tag, const char *step, HWND w, HRESULT hr)
{
    RECT r = {0};
    LONG s = GetWindowLongW(w, GWL_STYLE), ex = GetWindowLongW(w, GWL_EXSTYLE);
    pump();
    s = GetWindowLongW(w, GWL_STYLE);
    ex = GetWindowLongW(w, GWL_EXSTYLE);
    GetWindowRect(w, &r);
    printf("fs %s %-22s hr %08lx style %08lx ex %08lx rect %ld,%ld,%ld,%ld topmost %d visible %d fg %d\n", tag, step,
           (unsigned long)hr, (unsigned long)s, (unsigned long)ex, r.left, r.top, r.right, r.bottom,
           !!(ex & WS_EX_TOPMOST), !!IsWindowVisible(w), GetForegroundWindow() == w);
    fflush(stdout);
}

static void fspp(D3DPRESENT_PARAMETERS *pp, const D3DDISPLAYMODE *m, HWND w, BOOL windowed)
{
    memset(pp, 0, sizeof(*pp));
    pp->Windowed = windowed;
    pp->SwapEffect = D3DSWAPEFFECT_DISCARD;
    pp->hDeviceWindow = w;
    pp->BackBufferCount = 1;
    if (!windowed)
    {
        pp->BackBufferWidth = m->Width;
        pp->BackBufferHeight = m->Height;
        pp->BackBufferFormat = m->Format;
        pp->FullScreen_RefreshRateInHz = m->RefreshRate;
    }
}

/* one FS-3 sequence on a fresh window: ex = 0 with IDirect3D9, 1 with IDirect3D9Ex */
static void fs_seq(IDirect3D9 *d3d, IDirect3D9Ex *d3dex, int wstyle, DWORD flags)
{
    static const DWORD STY[] = { WS_OVERLAPPEDWINDOW, WS_POPUP | WS_CAPTION | WS_THICKFRAME };
    const DWORD EXS = WS_EX_WINDOWEDGE | WS_EX_CLIENTEDGE | WS_EX_APPWINDOW;
    char tag[64];
    D3DDISPLAYMODE m;
    D3DDISPLAYMODEEX mx;
    D3DPRESENT_PARAMETERS pp;
    IDirect3DDevice9 *dev = NULL;
    IDirect3DDevice9Ex *devex = NULL;
    HRESULT hr;
    HWND w;
    snprintf(tag, sizeof(tag), "%s/%s/%s", d3dex ? "ex" : "d9", wstyle ? "popupcap" : "overlapped",
             flags & D3DCREATE_NOWINDOWCHANGES ? "nowc" : "wc");
    IDirect3D9_GetAdapterDisplayMode(d3d, 0, &m);
    memset(&mx, 0, sizeof(mx));
    mx.Size = sizeof(mx);
    mx.Width = m.Width;
    mx.Height = m.Height;
    mx.RefreshRate = m.RefreshRate;
    mx.Format = m.Format;
    mx.ScanLineOrdering = D3DSCANLINEORDERING_PROGRESSIVE;
    w = mkwin(STY[wstyle] | WS_VISIBLE, EXS);
    show(tag, "window", w, 0);
    flags |= D3DCREATE_SOFTWARE_VERTEXPROCESSING;
    fspp(&pp, &m, w, FALSE);
    if (d3dex)
    {
        hr = IDirect3D9Ex_CreateDeviceEx(d3dex, 0, D3DDEVTYPE_HAL, w, flags, &pp, &mx, &devex);
        dev = (IDirect3DDevice9 *)devex;
    }
    else
        hr = IDirect3D9_CreateDevice(d3d, 0, D3DDEVTYPE_HAL, w, flags, &pp, &dev);
    show(tag, "create-fullscreen", w, hr);
    if (SUCCEEDED(hr))
    {
#define RESET(windowed, step) do { fspp(&pp, &m, w, windowed); \
            hr = devex ? IDirect3DDevice9Ex_ResetEx(devex, &pp, (windowed) ? NULL : &mx) : IDirect3DDevice9_Reset(dev, &pp); \
            show(tag, step, w, hr); } while (0)
        RESET(TRUE, "reset-windowed");
        RESET(FALSE, "reset-fullscreen");
        SetWindowLongW(w, GWL_STYLE, WS_POPUP | WS_VISIBLE | WS_SYSMENU);
        SetWindowLongW(w, GWL_EXSTYLE, WS_EX_TOOLWINDOW);
        SetWindowPos(w, NULL, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
        show(tag, "app-style-fullscreen", w, 0);
        RESET(TRUE, "app-reset-windowed");
        RESET(FALSE, "app-reset-fullscreen");
#undef RESET
        IDirect3DDevice9_Release(dev);
        show(tag, "release-fullscreen", w, 0);
        /* the same window, a second device made windowed then released from windowed */
        fspp(&pp, &m, w, FALSE);
        dev = NULL;
        hr = IDirect3D9_CreateDevice(d3d, 0, D3DDEVTYPE_HAL, w, flags, &pp, &dev);
        show(tag, "create2-fullscreen", w, hr);
        if (SUCCEEDED(hr))
        {
            fspp(&pp, &m, w, TRUE);
            hr = IDirect3DDevice9_Reset(dev, &pp);
            show(tag, "create2-reset-windowed", w, hr);
            IDirect3DDevice9_Release(dev);
            show(tag, "release-windowed", w, 0);
        }
    }
    DestroyWindow(w);
    pump();
}

static void fs(IDirect3D9 *d3d)
{
    IDirect3D9Ex *ex = NULL;
    HRESULT hr = Direct3DCreate9Ex(D3D_SDK_VERSION, &ex);
    printf("fs direct3dcreate9ex %08lx\n", (unsigned long)hr);
    for (int s = 0; s < 2; s++)
        for (int nwc = 0; nwc < 2; nwc++)
        {
            fs_seq(d3d, NULL, s, nwc ? D3DCREATE_NOWINDOWCHANGES : 0);
            if (ex) fs_seq((IDirect3D9 *)ex, ex, s, nwc ? D3DCREATE_NOWINDOWCHANGES : 0);
        }
    if (ex) IDirect3D9Ex_Release(ex);
}

static const struct { DWORD v; const char *n; } RS[] = {
    {7,"ZENABLE"},{8,"FILLMODE"},{9,"SHADEMODE"},{14,"ZWRITEENABLE"},{15,"ALPHATESTENABLE"},{16,"LASTPIXEL"},
    {19,"SRCBLEND"},{20,"DESTBLEND"},{22,"CULLMODE"},{23,"ZFUNC"},{24,"ALPHAREF"},{25,"ALPHAFUNC"},
    {26,"DITHERENABLE"},{27,"ALPHABLENDENABLE"},{28,"FOGENABLE"},{29,"SPECULARENABLE"},{34,"FOGCOLOR"},
    {35,"FOGTABLEMODE"},{36,"FOGSTART"},{37,"FOGEND"},{38,"FOGDENSITY"},{48,"RANGEFOGENABLE"},
    {52,"STENCILENABLE"},{53,"STENCILFAIL"},{54,"STENCILZFAIL"},{55,"STENCILPASS"},{56,"STENCILFUNC"},
    {57,"STENCILREF"},{58,"STENCILMASK"},{59,"STENCILWRITEMASK"},{60,"TEXTUREFACTOR"},{128,"WRAP0"},
    {129,"WRAP1"},{130,"WRAP2"},{131,"WRAP3"},{132,"WRAP4"},{133,"WRAP5"},{134,"WRAP6"},{135,"WRAP7"},
    {136,"CLIPPING"},{137,"LIGHTING"},{139,"AMBIENT"},{140,"FOGVERTEXMODE"},{141,"COLORVERTEX"},
    {142,"LOCALVIEWER"},{143,"NORMALIZENORMALS"},{145,"DIFFUSEMATERIALSOURCE"},{146,"SPECULARMATERIALSOURCE"},
    {147,"AMBIENTMATERIALSOURCE"},{148,"EMISSIVEMATERIALSOURCE"},{151,"VERTEXBLEND"},{152,"CLIPPLANEENABLE"},
    {154,"POINTSIZE"},{155,"POINTSIZE_MIN"},{156,"POINTSPRITEENABLE"},{157,"POINTSCALEENABLE"},
    {158,"POINTSCALE_A"},{159,"POINTSCALE_B"},{160,"POINTSCALE_C"},{161,"MULTISAMPLEANTIALIAS"},
    {162,"MULTISAMPLEMASK"},{163,"PATCHEDGESTYLE"},{165,"DEBUGMONITORTOKEN"},{166,"POINTSIZE_MAX"},
    {167,"INDEXEDVERTEXBLENDENABLE"},{168,"COLORWRITEENABLE"},{170,"TWEENFACTOR"},{171,"BLENDOP"},
    {172,"POSITIONDEGREE"},{173,"NORMALDEGREE"},{174,"SCISSORTESTENABLE"},{175,"SLOPESCALEDEPTHBIAS"},
    {176,"ANTIALIASEDLINEENABLE"},{178,"MINTESSELLATIONLEVEL"},{179,"MAXTESSELLATIONLEVEL"},
    {180,"ADAPTIVETESS_X"},{181,"ADAPTIVETESS_Y"},{182,"ADAPTIVETESS_Z"},{183,"ADAPTIVETESS_W"},
    {184,"ENABLEADAPTIVETESSELLATION"},{185,"TWOSIDEDSTENCILMODE"},{186,"CCW_STENCILFAIL"},
    {187,"CCW_STENCILZFAIL"},{188,"CCW_STENCILPASS"},{189,"CCW_STENCILFUNC"},{190,"COLORWRITEENABLE1"},
    {191,"COLORWRITEENABLE2"},{192,"COLORWRITEENABLE3"},{193,"BLENDFACTOR"},{194,"SRGBWRITEENABLE"},
    {195,"DEPTHBIAS"},{198,"WRAP8"},{199,"WRAP9"},{200,"WRAP10"},{201,"WRAP11"},{202,"WRAP12"},{203,"WRAP13"},
    {204,"WRAP14"},{205,"WRAP15"},{206,"SEPARATEALPHABLENDENABLE"},{207,"SRCBLENDALPHA"},
    {208,"DESTBLENDALPHA"},{209,"BLENDOPALPHA"},
};

enum { K_RS, K_TSS, K_SAMP };

static HRESULT get(IDirect3DDevice9 *d, int k, DWORD s, DWORD *v)
{
    return k == K_RS ? IDirect3DDevice9_GetRenderState(d, (D3DRENDERSTATETYPE)s, v)
         : k == K_TSS ? IDirect3DDevice9_GetTextureStageState(d, 0, (D3DTEXTURESTAGESTATETYPE)s, v)
         : IDirect3DDevice9_GetSamplerState(d, 0, (D3DSAMPLERSTATETYPE)s, v);
}

static HRESULT set(IDirect3DDevice9 *d, int k, DWORD s, DWORD v)
{
    return k == K_RS ? IDirect3DDevice9_SetRenderState(d, (D3DRENDERSTATETYPE)s, v)
         : k == K_TSS ? IDirect3DDevice9_SetTextureStageState(d, 0, (D3DTEXTURESTAGESTATETYPE)s, v)
         : IDirect3DDevice9_SetSamplerState(d, 0, (D3DSAMPLERSTATETYPE)s, v);
}

static void sb_one(IDirect3DDevice9 *d, int k, DWORD s, const char *name)
{
    static const char *const KN[] = { "rs", "tss", "samp" };
    static const DWORD alt[] = { 0, 1, 2 };
    DWORD def = 0, a, chk = 0, got[4] = {0};
    HRESULT hr = get(d, k, s, &def);
    int t, i, in[4] = {0};
    if (FAILED(hr)) { printf("sb %s %lu %s get-failed %08lx\n", KN[k], s, name, (unsigned long)hr); return; }
    a = def ^ 1;
    if (FAILED(hr = set(d, k, s, a))) { printf("sb %s %lu %s set-failed %08lx\n", KN[k], s, name, (unsigned long)hr); return; }
    for (i = 0; get(d, k, s, &chk), chk != a && i < 3; i++)
        if (alt[i] != def) { a = alt[i]; set(d, k, s, a); }
    if (chk != a)
    {
        set(d, k, s, def);
        printf("sb %s %lu %s default %08lx not-stored\n", KN[k], s, name, def);
        return;
    }
    for (t = 1; t <= 3; t++)
    {
        IDirect3DStateBlock9 *b = NULL;
        set(d, k, s, a);
        hr = IDirect3DDevice9_CreateStateBlock(d, (D3DSTATEBLOCKTYPE)t, &b);
        if (FAILED(hr)) { in[t] = -1; continue; }
        set(d, k, s, def);
        IDirect3DStateBlock9_Apply(b);
        get(d, k, s, &got[t]);
        in[t] = got[t] == a ? 1 : got[t] == def ? 0 : 2;
        IDirect3DStateBlock9_Release(b);
    }
    set(d, k, s, def);
    printf("sb %s %lu %s default %08lx value %08lx all %d pixel %d vertex %d\n", KN[k], s, name, def, a, in[1], in[2], in[3]);
}

static void sb(IDirect3D9 *d3d)
{
    HWND w = mkwin(WS_OVERLAPPEDWINDOW, 0);
    D3DPRESENT_PARAMETERS pp = {0};
    IDirect3DDevice9 *d = NULL;
    HRESULT hr;
    DWORD i;
    char n[16];
    pp.Windowed = TRUE;
    pp.SwapEffect = D3DSWAPEFFECT_DISCARD;
    pp.hDeviceWindow = w;
    hr = IDirect3D9_CreateDevice(d3d, 0, D3DDEVTYPE_HAL, w, D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, &d);
    printf("sb device hal swvp %08lx\n", (unsigned long)hr);
    if (FAILED(hr)) { DestroyWindow(w); return; }
    for (i = 0; i < sizeof(RS) / sizeof(RS[0]); i++) sb_one(d, K_RS, RS[i].v, RS[i].n);
    for (i = 1; i <= 32; i++)
    {
        if ((i > 11 && i < 22) || i == 25 || (i > 28 && i < 32)) continue;
        snprintf(n, sizeof(n), "TSS%lu", i);
        sb_one(d, K_TSS, i, n);
    }
    for (i = 1; i <= 13; i++)
    {
        snprintf(n, sizeof(n), "SAMP%lu", i);
        sb_one(d, K_SAMP, i, n);
    }
    IDirect3DDevice9_Release(d);
    DestroyWindow(w);
}

int main(int argc, char **argv)
{
    const char *what = argc > 1 ? argv[1] : "all";
    WNDCLASSW wc = {0};
    IDirect3D9 *d3d;
    int all = !strcmp(what, "all");
    setvbuf(stdout, NULL, _IONBF, 0);
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    inst = GetModuleHandleW(NULL);
    wc.lpfnWndProc = DefWindowProcW;
    wc.hInstance = inst;
    wc.lpszClassName = L"wo1d3d9";
    wc.hCursor = LoadCursorW(NULL, (LPCWSTR)IDC_ARROW);
    RegisterClassW(&wc);
    printf("d3d9oracle %d-bit\n", (int)sizeof(void *) * 8);
    if (all || !strcmp(what, "env")) env();
    d3d = Direct3DCreate9(D3D_SDK_VERSION);
    printf("adapter direct3dcreate9 %s\n", d3d ? "ok" : "null");
    if (!d3d) { printf("done\n"); return 2; }
    if (all || !strcmp(what, "adapter")) adapter(d3d);
    if (all || !strcmp(what, "sb")) sb(d3d);
    if (all || !strcmp(what, "fs")) fs(d3d);
    IDirect3D9_Release(d3d);
    printf("done\n");
    return 0;
}
