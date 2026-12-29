/* arm64ec_x64_gui.exe: an x86-64 GUI round trip on the ARM64EC engine (arm64-wine.md §9).
 * A window with an Edit, a Button and a Static like vmmate-fixture; it clicks its own button
 * (BM_CLICK: the native button window procedure sends WM_COMMAND back into this x64 window
 * procedure), the handler copies the edit text into the label, then the program checks the
 * label and exits 0 ("x64 gui: OK"). Steps go to stdout so a hang shows where it stopped.
 *
 * Build (VMM_ARM64EC=1 engine/build-arm64.sh <work-dir> hello does this):
 *   x86_64-w64-mingw32-clang -O2 -o arm64ec_x64_gui.exe arm64ec_x64_gui.c -luser32 -lgdi32
 */
#include <stdio.h>
#include <string.h>
#include <windows.h>

static HWND edit, button, label;
static int commands;

static LRESULT CALLBACK proc(HWND h, UINT m, WPARAM wp, LPARAM lp)
{
    if (m == WM_COMMAND && LOWORD(wp) == 102)
    {
        WCHAR buf[256], out[300];
        commands++;
        GetWindowTextW(edit, buf, 256);
        swprintf(out, 300, L"echo: %ls", buf);
        SetWindowTextW(label, out);
        return 0;
    }
    if (m == WM_DESTROY) { PostQuitMessage(0); return 0; }
    return DefWindowProcW(h, m, wp, lp);
}

int main(int argc, char **argv)
{
    WNDCLASSW wc = { 0 };
    WCHAR got[300];
    HWND main_w;
    MSG msg;
    /* --stay: after the round trip, keep the window open in a normal message loop (for
     * start-up/CPU/RAM measurements through the controller's launch/status/screenshot). */
    int stay = argc > 1 && !strcmp(argv[1], "--stay");

    setvbuf(stdout, NULL, _IONBF, 0);
    wc.lpfnWndProc = proc;
    wc.hInstance = GetModuleHandleW(NULL);
    wc.lpszClassName = L"X64Gui";
    if (!RegisterClassW(&wc)) { printf("RegisterClass failed\n"); return 1; }
    main_w = CreateWindowW(L"X64Gui", L"x64 gui", WS_OVERLAPPEDWINDOW | WS_VISIBLE, 100, 100, 400, 140,
                           NULL, NULL, wc.hInstance, NULL);
    edit = CreateWindowW(L"Edit", L"", WS_CHILD | WS_VISIBLE | WS_BORDER, 10, 10, 200, 24, main_w, (HMENU)101, NULL, NULL);
    button = CreateWindowW(L"Button", L"Echo", WS_CHILD | WS_VISIBLE, 220, 10, 80, 24, main_w, (HMENU)102, NULL, NULL);
    label = CreateWindowW(L"Static", L"", WS_CHILD | WS_VISIBLE, 10, 44, 300, 24, main_w, (HMENU)103, NULL, NULL);
    printf("windows created: %p %p %p %p\n", main_w, edit, button, label);
    if (!main_w || !edit || !button || !label)
    {
        /* e.g. a bare prefix without a display driver: run it through the controller */
        printf("x64 gui: FAIL (no windows: no display driver?)\n");
        return 3;
    }
    while (PeekMessageW(&msg, NULL, 0, 0, PM_REMOVE)) { TranslateMessage(&msg); DispatchMessageW(&msg); }
    printf("initial messages pumped\n");
    SetWindowTextW(edit, L"hello x64");
    printf("edit text set\n");
    SendMessageW(button, BM_CLICK, 0, 0);
    printf("clicked: %d command(s)\n", commands);
    GetWindowTextW(label, got, 300);
    printf("label: %ls\n", got);
    if (stay)
    {
        while (GetMessageW(&msg, NULL, 0, 0) > 0) { TranslateMessage(&msg); DispatchMessageW(&msg); }
        return 0;
    }
    DestroyWindow(main_w);
    while (GetMessageW(&msg, NULL, 0, 0) > 0) DispatchMessageW(&msg);
    if (commands != 1 || wcscmp(got, L"echo: hello x64")) { printf("x64 gui: FAIL\n"); return 2; }
    printf("x64 gui: OK\n");
    return 0;
}
