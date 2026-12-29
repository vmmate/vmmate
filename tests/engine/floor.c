/* Memory-floor probe: one process that walks through the stages a Windows process goes
 * through, stopping after each so the harness (scripts/mem-floor.py) can measure the
 * process from macOS (footprint, vmmap) at that point.
 *
 * Usage: floor.exe <dir> [fonts]
 *   Stage n is entered when <dir>\go<n> exists; after doing its work the probe writes
 *   <dir>\at<n> and waits (polling every 50 ms) for go<n+1>. Stages:
 *     0  nothing (kernel32 only: the idle console floor)
 *     1  LoadLibrary user32 + gdi32 (Wine's GUI stack mapped, no display yet)
 *     2  GetSystemMetrics + EnumDisplayMonitors (the display driver and the display
 *        configuration: what win32u's first display query costs)
 *     3  a window created, shown and painted, messages pumped (the first window)
 *   With "fonts", stage 2 also writes <dir>\fonts.txt (faces enumerated, what Arial maps to).
 *   After stage 3 (or when go<n> is "quit") the probe exits 0. Only kernel32 is imported;
 *   user32/gdi32 are loaded at run time so stage 0 is a true console process. */
#include <windows.h>
#include <stdio.h>

static char dir[MAX_PATH - 32];

static int exists(const char *name)
{
    char p[MAX_PATH];
    snprintf(p, sizeof(p), "%s\\%s", dir, name);
    return GetFileAttributesA(p) != INVALID_FILE_ATTRIBUTES;
}

