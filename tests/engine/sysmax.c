/* sysmax.exe [off] (x64, i386, ARM64): what the system command "maximize" does to hidden windows
 * (engine patch 0290). A window that is hidden and already maximized must stay hidden and inactive, as on
 * Windows; a later ShowWindow or SetWindowPlacement must still show, activate and size it. "off" is the
 * control run with VMMATE_SYSMAX=0: there the command shows and activates the window, as Wine does.
 * The first idea and its Windows 11 results come from Wine merge request 11501 by Xinyuanchen Chen
 * (dlls/user32/tests/win.c, LGPL-2.1-or-later). Cases 6 and 7 are not measured on Windows: they only pin
 * that the patch leaves them alone. Prints one line per check and "sysmax: done, N failed"; exits 0 when
 * N is 0. Licence: LGPL-2.1-or-later.
 */
#include <windows.h>
#include <stdio.h>

static int failed, activations;

static LRESULT CALLBACK proc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp)
{
    if (msg == WM_ACTIVATE && LOWORD(wp) != WA_INACTIVE) activations++;
    return DefWindowProcW(hwnd, msg, wp, lp);
}

static void pump(void)
{
    MSG msg;
    while (PeekMessageW(&msg, NULL, 0, 0, PM_REMOVE)) DispatchMessageW(&msg);
}

static HWND make(DWORD style)
{
    HWND hwnd = CreateWindowExW(0, L"vmmate_sysmax", L"sysmax", WS_OVERLAPPEDWINDOW | style, 100, 100, 400, 300,
                                0, 0, GetModuleHandleW(NULL), NULL);
    if (!hwnd)
    {
        printf("sysmax: no window, error %lu\n", GetLastError());
        exit(2);
    }
    pump();
    activations = 0;
    return hwnd;
}

static void check(const char *name, HWND hwnd, int visible, int zoomed, int active)
{
    int v = !!IsWindowVisible(hwnd), z = !!IsZoomed(hwnd), a = GetActiveWindow() == hwnd, n = activations;
    int ok = v == visible && z == zoomed && a == active && (n > 0) == active;
    RECT r;

    GetWindowRect(hwnd, &r);
    printf("%s %-44s visible %d maximized %d active %d WM_ACTIVATE %d rect %ld,%ld-%ld,%ld\n", ok ? "ok  " : "FAIL",
           name, v, z, a, n, r.left, r.top, r.right, r.bottom);
    if (!ok) failed++;
}

static void fills(const char *name, HWND hwnd)
{
    MONITORINFO mi = { sizeof(mi) };
    RECT r;
    int ok;

    GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY), &mi);
    GetWindowRect(hwnd, &r);
    ok = r.left <= mi.rcWork.left && r.top <= mi.rcWork.top && r.right >= mi.rcWork.right && r.bottom >= mi.rcWork.bottom;
    printf("%s %-44s work area %ld,%ld-%ld,%ld\n", ok ? "ok  " : "FAIL", name, mi.rcWork.left, mi.rcWork.top,
           mi.rcWork.right, mi.rcWork.bottom);
    if (!ok) failed++;
}

static void drop(HWND hwnd)
{
    DestroyWindow(hwnd);
    pump();
}

int main(int argc, char **argv)
{
    int off = argc > 1 && !strcmp(argv[1], "off");
    WNDCLASSW wc = { 0 };
    WINDOWPLACEMENT wp = { sizeof(wp) };
    HWND hwnd;

    setvbuf(stdout, NULL, _IONBF, 0);
    wc.lpfnWndProc = proc;
    wc.hInstance = GetModuleHandleW(NULL);
    wc.lpszClassName = L"vmmate_sysmax";
    RegisterClassW(&wc);
    /* the first ShowWindow of a process may use the command it was started with */
    hwnd = make(0);
    ShowWindow(hwnd, SW_SHOWNORMAL);
    drop(hwnd);

    hwnd = make(WS_MAXIMIZE);
    SendMessageW(hwnd, WM_SYSCOMMAND, SC_MAXIMIZE, 0);
    check("1 hidden maximized, SC_MAXIMIZE", hwnd, off, 1, off);
    if (!off)
    {
        ShowWindow(hwnd, SW_SHOW);
        check("2 then ShowWindow(SW_SHOW)", hwnd, 1, 1, 1);
        fills("2 fills the work area", hwnd);
    }
    drop(hwnd);

    hwnd = make(WS_MAXIMIZE);
    SendMessageW(hwnd, WM_SYSCOMMAND, SC_MAXIMIZE, 0);
    GetWindowPlacement(hwnd, &wp);
    wp.showCmd = SW_SHOWMAXIMIZED;
    SetRect(&wp.rcNormalPosition, 150, 150, 650, 550);
    SetWindowPlacement(hwnd, &wp);
    check("3 then SetWindowPlacement(maximized)", hwnd, 1, 1, 1);
    fills("3 fills the work area", hwnd);
    ShowWindow(hwnd, SW_RESTORE);
    check("3 then ShowWindow(SW_RESTORE)", hwnd, 1, 0, 1);
    drop(hwnd);

    hwnd = make(WS_MAXIMIZE);
    ShowWindow(hwnd, SW_SHOWMAXIMIZED);
    check("4 hidden maximized, SW_SHOWMAXIMIZED", hwnd, 1, 1, 1);
    fills("4 fills the work area", hwnd);
    drop(hwnd);

    hwnd = make(0);
    ShowWindow(hwnd, SW_SHOW);
    SendMessageW(hwnd, WM_SYSCOMMAND, SC_MAXIMIZE, 0);
    check("5 visible normal, SC_MAXIMIZE", hwnd, 1, 1, 1);
    fills("5 fills the work area", hwnd);
    ShowWindow(hwnd, SW_MINIMIZE);
    pump();
    activations = 0;
    SendMessageW(hwnd, WM_SYSCOMMAND, SC_MAXIMIZE, 0);
    check("5 then minimized, SC_MAXIMIZE", hwnd, 1, 1, 1);
    drop(hwnd);

    hwnd = make(0);
    SendMessageW(hwnd, WM_SYSCOMMAND, SC_MAXIMIZE, 0);
    check("6 hidden normal, SC_MAXIMIZE", hwnd, 1, 1, 1);
    drop(hwnd);

    hwnd = make(0);
    SetWindowLongW(hwnd, GWL_STYLE, GetWindowLongW(hwnd, GWL_STYLE) | WS_MAXIMIZE | WS_MINIMIZE);
    SendMessageW(hwnd, WM_SYSCOMMAND, SC_MAXIMIZE, 0);
    check("7 hidden, maximized and minimized, SC_MAXIMIZE", hwnd, 1, 1, 1);
    drop(hwnd);

    printf("sysmax: done, %d failed%s\n", failed, off ? " (control run)" : "");
    return failed ? 1 : 0;
}
