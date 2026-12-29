/* nprobe 1: the Windows probe for section N of d3d9-tables (docs/specs/d3d9-tables-n.md), entries WP-40 to WP-44 of
 * docs/specs/windows-probes-no.md (parts A to E). Our own probe, written from Microsoft's documentation only.
 * Pages fetched and read for this probe (learn.microsoft.com):
 *   Direct3DCreate9Ex, IDirect3D9::CreateDevice, IDirect3D9Ex::CreateDeviceEx, IDirect3D9::EnumAdapterModes,
 *   IDirect3D9::CheckDeviceMultiSampleType, IDirect3DDevice9::Reset, IDirect3DDevice9Ex::ResetEx,
 *   IDirect3DDevice9Ex::CheckDeviceState, IDirect3DSwapChain9::GetPresentParameters, and of IDirect3DDevice9:
 *   TestCooperativeLevel, CreateAdditionalSwapChain, GetSwapChain, GetBackBuffer, GetRenderTarget,
 *   GetDepthStencilSurface, SetCursorProperties, ShowCursor, CreateOffscreenPlainSurface, CreateStateBlock,
 *   CreateQuery, StretchRect, GetRenderTargetData; D3DPRESENT_PARAMETERS, D3DDISPLAYMODEEX, D3DSWAPEFFECT,
 *   D3DPRESENT, D3DPRESENTFLAG, D3DCREATE, D3DADAPTER_IDENTIFIER9, D3DVERTEXELEMENT9, D3DVIEWPORT9, D3DFVF, Lost
 *   Devices (Direct3D 9); WM_ACTIVATEAPP, SetForegroundWindow, GetActiveWindow, GetCursor, SetWindowLongPtrW,
 *   GetWindowLongPtrW, CallWindowProcW, ChangeDisplaySettingsW, GetUserObjectInformationW, USEROBJECTFLAGS,
 *   GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO, RtlGetVersion; PE Format (the export directory, address,
 *   name pointer and ordinal tables); the driver kit's Shader Code Format pages (Version Token, Instruction Token,
 *   Destination Parameter Token, Source Parameter Token, DCL Instruction Format, End Token,
 *   D3DSHADER_PARAM_REGISTER_TYPE) for the vs_1_1 tokens; and, in Microsoft's DirectX-Specs,
 *   d3d/TranslationLayerResourceInterop.md for D3D9ON12_ARGS, Direct3DCreate9On12Ex and Direct3DCreate9On12
 *   (declared here: the compiler's headers do not have them).
 * Calls used as the SDK header declares them, from memory of Microsoft's pages, not re-read:
 *   Direct3DCreate9; IUnknown's QueryInterface, AddRef and Release; of IDirect3D9 and IDirect3D9Ex: GetAdapterCount,
 *   GetAdapterIdentifier, GetAdapterDisplayMode, GetAdapterModeCount, GetAdapterModeCountEx, EnumAdapterModesEx
 *   (with D3DDISPLAYMODEFILTER); of IDirect3DDevice9: Present, Clear, GetDeviceCaps (D3DCAPS9),
 *   GetNumberOfSwapChains, CreateTexture, CreateCubeTexture, CreateVolumeTexture, CreateVertexBuffer,
 *   CreateIndexBuffer, CreateRenderTarget, CreateDepthStencilSurface, CreateVertexShader, CreateVertexDeclaration,
 *   BeginStateBlock, EndStateBlock, SetRenderTarget, SetDepthStencilSurface, SetStreamSource, SetIndices, and the
 *   Set and Get calls for a render state, a sampler state, a transform, the viewport, the scissor rectangle, a
 *   texture, the FVF and the vertex shader; IDirect3DTexture9::GetSurfaceLevel, IDirect3DSurface9::LockRect and
 *   UnlockRect; and the Win32 calls not named above: GetForegroundWindow, EnumDisplaySettingsW, the window, window
 *   class and message calls (CreateWindowExW, SendMessageW, PeekMessageW, MsgWaitForMultipleObjects, GetWindowRect,
 *   IsIconic, IsWindowVisible and the like), and the process, event, file mapping, module and exception filter calls
 *   of the harness.
 * Output: header lines start with '#'; every other line is "<part><step> <case> key=value ...", HRESULTs and DWORDs
 * as 8 hex digits, "na" for a call that was not made. stdout is unbuffered. The probe runs itself as a child; every
 * case passes want(), which numbers the cases, so that after a case that crashes or hangs (30 s) the parent prints
 * the case's line as far as it got, with "crashed code=..." or "hung", and starts a child after that case. Cases
 * marked "own child" run alone in a child. Part C's message lines: the window procedures only fill a ring, which is
 * printed after each call returns, so the "msg" lines before a line arrived during the calls that line reports
 * (messages are also dispatched from the queue after each call). In a "same" arrangement the one window is "focus".
 * The last line is "# nprobe done". Build: see run.sh. */
#define COBJMACROS
#include <windows.h>
#include <initguid.h>
#include <d3d9.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define X(v) ((unsigned long)(v))
#define CASE_MS 30000
#define NRING 400
#define SWVP D3DCREATE_SOFTWARE_VERTEXPROCESSING

/* Microsoft DirectX-Specs, "D3D9 Device Creation" */
typedef struct { BOOL Enable9On12; IUnknown *pD3D12Device; IUnknown *ppD3D12Queues[2]; UINT NumQueues; UINT NodeMask; } NP_ON12_ARGS;
typedef HRESULT (WINAPI *np_on12ex_fn)(UINT, NP_ON12_ARGS *, UINT, IDirect3D9Ex **);
typedef IDirect3D9 *(WINAPI *np_on12_fn)(UINT, NP_ON12_ARGS *, UINT);

/* vs_1_1; dcl_position v0; mov oPos, v0 (Shader Code Format: no instruction length below 2_0) */
static const DWORD vs11[] = {0xFFFE0101, 0x0000001F, 0x80000000, 0x900F0000, 0x00000001, 0xC00F0000, 0x90E40000, 0x0000FFFF};

/* ------------------------------------------------------------------ the gate, the line and the message ring */
struct msg { unsigned char win; unsigned short id; unsigned long long wp, lp; };
struct progress {
    LONG idx, done, reported, restart, beat; /* shared with the parent */
    LONG cdead; /* the part C arrangement whose device is being made again in a resumed child; kept across children */
    LONG mcount, mprinted, mdropped;
    char line[1024], mpfx[48], mstep[8];
    struct msg ring[NRING];
};
static struct progress *prog;
static LONG ncase, from, ran, own_ran;
static DWORD main_tid;
static void finish(int code);

static void flush_ring(void)
{
    for (LONG i = 0; i < prog->mcount && i < NRING; i++) {
        const struct msg *e = &prog->ring[i];
        if (prog->mprinted >= NRING) { prog->mdropped++; continue; }
        prog->mprinted++;
        printf("%s win=%s id=%04x wp=%08llx lp=%08llx\n", prog->mpfx, e->win ? "dev" : "focus", e->id, e->wp, e->lp);
    }
    prog->mcount = 0;
}

static void end_step(void)
{
    if (!prog->mpfx[0]) return;
    flush_ring();
    if (prog->mdropped) printf("%s msg-dropped n=%ld\n", prog->mstep, (long)prog->mdropped);
    prog->mprinted = prog->mdropped = 0;
    prog->mpfx[0] = 0;
}

static int gate(int own, const char *fmt, va_list ap)
{
    LONG i = ncase++;
    if (i < from) return 0;
    if (own_ran || (own && ran)) { prog->restart = i; finish(3); }
    vsnprintf(prog->line, sizeof(prog->line), fmt, ap);
    prog->done = 0;
    prog->idx = i;
    prog->beat++;
    ran++;
    own_ran = own;
    return 1;
}
static int want(const char *fmt, ...) { va_list ap; int r; va_start(ap, fmt); r = gate(0, fmt, ap); va_end(ap); return r; }
static int want_own(const char *fmt, ...) { va_list ap; int r; va_start(ap, fmt); r = gate(1, fmt, ap); va_end(ap); return r; }

/* a further line of the same case */
static void cont(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(prog->line, sizeof(prog->line), fmt, ap);
    va_end(ap);
    prog->done = 0;
    prog->beat++;
}

/* append " key=value ..." to the case's line; the parent prints the line as far as it got when the case dies */
static void L(const char *fmt, ...)
{
    size_t n = strlen(prog->line);
    va_list ap;
    if (n + 2 >= sizeof(prog->line)) return;
    prog->line[n++] = ' ';
    va_start(ap, fmt);
    vsnprintf(prog->line + n, sizeof(prog->line) - n, fmt, ap);
    va_end(ap);
}

static void emit(void) { printf("%s\n", prog->line); prog->done = 1; prog->beat++; }

static const char *h8(int ok, unsigned long v)
{
    static char buf[8][12];
    static int n;
    char *b = buf[n++ & 7];
    if (ok) snprintf(b, 12, "%08lx", v); else strcpy(b, "na");
    return b;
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
    end_step();
    printf("%s crashed code=%08lx at=%s+%lx thread=%s\n", prog->done ? "# nprobe outside a case:" : prog->line,
           X(e->ExceptionRecord->ExceptionCode), base ? base + 1 : name, X((ULONG_PTR)a - (ULONG_PTR)m),
           GetCurrentThreadId() == main_tid ? "main" : "other");
    prog->reported = 1;
    TerminateProcess(GetCurrentProcess(), e->ExceptionRecord->ExceptionCode);
    return EXCEPTION_EXECUTE_HANDLER;
}

/* ------------------------------------------------------------------ windows, objects, the device in use */
enum { K9, K9EX, K9EXC };
static const char *const knames[] = {"9", "9ex", "9exc"};
static HWND win0; /* the probe's first window; "other" in A8 and part C */
static BOOL sfw0;
static int fg_attach = -1, fg_input = -1, c_fg = -1; /* -1: not tried */
static UINT desk_w, desk_h, desk_hz;
static D3DFORMAT desk_fmt = D3DFMT_X8R8G8B8;
static IDirect3D9 *o9;
static IDirect3D9Ex *oex;
static HRESULT oex_hr = E_FAIL;
static int o9_tried, oex_tried;
static struct { int kind, autods, dirty; HWND win; IDirect3DDevice9 *dev; IDirect3DDevice9Ex *ex; HRESULT hr; IDirect3DTexture9 *tex; } D;

static void drain(void)
{
    MSG m;
    for (int i = 0; i < 2000 && PeekMessageW(&m, NULL, 0, 0, PM_REMOVE); i++) { TranslateMessage(&m); DispatchMessageW(&m); }
}

/* dispatch messages for ms milliseconds, or until h is signalled; returns 1 when it was */
static int pump(DWORD ms, HANDLE h)
{
    DWORD t0 = GetTickCount(), el;
    while ((el = GetTickCount() - t0) < ms) {
        DWORD r = MsgWaitForMultipleObjects(h ? 1 : 0, h ? &h : NULL, FALSE, ms - el, QS_ALLINPUT);
        if (h && r == WAIT_OBJECT_0) return 1;
        drain();
    }
    return 0;
}

static HWND mkwin(const wchar_t *cls, DWORD ex, DWORD style, int x, int y, int w, int h)
{
    HWND wnd = CreateWindowExW(ex, cls, L"nprobe", style, x, y, w, h, NULL, NULL, GetModuleHandleW(NULL), NULL);
    if (wnd) ShowWindow(wnd, SW_SHOW);
    drain();
    return wnd;
}

static void curmode(UINT *w, UINT *h)
{
    DEVMODEW dm;
    memset(&dm, 0, sizeof(dm));
    dm.dmSize = sizeof(dm);
    *w = *h = 0;
    if (EnumDisplaySettingsW(NULL, ENUM_CURRENT_SETTINGS, &dm)) { *w = dm.dmPelsWidth; *h = dm.dmPelsHeight; }
}

static void restore_mode(void)
{
    UINT w, h;
    curmode(&w, &h);
    if (desk_w && (w != desk_w || h != desk_h)) ChangeDisplaySettingsW(NULL, 0);
}

static IDirect3D9 *get9(void)
{
    if (!o9_tried) {
        o9_tried = 1;
        o9 = Direct3DCreate9(D3D_SDK_VERSION);
        if (!o9) printf("# Direct3DCreate9 returned NULL\n");
    }
    return o9;
}

static IDirect3D9Ex *getex(void)
{
    if (!oex_tried) {
        oex_tried = 1;
        oex_hr = Direct3DCreate9Ex(D3D_SDK_VERSION, &oex);
        if (FAILED(oex_hr)) { oex = NULL; printf("# Direct3DCreate9Ex hr=%08lx\n", X(oex_hr)); }
    }
    return oex;
}

static IDirect3D9 *d3d_of(int kind) { return kind == K9 ? get9() : (IDirect3D9 *)getex(); }

static void common(D3DPRESENT_PARAMETERS *pp, HWND w)
{
    memset(pp, 0, sizeof(*pp));
    pp->Windowed = TRUE;
    pp->BackBufferWidth = 640;
    pp->BackBufferHeight = 480;
    pp->BackBufferFormat = D3DFMT_X8R8G8B8;
    pp->BackBufferCount = 1;
    pp->SwapEffect = D3DSWAPEFFECT_DISCARD;
    pp->hDeviceWindow = w;
}

/* fm is used by kind 9ex only, and must be NULL for a windowed device */
static HRESULT mkdev(int kind, HWND focus, DWORD flags, D3DPRESENT_PARAMETERS *pp, D3DDISPLAYMODEEX *fm, IDirect3DDevice9 **out)
{
    IDirect3D9 *o = d3d_of(kind);
    *out = NULL;
    if (!o) return kind == K9 ? E_FAIL : oex_hr;
    if (kind == K9EX) {
        IDirect3DDevice9Ex *e = NULL;
        HRESULT hr = IDirect3D9Ex_CreateDeviceEx(oex, 0, D3DDEVTYPE_HAL, focus, flags, pp, fm, &e);
        *out = (IDirect3DDevice9 *)e;
        return hr;
    }
    return IDirect3D9_CreateDevice(o, 0, D3DDEVTYPE_HAL, focus, flags, pp, out);
}

static void devpp(D3DPRESENT_PARAMETERS *pp)
{
    common(pp, D.win);
    if (D.autods) { pp->EnableAutoDepthStencil = TRUE; pp->AutoDepthStencilFormat = D3DFMT_D24S8; }
}

static void dev_drop(void)
{
    if (D.tex) IDirect3DTexture9_Release(D.tex);
    if (D.ex) IDirect3DDevice9Ex_Release(D.ex);
    if (D.dev) IDirect3DDevice9_Release(D.dev);
    if (D.win) DestroyWindow(D.win);
    memset(&D, 0, sizeof(D));
}

/* a new windowed device of this kind on a new window of 640 x 480 */
static IDirect3DDevice9 *dev_new(int kind, int autods)
{
    D3DPRESENT_PARAMETERS pp;
    dev_drop();
    D.kind = kind;
    D.autods = autods;
    if (!d3d_of(kind)) { D.hr = kind == K9 ? E_FAIL : oex_hr; return NULL; }
    D.win = mkwin(L"nprobe_w", 0, WS_OVERLAPPEDWINDOW, 80, 80, 640, 480);
    devpp(&pp);
    D.hr = mkdev(kind, D.win, SWVP, &pp, NULL, &D.dev);
    if (D.dev && kind != K9 && FAILED(IDirect3DDevice9_QueryInterface(D.dev, &IID_IDirect3DDevice9Ex, (void **)&D.ex))) D.ex = NULL;
    return D.dev;
}

static IDirect3DDevice9 *usedev(int kind)
{
    if (!D.dev || D.kind != kind || D.dirty || D.autods) dev_new(kind, 0);
    return D.dev;
}

static void nodev(void) { L("device=none create=%08lx", X(D.hr)); emit(); }

static HRESULT recover(void)
{
    D3DPRESENT_PARAMETERS pp;
    HRESULT hr;
    devpp(&pp);
    hr = IDirect3DDevice9_Reset(D.dev, &pp);
    if (FAILED(hr)) D.dirty = 1;
    return hr;
}

static ULONG refs(IUnknown *u) { IUnknown_AddRef(u); return IUnknown_Release(u); }

/* ------------------------------------------------------------------ header */
static const char *tri(int v) { return v < 0 ? "na" : v ? "1" : "0"; }

/* SetForegroundWindow; when the window is still not the foreground window, again with the input of the foreground
 * window's thread attached (fg_attach), then around a synthetic F24 key press (fg_input) (item 2) */
static BOOL fg_take(HWND w)
{
    BOOL first = SetForegroundWindow(w), ok;
    HWND f;
    DWORD ft, me = GetCurrentThreadId();
    INPUT in[2];
    UINT sent;
    fg_attach = fg_input = -1;
    drain();
    if (GetForegroundWindow() == w) return first;
    f = GetForegroundWindow();
    ft = f ? GetWindowThreadProcessId(f, NULL) : 0;
    if (ft && ft != me && AttachThreadInput(me, ft, TRUE)) {
        fg_attach = SetForegroundWindow(w) ? 1 : 0;
        AttachThreadInput(me, ft, FALSE);
    } else fg_attach = 0;
    drain();
    if (GetForegroundWindow() == w) return first;
    memset(in, 0, sizeof(in));
    in[0].type = in[1].type = INPUT_KEYBOARD;
    in[0].ki.wVk = in[1].ki.wVk = VK_F24;
    in[1].ki.dwFlags = KEYEVENTF_KEYUP;
    sent = SendInput(1, &in[0], sizeof(INPUT));
    ok = SetForegroundWindow(w);
    sent += SendInput(1, &in[1], sizeof(INPUT));
    fg_input = sent == 2 && ok;
    drain();
    return first;
}

