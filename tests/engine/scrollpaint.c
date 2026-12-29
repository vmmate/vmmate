/* scrollpaint.exe <out file>: engine patch 0042 (scroll bars not repainted by an unchanged
 * SetScrollInfo). A window with standard vertical and horizontal scroll bars and
 * a scroll bar control go through a sequence of SetScrollInfo / SetScrollRange / SetScrollPos /
 * EnableScrollBar / ShowScrollBar calls (value changes, the same values again, page-only changes,
 * SIF_DISABLENOSCROLL, collapsed ranges that hide a bar, redraw TRUE and FALSE, an app drawing
 * over the bar first). After every step the window's pixels (window DC, whole window), its
 * scroll info, scroll bar info and style are written to the output. The probe runs it with
 * Wine's repaint (VMMATE_SCROLL_REPAINT=1) and without; the files must be identical, except
 * where Wine's own repaint wipes what the app drew over an unchanged bar (step "overdraw",
 * reported apart). */
#include <windows.h>
#include <stdio.h>

static FILE *out;
static HWND wnd, ctl;
static int step;

static DWORD hash(const BYTE *p, size_t n)
{
    DWORD h = 2166136261u;
    while (n--) h = (h ^ *p++) * 16777619u;
    return h;
}

static void capture(const char *label)
{
    RECT r;
    HDC wdc, mem;
    HBITMAP bmp, old;
    BITMAPINFO bi = { { sizeof(BITMAPINFOHEADER) } };
    BYTE *bits;
    int w, h, bar;
    MSG msg;

    while (PeekMessageW(&msg, NULL, 0, 0, PM_REMOVE)) DispatchMessageW(&msg);
    GetWindowRect(wnd, &r);
    w = r.right - r.left;
    h = r.bottom - r.top;
    bi.bmiHeader.biWidth = w;
    bi.bmiHeader.biHeight = -h;
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    wdc = GetWindowDC(wnd);
    mem = CreateCompatibleDC(wdc);
    bmp = CreateDIBSection(mem, &bi, DIB_RGB_COLORS, (void **)&bits, NULL, 0);
    old = SelectObject(mem, bmp);
    BitBlt(mem, 0, 0, w, h, wdc, 0, 0, SRCCOPY);
    fprintf(out, "%02d %-28s pixels %08lx", step++, label, hash(bits, (size_t)w * h * 4));
    for (bar = SB_HORZ; bar <= SB_CTL; bar++)
    {
        SCROLLINFO si = { sizeof(si), SIF_ALL };
        SCROLLBARINFO sbi = { sizeof(sbi) };
        HWND target = bar == SB_CTL ? ctl : wnd;
        GetScrollInfo(target, bar, &si);
        GetScrollBarInfo(target, bar == SB_HORZ ? OBJID_HSCROLL : bar == SB_VERT ? OBJID_VSCROLL : OBJID_CLIENT, &sbi);
        fprintf(out, " | %d %d %u %d %d st %lx/%lx/%lx thumb %d-%d", si.nMin, si.nMax, si.nPage, si.nPos,
                si.nTrackPos, sbi.rgstate[0], sbi.rgstate[1], sbi.rgstate[3], sbi.xyThumbTop, sbi.xyThumbBottom);
    }
    fprintf(out, " | style %08lx\n", GetWindowLongW(wnd, GWL_STYLE));
    SelectObject(mem, old);
    DeleteObject(bmp);
    DeleteDC(mem);
    ReleaseDC(wnd, wdc);
}

static void set(HWND target, int bar, UINT mask, int min, int max, UINT page, int pos, BOOL redraw, const char *label)
{
    SCROLLINFO si = { sizeof(si), mask, min, max, page, pos, 0 };
    SetScrollInfo(target, bar, &si, redraw);
    capture(label);
}