static void mark(const char *name)
{
    char p[MAX_PATH];
    HANDLE h;
    snprintf(p, sizeof(p), "%s\\%s", dir, name);
    h = CreateFileA(p, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
}

typedef BOOL (WINAPI *peek_fn)(MSG *, HWND, UINT, UINT, UINT);
typedef BOOL (WINAPI *translate_fn)(const MSG *);
typedef LRESULT (WINAPI *dispatch_fn)(const MSG *);
static peek_fn peek;
static translate_fn translate;
static dispatch_fn dispatch;

/* Wait for go<n>, pumping messages once a window exists. */
static void wait_go(int n, int pump)
{
    char name[16];
    snprintf(name, sizeof(name), "go%d", n);
    while (!exists(name))
    {
        if (pump)
        {
            MSG m;
            while (peek(&m, NULL, 0, 0, PM_REMOVE)) { translate(&m); dispatch(&m); }
        }
        Sleep(50);
    }
}

static BOOL CALLBACK count_monitor(HMONITOR m, HDC dc, RECT *r, LPARAM lp)
{
    (*(int *)lp)++;
    return TRUE;
}

static FILE *face_list;

static int CALLBACK count_face(const LOGFONTA *lf, const TEXTMETRICA *tm, DWORD type, LPARAM lp)
{
    (*(int *)lp)++;
    if (face_list) fprintf(face_list, "%s|%d|%lu\n", lf->lfFaceName, lf->lfCharSet, type);
    return 1;
}

/* <dir>\fonts.txt: how many font faces GDI enumerates and what "Arial" resolves to, so a
   change in how fonts are loaded can be checked against the same numbers. */
static void report_fonts(HMODULE user32, HMODULE gdi32)
{
    HDC (WINAPI *get_dc)(HWND) = (void *)GetProcAddress(user32, "GetDC");
    int (WINAPI *release_dc)(HWND, HDC) = (void *)GetProcAddress(user32, "ReleaseDC");
    int (WINAPI *enum_fonts)(HDC, LOGFONTA *, FONTENUMPROCA, LPARAM, DWORD) =
        (void *)GetProcAddress(gdi32, "EnumFontFamiliesExA");
    HFONT (WINAPI *create_font)(const LOGFONTA *) = (void *)GetProcAddress(gdi32, "CreateFontIndirectA");
    HGDIOBJ (WINAPI *select)(HDC, HGDIOBJ) = (void *)GetProcAddress(gdi32, "SelectObject");
    int (WINAPI *text_face)(HDC, int, char *) = (void *)GetProcAddress(gdi32, "GetTextFaceA");
    BOOL (WINAPI *del)(HGDIOBJ) = (void *)GetProcAddress(gdi32, "DeleteObject");
    LOGFONTA lf = {0};
    char face[LF_FACESIZE] = "", p[MAX_PATH];
    int faces = 0;
    HDC dc = get_dc(NULL);
    HFONT font, old;
    FILE *f;
    lf.lfCharSet = DEFAULT_CHARSET;
    snprintf(p, sizeof(p), "%s\\faces.txt", dir);
    face_list = fopen(p, "w");
    enum_fonts(dc, &lf, count_face, (LPARAM)&faces, 0);
    if (face_list) fclose(face_list);
    face_list = NULL;
    lstrcpyA(lf.lfFaceName, "Arial");
    lf.lfHeight = -16;
    font = create_font(&lf);
    old = select(dc, font);
    text_face(dc, sizeof(face), face);
    select(dc, old);
    del(font);
    release_dc(NULL, dc);
    snprintf(p, sizeof(p), "%s\\fonts.txt", dir);
    if ((f = fopen(p, "w")))
    {
        fprintf(f, "faces %d arial %s\n", faces, face);
        fclose(f);
    }
}

int main(int argc, char **argv)
{
    HMODULE user32, gdi32;
    int monitors = 0;
    if (argc < 2) return 2;
    lstrcpynA(dir, argv[1], sizeof(dir));

    wait_go(0, 0);
    mark("at0");

    wait_go(1, 0);
    user32 = LoadLibraryA("user32.dll");
    gdi32 = LoadLibraryA("gdi32.dll");
    if (!user32 || !gdi32) return 3;
    peek = (peek_fn)GetProcAddress(user32, "PeekMessageA");
    translate = (translate_fn)GetProcAddress(user32, "TranslateMessage");
    dispatch = (dispatch_fn)GetProcAddress(user32, "DispatchMessageA");
    mark("at1");

    wait_go(2, 0);
    {
        int (WINAPI *metrics)(int) = (void *)GetProcAddress(user32, "GetSystemMetrics");
        BOOL (WINAPI *enum_mon)(HDC, const RECT *, MONITORENUMPROC, LPARAM) =
            (void *)GetProcAddress(user32, "EnumDisplayMonitors");
        int cx = metrics(SM_CXSCREEN);
        enum_mon(NULL, NULL, count_monitor, (LPARAM)&monitors);
        printf("screen %d monitors %d\n", cx, monitors);
        fflush(stdout);
    }
    if (argc > 2 && !strcmp(argv[2], "fonts")) report_fonts(user32, gdi32);
    mark("at2");

    wait_go(3, 0);
    {
        ATOM (WINAPI *reg)(const WNDCLASSA *) = (void *)GetProcAddress(user32, "RegisterClassA");
        HWND (WINAPI *create)(DWORD, LPCSTR, LPCSTR, DWORD, int, int, int, int, HWND, HMENU, HINSTANCE, LPVOID) =
            (void *)GetProcAddress(user32, "CreateWindowExA");
        BOOL (WINAPI *show)(HWND, int) = (void *)GetProcAddress(user32, "ShowWindow");
        BOOL (WINAPI *update)(HWND) = (void *)GetProcAddress(user32, "UpdateWindow");
        WNDCLASSA wc = {0};
        HWND hwnd;
        wc.lpfnWndProc = (WNDPROC)GetProcAddress(user32, "DefWindowProcA");
        wc.hInstance = GetModuleHandleA(NULL);
        wc.lpszClassName = "vmmate_floor";
        wc.hbrBackground = (HBRUSH)(COLOR_WINDOW + 1);
        reg(&wc);
        hwnd = create(0, "vmmate_floor", "vmmate floor probe", WS_OVERLAPPEDWINDOW, 40, 40, 400, 300,
                      NULL, NULL, wc.hInstance, NULL);
        if (!hwnd) return 4;
        show(hwnd, SW_SHOWNORMAL);
        update(hwnd);
        {
            MSG m;
            DWORD end = GetTickCount() + 500;
            while (GetTickCount() < end)
            {
                while (peek(&m, NULL, 0, 0, PM_REMOVE)) { translate(&m); dispatch(&m); }
                Sleep(10);
            }
        }
    }
    mark("at3");
    wait_go(4, 1);
    return 0;
}