static void header(void)
{
    typedef LONG (WINAPI *rtlver_fn)(OSVERSIONINFOW *);
    rtlver_fn rtl = (rtlver_fn)(void *)GetProcAddress(GetModuleHandleA("ntdll.dll"), "RtlGetVersion");
    OSVERSIONINFOW vi;
    SYSTEMTIME st;
    wchar_t path[MAX_PATH];
    DWORD dummy, size;
    USEROBJECTFLAGS uof = {0};
    HMODULE m = GetModuleHandleA("d3d9.dll");
    char apath[MAX_PATH] = "";
    IDirect3D9 *o;

    emit(); /* "# nprobe 1" */
    GetSystemTime(&st);
    cont("# arch=%s date=%04u-%02u-%02uT%02u:%02u:%02uZ", sizeof(void *) == 8 ? "x86_64" : "x86", st.wYear, st.wMonth, st.wDay,
         st.wHour, st.wMinute, st.wSecond);
    emit();
    memset(&vi, 0, sizeof(vi));
    vi.dwOSVersionInfoSize = sizeof(vi);
    cont("# windows");
    if (rtl && rtl(&vi) >= 0) L("version=%lu.%lu build=%lu", X(vi.dwMajorVersion), X(vi.dwMinorVersion), X(vi.dwBuildNumber));
    else L("version=na");
    emit();
    if (m) GetModuleFileNameA(m, apath, MAX_PATH);
    cont("# d3d9.dll");
    if (m && GetModuleFileNameW(m, path, MAX_PATH) && (size = GetFileVersionInfoSizeW(path, &dummy))) {
        void *blk = malloc(size), *p = NULL;
        UINT len = 0;
        if (blk && GetFileVersionInfoW(path, 0, size, blk) && VerQueryValueW(blk, L"\\", &p, &len) && len >= sizeof(VS_FIXEDFILEINFO)) {
            const VS_FIXEDFILEINFO *f = p;
            L("version=%lu.%lu.%lu.%lu", X(HIWORD(f->dwFileVersionMS)), X(LOWORD(f->dwFileVersionMS)),
              X(HIWORD(f->dwFileVersionLS)), X(LOWORD(f->dwFileVersionLS)));
        } else L("version=na");
        free(blk);
    } else L("version=na");
    L("path=%s", apath[0] ? apath : "na");
    emit();
    o = get9();
    cont("# adapters");
    if (o) {
        D3DADAPTER_IDENTIFIER9 id;
        D3DDISPLAYMODE dm;
        HRESULT hr;
        L("count=%u", IDirect3D9_GetAdapterCount(o));
        emit();
        memset(&id, 0, sizeof(id));
        hr = IDirect3D9_GetAdapterIdentifier(o, 0, 0, &id);
        cont("# adapter0 hr=%08lx Driver=\"%.511s\" Description=\"%.511s\"", X(hr), id.Driver, id.Description);
        emit();
        cont("# adapter0 VendorId=%08lx DeviceId=%08lx SubSysId=%08lx Revision=%08lx DriverVersion=%08lx%08lx", X(id.VendorId),
             X(id.DeviceId), X(id.SubSysId), X(id.Revision), X(id.DriverVersion.HighPart), X(id.DriverVersion.LowPart));
        emit();
        memset(&dm, 0, sizeof(dm));
        hr = IDirect3D9_GetAdapterDisplayMode(o, 0, &dm);
        cont("# mode hr=%08lx %ux%u refresh=%u format=%u", X(hr), dm.Width, dm.Height, dm.RefreshRate, (unsigned)dm.Format);
    } else L("count=na");
    emit();
    cont("# session WSF_VISIBLE=");
    if (GetUserObjectInformationW(GetProcessWindowStation(), UOI_FLAGS, &uof, sizeof(uof), &dummy))
        snprintf(prog->line + strlen(prog->line), 8, "%d", (uof.dwFlags & WSF_VISIBLE) ? 1 : 0);
    else strcat(prog->line, "na");
    emit();
    cont("# foreground SetForegroundWindow=%d fg_is_window=%d attach=%s input=%s", sfw0 ? 1 : 0, GetForegroundWindow() == win0,
         tri(fg_attach), tri(fg_input));
    emit();
}

/* ------------------------------------------------------------------ part A */
static const IMAGE_EXPORT_DIRECTORY *exports(HMODULE m)
{
    const BYTE *b = (const BYTE *)m;
    const IMAGE_DOS_HEADER *dos = (const IMAGE_DOS_HEADER *)b;
    const IMAGE_NT_HEADERS *nt;
    const IMAGE_DATA_DIRECTORY *dd;
    if (!m || dos->e_magic != IMAGE_DOS_SIGNATURE) return NULL;
    nt = (const IMAGE_NT_HEADERS *)(b + dos->e_lfanew);
    if (nt->Signature != IMAGE_NT_SIGNATURE) return NULL;
    dd = &nt->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_EXPORT];
    if (!dd->VirtualAddress || !dd->Size) return NULL;
    return (const IMAGE_EXPORT_DIRECTORY *)(b + dd->VirtualAddress);
}

/* the name of the export address table entry with this index, or NULL */
static const char *exp_name(HMODULE m, const IMAGE_EXPORT_DIRECTORY *e, DWORD index)
{
    const DWORD *names = (const DWORD *)((const BYTE *)m + e->AddressOfNames);
    const WORD *ords = (const WORD *)((const BYTE *)m + e->AddressOfNameOrdinals);
    for (DWORD i = 0; i < e->NumberOfNames; i++)
        if (ords[i] == index) return (const char *)m + names[i];
    return NULL;
}

static void a1_exports(HMODULE m)
{
    const IMAGE_EXPORT_DIRECTORY *e = exports(m);
    if (e) {
        const DWORD *fn = (const DWORD *)((const BYTE *)m + e->AddressOfFunctions);
        for (DWORD i = 0; i < e->NumberOfFunctions; i++) {
            const char *n;
            if (!fn[i]) continue;
            n = exp_name(m, e, i);
            cont("A1 export ord=%lu name=%s", X(e->Base + i), n ? n : "-");
            emit();
        }
    } else printf("# A1 export: no export directory\n");
    prog->done = 1;
}

#ifdef __i386__
/* call fn with eight words on the stack (arg, then seven zeros); *removed = the bytes the callee took off */
static DWORD __attribute__((noinline)) call8(void *fn, DWORD arg, DWORD *removed)
{
    DWORD ret, diff, c = arg;
    __asm__ __volatile__(
        "movl %%esp, %%esi\n\t"
        "pushl $0\n\tpushl $0\n\tpushl $0\n\tpushl $0\n\tpushl $0\n\tpushl $0\n\tpushl $0\n\t"
        "pushl %%ecx\n\t"
        "movl %%esp, %%edi\n\t"
        "call *%%eax\n\t"
        "movl %%esp, %%edx\n\t"
        "subl %%edi, %%edx\n\t"
        "movl %%esi, %%esp\n\t"
        : "=a"(ret), "=d"(diff), "+c"(c)
        : "a"(fn)
        : "esi", "edi", "memory", "cc");
    *removed = diff;
    return ret;
}
#endif

/* the two undocumented exports, each in its own child; the line grows call by call */
static void a1_call(void *fn, int nargs)
{
    for (int a = 0; a < nargs; a++) {
#ifdef __i386__
        DWORD removed = 0, r = call8(fn, (DWORD)a, &removed);
        if (!a) L("argbytes=%lu", X(removed));
        L("ret%d=%08lx", a, X(r));
#else
        ULONG_PTR r;
        if (!a) L("argbytes=na");
        r = ((ULONG_PTR (*)(ULONG_PTR))fn)((ULONG_PTR)a);
        L("ret%d=%08lx", a, X(r));
#endif
    }
}

static void a1_calls(HMODULE m)
{
    for (int c = 0; c < 2; c++) { /* two child processes: a return that moves with the process is seen next to base (NX-3, NX-4) */
        if (want_own("A1 shim%s", c ? "-b" : "")) {
            void *fn = m ? (void *)GetProcAddress(m, "Direct3D9EnableMaximizedWindowedModeShim") : NULL;
            L("present=%d", fn != NULL);
            if (fn) a1_call(fn, 3); else L("argbytes=na ret0=na ret1=na ret2=na");
            L("base=%08lx", X((ULONG_PTR)m));
            emit();
        }
        if (want_own("A1 ord16%s", c ? "-b" : "")) {
            const IMAGE_EXPORT_DIRECTORY *e = exports(m);
            void *fn = m ? (void *)GetProcAddress(m, (LPCSTR)(ULONG_PTR)16) : NULL;
            L("present=%d named=%d", fn != NULL, e && 16 >= e->Base && 16 - e->Base < e->NumberOfFunctions && exp_name(m, e, 16 - e->Base));
            if (fn) a1_call(fn, 3); else L("argbytes=na ret0=na ret1=na ret2=na");
            L("base=%08lx", X((ULONG_PTR)m));
            emit();
        }
    }
}

static void a2(HMODULE m)
{
    np_on12ex_fn fex = m ? (np_on12ex_fn)(void *)GetProcAddress(m, "Direct3DCreate9On12Ex") : NULL;
    np_on12_fn f9 = m ? (np_on12_fn)(void *)GetProcAddress(m, "Direct3DCreate9On12") : NULL;
    if (want("A2 on12ex")) { L("present=%d", fex != NULL); emit(); }
    if (want("A2 on12")) { L("present=%d", f9 != NULL); emit(); }
    if (want("A2 on12ex n=0")) {
        IDirect3D9Ex *p = NULL, *q = NULL;
        if (fex) {
            HRESULT hr = fex(D3D_SDK_VERSION, NULL, 0, &p), qhr = E_FAIL;
            L("hr=%08lx obj=%d", X(hr), p != NULL);
            if (p) qhr = IDirect3D9Ex_QueryInterface(p, &IID_IDirect3D9Ex, (void **)&q);
            L("qi_ex=%s", h8(p != NULL, X(qhr)));
            if (p && SUCCEEDED(qhr) && q) IDirect3D9Ex_Release(q);
            if (p) IDirect3D9Ex_Release(p);
        } else L("hr=na obj=0 qi_ex=na");
        emit();
    }
    if (want("A2 on12ex n=1 enable=0")) {
        NP_ON12_ARGS args, zero;
        IDirect3D9Ex *p = NULL;
        memset(&args, 0, sizeof(args));
        memset(&zero, 0, sizeof(zero));
        if (fex) {
            IDirect3D9Ex *q = NULL;
            HRESULT hr = fex(D3D_SDK_VERSION, &args, 1, &p), qhr = E_FAIL;
            L("hr=%08lx obj=%d entry_changed=%d", X(hr), p != NULL, memcmp(&args, &zero, sizeof(args)) != 0);
            if (p) qhr = IDirect3D9Ex_QueryInterface(p, &IID_IDirect3D9Ex, (void **)&q);
            L("qi_ex=%s", h8(p != NULL, X(qhr)));
            if (p && SUCCEEDED(qhr) && q) IDirect3D9Ex_Release(q);
            if (p) IDirect3D9Ex_Release(p);
        } else L("hr=na obj=0 entry_changed=na qi_ex=na");
        emit();
    }
    if (want_own("A2 on12ex out=null")) {
        L("hr=%s", fex ? h8(1, X(fex(D3D_SDK_VERSION, NULL, 0, NULL))) : "na");
        emit();
    }
    if (want("A2 on12 n=0")) {
        IDirect3D9 *p = f9 ? f9(D3D_SDK_VERSION, NULL, 0) : NULL;
        IDirect3D9Ex *q = NULL;
        HRESULT qhr = E_FAIL;
        L("obj=%d", p != NULL);
        if (p) qhr = IDirect3D9_QueryInterface(p, &IID_IDirect3D9Ex, (void **)&q);
        L("qi_ex=%s", h8(p != NULL, X(qhr)));
        if (p && SUCCEEDED(qhr) && q) IDirect3D9Ex_Release(q);
        if (p) IDirect3D9_Release(p);
        emit();
    }
}

static const char *const a4names[] = {"d3d", "dev", "sc", "sc2"};

/* a referenced object for A4, or NULL */
static IUnknown *a4_obj(int kind, int o)
{
    IDirect3DDevice9 *d;
    IDirect3DSwapChain9 *sc = NULL;
    D3DPRESENT_PARAMETERS pp;
    if (o == 0) {
        IDirect3D9 *x = d3d_of(kind);
        if (x) IDirect3D9_AddRef(x);
        return (IUnknown *)x;
    }
    if (!(d = usedev(kind))) return NULL;
    if (o == 1) { IDirect3DDevice9_AddRef(d); return (IUnknown *)d; }
    if (o == 2) { if (FAILED(IDirect3DDevice9_GetSwapChain(d, 0, &sc))) sc = NULL; return (IUnknown *)sc; }
    devpp(&pp);
    if (FAILED(IDirect3DDevice9_CreateAdditionalSwapChain(d, &pp, &sc))) sc = NULL;
    return (IUnknown *)sc;
}

static void a4(void)
{
    static const GUID *const iids[] = {&IID_IDirect3D9Ex, &IID_IDirect3DDevice9Ex, &IID_IDirect3DSwapChain9Ex, &IID_IDirect3DSwapChain9Ex};
    for (int k = K9; k <= K9EXC; k++)
        for (int o = 0; o < 4; o++) {
            IUnknown *u, *p = (IUnknown *)(ULONG_PTR)0xdeadbeef;
            if (!want("A4 qi kind=%s obj=%s iid=ex", knames[k], a4names[o])) continue;
            if ((u = a4_obj(k, o))) {
                ULONG before = refs(u);
                HRESULT hr = IUnknown_QueryInterface(u, iids[o], (void **)&p);
                L("hr=%08lx ptr=%d ref_before=%lu ref_after=%lu", X(hr), p != NULL, X(before), X(refs(u)));
                if (SUCCEEDED(hr) && p && p != (IUnknown *)(ULONG_PTR)0xdeadbeef) IUnknown_Release(p);
                IUnknown_Release(u);
            } else L("hr=na ptr=na ref_before=na ref_after=na");
            emit();
        }
    for (int k = K9; k <= K9EXC; k++)
        for (int o = 0; o < 4; o++) {
            IUnknown *u;
            if (!want_own("A4 qi-null kind=%s obj=%s", knames[k], a4names[o])) continue;
            if ((u = a4_obj(k, o))) {
                L("hr=%08lx", X(IUnknown_QueryInterface(u, iids[o], NULL)));
                IUnknown_Release(u);
            } else L("hr=na");
            emit();
        }
}

static void a5(void)
{
    static const DWORD ses[] = {0, 1, 2, 3, 4, 5, 6, 0xFFFFFFFFu};
    static const UINT counts[] = {0, 1, 2, 3, 4, 30, 31};
    static const struct { DWORD se; UINT count; } cr[] = {{0, 1}, {4, 1}, {5, 1}, {6, 1}, {1, 4}, {1, 31}, {3, 2}};
    for (int k = K9; k <= K9EX; k++) {
        if (want("A5 bound-before kind=%s", knames[k])) { /* the bound key, read before any Reset (it reads 1) */
            IDirect3DDevice9 *d = usedev(k);
            IDirect3DBaseTexture9 *bt = NULL;
            if (d) {
                if (!D.tex && FAILED(IDirect3DDevice9_CreateTexture(d, 4, 4, 1, 0, D3DFMT_X8R8G8B8,
                    k == K9EX ? D3DPOOL_DEFAULT : D3DPOOL_MANAGED, &D.tex, NULL))) D.tex = NULL;
                IDirect3DDevice9_SetTexture(d, 0, (IDirect3DBaseTexture9 *)D.tex);
                if (FAILED(IDirect3DDevice9_GetTexture(d, 0, &bt))) bt = NULL;
                L("bound=%d", bt && bt == (IDirect3DBaseTexture9 *)D.tex);
                if (bt) IDirect3DBaseTexture9_Release(bt);
                emit();
            } else nodev();
        }
        for (unsigned s = 0; s < sizeof(ses) / sizeof(ses[0]); s++)
            for (unsigned c = 0; c < sizeof(counts) / sizeof(counts[0]); c++) {
                IDirect3DDevice9 *d;
                IDirect3DBaseTexture9 *bt = NULL;
                D3DPRESENT_PARAMETERS pp;
                HRESULT hr;
                if (!want("A5 reset kind=%s se=%08lx count=%u", knames[k], X(ses[s]), counts[c])) continue;
                if (!(d = usedev(k))) { nodev(); continue; }
                if (!D.tex && FAILED(IDirect3DDevice9_CreateTexture(d, 4, 4, 1, 0, D3DFMT_X8R8G8B8,
                    k == K9EX ? D3DPOOL_DEFAULT : D3DPOOL_MANAGED, &D.tex, NULL))) D.tex = NULL;
                IDirect3DDevice9_SetTexture(d, 0, (IDirect3DBaseTexture9 *)D.tex);
                devpp(&pp);
                pp.SwapEffect = (D3DSWAPEFFECT)ses[s];
                pp.BackBufferCount = counts[c];
                hr = IDirect3DDevice9_Reset(d, &pp);
                L("hr=%08lx count_after=%u w_after=%u fmt_after=%u", X(hr), pp.BackBufferCount, pp.BackBufferWidth, (unsigned)pp.BackBufferFormat);
                L("tcl=%08lx", X(IDirect3DDevice9_TestCooperativeLevel(d)));
                if (FAILED(IDirect3DDevice9_GetTexture(d, 0, &bt))) bt = NULL;
                L("bound=%d", bt && bt == (IDirect3DBaseTexture9 *)D.tex);
                if (bt) IDirect3DBaseTexture9_Release(bt);
                L("recover=%08lx", X(recover()));
                emit();
                if (SUCCEEDED(hr) && ses[s] >= 4) D.dirty = 1; /* a window that saw OVERLAY or FLIPEX is not reused */
            }
        for (unsigned i = 0; i < sizeof(cr) / sizeof(cr[0]); i++) {
            IDirect3DDevice9 *d = NULL;
            D3DPRESENT_PARAMETERS pp;
            HWND w;
            HRESULT hr;
            if (!want("A5 create kind=%s se=%08lx count=%u", knames[k], X(cr[i].se), cr[i].count)) continue;
            dev_drop();
            w = mkwin(L"nprobe_w", 0, WS_OVERLAPPEDWINDOW, 80, 80, 640, 480);
            common(&pp, w);
            pp.SwapEffect = (D3DSWAPEFFECT)cr[i].se;
            pp.BackBufferCount = cr[i].count;
            hr = mkdev(k, w, SWVP, &pp, NULL, &d);
            L("hr=%08lx count_after=%u", X(hr), pp.BackBufferCount);
            emit();
            if (d) IDirect3DDevice9_Release(d);
            if (w) DestroyWindow(w);
        }
        for (int z = 0; z < 2; z++) { /* the back buffer members left at zero: DISCARD, then swap effect 0 */
            IDirect3DDevice9 *d = NULL;
            D3DPRESENT_PARAMETERS pp;
            HWND w;
            HRESULT hr;
            if (!want("A5 create-fill kind=%s se=%08lx", knames[k], X(z ? 0 : D3DSWAPEFFECT_DISCARD))) continue;
            dev_drop();
            w = mkwin(L"nprobe_w", 0, WS_OVERLAPPEDWINDOW, 80, 80, 640, 480);
            common(&pp, w);
            pp.BackBufferWidth = pp.BackBufferHeight = pp.BackBufferCount = 0;
            pp.BackBufferFormat = D3DFMT_UNKNOWN;
            pp.SwapEffect = z ? (D3DSWAPEFFECT)0 : D3DSWAPEFFECT_DISCARD;
            hr = mkdev(k, w, SWVP, &pp, NULL, &d);
            L("hr=%08lx w_after=%u h_after=%u fmt_after=%u count_after=%u", X(hr), pp.BackBufferWidth, pp.BackBufferHeight,
              (unsigned)pp.BackBufferFormat, pp.BackBufferCount);
            emit();
            if (d) IDirect3DDevice9_Release(d);
            if (w) DestroyWindow(w);
        }
        for (int z = 0; z < 2; z++) { /* Reset with the back buffer members left at zero: swap effect 0, then 1 (NP-5) */
            IDirect3DDevice9 *d;
            D3DPRESENT_PARAMETERS pp;
            HRESULT hr;
            if (!want("A5 reset-fill kind=%s se=%08lx", knames[k], X((unsigned long)z))) continue;
            if (!(d = usedev(k))) { nodev(); continue; }
            devpp(&pp);
            pp.BackBufferWidth = pp.BackBufferHeight = pp.BackBufferCount = 0;
            pp.BackBufferFormat = D3DFMT_UNKNOWN;
            pp.SwapEffect = (D3DSWAPEFFECT)z;
            hr = IDirect3DDevice9_Reset(d, &pp);
            L("hr=%08lx w_after=%u h_after=%u fmt_after=%u count_after=%u", X(hr), pp.BackBufferWidth, pp.BackBufferHeight,
              (unsigned)pp.BackBufferFormat, pp.BackBufferCount);
            emit();
            D.dirty = 1;
        }
    }
}

