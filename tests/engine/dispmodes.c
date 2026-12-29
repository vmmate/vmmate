/* Engine probe dispmodes (docs/designs/display-modes.md): display modes stay
 * virtual and Presents are scaled into the window's frame.
 *
 *   dispmodes.exe main W H       W x H: the environment's screen (VMMATE_SCREEN); 16:9, e.g. 2560 1440
 *     modes        EnumDisplaySettings lists 640x480, 1024x768 and 1280x720, nothing above W x H
 *     cds          ChangeDisplaySettingsEx(1280x720, CDS_FULLSCREEN) succeeds; the screen metrics follow
 *     cursor       SetCursorPos/GetCursorPos round trip at the mode's corners; positions clamp into it
 *     d3d11-mode   a 1280x720 swap chain in a 1280x720 popup: its frame covers the screen, quadrants at the
 *                  scaled spots; at an exact 2x (W = 2560) the quadrant edge is pixel exact (nearest)
 *     d3d11-pillar a 1024x768 mode (4:3 on 16:9): image centred, the side bars black
 *     d3d11-stretch native mode, a 640x360 swap chain in a W x H window (DXGI_SCALING_STRETCH) covers it
 *     d3d11-aspect  native mode, a 480x360 flip swap chain with DXGI_SCALING_ASPECT_RATIO_STRETCH: pillarbox
 *     d3d9-mode    a D3D9 Windowed=FALSE 1280x720 device: the same checks as d3d11-mode; Release restores
 *     then exits leaving 1024x768 set with CDS_FULLSCREEN (the restorer's job)
 *   dispmodes.exe native W H     a later process sees the W x H mode again (the restorer ran)
 *   dispmodes.exe macmodes W H D on a Mac-aspect screen (e.g. 3456 2234, VMMATE_SCREEN_DPI=D): the list holds
 *                                75/67/59/50 % of it (engine patch 0255) and a 1280x720 mode has 96 DPI
 *   dispmodes.exe perfmode W H P  a session started with VMMATE_PERFMODE=spatial and VMMATE_UPSCALE_SCALE=P renders
 *                                at P % of the W x H screen (the desktop process set the mode)
 *
 * The frames are read from VMMATE_FRAMES/<hwnd>.frame (vmmate-display's layout) through Wine's
 * \\?\unix prefix. Prints "ok <name>" / "FAIL <name>: ..." and "DISPMODES-RESULT pass=N fail=M"; exit 1 on
 * a failure. Build: x86_64-w64-mingw32-gcc -O1 -o dispmodes.exe dispmodes.c -ld3d11 -ld3d9 -ldxgi -ldxguid
 * -luser32 -lgdi32 -lshcore */
#define COBJMACROS
#define _WIN32_WINNT 0x0A00
#define WINVER 0x0A00
#define NTDDI_VERSION 0x0A000006
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d11.h>
#include <d3d9.h>
#include <dxgi1_2.h>
#include <shellscalingapi.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int pass, fail;
static unsigned W, H;

static void result(int ok, const char *name, const char *fmt, ...)
{
    char buf[512] = "";
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    if (ok) { pass++; printf("ok %s%s%s\n", name, *buf ? ": " : "", buf); }
    else { fail++; printf("FAIL %s: %s\n", name, buf); }
    fflush(stdout);
}

/* ---------- frames ---------- */

struct frame
{
    unsigned char *data;
    DWORD size;
    unsigned w, h, stride;
    int window[4], client[4], visible[4];
};

static int rd32(const unsigned char *p) { return (int)(p[0] | p[1] << 8 | p[2] << 16 | (unsigned)p[3] << 24); }