int main(int argc, char **argv)
{
    HDC dc;
    RECT r;
    int i;

    if (argc < 2 || !(out = fopen(argv[1], "w"))) return 2;
    wnd = CreateWindowExW(0, L"STATIC", L"scrollpaint", WS_OVERLAPPEDWINDOW | WS_VSCROLL | WS_HSCROLL | WS_VISIBLE,
                          10, 10, 420, 300, NULL, NULL, NULL, NULL);
    ctl = CreateWindowExW(0, L"SCROLLBAR", L"", WS_CHILD | WS_VISIBLE | SBS_HORZ, 10, 10, 200, 20, wnd, NULL, NULL, NULL);
    UpdateWindow(wnd);
    capture("initial");
    for (i = 0; i < 2; i++)
    {
        set(wnd, SB_VERT, SIF_ALL, 0, 100, 10, 0, TRUE, "vert range");
        set(wnd, SB_VERT, SIF_ALL, 0, 100, 10, 0, TRUE, "vert same");
        set(wnd, SB_VERT, SIF_POS, 0, 0, 0, 40, TRUE, "vert pos");
        set(wnd, SB_VERT, SIF_POS, 0, 0, 0, 40, TRUE, "vert pos same");
        set(wnd, SB_VERT, SIF_PAGE, 0, 0, 30, 0, TRUE, "vert page");
        set(wnd, SB_VERT, SIF_PAGE, 0, 0, 30, 0, TRUE, "vert page same");
        set(wnd, SB_VERT, SIF_POS, 0, 0, 0, 500, TRUE, "vert pos clamped");
        set(wnd, SB_VERT, SIF_POS, 0, 0, 0, 500, TRUE, "vert pos clamped same");
        set(wnd, SB_VERT, SIF_ALL, 0, 5, 10, 0, TRUE, "vert collapse (hide)");
        set(wnd, SB_VERT, SIF_ALL, 0, 5, 10, 0, TRUE, "vert collapse same");
        set(wnd, SB_VERT, SIF_ALL | SIF_DISABLENOSCROLL, 0, 5, 10, 0, TRUE, "vert disablenoscroll");
        set(wnd, SB_VERT, SIF_ALL | SIF_DISABLENOSCROLL, 0, 5, 10, 0, TRUE, "vert disablenoscroll same");
        set(wnd, SB_VERT, SIF_ALL, 0, 200, 20, 7, TRUE, "vert show again");
        set(wnd, SB_HORZ, SIF_ALL, 0, 50, 5, 3, FALSE, "horz no redraw");
        set(wnd, SB_HORZ, SIF_ALL, 0, 50, 5, 3, TRUE, "horz same, redraw");
        set(wnd, SB_HORZ, SIF_ALL, 0, 50, 5, 9, TRUE, "horz pos");
        set(ctl, SB_CTL, SIF_ALL, 0, 10, 2, 1, TRUE, "ctl range");
        set(ctl, SB_CTL, SIF_ALL, 0, 10, 2, 1, TRUE, "ctl same");
        set(ctl, SB_CTL, SIF_ALL | SIF_DISABLENOSCROLL, 0, 1, 2, 0, TRUE, "ctl disable");
        set(ctl, SB_CTL, SIF_ALL | SIF_DISABLENOSCROLL, 0, 1, 2, 0, TRUE, "ctl disable same");
        set(ctl, SB_CTL, SIF_ALL, 0, 10, 2, 5, TRUE, "ctl enable");
        SetScrollRange(wnd, SB_VERT, 0, 300, TRUE);
        capture("SetScrollRange");
        SetScrollRange(wnd, SB_VERT, 0, 300, TRUE);
        capture("SetScrollRange same");
        SetScrollPos(wnd, SB_VERT, 30, TRUE);
        capture("SetScrollPos");
        SetScrollPos(wnd, SB_VERT, 30, TRUE);
        capture("SetScrollPos same");
        EnableScrollBar(wnd, SB_VERT, ESB_DISABLE_UP);
        capture("EnableScrollBar up");
        set(wnd, SB_VERT, SIF_POS, 0, 0, 0, 30, TRUE, "after enable, pos same");
        EnableScrollBar(wnd, SB_VERT, ESB_ENABLE_BOTH);
        capture("EnableScrollBar both");
        ShowScrollBar(wnd, SB_HORZ, FALSE);
        capture("hide horz");
        set(wnd, SB_HORZ, SIF_ALL, 0, 50, 5, 9, TRUE, "horz same while hidden");
        ShowScrollBar(wnd, SB_HORZ, TRUE);
        capture("show horz");
        SetWindowPos(wnd, NULL, 0, 0, 380 + i * 30, 260, SWP_NOMOVE | SWP_NOZORDER);
        capture("resized");
        set(wnd, SB_VERT, SIF_ALL, 0, 300, 20, 30, TRUE, "after resize, same");
    }
    /* an app drawing over its unchanged scroll bar: Wine's repaint wiped it, now it stays */
    dc = GetWindowDC(wnd);
    GetWindowRect(wnd, &r);
    PatBlt(dc, 0, 0, r.right - r.left, r.bottom - r.top, BLACKNESS);
    ReleaseDC(wnd, dc);
    set(wnd, SB_VERT, SIF_ALL, 0, 300, 20, 30, TRUE, "overdraw");
    fclose(out);
    DestroyWindow(wnd);
    return 0;
}