static void a6(void)
{
    static const DWORD iv[] = {0, 1, 2, 3, 4, 5, 8, 16, 0x80000000u, 0x80000001u, 0xFFFFFFFFu};
    for (int k = K9; k <= K9EX; k++) {
        if (want("A6 caps kind=%s", knames[k])) {
            IDirect3DDevice9 *d = usedev(k);
            D3DCAPS9 caps;
            memset(&caps, 0, sizeof(caps));
            if (d && SUCCEEDED(IDirect3DDevice9_GetDeviceCaps(d, &caps))) { L("intervals=%08lx", X(caps.PresentationIntervals)); emit(); }
            else if (d) { L("intervals=na"); emit(); }
            else nodev();
        }
        for (unsigned i = 0; i < sizeof(iv) / sizeof(iv[0]); i++) {
            IDirect3DDevice9 *d;
            D3DPRESENT_PARAMETERS pp;
            if (!want("A6 reset kind=%s interval=%08lx", knames[k], X(iv[i]))) continue;
            if (!(d = usedev(k))) { nodev(); continue; }
            devpp(&pp);
            pp.PresentationInterval = iv[i];
            L("hr=%08lx", X(IDirect3DDevice9_Reset(d, &pp)));
            L("tcl=%08lx", X(IDirect3DDevice9_TestCooperativeLevel(d)));
            L("recover=%08lx", X(recover()));
            emit();
        }
    }
}

static void a7(void)
{
    static const char *const cases[] = {"plain", "zero", "se0", "se6", "count4", "count31", "copy2", "interval3", "interval2", "null", "fullscreen"};
    for (int k = K9; k <= K9EX; k++) {
        for (unsigned i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
            IDirect3DDevice9 *d;
            IDirect3DSwapChain9 *sc = NULL;
            D3DPRESENT_PARAMETERS pp;
            HRESULT hr;
            int null = i == 9, full = i == 10;
            if (!(null ? want_own("A7 asc kind=%s case=%s", knames[k], cases[i]) : want("A7 asc kind=%s case=%s", knames[k], cases[i]))) continue;
            if (!(d = usedev(k))) { nodev(); continue; }
            devpp(&pp);
            switch (i) {
            case 1: pp.BackBufferWidth = pp.BackBufferHeight = 0; pp.BackBufferFormat = D3DFMT_UNKNOWN; pp.BackBufferCount = 0; break;
            case 2: pp.SwapEffect = (D3DSWAPEFFECT)0; break;
            case 3: pp.SwapEffect = (D3DSWAPEFFECT)6; break;
            case 4: pp.BackBufferCount = 4; break;
            case 5: pp.BackBufferCount = 31; break;
            case 6: pp.SwapEffect = D3DSWAPEFFECT_COPY; pp.BackBufferCount = 2; break;
            case 7: pp.PresentationInterval = 3; break;
            case 8: pp.PresentationInterval = 2; break;
            case 10: pp.Windowed = FALSE; pp.BackBufferWidth = desk_w; pp.BackBufferHeight = desk_h; pp.BackBufferFormat = desk_fmt; break;
            }
            hr = IDirect3DDevice9_CreateAdditionalSwapChain(d, null ? NULL : &pp, &sc);
            if (FAILED(hr)) sc = NULL;
            L("hr=%08lx", X(hr));
            if (null) L("w_after=na h_after=na fmt_after=na count_after=na");
            else L("w_after=%u h_after=%u fmt_after=%u count_after=%u", pp.BackBufferWidth, pp.BackBufferHeight, (unsigned)pp.BackBufferFormat, pp.BackBufferCount);
            L("nsc=%u", IDirect3DDevice9_GetNumberOfSwapChains(d));
            if (full) { UINT w, h; curmode(&w, &h); L("mode=%ux%u", w, h); }
            emit();
            if (sc) IDirect3DSwapChain9_Release(sc);
            if (full) { dev_drop(); restore_mode(); }
        }
    for (int z = 0; z < 2 && k == K9; z++) { /* a failing additional swap chain with a zero member (NS-3) */
        IDirect3DDevice9 *d;
        IDirect3DSwapChain9 *sc = NULL;
        D3DPRESENT_PARAMETERS pp;
        HRESULT hr;
        if (!want("A7 asc kind=9 case=%s", z ? "zero-count4" : "zero-se0")) continue;
        if (!(d = usedev(k))) { nodev(); continue; }
        devpp(&pp);
        pp.BackBufferWidth = pp.BackBufferHeight = 0;
        pp.BackBufferFormat = D3DFMT_UNKNOWN;
        pp.BackBufferCount = z ? 4 : 0;
        pp.SwapEffect = z ? D3DSWAPEFFECT_DISCARD : (D3DSWAPEFFECT)0;
        hr = IDirect3DDevice9_CreateAdditionalSwapChain(d, &pp, &sc);
        if (FAILED(hr)) sc = NULL;
        L("hr=%08lx w_after=%u h_after=%u fmt_after=%u count_after=%u nsc=%u", X(hr), pp.BackBufferWidth, pp.BackBufferHeight,
          (unsigned)pp.BackBufferFormat, pp.BackBufferCount, IDirect3DDevice9_GetNumberOfSwapChains(d));
        emit();
        if (sc) IDirect3DSwapChain9_Release(sc);
    }
    }
}

static void a8(void)
{
    static const char *const args[] = {"null", "dev", "other", "minimized", "invalid"};
    if (want("A8 tcl kind=9")) {
        IDirect3DDevice9 *d = usedev(K9);
        if (d) { L("hr=%08lx", X(IDirect3DDevice9_TestCooperativeLevel(d))); emit(); } else nodev();
    }
    if (want("A8 deact kind=9")) {
        IDirect3DDevice9 *d = usedev(K9);
        if (d) {
            SendMessageW(D.win, WM_ACTIVATEAPP, FALSE, 0);
            L("tcl=%08lx", X(IDirect3DDevice9_TestCooperativeLevel(d)));
            L("present=%08lx", X(IDirect3DDevice9_Present(d, NULL, NULL, NULL, NULL)));
            emit();
            SendMessageW(D.win, WM_ACTIVATEAPP, TRUE, 0);
            D.dirty = 1;
        } else nodev();
    }
    for (int i = 0; i < 5; i++) {
        HWND arg;
        if (!want("A8 cds kind=9ex arg=%s", args[i])) continue;
        if (!usedev(K9EX)) { nodev(); continue; }
        if (!D.ex) { L("hr=na"); emit(); continue; }
        arg = i == 0 ? NULL : i == 2 ? win0 : i == 4 ? (HWND)(ULONG_PTR)0x12345678 : D.win;
        if (i == 3) ShowWindow(D.win, SW_MINIMIZE);
        L("hr=%08lx", X(IDirect3DDevice9Ex_CheckDeviceState(D.ex, arg)));
        emit();
        if (i == 3) { ShowWindow(D.win, SW_RESTORE); drain(); }
    }
}

static void part_a(void)
{
    HMODULE m = GetModuleHandleA("d3d9.dll");
    if (want("A1 export")) a1_exports(m);
    a2(m);
    for (int k = K9; k <= K9EXC; k++)
        if (want("A3 device kind=%s", knames[k])) { dev_new(k, 0); L("hr=%08lx", X(D.hr)); emit(); }
    a4();
    a5();
    a6();
    a7();
    a8();
    a1_calls(m);
}

/* ------------------------------------------------------------------ part B */
union obj {
    IUnknown *u; IDirect3DTexture9 *tex; IDirect3DCubeTexture9 *cube; IDirect3DVolumeTexture9 *vol; IDirect3DVertexBuffer9 *vb;
    IDirect3DIndexBuffer9 *ib; IDirect3DSurface9 *surf; IDirect3DSwapChain9 *sc; IDirect3DStateBlock9 *sb; IDirect3DQuery9 *q;
    IDirect3DVertexShader9 *vs; IDirect3DVertexDeclaration9 *decl;
};
static const char *const bobj[] = {"tex-default", "tex-managed", "tex-sysmem", "cube-default", "volume-default", "vb-default",
    "ib-default", "vb-managed", "rt", "ds", "plain-default", "plain-sysmem", "plain-scratch", "asc", "backbuffer", "autods", "sb",
    "query", "vs", "decl"};
enum { O_TEXD, O_TEXM, O_TEXS, O_CUBE, O_VOL, O_VBD, O_IBD, O_VBM, O_RT, O_DS, O_PLD, O_PLS, O_PLSC, O_ASC, O_BB, O_AUTODS, O_SB,
    O_QUERY, O_VS, O_DECL, O_COUNT };

static HRESULT mkobj(IDirect3DDevice9 *d, int o, union obj *p)
{
    static const D3DVERTEXELEMENT9 el[] = {{0, 0, D3DDECLTYPE_FLOAT3, D3DDECLMETHOD_DEFAULT, D3DDECLUSAGE_POSITION, 0}, D3DDECL_END()};
    D3DPRESENT_PARAMETERS pp;
    HRESULT hr = E_FAIL;
    p->u = NULL;
    switch (o) {
    case O_TEXD: hr = IDirect3DDevice9_CreateTexture(d, 64, 64, 1, 0, D3DFMT_X8R8G8B8, D3DPOOL_DEFAULT, &p->tex, NULL); break;
    case O_TEXM: hr = IDirect3DDevice9_CreateTexture(d, 64, 64, 1, 0, D3DFMT_X8R8G8B8, D3DPOOL_MANAGED, &p->tex, NULL); break;
    case O_TEXS: hr = IDirect3DDevice9_CreateTexture(d, 64, 64, 1, 0, D3DFMT_X8R8G8B8, D3DPOOL_SYSTEMMEM, &p->tex, NULL); break;
    case O_CUBE: hr = IDirect3DDevice9_CreateCubeTexture(d, 64, 1, 0, D3DFMT_X8R8G8B8, D3DPOOL_DEFAULT, &p->cube, NULL); break;
    case O_VOL: hr = IDirect3DDevice9_CreateVolumeTexture(d, 16, 16, 4, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_DEFAULT, &p->vol, NULL); break;
    case O_VBD: hr = IDirect3DDevice9_CreateVertexBuffer(d, 1024, 0, D3DFVF_XYZ, D3DPOOL_DEFAULT, &p->vb, NULL); break;
    case O_IBD: hr = IDirect3DDevice9_CreateIndexBuffer(d, 1024, 0, D3DFMT_INDEX16, D3DPOOL_DEFAULT, &p->ib, NULL); break;
    case O_VBM: hr = IDirect3DDevice9_CreateVertexBuffer(d, 1024, 0, D3DFVF_XYZ, D3DPOOL_MANAGED, &p->vb, NULL); break;
    case O_RT: hr = IDirect3DDevice9_CreateRenderTarget(d, 64, 64, D3DFMT_X8R8G8B8, D3DMULTISAMPLE_NONE, 0, FALSE, &p->surf, NULL); break;
    case O_DS: hr = IDirect3DDevice9_CreateDepthStencilSurface(d, 64, 64, D3DFMT_D24S8, D3DMULTISAMPLE_NONE, 0, TRUE, &p->surf, NULL); break;
    case O_PLD: hr = IDirect3DDevice9_CreateOffscreenPlainSurface(d, 64, 64, D3DFMT_X8R8G8B8, D3DPOOL_DEFAULT, &p->surf, NULL); break;
    case O_PLS: hr = IDirect3DDevice9_CreateOffscreenPlainSurface(d, 64, 64, D3DFMT_X8R8G8B8, D3DPOOL_SYSTEMMEM, &p->surf, NULL); break;
    case O_PLSC: hr = IDirect3DDevice9_CreateOffscreenPlainSurface(d, 64, 64, D3DFMT_X8R8G8B8, D3DPOOL_SCRATCH, &p->surf, NULL); break;
    case O_ASC: devpp(&pp); pp.EnableAutoDepthStencil = FALSE; hr = IDirect3DDevice9_CreateAdditionalSwapChain(d, &pp, &p->sc); break;
    case O_BB: hr = IDirect3DDevice9_GetBackBuffer(d, 0, 0, D3DBACKBUFFER_TYPE_MONO, &p->surf); break;
    case O_AUTODS: hr = IDirect3DDevice9_GetDepthStencilSurface(d, &p->surf); break;
    case O_SB: hr = IDirect3DDevice9_CreateStateBlock(d, D3DSBT_ALL, &p->sb); break;
    case O_QUERY: hr = IDirect3DDevice9_CreateQuery(d, D3DQUERYTYPE_EVENT, &p->q); break;
    case O_VS: hr = IDirect3DDevice9_CreateVertexShader(d, vs11, &p->vs); break;
    case O_DECL: hr = IDirect3DDevice9_CreateVertexDeclaration(d, el, &p->decl); break;
    }
    if (FAILED(hr)) p->u = NULL;
    return hr;
}

/* B3 and B4: the state set before the Reset */
static void b_setup(IDirect3DDevice9 *d, IDirect3DTexture9 **tex, IDirect3DVertexShader9 **vs)
{
    D3DVIEWPORT9 vp = {10, 20, 100, 50, 0.25f, 0.75f};
    RECT sc = {1, 2, 3, 4};
    D3DMATRIX w;
    memset(&w, 0, sizeof(w));
    w._11 = 2.0f;
    w._22 = w._33 = w._44 = 1.0f;
    *tex = NULL;
    *vs = NULL;
    IDirect3DDevice9_SetRenderState(d, D3DRS_ZFUNC, 8);
    IDirect3DDevice9_SetSamplerState(d, 0, D3DSAMP_MAGFILTER, 2);
    IDirect3DDevice9_SetTransform(d, D3DTS_WORLD, &w);
    IDirect3DDevice9_SetViewport(d, &vp);
    IDirect3DDevice9_SetScissorRect(d, &sc);
    if (FAILED(IDirect3DDevice9_CreateTexture(d, 4, 4, 1, 0, D3DFMT_X8R8G8B8, D3DPOOL_MANAGED, tex, NULL))) *tex = NULL;
    IDirect3DDevice9_SetTexture(d, 0, (IDirect3DBaseTexture9 *)*tex);
    IDirect3DDevice9_SetFVF(d, 0x142);
    if (FAILED(IDirect3DDevice9_CreateVertexShader(d, vs11, vs))) *vs = NULL;
    IDirect3DDevice9_SetVertexShader(d, *vs);
}