static BOOL frame_read(HWND hwnd, struct frame *f)
{
    char dir[1024], path[1200];
    WCHAR wpath[1200];
    HANDLE h;
    DWORD got = 0, size;
    int i;

    memset(f, 0, sizeof(*f));
    if (!GetEnvironmentVariableA("VMMATE_FRAMES", dir, sizeof(dir))) return FALSE;
    snprintf(path, sizeof(path), "\\\\?\\unix%s/%llx.frame", dir, (unsigned long long)(ULONG_PTR)hwnd);
    MultiByteToWideChar(CP_UTF8, 0, path, -1, wpath, ARRAYSIZE(wpath));
    h = CreateFileW(wpath, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                    OPEN_EXISTING, 0, NULL);
    if (h == INVALID_HANDLE_VALUE) return FALSE;
    size = GetFileSize(h, NULL);
    if (size < 128 || size > 512u << 20 || !(f->data = malloc(size))) { CloseHandle(h); return FALSE; }
    ReadFile(h, f->data, size, &got, NULL);
    CloseHandle(h);
    if (got < 128 || memcmp(f->data, "VMMF", 4)) { free(f->data); f->data = NULL; return FALSE; }
    f->size = got;
    f->w = rd32(f->data + 8);
    f->h = rd32(f->data + 12);
    f->stride = rd32(f->data + 16);
    for (i = 0; i < 4; i++)
    {
        f->window[i] = rd32(f->data + 48 + 4 * i);
        f->client[i] = rd32(f->data + 64 + 4 * i);
        f->visible[i] = rd32(f->data + 80 + 4 * i);
    }
    return TRUE;
}

/* the BGRX pixel at screen pixel (x, y) as 0xRRGGBB; -1 outside the surface */
static int frame_px(const struct frame *f, int x, int y)
{
    int sx = x - f->visible[0], sy = y - f->visible[1];
    size_t o;
    if (sx < 0 || sy < 0 || (unsigned)sx >= f->w || (unsigned)sy >= f->h) return -1;
    o = 128 + (size_t)sy * f->stride + (size_t)sx * 4;
    if (o + 4 > f->size) return -1;
    return f->data[o + 2] << 16 | f->data[o + 1] << 8 | f->data[o];
}

#define RED 0xff0000
#define GREEN 0x00ff00
#define BLUE 0x0000ff
#define WHITE 0xffffff

/* quadrant colour of image pixel (x, y) of a w x h pattern */
static int quad(unsigned x, unsigned y, unsigned w, unsigned h)
{
    int right = x >= w / 2, bottom = y >= h / 2;
    return bottom ? (right ? WHITE : BLUE) : (right ? GREEN : RED);
}

/* checks the four quadrant centres of an image that lands on screen rect (l, t, r, b) */
static int check_quadrants(const char *name, const struct frame *f, int l, int t, int r, int b)
{
    static const int want[4] = {RED, GREEN, BLUE, WHITE};
    int i, bad = 0;
    for (i = 0; i < 4; i++)
    {
        int x = l + (r - l) * (1 + 2 * (i & 1)) / 4, y = t + (b - t) * (1 + 2 * (i >> 1)) / 4;
        int p = frame_px(f, x, y);
        if (p != want[i])
        {
            result(0, name, "quadrant %d at %d,%d is %06x, want %06x (frame %ux%u visible %d,%d)", i, x, y, p,
                   want[i], f->w, f->h, f->visible[0], f->visible[1]);
            bad++;
        }
    }
    return !bad;
}

/* ---------- windows and modes ---------- */

static LRESULT CALLBACK wndproc(HWND h, UINT m, WPARAM w, LPARAM l) { return DefWindowProcW(h, m, w, l); }

static HWND popup(int w, int h)
{
    static ATOM cls;
    HWND hwnd;
    MSG msg;
    if (!cls)
    {
        WNDCLASSW wc = {0};
        wc.lpfnWndProc = wndproc;
        wc.hInstance = GetModuleHandleW(NULL);
        wc.lpszClassName = L"dispmodes";
        wc.hbrBackground = GetStockObject(BLACK_BRUSH);
        cls = RegisterClassW(&wc);
    }
    hwnd = CreateWindowExW(0, L"dispmodes", L"dispmodes", WS_POPUP | WS_VISIBLE, 0, 0, w, h, NULL, NULL,
                           GetModuleHandleW(NULL), NULL);
    while (PeekMessageW(&msg, NULL, 0, 0, PM_REMOVE)) DispatchMessageW(&msg);
    return hwnd;
}

static void pump(DWORD ms)
{
    DWORD end = GetTickCount() + ms;
    MSG msg;
    while ((LONG)(end - GetTickCount()) > 0)
    {
        while (PeekMessageW(&msg, NULL, 0, 0, PM_REMOVE)) DispatchMessageW(&msg);
        Sleep(10);
    }
}

static LONG set_mode(unsigned w, unsigned h)
{
    DEVMODEW dm = {0};
    dm.dmSize = sizeof(dm);
    dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
    dm.dmPelsWidth = w;
    dm.dmPelsHeight = h;
    return ChangeDisplaySettingsExW(NULL, &dm, NULL, CDS_FULLSCREEN, NULL);
}

static void restore_mode(void) { ChangeDisplaySettingsExW(NULL, NULL, NULL, 0, NULL); }

static BOOL has_mode(unsigned w, unsigned h)
{
    DEVMODEW dm = {0};
    DWORD i;
    dm.dmSize = sizeof(dm);
    for (i = 0; EnumDisplaySettingsW(NULL, i, &dm); i++)
        if (dm.dmPelsWidth == w && dm.dmPelsHeight == h) return TRUE;
    return FALSE;
}

static void leg_modes(void)
{
    DEVMODEW dm = {0};
    DWORD i, n = 0, big = 0;
    dm.dmSize = sizeof(dm);
    for (i = 0; EnumDisplaySettingsW(NULL, i, &dm); i++)
    {
        n++;
        if (dm.dmPelsWidth > W || dm.dmPelsHeight > H) big++;
    }
    result(n > 0 && has_mode(640, 480) && has_mode(1024, 768) && has_mode(1280, 720) && has_mode(W, H) && !big,
           "modes", "%lu modes, %lu above the screen, 640x480 %d 1024x768 %d 1280x720 %d", n, big,
           has_mode(640, 480), has_mode(1024, 768), has_mode(1280, 720));
}

static void leg_cds_cursor(void)
{
    POINT p;
    RECT clip;
    LONG r = set_mode(1280, 720);
    int cx = GetSystemMetrics(SM_CXSCREEN), cy = GetSystemMetrics(SM_CYSCREEN);
    result(r == DISP_CHANGE_SUCCESSFUL && cx == 1280 && cy == 720, "cds", "ret %ld, screen %dx%d", r, cx, cy);
    SetCursorPos(1279, 719);
    GetCursorPos(&p);
    {
        POINT q;
        SetCursorPos(0, 0);
        GetCursorPos(&q);
        POINT z;
        SetCursorPos(5000, 5000);
        GetCursorPos(&z);
        ClipCursor(NULL);
        GetClipCursor(&clip);
        result(p.x == 1279 && p.y == 719 && q.x == 0 && q.y == 0 && z.x == 1279 && z.y == 719 && clip.left >= 0 &&
                   clip.top >= 0 && clip.right <= 1280 && clip.bottom <= 720,
               "cursor", "corner %ld,%ld origin %ld,%ld clamped %ld,%ld clip %ld,%ld-%ld,%ld", p.x, p.y, q.x, q.y,
               z.x, z.y, clip.left, clip.top, clip.right, clip.bottom);
    }
}

/* a low mode on a large screen (ratio 3 to 5): every virtual position round-trips through SetCursorPos and
   GetCursorPos (both edges swept), corners stay in the mode, positions outside clamp to its edge */
static void leg_cursor_mode(unsigned mw, unsigned mh)
{
    static const POINT outside[4] = {{-50, -50}, {5000, -50}, {-50, 5000}, {5000, 5000}};
    char name[32], bad[160] = "";
    unsigned i;
    int n = 0;
    POINT p;

    snprintf(name, sizeof(name), "cursor-%ux%u", mw, mh);
    if (set_mode(mw, mh) != DISP_CHANGE_SUCCESSFUL) { result(0, name, "mode refused"); return; }
    for (i = 0; i < mw + mh; i++)
    {
        /* the top and bottom rows, then the left and right columns */
        int x = i < mw ? (int)i : (i & 1 ? (int)mw - 1 : 0), y = i < mw ? (i & 1 ? (int)mh - 1 : 0) : (int)(i - mw);
        SetCursorPos(x, y);
        GetCursorPos(&p);
        if ((p.x != x || p.y != y) && !n++) snprintf(bad, sizeof(bad), "%d,%d -> %ld,%ld", x, y, p.x, p.y);
    }
    for (i = 0; i < 4; i++)
    {
        int wx = outside[i].x < 0 ? 0 : (int)mw - 1, wy = outside[i].y < 0 ? 0 : (int)mh - 1;
        SetCursorPos(outside[i].x, outside[i].y);
        GetCursorPos(&p);
        if ((p.x != wx || p.y != wy) && !n++)
            snprintf(bad, sizeof(bad), "%ld,%ld -> %ld,%ld (want %d,%d)", outside[i].x, outside[i].y, p.x, p.y, wx, wy);
    }
    result(!n, name, n ? "%d wrong, first %s" : "edges, corners and clamps exact", n, bad);
    restore_mode();
}