/* B3 and B4: the keys read after the Reset */
static void b_after(IDirect3DDevice9 *d, void *sc_before)
{
    DWORD z = 0, mag = 0, fvf = 0;
    D3DMATRIX w;
    D3DVIEWPORT9 vp;
    RECT r = {0, 0, 0, 0};
    IDirect3DBaseTexture9 *bt = NULL;
    IDirect3DVertexShader9 *vs = NULL;
    IDirect3DSurface9 *rt0 = NULL, *bb = NULL, *rt1 = NULL, *ds = NULL;
    IDirect3DSwapChain9 *sc = NULL;
    HRESULT h1, h2;
    memset(&w, 0, sizeof(w));
    memset(&vp, 0, sizeof(vp));
    IDirect3DDevice9_GetRenderState(d, D3DRS_ZFUNC, &z);
    IDirect3DDevice9_GetSamplerState(d, 0, D3DSAMP_MAGFILTER, &mag);
    IDirect3DDevice9_GetTransform(d, D3DTS_WORLD, &w);
    IDirect3DDevice9_GetViewport(d, &vp);
    IDirect3DDevice9_GetScissorRect(d, &r);
    L("zfunc=%lu magfilter=%lu world11=%.9g vp=%lu,%lu,%lu,%lu,%.9g,%.9g scissor=%ld,%ld,%ld,%ld", X(z), X(mag), w._11, X(vp.X), X(vp.Y),
      X(vp.Width), X(vp.Height), vp.MinZ, vp.MaxZ, (long)r.left, (long)r.top, (long)r.right, (long)r.bottom);
    if (FAILED(IDirect3DDevice9_GetTexture(d, 0, &bt))) bt = NULL;
    IDirect3DDevice9_GetFVF(d, &fvf);
    if (FAILED(IDirect3DDevice9_GetVertexShader(d, &vs))) vs = NULL;
    L("tex0=%d fvf=%08lx vs=%d", bt != NULL, X(fvf), vs != NULL);
    if (FAILED(IDirect3DDevice9_GetRenderTarget(d, 0, &rt0))) rt0 = NULL;
    if (FAILED(IDirect3DDevice9_GetBackBuffer(d, 0, 0, D3DBACKBUFFER_TYPE_MONO, &bb))) bb = NULL;
    h1 = IDirect3DDevice9_GetRenderTarget(d, 1, &rt1);
    h2 = IDirect3DDevice9_GetDepthStencilSurface(d, &ds);
    if (FAILED(IDirect3DDevice9_GetSwapChain(d, 0, &sc))) sc = NULL;
    L("rt0_is_bb=%d rt1=%08lx ds=%08lx sc_same=%d", rt0 && rt0 == bb, X(h1), X(h2), sc && (void *)sc == sc_before);
    if (bt) IDirect3DBaseTexture9_Release(bt);
    if (vs) IDirect3DVertexShader9_Release(vs);
    if (rt0) IDirect3DSurface9_Release(rt0);
    if (bb) IDirect3DSurface9_Release(bb);
    if (SUCCEEDED(h1) && rt1) IDirect3DSurface9_Release(rt1);
    if (SUCCEEDED(h2) && ds) IDirect3DSurface9_Release(ds);
    if (sc) IDirect3DSwapChain9_Release(sc);
}

/* B3 (kind 9) and B4 (kind 9ex, Reset or ResetEx) */
static void b_reset_state(int kind, int ex_call)
{
    IDirect3DDevice9 *d = dev_new(kind, 0);
    IDirect3DTexture9 *tex, *live = NULL;
    IDirect3DVertexShader9 *vs;
    IDirect3DSurface9 *rt = NULL;
    IDirect3DSwapChain9 *sc = NULL;
    D3DPRESENT_PARAMETERS pp;
    void *sc_before;
    HRESULT hr;
    if (!d) { nodev(); return; }
    if (kind != K9) {
        D3DCAPS9 caps;
        HRESULT set = E_FAIL;
        memset(&caps, 0, sizeof(caps));
        IDirect3DDevice9_GetDeviceCaps(d, &caps);
        if (FAILED(IDirect3DDevice9_CreateTexture(d, 64, 64, 1, 0, D3DFMT_X8R8G8B8, D3DPOOL_DEFAULT, &live, NULL))) live = NULL;
        if (caps.NumSimultaneousRTs >= 2 &&
            SUCCEEDED(IDirect3DDevice9_CreateRenderTarget(d, 640, 480, D3DFMT_X8R8G8B8, D3DMULTISAMPLE_NONE, 0, FALSE, &rt, NULL)))
            set = IDirect3DDevice9_SetRenderTarget(d, 1, rt);
        else rt = NULL;
        L("rt1_set=%s", h8(rt != NULL, X(set)));
    }
    b_setup(d, &tex, &vs);
    if (FAILED(IDirect3DDevice9_GetSwapChain(d, 0, &sc))) sc = NULL;
    sc_before = sc;
    if (sc) IDirect3DSwapChain9_Release(sc);
    devpp(&pp);
    pp.BackBufferWidth = 320;
    pp.BackBufferHeight = 240;
    if (ex_call) hr = D.ex ? IDirect3DDevice9Ex_ResetEx(D.ex, &pp, NULL) : E_NOINTERFACE;
    else hr = IDirect3DDevice9_Reset(d, &pp);
    L("hr=%s", h8(!ex_call || D.ex, X(hr)));
    b_after(d, sc_before);
    emit();
    if (rt) IDirect3DSurface9_Release(rt);
    if (live) IDirect3DTexture9_Release(live);
    if (tex) IDirect3DTexture9_Release(tex);
    if (vs) IDirect3DVertexShader9_Release(vs);
    D.dirty = 1;
}

static void part_b(void)
{
    static const int b2objs[] = {O_TEXD, O_VBD, O_IBD, O_RT, O_DS};
    D3DPRESENT_PARAMETERS pp;
    union obj p;
    for (int k = K9; k <= K9EX; k++) {
        for (int o = 0; o < O_COUNT; o++) {
            IDirect3DDevice9 *d;
            if (!want("B1 held kind=%s obj=%s", knames[k], bobj[o])) continue;
            if (!(d = dev_new(k, o == O_AUTODS))) { nodev(); continue; }
            L("create=%08lx", X(mkobj(d, o, &p)));
            devpp(&pp);
            L("reset=%08lx", X(IDirect3DDevice9_Reset(d, &pp)));
            L("tcl=%08lx", X(IDirect3DDevice9_TestCooperativeLevel(d)));
            L("present=%08lx", X(IDirect3DDevice9_Present(d, NULL, NULL, NULL, NULL)));
            if (p.u) IUnknown_Release(p.u);
            devpp(&pp);
            L("reset2=%08lx", X(IDirect3DDevice9_Reset(d, &pp)));
            L("tcl2=%08lx", X(IDirect3DDevice9_TestCooperativeLevel(d)));
            emit();
            D.dirty = 1;
        }
        if (k == K9 && want("B1 held-asc kind=9 obj=tex-default")) { /* a swap chain on a device left not reset (NS-4) */
            IDirect3DDevice9 *d = dev_new(k, 0);
            IDirect3DSwapChain9 *sc = NULL;
            HRESULT hr;
            if (d) {
                L("create=%08lx", X(mkobj(d, O_TEXD, &p)));
                devpp(&pp);
                L("reset=%08lx", X(IDirect3DDevice9_Reset(d, &pp)));
                L("tcl=%08lx", X(IDirect3DDevice9_TestCooperativeLevel(d)));
                devpp(&pp);
                hr = IDirect3DDevice9_CreateAdditionalSwapChain(d, &pp, &sc);
                L("asc=%08lx", X(hr));
                emit();
                if (SUCCEEDED(hr) && sc) IDirect3DSwapChain9_Release(sc);
                if (p.u) IUnknown_Release(p.u);
                D.dirty = 1;
            } else nodev();
        }
        if (want_own("B1 null kind=%s", knames[k])) {
            IDirect3DDevice9 *d = dev_new(k, 0);
            if (d) {
                L("reset=%08lx", X(IDirect3DDevice9_Reset(d, NULL)));
                L("tcl=%08lx", X(IDirect3DDevice9_TestCooperativeLevel(d)));
                emit();
                D.dirty = 1;
            } else nodev();
        }
    }
    for (unsigned i = 0; i < sizeof(b2objs) / sizeof(b2objs[0]); i++) {
        IDirect3DDevice9 *d;
        int o = b2objs[i];
        if (!want("B2 bound obj=%s", bobj[o])) continue;
        if (!(d = dev_new(K9, 0))) { nodev(); continue; }
        mkobj(d, o, &p);
        if (p.u) {
            if (o == O_TEXD) IDirect3DDevice9_SetTexture(d, 0, (IDirect3DBaseTexture9 *)p.tex);
            if (o == O_VBD) IDirect3DDevice9_SetStreamSource(d, 0, p.vb, 0, 12);
            if (o == O_IBD) IDirect3DDevice9_SetIndices(d, p.ib);
            if (o == O_RT) IDirect3DDevice9_SetRenderTarget(d, 0, p.surf);
            if (o == O_DS) IDirect3DDevice9_SetDepthStencilSurface(d, p.surf);
            L("release=%lu", X(IUnknown_Release(p.u)));
        } else L("release=na");
        devpp(&pp);
        L("reset=%08lx", X(IDirect3DDevice9_Reset(d, &pp)));
        L("tcl=%08lx", X(IDirect3DDevice9_TestCooperativeLevel(d)));
        emit();
        D.dirty = 1;
    }
    for (int first = 0; first < 2; first++) { /* a state block held across Reset (sbheld), or released before it (sbfirst) */
        IDirect3DDevice9 *d;
        IDirect3DStateBlock9 *sb = NULL;
        ULONG sb_ref = 0, res_ref = 0;
        if (!want("B2 %s", first ? "sbfirst" : "sbheld")) continue;
        if (!(d = dev_new(K9, 0))) { nodev(); continue; }
        mkobj(d, O_TEXD, &p);
        IDirect3DDevice9_SetTexture(d, 0, (IDirect3DBaseTexture9 *)p.tex);
        if (FAILED(IDirect3DDevice9_CreateStateBlock(d, D3DSBT_ALL, &sb))) sb = NULL;
        IDirect3DDevice9_SetTexture(d, 0, NULL);
        if (p.u) res_ref = IUnknown_Release(p.u);
        if (first && sb) { sb_ref = IDirect3DStateBlock9_Release(sb); sb = NULL; }
        devpp(&pp);
        L("reset=%08lx", X(IDirect3DDevice9_Reset(d, &pp)));
        L("tcl=%08lx", X(IDirect3DDevice9_TestCooperativeLevel(d)));
        if (!first && sb) { sb_ref = IDirect3DStateBlock9_Release(sb); sb = NULL; }
        devpp(&pp);
        L("reset_after=%08lx sb_ref=%lu res_ref=%lu", X(IDirect3DDevice9_Reset(d, &pp)), X(sb_ref), X(res_ref));
        emit();
        D.dirty = 1;
    }
    if (want("B2 heldrt")) { /* a render target set as target 0 and kept by the application, on a device with an automatic depth stencil */
        IDirect3DDevice9 *d = dev_new(K9, 1);
        if (d) {
            IDirect3DSurface9 *s = NULL;
            HRESULT made = mkobj(d, O_RT, &p), set = p.surf ? IDirect3DDevice9_SetRenderTarget(d, 0, p.surf) : E_FAIL, hr;
            if (FAILED(set)) printf("# B2 heldrt: the render target is not set, create=%08lx set=%s\n", X(made), h8(p.surf != NULL, X(set)));
            devpp(&pp);
            L("reset=%08lx", X(IDirect3DDevice9_Reset(d, &pp)));
            L("tcl=%08lx", X(IDirect3DDevice9_TestCooperativeLevel(d)));
            hr = IDirect3DDevice9_GetRenderTarget(d, 0, &s);
            L("rt0=%08lx", X(hr));
            if (SUCCEEDED(hr) && s) IDirect3DSurface9_Release(s);
            s = NULL;
            hr = IDirect3DDevice9_GetDepthStencilSurface(d, &s);
            L("ds=%08lx", X(hr));
            if (SUCCEEDED(hr) && s) IDirect3DSurface9_Release(s);
            if (p.u) IUnknown_Release(p.u); /* SetRenderTarget is not called again */
            devpp(&pp);
            L("reset_after=%08lx", X(IDirect3DDevice9_Reset(d, &pp)));
            s = NULL;
            hr = IDirect3DDevice9_GetRenderTarget(d, 0, &s);
            L("rt0_after=%08lx", X(hr));
            if (SUCCEEDED(hr) && s) IDirect3DSurface9_Release(s);
            emit();
            D.dirty = 1;
        } else nodev();
    }
    if (want("B3 after kind=9")) b_reset_state(K9, 0);
    if (want("B4 after kind=9ex call=reset")) b_reset_state(K9EX, 0);
    if (want("B4 after kind=9ex call=resetex")) b_reset_state(K9EX, 1);
    for (int k = K9; k <= K9EX; k++)
        for (int good = 0; good < 2; good++) {
            IDirect3DDevice9 *d;
            IDirect3DStateBlock9 *sb = NULL;
            HRESULT hr;
            if (!want("B5 rec kind=%s case=%s", knames[k], good ? "good" : "refused")) continue;
            if (!(d = dev_new(k, 0))) { nodev(); continue; }
            IDirect3DDevice9_BeginStateBlock(d);
            devpp(&pp);
            if (!good) pp.SwapEffect = (D3DSWAPEFFECT)0;
            L("reset=%08lx", X(IDirect3DDevice9_Reset(d, &pp)));
            hr = IDirect3DDevice9_EndStateBlock(d, &sb);
            L("end=%08lx", X(hr));
            emit();
            if (SUCCEEDED(hr) && sb) IDirect3DStateBlock9_Release(sb);
            D.dirty = 1;
        }
    if (want("B5 rec kind=9 case=lost")) { /* a recording open across the Reset of a lost fullscreen device (NR-1c) */
        HWND w = mkwin(L"nprobe_w", 0, WS_POPUP, 0, 0, desk_w, desk_h);
        IDirect3DDevice9 *d = NULL;
        IDirect3DStateBlock9 *sb = NULL;
        HRESULT hr = E_FAIL;
        for (int i = 0; i < 2; i++) {
            if (i && !d) break;
            common(&pp, w);
            pp.Windowed = FALSE;
            pp.BackBufferWidth = desk_w;
            pp.BackBufferHeight = desk_h;
            if (!i) { if (w) hr = mkdev(K9, w, SWVP, &pp, NULL, &d); continue; }
            SendMessageW(w, WM_ACTIVATEAPP, FALSE, 0);
            drain();
            L("tcl=%08lx", X(IDirect3DDevice9_TestCooperativeLevel(d)));
            IDirect3DDevice9_BeginStateBlock(d);
            L("reset=%08lx", X(IDirect3DDevice9_Reset(d, &pp)));
            hr = IDirect3DDevice9_EndStateBlock(d, &sb);
            L("end=%08lx", X(hr));
            if (SUCCEEDED(hr) && sb) IDirect3DStateBlock9_Release(sb);
        }
        if (!d) L("device=none create=%08lx", X(hr));
        emit();
        if (d) IDirect3DDevice9_Release(d);
        if (w) DestroyWindow(w);
        drain();
        restore_mode();
    }
}

/* ------------------------------------------------------------------ part C */
#define NSIZES 64
static struct {
    int no, kind, split, nwc, made, log, step, skip;
    int fs_ok;          /* the last Reset or CreateDevice left the device fullscreen in the C0 mode */
    int redo;           /* before the next case, without lines: 2 WM_ACTIVATEAPP TRUE, 3 the desktop's mode; then Reset to fullscreen */
    int arm, trig, trig_win, t11, t13, fdead, t14, nofg, arm2, dc, nested;
    UINT trig_msg;
    LONG seen1, seen2;  /* WM_APP + 1 at the first and at the second procedure */
    LONG nmsg, naapp;   /* messages, and WM_ACTIVATEAPP, at our windows (step 4's nested case, steps 6 and 15) */
    int aapp_n, aapp_wp, aapp_ic, t6s, t16, t17; /* the last WM_ACTIVATEAPP the focus window's procedure received (aapp) */
    HWND aapp_act;
    char tail[64];      /* keys that end the next state line (step 6's waited and activateapp) */
    WNDPROC sub_prev;   /* what SetWindowLongPtrW returned when the second procedure went on (step 9) */
    char arr[20];
    HWND focus, dev_w;
    IDirect3DDevice9 *dev;
    IDirect3DDevice9Ex *ex; /* dev itself, for kind 9ex */
} C;
static struct { UINT w, h, hz; } sizes[NSIZES]; /* the listed X8R8G8B8 sizes that are not the desktop's */
static UINT nsizes, fs_w, fs_h, t_w, t_h;        /* F, the fullscreen size of C0, and T, another listed size (0: none) */
static int fs_known;
static HANDLE help_proc, help_e1, help_e2;

static LRESULT CALLBACK cproc(HWND h, UINT m, WPARAM wp, LPARAM lp)
{
    int ours = h == C.focus || h == C.dev_w;
    if (ours && m == WM_APP + 1) C.seen1++;
    if (ours) C.nmsg++;
    if (ours && m == WM_ACTIVATEAPP) C.naapp++;
    if (h == C.focus && m == WM_ACTIVATEAPP) {
        C.aapp_n = 1;
        C.aapp_wp = wp ? 1 : 0;
        C.aapp_act = GetActiveWindow();
        C.aapp_ic = C.dev_w && IsIconic(C.dev_w) ? 1 : 0;
    }
    if (C.log && ours && m < 0x0400 && m != 0x000D && m != 0x000E && m != 0x0020 && m != 0x0084 && !(m >= 0x0200 && m <= 0x020E)) {
        if (prog->mcount < NRING) {
            struct msg *e = &prog->ring[prog->mcount];
            e->win = h == C.focus ? 0 : 1;
            e->id = (unsigned short)m;
            e->wp = (unsigned long long)wp;
            e->lp = (unsigned long long)(ULONG_PTR)lp;
            prog->mcount++;
        } else prog->mdropped++;
    }
    if (C.arm == 1 && ours) { /* step 10: one deactivation from inside the first message that arrives */
        C.arm = 0;
        C.trig = 1;
        C.trig_win = h == C.focus ? 0 : 1;
        C.trig_msg = m;
        SendMessageW(C.focus, WM_ACTIVATEAPP, FALSE, 0);
    }
    if (C.arm == 2 && ours && m == WM_DISPLAYCHANGE) C.arm = 1; /* step 10 (d), (e): fire at the next message instead */
    if (C.arm2 && ours && m == WM_DISPLAYCHANGE) { /* step 4's nested case: FALSE again from inside the first one's WM_DISPLAYCHANGE */
        LONG before = C.naapp;
        C.arm2 = 0;
        C.dc = 1;
        SendMessageW(C.focus, WM_ACTIVATEAPP, FALSE, 0);
        C.nested = C.naapp != before;
    }
    return DefWindowProcW(h, m, wp, lp);
}