/* ---------- Direct3D 11 ---------- */

static void fill_pattern(ID3D11DeviceContext *ctx, ID3D11Resource *tex, unsigned w, unsigned h)
{
    unsigned char *px = malloc((size_t)w * h * 4);
    unsigned x, y;
    if (!px) return;
    for (y = 0; y < h; y++)
        for (x = 0; x < w; x++)
        {
            int c = quad(x, y, w, h);
            unsigned char *p = px + ((size_t)y * w + x) * 4;
            p[0] = c & 0xff; p[1] = (c >> 8) & 0xff; p[2] = (c >> 16) & 0xff; p[3] = 0xff;
        }
    ID3D11DeviceContext_UpdateSubresource(ctx, tex, 0, NULL, px, w * 4, 0);
    free(px);
}

/* a w x h swap chain in `hwnd` (bitblt model unless aspect: then flip with ASPECT_RATIO_STRETCH), the
   pattern presented; returns FALSE when D3D11 is not there */
static BOOL d3d11_present(HWND hwnd, unsigned w, unsigned h, BOOL aspect, char *err, size_t errlen)
{
    ID3D11Device *dev = NULL;
    ID3D11DeviceContext *ctx = NULL;
    IDXGISwapChain *sc = NULL;
    IDXGISwapChain1 *sc1 = NULL;
    ID3D11Resource *bb = NULL;
    HRESULT hr;

    if (!aspect)
    {
        DXGI_SWAP_CHAIN_DESC d = {0};
        d.BufferDesc.Width = w;
        d.BufferDesc.Height = h;
        d.BufferDesc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        d.SampleDesc.Count = 1;
        d.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
        d.BufferCount = 1;
        d.OutputWindow = hwnd;
        d.Windowed = TRUE;
        d.SwapEffect = DXGI_SWAP_EFFECT_DISCARD;
        hr = D3D11CreateDeviceAndSwapChain(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, NULL, 0, D3D11_SDK_VERSION, &d,
                                           &sc, &dev, NULL, &ctx);
        if (FAILED(hr)) { snprintf(err, errlen, "D3D11CreateDeviceAndSwapChain %#lx", hr); return FALSE; }
    }
    else
    {
        IDXGIFactory2 *f = NULL;
        DXGI_SWAP_CHAIN_DESC1 d = {0};
        hr = D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, NULL, 0, D3D11_SDK_VERSION, &dev, NULL, &ctx);
        if (FAILED(hr)) { snprintf(err, errlen, "D3D11CreateDevice %#lx", hr); return FALSE; }
        hr = CreateDXGIFactory1(&IID_IDXGIFactory2, (void **)&f);
        if (FAILED(hr)) { snprintf(err, errlen, "CreateDXGIFactory1 %#lx", hr); goto done; }
        d.Width = w;
        d.Height = h;
        d.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        d.SampleDesc.Count = 1;
        d.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
        d.BufferCount = 2;
        d.Scaling = DXGI_SCALING_ASPECT_RATIO_STRETCH;
        d.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
        hr = IDXGIFactory2_CreateSwapChainForHwnd(f, (IUnknown *)dev, hwnd, &d, NULL, NULL, &sc1);
        IDXGIFactory2_Release(f);
        if (FAILED(hr)) { snprintf(err, errlen, "CreateSwapChainForHwnd %#lx", hr); goto done; }
        IDXGISwapChain1_QueryInterface(sc1, &IID_IDXGISwapChain, (void **)&sc);
    }
    hr = IDXGISwapChain_GetBuffer(sc, 0, &IID_ID3D11Resource, (void **)&bb);
    if (FAILED(hr)) { snprintf(err, errlen, "GetBuffer %#lx", hr); goto done; }
    fill_pattern(ctx, bb, w, h);
    hr = IDXGISwapChain_Present(sc, 0, 0);
    if (FAILED(hr)) { snprintf(err, errlen, "Present %#lx", hr); goto done; }
    ID3D11DeviceContext_Flush(ctx);
    pump(600);
done:
    if (bb) ID3D11Resource_Release(bb);
    if (sc) IDXGISwapChain_Release(sc);
    if (sc1) IDXGISwapChain1_Release(sc1);
    if (ctx) ID3D11DeviceContext_Release(ctx);
    if (dev) ID3D11Device_Release(dev);
    return SUCCEEDED(hr);
}

/* the image of a mode of mw x mh on the W x H screen (win32u: one ratio, centred) */
static void mode_band(unsigned mw, unsigned mh, int r[4])
{
    if ((unsigned long long)W * mh > (unsigned long long)H * mw)
    {
        unsigned iw = (unsigned)((unsigned long long)H * mw / mh);
        r[0] = (W - iw) / 2; r[1] = 0; r[2] = r[0] + iw; r[3] = H;
    }
    else
    {
        unsigned ih = (unsigned)((unsigned long long)W * mh / mw);
        r[0] = 0; r[1] = (H - ih) / 2; r[2] = W; r[3] = r[1] + ih;
    }
}

static void check_mode_frame(const char *name, HWND hwnd, unsigned mw, unsigned mh)
{
    struct frame f;
    int band[4], ok;
    if (!frame_read(hwnd, &f)) { result(0, name, "no frame file for %p (VMMATE_FRAMES)", hwnd); return; }
    mode_band(mw, mh, band);
    ok = check_quadrants(name, &f, band[0], band[1], band[2], band[3]);
    if (ok && W == 2 * mw && H == 2 * mh)
    {
        /* exact 2x: nearest, the quadrant edge between screen columns W/2 - 1 and W/2 is sharp */
        int a = frame_px(&f, W / 2 - 1, H / 4), b = frame_px(&f, W / 2, H / 4);
        int c = frame_px(&f, W / 4, H / 2 - 1), d = frame_px(&f, W / 4, H / 2);
        if (a != RED || b != GREEN || c != RED || d != BLUE)
        {
            result(0, name, "2x edge not exact: %06x|%06x %06x/%06x (want nearest)", a, b, c, d);
            ok = 0;
        }
    }
    if (ok && band[0] > 0)
    {
        /* pillarbox: the bars are black, or outside this window's surface */
        int l = frame_px(&f, band[0] / 2, H / 2), r = frame_px(&f, (band[2] + (int)W) / 2, H / 2);
        if ((l != 0 && l != -1) || (r != 0 && r != -1))
        {
            result(0, name, "bars %06x %06x, want black", l, r);
            ok = 0;
        }
        else
            printf("  %s: bars %s\n", name, l == 0 ? "black in the frame" : "outside the surface");
    }
    if (ok) result(1, name, "frame %ux%u, image %d,%d-%d,%d", f.w, f.h, band[0], band[1], band[2], band[3]);
    free(f.data);
}

static void leg_d3d11_mode(const char *name, unsigned mw, unsigned mh)
{
    char err[256] = "";
    HWND hwnd;
    LONG r = set_mode(mw, mh);
    if (r != DISP_CHANGE_SUCCESSFUL) { result(0, name, "mode %ux%u: %ld", mw, mh, r); return; }
    hwnd = popup(mw, mh);
    if (!d3d11_present(hwnd, mw, mh, FALSE, err, sizeof(err))) result(0, name, "%s", err);
    else check_mode_frame(name, hwnd, mw, mh);
    DestroyWindow(hwnd);
}