/* step 9: the second procedure, on top of whatever was the focus window's procedure when it went on */
static LRESULT CALLBACK cproc2(HWND h, UINT m, WPARAM wp, LPARAM lp)
{
    if (m == WM_APP + 1) C.seen2++;
    return CallWindowProcW(C.sub_prev, h, m, wp, lp);
}

/* F: 800 x 600 if listed for X8R8G8B8, else the first listed size that is not the desktop's, else the desktop's;
 * T: the first listed size that is neither the desktop's nor F */
static void c_mode(void)
{
    IDirect3D9 *o = get9();
    D3DDISPLAYMODE dm;
    UINT n, k, has800 = 0;
    if (fs_known) return;
    fs_known = 1;
    n = o ? IDirect3D9_GetAdapterModeCount(o, 0, D3DFMT_X8R8G8B8) : 0;
    for (UINT i = 0; i < n; i++) {
        if (FAILED(IDirect3D9_EnumAdapterModes(o, 0, D3DFMT_X8R8G8B8, i, &dm))) continue;
        if (dm.Width == 800 && dm.Height == 600) has800 = 1;
        if (dm.Width == desk_w && dm.Height == desk_h) continue;
        for (k = 0; k < nsizes && (sizes[k].w != dm.Width || sizes[k].h != dm.Height); k++) ;
        if (k == nsizes && nsizes < NSIZES) { sizes[k].w = dm.Width; sizes[k].h = dm.Height; sizes[k].hz = dm.RefreshRate; nsizes++; }
    }
    if (has800) { fs_w = 800; fs_h = 600; }
    else if (nsizes) { fs_w = sizes[0].w; fs_h = sizes[0].h; }
    else { fs_w = desk_w; fs_h = desk_h; }
    for (k = 0; k < nsizes; k++)
        if (sizes[k].w != fs_w || sizes[k].h != fs_h) { t_w = sizes[k].w; t_h = sizes[k].h; break; }
}

/* kind 9ex: the first mode of this size the Ex list has for X8R8G8B8, progressive; else the size with the refresh
 * rate of the EnumAdapterModes entry */
static void c_modeex(UINT w, UINT h, D3DDISPLAYMODEEX *m)
{
    D3DDISPLAYMODEFILTER f = {sizeof(f), D3DFMT_X8R8G8B8, D3DSCANLINEORDERING_PROGRESSIVE};
    IDirect3D9Ex *e = getex();
    D3DDISPLAYMODEEX mx;
    UINT nx = e ? IDirect3D9Ex_GetAdapterModeCountEx(e, 0, &f) : 0;
    memset(m, 0, sizeof(*m));
    m->Size = sizeof(*m);
    m->Width = w;
    m->Height = h;
    m->RefreshRate = desk_hz;
    m->Format = D3DFMT_X8R8G8B8;
    m->ScanLineOrdering = D3DSCANLINEORDERING_PROGRESSIVE;
    for (UINT k = 0; k < nsizes; k++)
        if (sizes[k].w == w && sizes[k].h == h) m->RefreshRate = sizes[k].hz;
    for (UINT i = 0; i < nx; i++) {
        memset(&mx, 0, sizeof(mx));
        mx.Size = sizeof(mx);
        if (SUCCEEDED(IDirect3D9Ex_EnumAdapterModesEx(e, 0, &f, i, &mx)) && mx.Width == w && mx.Height == h) { *m = mx; return; }
    }
}

static void c_fullpp(D3DPRESENT_PARAMETERS *pp, D3DDISPLAYMODEEX *m, UINT w, UINT h)
{
    common(pp, C.dev_w);
    pp->Windowed = FALSE;
    pp->BackBufferWidth = w;
    pp->BackBufferHeight = h;
    memset(m, 0, sizeof(*m));
    if (C.kind == K9EX) { c_modeex(w, h, m); pp->FullScreen_RefreshRateInHz = m->RefreshRate; }
}

static HRESULT c_create(void)
{
    D3DPRESENT_PARAMETERS pp;
    D3DDISPLAYMODEEX m;
    HRESULT hr;
    c_fullpp(&pp, &m, fs_w, fs_h);
    hr = mkdev(C.kind, C.focus, SWVP | (C.nwc ? D3DCREATE_NOWINDOWCHANGES : 0), &pp, &m, &C.dev);
    C.ex = C.kind == K9EX ? (IDirect3DDevice9Ex *)C.dev : NULL;
    C.fs_ok = SUCCEEDED(hr);
    return hr;
}

/* Reset for kind 9, ResetEx for kind 9ex; to fullscreen of this size, or to windowed (0, 0) */
static HRESULT c_reset_to(UINT w, UINT h)
{
    D3DPRESENT_PARAMETERS pp;
    D3DDISPLAYMODEEX m;
    HRESULT hr;
    if (w) c_fullpp(&pp, &m, w, h); else common(&pp, C.dev_w);
    if (C.ex) hr = IDirect3DDevice9Ex_ResetEx(C.ex, &pp, w ? &m : NULL);
    else hr = IDirect3DDevice9_Reset(C.dev, &pp);
    C.fs_ok = w && w == fs_w && h == fs_h && SUCCEEDED(hr);
    return hr;
}

static HRESULT c_reset(int fullscreen) { return fullscreen ? c_reset_to(fs_w, fs_h) : c_reset_to(0, 0); }

/* a preparation whose messages are not printed: c_mute(1) before it, c_mute(0) after it */
static void c_mute(int on) { drain(); C.log = !on; if (!on) C.aapp_n = 0; }

/* without lines: what an earlier step left to do before this one (C.redo), and, with always, a device that is not
 * fullscreen in the C0 mode made so again, by Reset or, when that fails, by a new device */
static HRESULT c_fresh(int create);

static void c_ready(int always)
{
    if (!C.redo && !(always && C.dev && !C.fs_ok)) return;
    c_mute(1);
    if (C.redo == 2 && !c_fg) { /* without the foreground the TRUE brings nothing back: a new device and windows */
        HRESULT hr = c_fresh(1);
        if (FAILED(hr)) printf("# C%d arr=%s device made again create=%08lx\n", C.step, C.arr, X(hr));
        c_mute(0);
        C.redo = 0;
        return;
    }
    if (C.redo == 3) ChangeDisplaySettingsW(NULL, 0);
    if (C.redo == 2) SendMessageW(C.focus, WM_ACTIVATEAPP, TRUE, 0);
    if (C.dev && FAILED(c_reset(1))) {
        HRESULT hr;
        IDirect3DDevice9_Release(C.dev);
        C.dev = NULL;
        C.ex = NULL;
        hr = c_create();
        printf("# C%d arr=%s device made again create=%08lx\n", C.step, C.arr, X(hr));
    }
    c_mute(0);
    C.redo = 0;
}

static void helper_stop(void)
{
    if (help_e2) SetEvent(help_e2);
    if (help_proc) {
        if (WaitForSingleObject(help_proc, 3000) == WAIT_TIMEOUT) TerminateProcess(help_proc, 1);
        CloseHandle(help_proc);
    }
    if (help_e1) CloseHandle(help_e1);
    if (help_e2) CloseHandle(help_e2);
    help_proc = help_e1 = help_e2 = NULL;
}

/* start the probe as the helper that takes the foreground; pump until it says so (3 s at most), then for 1 s */
/* pump until no message has reached our windows for 200 ms, at most max ms; returns the ms waited */
static DWORD c_quiet(DWORD max)
{
    DWORD t0 = GetTickCount(), last = t0, now;
    LONG n = C.nmsg;
    while ((now = GetTickCount()) - t0 < max && now - last < 200) {
        MsgWaitForMultipleObjects(0, NULL, FALSE, 200 - (now - last), QS_ALLINPUT);
        drain();
        if (C.nmsg != n) { n = C.nmsg; last = GetTickCount(); }
    }
    return GetTickCount() - t0;
}