static void leg_d3d11_native(const char *name, unsigned w, unsigned h, BOOL aspect)
{
    char err[256] = "";
    struct frame f;
    HWND hwnd;
    restore_mode();
    hwnd = popup(W, H);
    if (!d3d11_present(hwnd, w, h, aspect, err, sizeof(err))) { result(0, name, "%s", err); DestroyWindow(hwnd); return; }
    if (!frame_read(hwnd, &f)) { result(0, name, "no frame file"); DestroyWindow(hwnd); return; }
    if (!aspect)
    {
        if (check_quadrants(name, &f, 0, 0, W, H)) result(1, name, "%ux%u stretched over %ux%u", w, h, W, H);
    }
    else
    {
        /* 4:3 into 16:9: the image is H * w / h wide, centred; bars black */
        int iw = (int)((unsigned long long)H * w / h), l = ((int)W - iw) / 2;
        int bl = frame_px(&f, l / 2, H / 2), br = frame_px(&f, W - l / 2, H / 2);
        if (check_quadrants(name, &f, l, 0, l + iw, H))
        {
            if (bl == 0 && br == 0) result(1, name, "%ux%u fitted at %d..%d, bars black", w, h, l, l + iw);
            else result(0, name, "bars %06x %06x, want black", bl, br);
        }
    }
    free(f.data);
    DestroyWindow(hwnd);
}

/* ---------- Direct3D 9 ---------- */

static void leg_d3d9(void)
{
    const char *name = "d3d9-mode";
    IDirect3D9 *d3d = Direct3DCreate9(D3D_SDK_VERSION);
    IDirect3DDevice9 *dev = NULL;
    D3DPRESENT_PARAMETERS pp = {0};
    D3DRECT rects[4] = {{0, 0, 640, 360}, {640, 0, 1280, 360}, {0, 360, 640, 720}, {640, 360, 1280, 720}};
    static const D3DCOLOR colors[4] = {0xffff0000, 0xff00ff00, 0xff0000ff, 0xffffffff};
    HWND hwnd;
    HRESULT hr;
    int i, cx;

    restore_mode();
    if (!d3d) { result(0, name, "Direct3DCreate9 failed"); return; }
    hwnd = popup(1280, 720);
    pp.BackBufferWidth = 1280;
    pp.BackBufferHeight = 720;
    pp.BackBufferFormat = D3DFMT_X8R8G8B8;
    pp.BackBufferCount = 1;
    pp.SwapEffect = D3DSWAPEFFECT_DISCARD;
    pp.hDeviceWindow = hwnd;
    pp.Windowed = FALSE;
    pp.FullScreen_RefreshRateInHz = 60;
    pp.PresentationInterval = D3DPRESENT_INTERVAL_IMMEDIATE;
    hr = IDirect3D9_CreateDevice(d3d, D3DADAPTER_DEFAULT, D3DDEVTYPE_HAL, hwnd, D3DCREATE_HARDWARE_VERTEXPROCESSING,
                                 &pp, &dev);
    if (FAILED(hr)) { result(0, name, "CreateDevice %#lx", hr); goto done; }
    cx = GetSystemMetrics(SM_CXSCREEN);
    if (cx != 1280) result(0, name, "fullscreen device: screen %d wide, want 1280", cx);
    for (i = 0; i < 4; i++) IDirect3DDevice9_Clear(dev, 1, &rects[i], D3DCLEAR_TARGET, colors[i], 1.0f, 0);
    hr = IDirect3DDevice9_Present(dev, NULL, NULL, NULL, NULL);
    if (FAILED(hr)) { result(0, name, "Present %#lx", hr); goto done; }
    pump(600);
    check_mode_frame(name, hwnd, 1280, 720);
done:
    if (dev) IDirect3DDevice9_Release(dev);
    IDirect3D9_Release(d3d);
    pump(300);
    cx = GetSystemMetrics(SM_CXSCREEN);
    result(cx == (int)W, "d3d9-restore", "screen %d wide after Release, want %u", cx, W);
    DestroyWindow(hwnd);
}

/* ---------- Mac-aspect modes and DPI ---------- */

static void leg_macmodes(unsigned dpi_native)
{
    static const unsigned pct[4] = {75, 67, 59, 50};
    UINT dx = 0, dy = 0, d0 = 0;
    int i, all = 1;
    char got[256] = "";
    HMONITOR mon;
    for (i = 0; i < 4; i++)
    {
        unsigned w = (unsigned)((unsigned long long)W * pct[i] / 100) & ~1u;
        unsigned h = (unsigned)((unsigned long long)H * pct[i] / 100) & ~1u;
        BOOL has = has_mode(w, h);
        all &= has;
        snprintf(got + strlen(got), sizeof(got) - strlen(got), " %ux%u=%d", w, h, has);
    }
    result(all, "macmodes", "%s", got);
    leg_cursor_mode(640, 480);
    leg_cursor_mode(800, 600);
    mon = MonitorFromPoint((POINT){0, 0}, MONITOR_DEFAULTTOPRIMARY);
    GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &d0, &dy);
    if (set_mode(1280, 720) != DISP_CHANGE_SUCCESSFUL) { result(0, "mode-dpi", "mode 1280x720 refused"); return; }
    pump(200);
    mon = MonitorFromPoint((POINT){0, 0}, MONITOR_DEFAULTTOPRIMARY);
    GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &dx, &dy);
    result(d0 == dpi_native && dx == 96, "mode-dpi", "native %u (want %u), in 1280x720 %u (want 96)", d0, dpi_native, dx);
    restore_mode();
}

/* ---------- performance mode ---------- */

/* VMMATE_PERFMODE=spatial in the session: the desktop process set the pct % Mac-aspect mode before
 * this process started (docs/designs/perfmode.md section 2, PM3) */
static void leg_perfmode(unsigned pct)
{
    unsigned w = (unsigned)((unsigned long long)W * pct / 100) & ~1u;
    unsigned h = (unsigned)((unsigned long long)H * pct / 100) & ~1u;
    DEVMODEW m = {.dmSize = sizeof(m)};
    EnumDisplaySettingsW(NULL, ENUM_CURRENT_SETTINGS, &m);
    result(m.dmPelsWidth == w && m.dmPelsHeight == h, "perfmode-mode", "current %lux%lu, want %ux%u (%u %%)",
           m.dmPelsWidth, m.dmPelsHeight, w, h, pct);
    result(GetSystemMetrics(SM_CXSCREEN) == (int)w, "perfmode-metrics", "screen %d wide, want %u",
           GetSystemMetrics(SM_CXSCREEN), w);
}

int main(int argc, char **argv)
{
    const char *leg = argc > 1 ? argv[1] : "main";
    W = argc > 2 ? (unsigned)atoi(argv[2]) : 1920;
    H = argc > 3 ? (unsigned)atoi(argv[3]) : 1080;
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    printf("dispmodes %s screen %ux%u (metrics %dx%d)\n", leg, W, H, GetSystemMetrics(SM_CXSCREEN),
           GetSystemMetrics(SM_CYSCREEN));
    if (strcmp(leg, "native") && strcmp(leg, "perfmode") && (GetSystemMetrics(SM_CXSCREEN) != (int)W || GetSystemMetrics(SM_CYSCREEN) != (int)H))
    {
        /* every later check assumes this screen (VMMATE_SCREEN did not reach the engine) */
        result(0, "screen", "metrics %dx%d, want %ux%u", GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN),
               W, H);
        printf("DISPMODES-RESULT pass=%d fail=%d\n", pass, fail);
        return 1;
    }
    if (!strcmp(leg, "main"))
    {
        leg_modes();
        leg_cds_cursor();
        leg_cursor_mode(640, 480);
        leg_cursor_mode(800, 600);
        leg_d3d11_mode("d3d11-mode", 1280, 720);
        leg_d3d11_mode("d3d11-pillar", 1024, 768);
        leg_d3d11_native("d3d11-stretch", 640, 360, FALSE);
        leg_d3d11_native("d3d11-aspect", 480, 360, TRUE);
        leg_d3d9();
        /* left set for the restorer (dispmodes.exe native) */
        result(set_mode(1024, 768) == DISP_CHANGE_SUCCESSFUL, "leave-mode", "1024x768 set at exit");
    }
    else if (!strcmp(leg, "native"))
    {
        int cx = GetSystemMetrics(SM_CXSCREEN), cy = GetSystemMetrics(SM_CYSCREEN);
        result(cx == (int)W && cy == (int)H, "restored", "screen %dx%d, want %ux%u", cx, cy, W, H);
    }
    else if (!strcmp(leg, "macmodes"))
        leg_macmodes(argc > 4 ? (unsigned)atoi(argv[4]) : 96);
    else if (!strcmp(leg, "perfmode"))
        leg_perfmode(argc > 4 ? (unsigned)atoi(argv[4]) : 67);
    else
        result(0, "args", "unknown leg %s", leg);
    printf("DISPMODES-RESULT pass=%d fail=%d\n", pass, fail);
    fflush(stdout);
    return fail ? 1 : 0;
}