static void helper_go(int settle)
{
    static int serial;
    char self[MAX_PATH], cmd[MAX_PATH + 96], n1[40], n2[40];
    STARTUPINFOA si;
    PROCESS_INFORMATION pi;
    int started = 0, signalled = 0;
    helper_stop();
    snprintf(n1, sizeof(n1), "nprobe-%lu-%d-a", X(GetCurrentProcessId()), ++serial);
    snprintf(n2, sizeof(n2), "nprobe-%lu-%d-b", X(GetCurrentProcessId()), serial);
    help_e1 = CreateEventA(NULL, TRUE, FALSE, n1);
    help_e2 = CreateEventA(NULL, TRUE, FALSE, n2);
    memset(&si, 0, sizeof(si));
    si.cb = sizeof(si);
    if (help_e1 && help_e2 && GetModuleFileNameA(NULL, self, sizeof(self))) {
        snprintf(cmd, sizeof(cmd), "\"%s\" helper %s %s", self, n1, n2);
        if (CreateProcessA(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) {
            CloseHandle(pi.hThread);
            help_proc = pi.hProcess;
            started = 1;
            signalled = pump(3000, help_e1);
        }
    }
    if (!signalled) printf("# C%d helper arr=%s started=%d signalled=0\n", C.step, C.arr, started);
    if (settle) pump(1000, NULL);
}

static void helper_start(void) { helper_go(1); }

static int helper(const char *n1, const char *n2)
{
    HANDLE e1 = OpenEventA(EVENT_MODIFY_STATE, FALSE, n1), hs[2] = {OpenEventA(SYNCHRONIZE, FALSE, n2), NULL};
    HWND w = mkwin(L"nprobe_w", WS_EX_TOPMOST, WS_POPUP, 0, 0, 320, 200);
    DWORD t0 = GetTickCount(), el, n = 1;
    unsigned long pid = 0;
    if (sscanf(n1, "nprobe-%lu-", &pid) == 1 && (hs[1] = OpenProcess(SYNCHRONIZE, FALSE, pid))) n = 2; /* the probe's child */
    if (w) SetForegroundWindow(w);
    drain();
    if (e1) SetEvent(e1);
    while (hs[0] && (el = GetTickCount() - t0) < 20000 && MsgWaitForMultipleObjects(n, hs, FALSE, 20000 - el, QS_ALLINPUT) == WAIT_OBJECT_0 + n)
        drain();
    if (w) DestroyWindow(w);
    return 0;
}

static void c_end(void)
{
    if (!C.made) return;
    helper_stop();
    if (C.dev) IDirect3DDevice9_Release(C.dev);
    drain();
    end_step();
    C.log = 0;
    if (C.redo == 3) ChangeDisplaySettingsW(NULL, 0); /* step 11 */
    restore_mode();
    if (C.sub_prev && C.focus) SetWindowLongPtrW(C.focus, GWLP_WNDPROC, (LONG_PTR)C.sub_prev); /* step 9 */
    if (C.split && C.focus) DestroyWindow(C.focus);
    if (C.dev_w) DestroyWindow(C.dev_w);
    drain();
    memset(&C, 0, sizeof(C));
}

/* a case of part C; the first one a child runs in an arrangement makes the windows, and the device when the child
 * resumes after step 1 */
static int cgate(int step, const char *fmt, ...)
{
    char tag[160];
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(tag, sizeof(tag), fmt, ap);
    va_end(ap);
    if (!want("C%d %s", step, tag)) return 0;
    if (C.skip) {
        if (C.skip++ == 1) printf("# C arr=%s skipped: a resumed child died making its device again\n", C.arr);
        prog->done = 1;
        return 0;
    }
    if (c_fg < 0) { /* item 2: the foreground, once per child before its first case of part C */
        BOOL first = win0 ? fg_take(win0) : FALSE;
        c_fg = win0 && GetForegroundWindow() == win0;
        printf("# C foreground arr=%s sfw=%d attach=%s input=%s fg_is_window=%d\n", C.arr, first ? 1 : 0, tri(fg_attach),
               tri(fg_input), c_fg);
    }
    if (!c_fg && (step == 6 || step == 14 || step == 15 || step == 17)) { /* a real focus change, and step 17's 9ex fullscreen lines, need the foreground */
        if (!(C.nofg & (1 << step))) printf("# C%d skipped no-foreground arr=%s\n", step, C.arr);
        C.nofg |= 1 << step;
        prog->done = 1;
        return 0;
    }
    c_mode();
    if (!C.made) {
        C.dev_w = mkwin(L"nprobe_c", 0, WS_OVERLAPPEDWINDOW, 80, 80, 640, 480);
        C.focus = C.split ? mkwin(L"nprobe_c", 0, WS_OVERLAPPEDWINDOW, 760, 80, 320, 240) : C.dev_w;
        C.made = 1;
        if (!c_fg && C.kind == K9EX) printf("# C arr=%s no-foreground: the fullscreen lines of steps 2 to 6, 10, 12, 13 and 16 are not answers\n", C.arr);
        if (step > 1) {
            HRESULT hr;
            prog->cdead = C.no;
            hr = c_create();
            prog->cdead = 0;
            drain();
            printf("# C resume arr=%s step=%d create=%08lx\n", C.arr, step, X(hr));
        }
        prog->mcount = 0;
        C.log = 1;
    }
    if (C.step != step) end_step();
    C.step = step;
    snprintf(prog->mpfx, sizeof(prog->mpfx), "C%d msg arr=%s", step, C.arr);
    snprintf(prog->mstep, sizeof(prog->mstep), "C%d", step);
    C.aapp_n = 0;
    return 1;
}

static const char *wname(HWND w) { return !w ? "none" : w == C.focus ? "focus" : w == C.dev_w ? "dev" : "other"; }

static const char *procname(HWND w)
{
    WNDPROC p = (WNDPROC)GetWindowLongPtrW(w, GWLP_WNDPROC);
    return p == cproc ? "app" : p == cproc2 ? "app2" : "other";
}

/* the facts about the windows and the display that end a state line (state = 1) and make up C8 */
static void c_windows(int state)
{
    RECT r = {0, 0, 0, 0};
    UINT w, h;
    GetWindowRect(C.dev_w, &r);
    curmode(&w, &h);
    L("proc_focus=%s proc_dev=%s fg=%s", C.fdead ? "na" : procname(C.focus), procname(C.dev_w), wname(GetForegroundWindow()));
    if (state) L("active=%s", wname(GetActiveWindow()));
    L("iconic=%d", IsIconic(C.dev_w) ? 1 : 0);
    if (state) L("visible=%d", IsWindowVisible(C.dev_w) ? 1 : 0);
    L("rect=%ld,%ld,%ld,%ld mode=%ux%u", (long)r.left, (long)r.top, (long)r.right, (long)r.bottom, w, h);
}

/* the state line; newline = 0 when the case's own line is the state line */
static void c_state(const char *label, int newline)
{
    HRESULT tcl = 0, pr = 0, c0 = 0, c1 = 0, c2 = 0;
    if (newline) cont("C%d state arr=%s at=%s", C.step, C.arr, label);
    if (C.dev) {
        tcl = IDirect3DDevice9_TestCooperativeLevel(C.dev);
        pr = IDirect3DDevice9_Present(C.dev, NULL, NULL, NULL, NULL);
    }
    if (C.ex) {
        c0 = IDirect3DDevice9Ex_CheckDeviceState(C.ex, NULL);
        c1 = IDirect3DDevice9Ex_CheckDeviceState(C.ex, C.dev_w);
        c2 = IDirect3DDevice9Ex_CheckDeviceState(C.ex, win0);
    }
    drain();
    flush_ring();
    L("tcl=%s present=%s cds_null=%s cds_dev=%s cds_other=%s", h8(C.dev != NULL, X(tcl)), h8(C.dev != NULL, X(pr)),
      h8(C.ex != NULL, X(c0)), h8(C.ex != NULL, X(c1)), h8(C.ex != NULL, X(c2)));
    c_windows(1);
    L("above=%s topmost=%d", wname(C.dev_w ? GetWindow(C.dev_w, GW_HWNDPREV) : NULL),
      C.dev_w && (GetWindowLongW(C.dev_w, GWL_EXSTYLE) & WS_EX_TOPMOST) ? 1 : 0);
    if (C.aapp_n) L("aapp=%d/%s/%d", C.aapp_wp, wname(C.aapp_act), C.aapp_ic);
    else L("aapp=na");
    C.aapp_n = 0;
    if (C.tail[0]) { L("%s", C.tail); C.tail[0] = 0; }
    emit();
}

/* the call's line (its hr, or na without a device), after the messages that arrived during the call */
static void c_called(HRESULT hr, const char *label)
{
    drain();
    flush_ring();
    L("hr=%s", h8(C.dev != NULL || !strcmp(label, "created"), X(hr)));
    emit();
    c_state(label, 1);
}

static void c_reset_case(int step, const char *name, const char *extra, int fullscreen, const char *label)
{
    if (!cgate(step, "%s arr=%s%s", name, C.arr, extra)) return;
    c_called(C.dev ? c_reset(fullscreen) : 0, label);
}

/* a case whose answer needs the probe's window in the foreground: without it, a comment line in its place */
static int c_nofg(const char *label)
{
    if (c_fg) return 0;
    printf("# C%d skipped no-foreground arr=%s at=%s\n", C.step, C.arr, label);
    prog->done = 1;
    return 1;
}

/* c_reset_case for a Reset that follows a TRUE; when it is skipped, fresh = 1 gives the next case a new device */
static void c_reset_case_fg(int step, const char *name, int fullscreen, const char *label, int fresh)
{
    if (!cgate(step, "%s arr=%s", name, C.arr)) return;
    if (c_nofg(label)) {
        if (fresh) { c_mute(1); c_fresh(1); C.redo = 0; c_mute(0); }
        return;
    }
    c_called(C.dev ? c_reset(fullscreen) : 0, label);
}

/* a state line after WM_ACTIVATEAPP sent to the focus window */
static void c_sim_case(int step, const char *label, BOOL active)
{
    LRESULT ret;
    if (!cgate(step, "state arr=%s at=%s", C.arr, label)) return;
    if (active && c_nofg(label)) return;
    ret = SendMessageW(C.focus, WM_ACTIVATEAPP, active, 0);
    printf("# C%d send arr=%s msg=001c wp=%d ret=%ld\n", step, C.arr, active ? 1 : 0, (long)ret);
    c_state(label, 0);
}

static void c_asc_case(int step, const char *name, const char *label)
{
    IDirect3DSwapChain9 *sc = NULL;
    D3DPRESENT_PARAMETERS pp;
    HRESULT hr = 0;
    if (!cgate(step, "%s arr=%s", name, C.arr)) return;
    common(&pp, C.dev_w);
    if (C.dev) hr = IDirect3DDevice9_CreateAdditionalSwapChain(C.dev, &pp, &sc);
    if (C.dev && SUCCEEDED(hr) && sc) IDirect3DSwapChain9_Release(sc);
    c_called(hr, label);
}

/* step 9: a second procedure of the application on the focus window, across Reset to windowed, back, and release */
static void c_step9(void)
{
    static const char *const labels[] = {"installed", "windowed", "fullscreen", "released"};
    for (int i = 0; i < 4; i++) {
        HRESULT hr = 0;
        ULONG n = 0;
        int has = 0;
        if (!cgate(9, "subclass arr=%s at=%s", C.arr, labels[i])) continue;
        if (!i) c_ready(1);
        if (!C.sub_prev) {
            WNDPROC prev;
            if (i) printf("# C9 arr=%s the second procedure is put on again in a resumed child\n", C.arr);
            C.sub_prev = (WNDPROC)GetWindowLongPtrW(C.focus, GWLP_WNDPROC);
            prev = (WNDPROC)SetWindowLongPtrW(C.focus, GWLP_WNDPROC, (LONG_PTR)cproc2);
            if (prev) C.sub_prev = prev;
        }
        if ((i == 1 || i == 2) && C.dev) { hr = c_reset(i == 2); has = 1; }
        if (i == 3 && C.dev) { n = IDirect3DDevice9_Release(C.dev); C.dev = NULL; C.ex = NULL; }
        drain();
        flush_ring();
        L("hr=%s top=%s", h8(has, X(hr)), procname(C.focus));
        C.seen1 = C.seen2 = 0;
        SendMessageW(C.focus, WM_APP + 1, 0, 0);
        L("seen2=%ld seen1=%ld", (long)C.seen2, (long)C.seen1);
        emit();
        if (n) printf("# C9 arr=%s the last Release returned %lu\n", C.arr, X(n));
    }
}

/* step 10: WM_ACTIVATEAPP FALSE sent from inside the first message that arrives during a Reset: to fullscreen (cases a
 * and b) and, case c, from fullscreen to windowed, followed by a second Reset to windowed */
static void c_step10(void)
{
    static const char *const late[] = {"ok-late", "ok-to-windowed-late"};
    for (int b = 0; b < 5; b++) {
        const char *from = b >= 3 ? late[b - 3] : !b ? "ok" : b == 2 ? "ok-to-windowed" : C.kind == K9 ? "notreset" : "lost";
        int towin = b == 2 || b == 4;
        char label[32], tm[12] = "na";
        UINT w, h, mw, mh;
        HRESULT hr = 0;
        if (!cgate(10, "in-reset arr=%s from=%s", C.arr, from)) continue;
        snprintf(label, sizeof(label), "in-reset-%s", from);
        if (b == 1 && c_nofg(label)) { C.redo = 2; continue; } /* the TRUE before the call needs the foreground */
        c_ready(1);
        w = fs_w;
        h = fs_h;
        if ((b == 1 || b == 2) && t_w) { w = t_w; h = t_h; }
        if (C.dev) {
            c_mute(1);
            if (!b || b == 3) c_reset(0);
            else if (b == 1) {
                SendMessageW(C.focus, WM_ACTIVATEAPP, FALSE, 0);
                SendMessageW(C.focus, WM_ACTIVATEAPP, TRUE, 0);
            }
            c_mute(0);
        }
        if (b == 1) { c_state("pre-notreset", 1); cont("C%d in-reset arr=%s from=%s", C.step, C.arr, from); }
        if (b == 1) L("size=%ux%u", w, h);
        C.trig = 0;
        if (C.dev) { C.arm = b >= 3 ? 2 : 1; hr = towin ? c_reset(0) : c_reset_to(w, h); C.arm = 0; }
        curmode(&mw, &mh); /* before any message that waits is dispatched */
        drain();
        flush_ring();
        if (C.trig) snprintf(tm, sizeof(tm), "%04x", C.trig_msg);
        L("hr=%s trigger=%d trig_win=%s trig_msg=%s", h8(C.dev != NULL, X(hr)), C.trig, !C.trig ? "na" : C.trig_win ? "dev" : "focus", tm);
        L("mode_now=%ux%u", mw, mh);
        emit();
        c_state(label, 1);
        if (towin) { /* can a Reset still bring the device back? */
            HRESULT again = C.dev ? c_reset(0) : 0;
            drain();
            flush_ring();
            cont("C%d in-reset-again arr=%s", C.step, C.arr);
            L("hr=%s", h8(C.dev != NULL, X(again)));
            emit();
        }
        C.redo = 2;
    }
}

/* step 12, kind 9ex: the display mode argument of ResetEx and of CreateDeviceEx: NULL with fullscreen parameters, a
 * mode of another size, and a mode given with windowed parameters. No message lines. */
static void c_step12(void)
{
    static const char *const names[] = {"full-null", "full-othersize", "win-mode"};
    for (int call = 0; call < 2; call++)
        for (int k = 0; k < 3; k++) {
            D3DPRESENT_PARAMETERS pp;
            D3DDISPLAYMODEEX m, *fm = &m;
            DEVMODEW dm;
            HRESULT hr = 0, tcl = 0;
            IDirect3DDevice9 *d = NULL;
            int called = 1;
            if (!cgate(12, "modearg arr=%s call=%s case=%s", C.arr, call ? "createdeviceex" : "resetex", names[k])) continue;
            c_ready(1);
            if (k == 1 && !t_w) { L("skipped sizes=%u", nsizes); emit(); continue; }
            c_mute(1);
            if (k == 2) { common(&pp, C.dev_w); c_modeex(fs_w, fs_h, &m); }
            else {
                c_fullpp(&pp, &m, fs_w, fs_h);
                if (k == 0) fm = NULL;
                else c_modeex(t_w, t_h, &m);
            }
            if (!call) {
                called = C.ex != NULL;
                if (C.ex) {
                    hr = IDirect3DDevice9Ex_ResetEx(C.ex, &pp, fm);
                    tcl = IDirect3DDevice9_TestCooperativeLevel(C.dev);
                }
                C.fs_ok = 0;
            } else {
                if (C.dev) { IDirect3DDevice9_Release(C.dev); C.dev = NULL; C.ex = NULL; }
                hr = mkdev(K9EX, C.focus, SWVP, &pp, fm, &d);
            }
            drain();
            memset(&dm, 0, sizeof(dm));
            dm.dmSize = sizeof(dm);
            EnumDisplaySettingsW(NULL, ENUM_CURRENT_SETTINGS, &dm);
            L("hr=%s", h8(called, X(hr)));
            if (!call) L("tcl=%s", h8(called, X(tcl)));
            L("display=%lux%lu", (unsigned long)dm.dmPelsWidth, (unsigned long)dm.dmPelsHeight);
            if (call) {
                HRESULT again;
                if (d) IDirect3DDevice9_Release(d);
                again = c_create();
                if (FAILED(again)) printf("# C12 arr=%s device made again create=%08lx\n", C.arr, X(again));
            }
            c_mute(0);
            emit();
        }
}

/* step 11: the display in a temporary mode T (ChangeDisplaySettingsW, CDS_FULLSCREEN) before the device goes fullscreen in F */
static void c_step11(void)
{
    static const char *const tags[] = {"tempmode", "reset", "state", "reset", "released"};
    static const char *const extra[] = {"", " to=fullscreen", " at=temp-away", " to=windowed", ""};
    for (int i = 0; i < 5; i++) {
        if (!cgate(11, "%s arr=%s%s", tags[i], C.arr, extra[i])) continue;
        if (!i) {
            DEVMODEW dm;
            LONG r;
            c_ready(1);
            if (!t_w || (fs_w == desk_w && fs_h == desk_h)) { L("skipped sizes=%u", nsizes); emit(); C.t11 = 2; continue; }
            c_mute(1);
            if (C.dev) c_reset(0);
            c_mute(0);
            memset(&dm, 0, sizeof(dm));
            dm.dmSize = sizeof(dm);
            dm.dmPelsWidth = t_w;
            dm.dmPelsHeight = t_h;
            dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
            r = ChangeDisplaySettingsW(&dm, CDS_FULLSCREEN);
            drain();
            flush_ring();
            L("set=%ux%u cds=%ld", t_w, t_h, (long)r);
            emit();
            C.t11 = 1;
            C.redo = 3;
            continue;
        }
        if (C.t11 != 1) { /* skipped, or a resumed child: the temporary mode is gone */
            if (!C.t11) { printf("# C11 arr=%s not continued in a resumed child\n", C.arr); C.t11 = 2; }
            prog->done = 1;
            continue;
        }
        if (i == 1) c_called(C.dev ? c_reset(1) : 0, "temp-fullscreen");
        if (i == 2) { SendMessageW(C.focus, WM_ACTIVATEAPP, FALSE, 0); c_state("temp-away", 0); }
        if (i == 3) {
            c_mute(1);
            SendMessageW(C.focus, WM_ACTIVATEAPP, TRUE, 0);
            if (C.dev) c_reset(1);
            c_mute(0);
            c_called(C.dev ? c_reset(0) : 0, "temp-windowed");
        }
        if (i == 4) { /* item 21: the last Release from fullscreen while the mode from before fullscreen is still T */
            ULONG n;
            HRESULT hr;
            c_mute(1);
            if (C.dev) c_reset(1);
            c_mute(0);
            n = C.dev ? IDirect3DDevice9_Release(C.dev) : 0;
            C.dev = NULL;
            C.ex = NULL;
            drain();
            flush_ring();
            L("ret=%lu", X(n));
            c_windows(0);
            emit();
            c_mute(1);
            ChangeDisplaySettingsW(NULL, 0);
            C.redo = 0;
            hr = c_create();
            c_mute(0);
            if (FAILED(hr)) printf("# C11 arr=%s device made again create=%08lx\n", C.arr, X(hr));
        }
    }
}

/* item 20 (NL-5a), 9ex: after the windowed ResetEx, two more Present and a ResetEx that stays windowed */
static void c_mode_changed(void)
{
    HRESULT p1 = 0, p2 = 0, r = 0;
    if (!cgate(2, "mode-changed arr=%s", C.arr)) return;
    if (C.dev) {
        p1 = IDirect3DDevice9_Present(C.dev, NULL, NULL, NULL, NULL);
        p2 = IDirect3DDevice9_Present(C.dev, NULL, NULL, NULL, NULL);
        r = c_reset(0);
    }
    drain();
    flush_ring();
    L("p1=%s p2=%s reset=%s", h8(C.dev != NULL, X(p1)), h8(C.dev != NULL, X(p2)), h8(C.dev != NULL, X(r)));
    emit();
    c_state("windowed2", 1);
}

/* item 1 (NL-3): on a fresh fullscreen device, WM_ACTIVATEAPP FALSE then TRUE with no Reset between, then a Reset */
static void c_noreset4(void)
{
    if (cgate(4, "state arr=%s at=sim-away-noreset", C.arr)) {
        HRESULT hr;
        c_mute(1);
        hr = c_fresh(1); /* a device and windows of its own: no earlier ResetEx, no window left minimized */
        C.redo = 0;
        c_mute(0);
        if (FAILED(hr)) printf("# C4 arr=%s device create=%08lx\n", C.arr, X(hr));
        SendMessageW(C.focus, WM_ACTIVATEAPP, FALSE, 0);
        c_state("sim-away-noreset", 0);
    }
    if (cgate(4, "state arr=%s at=sim-back-noreset", C.arr) && !c_nofg("sim-back-noreset")) {
        SendMessageW(C.focus, WM_ACTIVATEAPP, TRUE, 0);
        c_state("sim-back-noreset", 0);
    }
    c_reset_case_fg(4, "reset-noreset", 1, "sim-back-noreset-reset", 1);
}

/* item 1 (NL-3) for the real focus change: away then back with no Reset between, then a Reset */
static void c_noreset6(void)
{
    if (cgate(6, "state arr=%s at=away-noreset", C.arr)) {
        HRESULT hr;
        DWORD waited;
        c_mute(1);
        hr = c_fresh(1);
        C.redo = 0;
        c_mute(0);
        if (FAILED(hr)) printf("# C6 arr=%s device create=%08lx\n", C.arr, X(hr));
        C.naapp = 0;
        helper_start();
        waited = c_quiet(3000);
        snprintf(C.tail, sizeof(C.tail), "waited=%lu activateapp=%d", X(waited), C.naapp != 0);
        c_state("away-noreset", 0);
    }
    if (cgate(6, "state arr=%s at=back-noreset", C.arr)) {
        helper_stop();
        SetForegroundWindow(C.focus);
        pump(1000, NULL);
        c_state("back-noreset", 0);
    }
    c_reset_case(6, "reset-noreset", "", 1, "back-noreset-reset");
}

/* steps 13 to 15: windows of their own (and a fullscreen device with create); the arrangement's are gone by here */
static HRESULT c_fresh(int create)
{
    HRESULT hr = S_OK;
    if (C.dev) { IDirect3DDevice9_Release(C.dev); C.dev = NULL; C.ex = NULL; }
    if (C.focus && C.focus != C.dev_w) DestroyWindow(C.focus);
    if (C.dev_w) DestroyWindow(C.dev_w);
    C.focus = C.dev_w = NULL;
    C.sub_prev = NULL;
    C.fdead = 0;
    drain();
    C.dev_w = mkwin(L"nprobe_c", 0, WS_OVERLAPPEDWINDOW, 80, 80, 640, 480);
    C.focus = C.split ? mkwin(L"nprobe_c", 0, WS_OVERLAPPEDWINDOW, 760, 80, 320, 240) : C.dev_w;
    if (create) hr = c_create();
    drain();
    prog->mcount = 0;
    return hr;
}

/* step 13 (NL-3a, NF-4a, NR-1a (2)): arrangements 9/split/0 and 9ex/split/0, each case on its own device */
static void c_step13(void)
{
    if (cgate(13, "state arr=%s at=before", C.arr)) {
        HRESULT hr = c_fresh(1);
        if (FAILED(hr)) printf("# C13 arr=%s device create=%08lx\n", C.arr, X(hr));
        C.t13 = 1;
        c_state("before", 0);
    }
    if (cgate(13, "in-reset arr=%s from=ok", C.arr)) {
        if (C.t13 != 1) { printf("# C13 arr=%s not continued in a resumed child\n", C.arr); prog->done = 1; }
        else {
            UINT w = t_w ? t_w : fs_w, h = t_w ? t_h : fs_h;
            char tm[12] = "na";
            HRESULT hr = 0;
            UINT mw, mh;
            if (!c_fg && C.kind == K9EX) printf("# C13 arr=%s no-foreground: the window keys of in-reset-fs are not answers\n", C.arr);
            L("size=%ux%u", w, h);
            C.trig = 0;
            if (C.dev) { C.arm = 1; hr = c_reset_to(w, h); C.arm = 0; }
            curmode(&mw, &mh);
            drain();
            flush_ring();
            if (C.trig) snprintf(tm, sizeof(tm), "%04x", C.trig_msg);
            L("hr=%s trigger=%d trig_win=%s trig_msg=%s", h8(C.dev != NULL, X(hr)), C.trig, !C.trig ? "na" : C.trig_win ? "dev" : "focus", tm);
            L("mode_now=%ux%u", mw, mh);
            emit();
            c_state("in-reset-fs", 1);
        }
    }
    if (cgate(13, "state arr=%s at=away", C.arr)) {
        c_fresh(1);
        C.t13 = 2;
        SendMessageW(C.focus, WM_ACTIVATEAPP, FALSE, 0);
        c_state("away", 0);
    }
    if (cgate(13, "state arr=%s at=destroyed", C.arr)) {
        if (C.t13 != 2) { printf("# C13 arr=%s not continued in a resumed child\n", C.arr); prog->done = 1; }
        else {
            if (C.focus && C.focus != C.dev_w) DestroyWindow(C.focus);
            C.focus = NULL;
            C.fdead = 1;
            drain();
            c_state("destroyed", 0);
        }
    }
    for (int n = 1; n <= 3; n++) {
        int win = n == 3;
        if (!cgate(13, "reset arr=%s n=%d to=%s", C.arr, n, win ? "windowed" : "fullscreen")) continue;
        if (C.t13 != 2) { printf("# C13 arr=%s not continued in a resumed child\n", C.arr); prog->done = 1; continue; }
        c_called(C.dev ? c_reset(!win) : 0, win ? "destroyed-win" : (n == 1 ? "destroyed-fs1" : "destroyed-fs2"));
    }
}

/* a resumed child cannot continue a sequence that needs its device: say so once per case */
static int c_resumed(int have, int need)
{
    if (have == need) return 0;
    printf("# C%d arr=%s not continued in a resumed child\n", C.step, C.arr);
    prog->done = 1;
    return 1;
}

/* item 8: a Reset refused for its parameters (swap effect 0, fullscreen size F) */
static void c_refused_case(int step, const char *label)
{
    D3DPRESENT_PARAMETERS pp;
    D3DDISPLAYMODEEX m;
    HRESULT hr = 0;
    if (!cgate(step, "reset-refused arr=%s se=0", C.arr)) return;
    c_fullpp(&pp, &m, fs_w, fs_h);
    pp.SwapEffect = (D3DSWAPEFFECT)0;
    if (C.ex) hr = IDirect3DDevice9Ex_ResetEx(C.ex, &pp, &m);
    else if (C.dev) hr = IDirect3DDevice9_Reset(C.dev, &pp);
    C.fs_ok = 0;
    c_called(hr, label);
}

/* item 18 (NF-3a): FALSE, and FALSE again from the application's procedure while it handles the WM_DISPLAYCHANGE */
static void c_nested4(void)
{
    LRESULT ret;
    if (!cgate(4, "state arr=%s at=sim-away-nested", C.arr)) return;
    c_ready(1);
    C.dc = C.nested = 0;
    C.arm2 = 1;
    ret = SendMessageW(C.focus, WM_ACTIVATEAPP, FALSE, 0);
    printf("# C4 send arr=%s msg=001c wp=0 ret=%ld\n", C.arr, (long)ret);
    c_quiet(3000);
    C.arm2 = 0;
    L("displaychange=%d nested_seen=%s", C.dc, C.dc ? (C.nested ? "1" : "0") : "na");
    c_state("sim-away-nested", 0);
    C.redo = 2;
}

/* step 14 (NF-2): creation, and Reset from windowed to fullscreen, while a helper's window is the foreground window */
static void c_step14(void)
{
    if (cgate(14, "state arr=%s at=before-create", C.arr)) {
        c_fresh(0);
        helper_start();
        C.t14 = 1;
        c_state("before-create", 0);
    }
    if (cgate(14, "create arr=%s", C.arr) && !c_resumed(C.t14, 1)) c_called(c_create(), "created-away");
    if (cgate(14, "state arr=%s at=before-fullscreen", C.arr) && !c_resumed(C.t14, 1)) {
        c_mute(1);
        helper_stop();
        SetForegroundWindow(C.focus);
        drain();
        if (C.dev) c_reset(0);
        helper_start();
        c_mute(0);
        c_state("before-fullscreen", 0);
    }
    if (cgate(14, "reset arr=%s to=fullscreen", C.arr) && !c_resumed(C.t14, 1)) c_called(C.dev ? c_reset(1) : 0, "fullscreen-away");
    helper_stop();
}

/* step 15 (item 4): the real focus change three times on 9Ex, each on a device of its own, read once messages stop */
static void c_step15(void)
{
    for (int n = 1; n <= 3; n++) {
        DWORD waited;
        HRESULT hr;
        if (!cgate(15, "away arr=%s n=%d", C.arr, n)) continue;
        if (FAILED(hr = c_fresh(1))) printf("# C15 arr=%s device create=%08lx\n", C.arr, X(hr));
        C.naapp = 0;
        helper_go(0);
        waited = c_quiet(3000);
        L("waited=%lu activateapp=%d", X(waited), C.naapp != 0);
        c_state("away", 0);
        c_mute(1);
        helper_stop();
        c_mute(0);
    }
}

/* item 1 of run 17 (NF-1, NL-3): WM_ACTIVATEAPP TRUE sent to the focus window while a helper's window is the
 * foreground window; step 6, so a runner without the foreground skips it */
static void c_sent6(void)
{
    if (cgate(6, "state arr=%s at=away-sent", C.arr)) {
        c_ready(1);
        helper_start();
        c_quiet(3000);
        C.t6s = 1;
        c_state("away-sent", 0);
    }
    if (cgate(6, "state arr=%s at=back-sent-nofg", C.arr) && !c_resumed(C.t6s, 1)) {
        LRESULT ret = SendMessageW(C.focus, WM_ACTIVATEAPP, TRUE, 0);
        printf("# C6 send arr=%s msg=001c wp=1 ret=%ld\n", C.arr, (long)ret);
        c_state("back-sent-nofg", 0);
        c_mute(1);
        helper_stop();
        SetForegroundWindow(C.focus);
        pump(1000, NULL);
        c_mute(0);
        C.redo = 2;
        C.t6s = 2;
    }
}

/* step 16 (NL-2c): the device window made and served by a second thread, the focus window by the probe's thread */
static HWND t16_win;
static HANDLE t16_ready, t16_thread;
static DWORD t16_tid;

static DWORD WINAPI t16_main(LPVOID unused)
{
    MSG m;
    (void)unused;
    PeekMessageW(&m, NULL, 0, 0, PM_NOREMOVE);
    t16_win = mkwin(L"nprobe_c", 0, WS_OVERLAPPEDWINDOW, 80, 80, 640, 480);
    SetEvent(t16_ready);
    while (GetMessageW(&m, NULL, 0, 0) > 0) { TranslateMessage(&m); DispatchMessageW(&m); }
    if (t16_win) DestroyWindow(t16_win);
    return 0;
}

static void c_step16(void)
{
    if (cgate(16, "state arr=%s at=created", C.arr)) {
        HRESULT hr = E_FAIL;
        c_fresh(0);
        C.log = 0; /* two threads run the procedures: no message lines in this step */
        if (C.dev_w && C.dev_w != C.focus) DestroyWindow(C.dev_w);
        C.dev_w = t16_win = NULL;
        t16_ready = CreateEventW(NULL, TRUE, FALSE, NULL);
        t16_thread = t16_ready ? CreateThread(NULL, 0, t16_main, NULL, 0, &t16_tid) : NULL;
        if (t16_thread) WaitForSingleObject(t16_ready, 5000);
        C.dev_w = t16_win;
        if (C.dev_w) hr = c_create();
        drain();
        if (FAILED(hr))
            printf("# C16 arr=%s device create=%08lx thread=%d window=%d\n", C.arr, X(hr), t16_thread != NULL, C.dev_w != NULL);
        C.t16 = 1;
        c_state("created", 0);
    }
    if (cgate(16, "state arr=%s at=away", C.arr) && !c_resumed(C.t16, 1)) {
        C.log = 0;
        SendMessageW(C.focus, WM_ACTIVATEAPP, FALSE, 0);
        c_quiet(3000);
        c_state("away", 0);
    }
    if (cgate(16, "state arr=%s at=back", C.arr) && !c_resumed(C.t16, 1) && !c_nofg("back")) {
        C.log = 0;
        SendMessageW(C.focus, WM_ACTIVATEAPP, TRUE, 0);
        c_quiet(3000);
        c_state("back", 0);
    }
    if (cgate(16, "released arr=%s", C.arr) && !c_resumed(C.t16, 1)) {
        ULONG n = C.dev ? IDirect3DDevice9_Release(C.dev) : 0;
        DWORD w = WAIT_FAILED;
        C.dev = NULL;
        C.ex = NULL;
        drain();
        if (t16_thread) {
            PostThreadMessageW(t16_tid, WM_QUIT, 0, 0);
            w = WaitForSingleObject(t16_thread, 5000);
            CloseHandle(t16_thread);
            t16_thread = NULL;
        }
        if (t16_ready) { CloseHandle(t16_ready); t16_ready = NULL; }
        C.dev_w = NULL;
        drain();
        L("ret=%lu thread=%s", X(n), w == WAIT_OBJECT_0 ? "ended" : "timeout");
        emit();
        C.t16 = 2;
    }
    C.log = 1;
}

/* step 17 (NL-2's Reset on a 9Ex device): the same sequence with Reset and with ResetEx, each pass on a new fullscreen
 * device and windows of its own; Reset gets the parameters alone, ResetEx the D3DDISPLAYMODEEX as well */
static void c_reset17(int plain, int fullscreen, const char *label)
{
    D3DPRESENT_PARAMETERS pp;
    D3DDISPLAYMODEEX m;
    HRESULT hr = 0;
    UINT mw, mh;
    if (fullscreen) c_fullpp(&pp, &m, fs_w, fs_h); else common(&pp, C.dev_w);
    if (C.ex) hr = plain ? IDirect3DDevice9_Reset(C.dev, &pp) : IDirect3DDevice9Ex_ResetEx(C.ex, &pp, fullscreen ? &m : NULL);
    C.fs_ok = fullscreen && SUCCEEDED(hr);
    curmode(&mw, &mh);
    drain();
    flush_ring();
    L("hr=%s mode_now=%ux%u", h8(C.ex != NULL, X(hr)), mw, mh);
    emit();
    c_state(label, 1);
}

static void c_step17(void)
{
    static const char *const calls[] = {"reset", "resetex"};
    char label[32];
    for (int c = 0; c < 2; c++) {
        const char *cn = calls[c];
        if (cgate(17, "reset arr=%s call=%s to=windowed", C.arr, cn)) {
            HRESULT hr = c_fresh(1);
            if (FAILED(hr)) printf("# C17 arr=%s call=%s device create=%08lx\n", C.arr, cn, X(hr));
            C.t17 = c + 1;
            snprintf(label, sizeof(label), "%s-windowed", cn);
            c_reset17(!c, 0, label);
        }
        if (cgate(17, "reset arr=%s call=%s to=fullscreen", C.arr, cn) && !c_resumed(C.t17, c + 1)) {
            snprintf(label, sizeof(label), "%s-fullscreen", cn);
            c_reset17(!c, 1, label);
        }
        snprintf(label, sizeof(label), "%s-away", cn);
        if (cgate(17, "state arr=%s at=%s", C.arr, label) && !c_resumed(C.t17, c + 1)) {
            LRESULT ret = SendMessageW(C.focus, WM_ACTIVATEAPP, FALSE, 0);
            printf("# C17 send arr=%s msg=001c wp=0 ret=%ld\n", C.arr, (long)ret);
            c_quiet(3000);
            c_state(label, 0);
        }
        if (cgate(17, "reset arr=%s call=%s to=fullscreen", C.arr, cn) && !c_resumed(C.t17, c + 1)) {
            snprintf(label, sizeof(label), "%s-away-reset", cn);
            c_reset17(!c, 1, label);
        }
    }
}

static void c_arr(int no, int kind, int split, int nwc)
{
    memset(&C, 0, sizeof(C));
    C.no = no;
    C.skip = prog->cdead == no;
    C.kind = kind;
    C.split = split;
    C.nwc = nwc;
    snprintf(C.arr, sizeof(C.arr), "%s/%s/%s", knames[kind], split ? "split" : "same", nwc ? "nwc" : "0");
    if (cgate(1, "create arr=%s", C.arr)) c_called(c_create(), "created");
    c_reset_case(2, "reset", " to=windowed", 0, "windowed");
    if (kind == K9EX) c_mode_changed();
    c_reset_case(2, "reset", " to=fullscreen", 1, "fullscreen2");
    c_reset_case(2, "reset", " to=fullscreen", 1, "fullscreen3");
    c_refused_case(2, "refused");
    c_reset_case(2, "reset", " to=fullscreen", 1, "refused-reset");
    if (!nwc) c_asc_case(3, "asc", "asc");
    c_sim_case(4, "sim-away", FALSE);
    if (cgate(4, "state arr=%s at=sim-away-again", C.arr)) { /* NL-2a: FALSE again, the window left as the first left it */
        LRESULT ret;
        L("iconic_before=%d", IsIconic(C.dev_w) ? 1 : 0);
        ret = SendMessageW(C.focus, WM_ACTIVATEAPP, FALSE, 0);
        printf("# C4 send arr=%s msg=001c wp=0 ret=%ld\n", C.arr, (long)ret);
        c_state("sim-away-again", 0);
    }
    if (cgate(4, "state arr=%s at=sim-away2", C.arr)) { /* NL-2a: restore the device window, then FALSE again */
        LRESULT ret;
        ShowWindow(C.dev_w, SW_SHOWNOACTIVATE);
        drain();
        ret = SendMessageW(C.focus, WM_ACTIVATEAPP, FALSE, 0);
        printf("# C4 send arr=%s msg=001c wp=0 ret=%ld\n", C.arr, (long)ret);
        c_state("sim-away2", 0);
    }
    if (!nwc) c_asc_case(5, "asc-lost", "asc-lost");
    c_refused_case(4, "sim-away-refused");
    c_reset_case(4, "reset-away", "", 1, "sim-away-reset");
    c_sim_case(4, "sim-back", TRUE);
    c_reset_case_fg(4, "reset-back", 1, "sim-back-reset", 0);
    c_noreset4();
    if (!split) c_nested4();
    if (cgate(6, "state arr=%s at=away", C.arr)) {
        DWORD waited;
        c_ready(0);
        C.naapp = 0;
        helper_start();
        waited = c_quiet(3000);
        snprintf(C.tail, sizeof(C.tail), "waited=%lu activateapp=%d", X(waited), C.naapp != 0);
        c_state("away", 0);
    }
    c_reset_case(6, "reset-away", "", 1, "away-reset");
    if (cgate(6, "state arr=%s at=back", C.arr)) {
        helper_stop();
        SetForegroundWindow(C.focus);
        pump(1000, NULL);
        c_state("back", 0);
    }
    c_reset_case(6, "reset-back", "", 1, "back-reset");
    c_noreset6();
    c_sent6();
    if (!split && !nwc) c_step9();
    if (split) c_step10();
    if (no == 2) c_step11();
    if (no == 4) c_step12();
    if (cgate(8, "released arr=%s", C.arr)) {
        ULONG n;
        c_ready(0);
        n = C.dev ? IDirect3DDevice9_Release(C.dev) : 0;
        C.dev = NULL;
        C.ex = NULL;
        drain();
        flush_ring();
        c_windows(0);
        emit();
        if (n) printf("# C8 arr=%s the last Release returned %lu\n", C.arr, X(n));
    }
    if (split && !nwc) c_step13();
    if (!nwc) c_step14();
    if (kind == K9EX) c_step15();
    if (split && !nwc) c_step16();
    if (kind == K9EX) c_step17();
    c_end();
}

static void part_c(void)
{
    if (want("C0 mode")) { c_mode(); L("desktop=%ux%u fullscreen=%ux%u", desk_w, desk_h, fs_w, fs_h); emit(); }
    dev_drop();
    c_arr(1, K9, 0, 0);
    c_arr(2, K9, 1, 0);
    c_arr(3, K9EX, 0, 0);
    c_arr(4, K9EX, 1, 0);
    c_arr(5, K9, 0, 1);
    c_arr(6, K9EX, 0, 1);
}

/* ------------------------------------------------------------------ part D */
static const char *curs(HCURSOR before)
{
    HCURSOR c = GetCursor();
    return !c ? "null" : c == before ? "same" : "new";
}

static IDirect3DSurface9 *sysmem(IDirect3DDevice9 *d, UINT w, UINT h, D3DFORMAT f)
{
    IDirect3DSurface9 *s = NULL;
    HRESULT hr = IDirect3DDevice9_CreateOffscreenPlainSurface(d, w, h, f, D3DPOOL_SYSTEMMEM, &s, NULL);
    if (FAILED(hr)) { s = NULL; printf("# surface %ux%u format=%u create=%08lx\n", w, h, (unsigned)f, X(hr)); }
    return s;
}

/* a 32 x 32 A8R8G8B8 image as the device's cursor */
static void set_image(IDirect3DDevice9 *d)
{
    IDirect3DSurface9 *s = sysmem(d, 32, 32, D3DFMT_A8R8G8B8);
    HRESULT hr = s ? IDirect3DDevice9_SetCursorProperties(d, 0, 0, s) : E_FAIL;
    if (FAILED(hr)) printf("# SetCursorProperties 32x32 hr=%08lx\n", X(hr));
    if (s) IDirect3DSurface9_Release(s);
}

static UINT above(UINT v) { UINT p = 1; while (p <= v) p <<= 1; return p; }

static void d2(void)
{
    static const struct { const char *name; UINT w, h; D3DFORMAT f; UINT hx, hy; } t[] = {
        {"argb32", 32, 32, D3DFMT_A8R8G8B8, 0, 0}, {"argb16x64", 16, 64, D3DFMT_A8R8G8B8, 0, 0}, {"xrgb32", 32, 32, D3DFMT_X8R8G8B8, 0, 0},
        {"argb48x32", 48, 32, D3DFMT_A8R8G8B8, 0, 0}, {"argb32x48", 32, 48, D3DFMT_A8R8G8B8, 0, 0}, {"modew", 0, 32, D3DFMT_A8R8G8B8, 0, 0},
        {"modeh", 32, 0, D3DFMT_A8R8G8B8, 0, 0}, {"over", 0, 0, D3DFMT_A8R8G8B8, 0, 0}, {"null", 0, 0, D3DFMT_A8R8G8B8, 0, 0},
        {"hot31", 32, 32, D3DFMT_A8R8G8B8, 31, 31}, {"hot32", 32, 32, D3DFMT_A8R8G8B8, 32, 32}, {"hot1000", 32, 32, D3DFMT_A8R8G8B8, 1000, 1000},
        {"texlevel", 32, 32, D3DFMT_A8R8G8B8, 0, 0}, {"rt", 32, 32, D3DFMT_A8R8G8B8, 0, 0}, {"rtms", 32, 32, D3DFMT_A8R8G8B8, 0, 0},
        {"rttex", 32, 32, D3DFMT_A8R8G8B8, 0, 0}};
    for (unsigned i = 0; i < sizeof(t) / sizeof(t[0]); i++) {
        IDirect3DDevice9 *d;
        IDirect3DSurface9 *s = NULL;
        IDirect3DTexture9 *tex = NULL;
        UINT w = t[i].w, h = t[i].h, mw, mh;
        int call = 1, null = i == 8;
        if (!(null ? want_own("D2 props case=%s", t[i].name) : want("D2 props case=%s", t[i].name))) continue;
        if (!(d = usedev(K9))) { nodev(); continue; }
        curmode(&mw, &mh);
        if (i == 5) { w = mw; call = w && !(w & (w - 1)); }
        if (i == 6) { h = mh; call = h && !(h & (h - 1)); }
        if (i == 7) { w = above(mw); h = above(mh); }
        L("size=%ux%u hot=%u,%u", w, h, t[i].hx, t[i].hy);
        if (i == 12) {
            if (SUCCEEDED(IDirect3DDevice9_CreateTexture(d, 32, 32, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED, &tex, NULL)) && tex) {
                if (FAILED(IDirect3DTexture9_GetSurfaceLevel(tex, 0, &s))) s = NULL;
            } else tex = NULL;
        } else if (i == 13 || i == 14) {
            D3DMULTISAMPLE_TYPE ms = D3DMULTISAMPLE_NONE;
            if (i == 14) {
                if (SUCCEEDED(IDirect3D9_CheckDeviceMultiSampleType(o9, 0, D3DDEVTYPE_HAL, D3DFMT_A8R8G8B8, TRUE, D3DMULTISAMPLE_2_SAMPLES, NULL)))
                    ms = D3DMULTISAMPLE_2_SAMPLES;
                else if (SUCCEEDED(IDirect3D9_CheckDeviceMultiSampleType(o9, 0, D3DDEVTYPE_HAL, D3DFMT_A8R8G8B8, TRUE, D3DMULTISAMPLE_4_SAMPLES, NULL)))
                    ms = D3DMULTISAMPLE_4_SAMPLES;
                else call = 0;
            }
            if (call && FAILED(IDirect3DDevice9_CreateRenderTarget(d, 32, 32, D3DFMT_A8R8G8B8, ms, 0, FALSE, &s, NULL))) s = NULL;
        } else if (i == 15) { /* level 0 of a render-target texture (NC-2) */
            if (SUCCEEDED(IDirect3DDevice9_CreateTexture(d, 32, 32, 1, D3DUSAGE_RENDERTARGET, D3DFMT_A8R8G8B8, D3DPOOL_DEFAULT, &tex, NULL)) && tex) {
                if (FAILED(IDirect3DTexture9_GetSurfaceLevel(tex, 0, &s))) s = NULL;
            } else tex = NULL;
        } else if (call && !null) s = sysmem(d, w, h, t[i].f);
        if (call && (s || null)) L("hr=%08lx", X(IDirect3DDevice9_SetCursorProperties(d, t[i].hx, t[i].hy, s)));
        else L("hr=na");
        if (i == 0) L("mode=%ux%u", mw, mh);
        emit();
        if (s) IDirect3DSurface9_Release(s);
        if (tex) IDirect3DTexture9_Release(tex);
    }
    for (int c = 0; c < 2; c++) { /* item 15: modew and modeh on a fullscreen device in the first listed mode they fit */
        IDirect3D9 *o = get9();
        IDirect3DDevice9 *d = NULL;
        IDirect3DSurface9 *s = NULL;
        D3DPRESENT_PARAMETERS pp;
        D3DDISPLAYMODE dm, pick;
        HWND w;
        UINT n = o ? IDirect3D9_GetAdapterModeCount(o, 0, D3DFMT_X8R8G8B8) : 0;
        HRESULT hr;
        int found = 0;
        if (!want("D2 props case=%s", c ? "modeh-fs" : "modew-fs")) continue;
        memset(&pick, 0, sizeof(pick));
        for (UINT i = 0; i < n && !found; i++) {
            UINT v;
            if (FAILED(IDirect3D9_EnumAdapterModes(o, 0, D3DFMT_X8R8G8B8, i, &dm))) continue;
            v = c ? dm.Height : dm.Width;
            if (v && !(v & (v - 1))) { pick = dm; found = 1; }
        }
        if (!found) { L("size=0x0 hot=0,0 hr=na mode=na"); emit(); continue; }
        L("size=%ux%u hot=0,0", c ? 32 : pick.Width, c ? pick.Height : 32);
        dev_drop();
        w = mkwin(L"nprobe_w", 0, WS_POPUP, 0, 0, pick.Width, pick.Height);
        common(&pp, w);
        pp.Windowed = FALSE;
        pp.BackBufferWidth = pick.Width;
        pp.BackBufferHeight = pick.Height;
        pp.FullScreen_RefreshRateInHz = pick.RefreshRate;
        hr = w ? mkdev(K9, w, SWVP, &pp, NULL, &d) : E_FAIL;
        if (!d) printf("# D2 fullscreen %ux%u create=%08lx\n", pick.Width, pick.Height, X(hr));
        if (d) s = sysmem(d, c ? 32 : pick.Width, c ? pick.Height : 32, D3DFMT_A8R8G8B8);
        if (s) L("hr=%08lx", X(IDirect3DDevice9_SetCursorProperties(d, 0, 0, s)));
        else L("hr=na");
        L("mode=%ux%u", pick.Width, pick.Height);
        emit();
        if (s) IDirect3DSurface9_Release(s);
        if (d) IDirect3DDevice9_Release(d);
        if (w) DestroyWindow(w);
        drain();
        restore_mode();
    }
}

static void part_d(void)
{
    if (want("D1 show n=1")) {
        IDirect3DDevice9 *d = dev_new(K9, 0);
        HCURSOR before = GetCursor();
        if (d) {
            for (int n = 1; n <= 2; n++) {
                if (n > 1) cont("D1 show n=%d", n);
                L("ret=%d", IDirect3DDevice9_ShowCursor(d, TRUE) ? 1 : 0);
                L("cur=%s", curs(before));
                emit();
            }
        } else nodev();
    }
    d2();
    if (want("D3 show arg=1")) {
        static const BOOL args[] = {TRUE, TRUE, FALSE, FALSE};
        IDirect3DDevice9 *d = dev_new(K9, 0);
        if (d) {
            IDirect3DSurface9 *bad = sysmem(d, 32, 32, D3DFMT_X8R8G8B8);
            HCURSOR before;
            set_image(d);
            before = GetCursor();
            for (int n = 0; n < 4; n++) {
                if (n) cont("D3 show arg=%d", args[n] ? 1 : 0);
                L("ret=%d", IDirect3DDevice9_ShowCursor(d, args[n]) ? 1 : 0);
                L("cur=%s", curs(before));
                emit();
            }
            cont("D3 failed-props");
            IDirect3DDevice9_ShowCursor(d, TRUE);
            before = GetCursor(); /* "same" here: as just before the failing call */
            L("hr=%s", bad ? h8(1, X(IDirect3DDevice9_SetCursorProperties(d, 0, 0, bad))) : "na");
            L("cur=%s", curs(before));
            emit();
            if (bad) IDirect3DSurface9_Release(bad);
        } else nodev();
    }
    for (int shown = 1; shown >= 0; shown--) {
        IDirect3DDevice9 *d;
        D3DPRESENT_PARAMETERS pp;
        HCURSOR before;
        if (!want("D4 reset shown=%d", shown)) continue;
        if (!(d = dev_new(K9, 0))) { nodev(); continue; }
        set_image(d);
        if (shown) IDirect3DDevice9_ShowCursor(d, TRUE);
        before = GetCursor();
        devpp(&pp);
        L("hr=%08lx", X(IDirect3DDevice9_Reset(d, &pp)));
        L("show_ret=%d", IDirect3DDevice9_ShowCursor(d, TRUE) ? 1 : 0);
        L("cur=%s", curs(before));
        L("show2_ret=%d base=%s", IDirect3DDevice9_ShowCursor(d, TRUE) ? 1 : 0, before ? "set" : "null");
        emit();
    }
    for (int kind = K9; kind <= K9EX; kind++) { /* a Reset refused for a held resource (kind 9), and kind 9ex (NC-4) */
        IDirect3DDevice9 *d;
        IDirect3DTexture9 *held = NULL;
        D3DPRESENT_PARAMETERS pp;
        HCURSOR before;
        int fail = kind == K9;
        if (!want("D4 %s shown=1", fail ? "reset-failed" : "reset-9ex")) continue;
        if (!(d = dev_new(kind, 0))) { nodev(); continue; }
        set_image(d);
        IDirect3DDevice9_ShowCursor(d, TRUE);
        if (fail && FAILED(IDirect3DDevice9_CreateTexture(d, 64, 64, 1, 0, D3DFMT_X8R8G8B8, D3DPOOL_DEFAULT, &held, NULL))) held = NULL;
        before = GetCursor();
        devpp(&pp);
        L("hr=%08lx", X(IDirect3DDevice9_Reset(d, &pp)));
        L("show_ret=%d", IDirect3DDevice9_ShowCursor(d, TRUE) ? 1 : 0);
        L("cur=%s", curs(before));
        L("show2_ret=%d base=%s", IDirect3DDevice9_ShowCursor(d, TRUE) ? 1 : 0, before ? "set" : "null");
        emit();
        if (held) IDirect3DTexture9_Release(held);
        D.dirty = 1;
    }
    dev_drop();
}

/* ------------------------------------------------------------------ part E */
/* the centre pixel of the back buffer, through a plain render target when it is multisampled */
static int centre(IDirect3DDevice9 *d, int ms, DWORD *out)
{
    IDirect3DSurface9 *bb = NULL, *rt = NULL, *sys = NULL, *src;
    D3DLOCKED_RECT lr;
    int ok = 0;
    if (FAILED(IDirect3DDevice9_GetBackBuffer(d, 0, 0, D3DBACKBUFFER_TYPE_MONO, &bb))) return 0;
    if (FAILED(IDirect3DDevice9_CreateOffscreenPlainSurface(d, 640, 480, D3DFMT_X8R8G8B8, D3DPOOL_SYSTEMMEM, &sys, NULL))) sys = NULL;
    src = bb;
    if (ms) {
        if (FAILED(IDirect3DDevice9_CreateRenderTarget(d, 640, 480, D3DFMT_X8R8G8B8, D3DMULTISAMPLE_NONE, 0, FALSE, &rt, NULL))) rt = NULL;
        src = rt && SUCCEEDED(IDirect3DDevice9_StretchRect(d, bb, NULL, rt, NULL, D3DTEXF_NONE)) ? rt : NULL;
    }
    if (src && sys && SUCCEEDED(IDirect3DDevice9_GetRenderTargetData(d, src, sys)) &&
        SUCCEEDED(IDirect3DSurface9_LockRect(sys, &lr, NULL, D3DLOCK_READONLY))) {
        memcpy(out, (const BYTE *)lr.pBits + 240 * lr.Pitch + 320 * 4, 4);
        IDirect3DSurface9_UnlockRect(sys);
        ok = 1;
    }
    if (rt) IDirect3DSurface9_Release(rt);
    if (sys) IDirect3DSurface9_Release(sys);
    IDirect3DSurface9_Release(bb);
    return ok;
}

static void part_e(void)
{
    static const int types[] = {0, 2, 4};
    for (int i = 0; i < 3; i++) {
        int ms = types[i];
        for (int line = 0; line < 2; line++) {
            IDirect3DDevice9 *d;
            D3DPRESENT_PARAMETERS pp;
            HRESULT chk, hr;
            DWORD before = 0, after = 0;
            int okb, oka;
            if (!want("E1 %s ms=%d", line ? "discard" : "reset", ms)) continue;
            if (!(d = usedev(K9))) { nodev(); continue; }
            chk = ms ? IDirect3D9_CheckDeviceMultiSampleType(o9, 0, D3DDEVTYPE_HAL, D3DFMT_X8R8G8B8, TRUE, (D3DMULTISAMPLE_TYPE)ms, NULL) : D3D_OK;
            if (FAILED(chk)) { cont("# E1 %s ms=%d not offered check=%08lx", line ? "discard" : "reset", ms, X(chk)); emit(); continue; }
            devpp(&pp);
            pp.MultiSampleType = (D3DMULTISAMPLE_TYPE)ms;
            hr = IDirect3DDevice9_Reset(d, &pp);
            if (!line) {
                L("hr=%08lx", X(hr));
                devpp(&pp);
                pp.MultiSampleType = (D3DMULTISAMPLE_TYPE)ms;
                pp.Flags = D3DPRESENTFLAG_LOCKABLE_BACKBUFFER;
                L("lockable=%08lx", X(IDirect3DDevice9_Reset(d, &pp)));
            } else if (SUCCEEDED(hr)) {
                IDirect3DDevice9_Clear(d, 0, NULL, D3DCLEAR_TARGET, 0xFF336699, 1.0f, 0);
                okb = centre(d, ms, &before);
                L("present=%08lx", X(IDirect3DDevice9_Present(d, NULL, NULL, NULL, NULL)));
                oka = centre(d, ms, &after);
                L("before=%s after=%s", h8(okb, X(before)), h8(oka, X(after)));
            } else L("present=na before=na after=na");
            emit();
            recover();
        }
    }
    dev_drop();
}

/* ------------------------------------------------------------------ child, parent, main */
static void finish(int code)
{
    c_end();
    dev_drop();
    if (oex) IDirect3D9Ex_Release(oex);
    if (o9) IDirect3D9_Release(o9);
    ExitProcess(code);
}

static void classes(void)
{
    WNDCLASSW wc;
    memset(&wc, 0, sizeof(wc));
    wc.hInstance = GetModuleHandleW(NULL);
    wc.hCursor = LoadCursorW(NULL, (LPCWSTR)IDC_ARROW);
    wc.hbrBackground = (HBRUSH)GetStockObject(BLACK_BRUSH);
    wc.lpfnWndProc = DefWindowProcW;
    wc.lpszClassName = L"nprobe_w";
    RegisterClassW(&wc);
    wc.lpfnWndProc = cproc;
    wc.lpszClassName = L"nprobe_c";
    RegisterClassW(&wc);
}

static void child(void)
{
    IDirect3D9 *o;
    D3DDISPLAYMODE dm;
    classes();
    win0 = mkwin(L"nprobe_w", 0, WS_OVERLAPPEDWINDOW, 40, 40, 640, 480);
    sfw0 = win0 ? fg_take(win0) : FALSE;
    drain();
    curmode(&desk_w, &desk_h);
    if ((o = get9()) && SUCCEEDED(IDirect3D9_GetAdapterDisplayMode(o, 0, &dm))) { desk_fmt = dm.Format; desk_hz = dm.RefreshRate; }
    if (want("# nprobe 1")) header();
    part_a();
    part_b();
    part_c();
    part_d();
    part_e();
    finish(0);
}

/* run children until one ends with 0: from the case a child asked for (own child), or after a case that died */
static int parent(void)
{
    SECURITY_ATTRIBUTES sa = {sizeof(sa), NULL, TRUE};
    HANDLE h[3] = {GetStdHandle(STD_INPUT_HANDLE), GetStdHandle(STD_OUTPUT_HANDLE), GetStdHandle(STD_ERROR_HANDLE)};
    HANDLE map = CreateFileMappingA(INVALID_HANDLE_VALUE, &sa, PAGE_READWRITE, 0, sizeof(struct progress), NULL);
    char self[MAX_PATH], cmd[MAX_PATH + 64];
    LONG next = 0;
    int bad = 0;
    if (!map || !(prog = MapViewOfFile(map, FILE_MAP_WRITE, 0, 0, sizeof(*prog))) || !GetModuleFileNameA(NULL, self, sizeof(self))) {
        printf("# nprobe parent setup error=%lu\n", X(GetLastError()));
        return 1;
    }
    for (int k = 0; k < 3; k++) SetHandleInformation(h[k], HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
    for (int run = 0; run < 500 && bad < 64; run++) {
        STARTUPINFOA si;
        PROCESS_INFORMATION pi;
        DWORD code = 0, t0;
        LONG beat, cdead = prog->cdead;
        int hung = 0;
        memset(prog, 0, sizeof(*prog));
        prog->cdead = cdead;
        prog->idx = -1;
        prog->done = 1;
        prog->restart = -1;
        memset(&si, 0, sizeof(si));
        si.cb = sizeof(si);
        si.dwFlags = STARTF_USESTDHANDLES;
        si.hStdInput = h[0]; si.hStdOutput = h[1]; si.hStdError = h[2];
        snprintf(cmd, sizeof(cmd), "\"%s\" --child %ld %lu", self, (long)next, X((ULONG_PTR)map));
        if (!CreateProcessA(NULL, cmd, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi)) {
            printf("# nprobe child create error=%lu\n", X(GetLastError()));
            return 1;
        }
        beat = prog->beat;
        t0 = GetTickCount();
        while (WaitForSingleObject(pi.hProcess, 100) == WAIT_TIMEOUT) {
            if (prog->beat != beat) { beat = prog->beat; t0 = GetTickCount(); }
            else if (GetTickCount() - t0 > CASE_MS) {
                hung = 1;
                TerminateProcess(pi.hProcess, 2);
                WaitForSingleObject(pi.hProcess, 5000);
                break;
            }
        }
        GetExitCodeProcess(pi.hProcess, &code);
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        if (!hung && code == 0) { printf("# nprobe done\n"); return 0; }
        if (!hung && code == 3 && prog->restart >= next) { next = prog->restart; continue; }
        bad++;
        ChangeDisplaySettingsW(NULL, 0); /* a child that died fullscreen */
        if (!prog->reported) end_step();
        if (!hung && prog->done && prog->restart > next) { /* died while leaving for an own-child case */
            printf("# nprobe child ended with code=%08lx before case %ld\n", X(code), (long)prog->restart);
            next = prog->restart;
        } else if (prog->idx >= next && !prog->done) {
            if (hung) printf("%s hung\n", prog->line);
            else if (!prog->reported) printf("%s crashed code=%08lx\n", prog->line, X(code));
            next = prog->idx + 1;
        } else {
            next = (prog->idx >= next ? prog->idx + 1 : next) + 1;
            printf("# nprobe %s outside a case code=%08lx; case %ld skipped\n", hung ? "hung" : "ended", X(code), (long)next - 1);
        }
    }
    printf("# nprobe stopped: too many restarts\n# nprobe done\n");
    return 1;
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc == 4 && !strcmp(argv[1], "helper")) { classes(); return helper(argv[2], argv[3]); }
    if (argc != 4 || strcmp(argv[1], "--child")) return parent();
    from = strtol(argv[2], NULL, 10);
    prog = MapViewOfFile((HANDLE)(ULONG_PTR)strtoul(argv[3], NULL, 10), FILE_MAP_WRITE, 0, 0, sizeof(*prog));
    if (!prog) return 1;
    main_tid = GetCurrentThreadId();
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    SetUnhandledExceptionFilter(crashed);
    child();
    return 0;
}
