/* docs/designs/inproc-msgqueue-afd.md §5e: window_from_point's hit test with the hitcache.
 *   hitcache check   the thread's own writes are seen by its next WindowFromPoint at once (SetWindowPos move, ShowWindow
 *                    SW_HIDE/SW_SHOWNA, SetWindowLong WS_DISABLED on a child, z-order), each asked twice so that a second
 *                    ask can come from the cache; then another thread's window over the point, and its destruction;
 *                    then with requests the thread keeps (patch 0050: set_window_text, redraw_window not sent yet),
 *                    which the hitcache must send on to the server (engine-probes.py asserts hit.kept > 0)
 *   hitcache bench N ns per WindowFromPoint on an unchanged desktop
 * Prints PASSED or FAIL lines. engine-probes.py runs it with the switch off, on, and in verify mode. */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int failures;
#define CHECK(c, ...) do { if (!(c)) { failures++; printf("FAIL line %d: ", __LINE__); printf(__VA_ARGS__); printf("\n"); } } while (0)

static const POINT inside = {300, 300};
static const POINT moved = {900, 700};

static HWND top_at(POINT pt)
{
    HWND h = WindowFromPoint(pt);
    return h ? GetAncestor(h, GA_ROOT) : NULL;
}

static void twice(HWND want, BOOL equal, POINT pt, const char *what)
{
    int i;
    for (i = 0; i < 2; i++)
    {
        HWND got = top_at(pt);
        if (equal) CHECK(got == want, "%s (ask %d): %p, want %p", what, i, got, want);
        else CHECK(got != want, "%s (ask %d): still %p", what, i, got);
    }
}

static HWND make(DWORD style, DWORD ex, int x, int y, HWND parent)
{
    return CreateWindowExA(ex, "hitcache", "", style, x, y, 200, 200, parent, NULL, GetModuleHandleA(NULL), NULL);
}

static LRESULT CALLBACK proc(HWND h, UINT m, WPARAM w, LPARAM l)
{
    return DefWindowProcA(h, m, w, l);
}

static HANDLE ready, done;
static HWND other;

static DWORD WINAPI other_thread(void *arg)
{
    MSG msg;
    (void)arg;
    other = make(WS_POPUP | WS_VISIBLE, WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, 250, 250, NULL);
    SetEvent(ready);
    while (WaitForSingleObject(done, 0) == WAIT_TIMEOUT)
        while (PeekMessageA(&msg, NULL, 0, 0, PM_REMOVE)) DispatchMessageA(&msg);
    DestroyWindow(other);
    return 0;
}

static void check(void)
{
    HWND w = make(WS_POPUP | WS_VISIBLE, WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, 200, 200, NULL);
    HWND child, w2;
    HANDLE t;
    MSG msg;

    CHECK(w != NULL, "CreateWindowEx %lu", GetLastError());
    while (PeekMessageA(&msg, NULL, 0, 0, PM_REMOVE)) DispatchMessageA(&msg);
    twice(w, TRUE, inside, "visible window under the point");

    ShowWindow(w, SW_HIDE);
    twice(w, FALSE, inside, "after the own SW_HIDE");
    ShowWindow(w, SW_SHOWNA);
    twice(w, TRUE, inside, "after the own SW_SHOWNA");

    SetWindowPos(w, NULL, 800, 600, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    twice(w, FALSE, inside, "after the own move away");
    twice(w, TRUE, moved, "at the new place");
    SetWindowPos(w, NULL, 200, 200, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    twice(w, TRUE, inside, "after the own move back");

    child = make(WS_CHILD | WS_VISIBLE, 0, 50, 50, w);
    CHECK(WindowFromPoint(inside) == child, "the child under the point: %p, want %p", WindowFromPoint(inside), child);
    SetWindowLongA(child, GWL_STYLE, GetWindowLongA(child, GWL_STYLE) | WS_DISABLED);
    CHECK(WindowFromPoint(inside) == w, "a disabled child is skipped: %p, want %p", WindowFromPoint(inside), w);
    CHECK(WindowFromPoint(inside) == w, "again: %p", WindowFromPoint(inside));
    DestroyWindow(child);

    w2 = make(WS_POPUP | WS_VISIBLE, WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, 220, 220, NULL);
    twice(w2, TRUE, inside, "a newer topmost window on top");
    SetWindowPos(w2, HWND_BOTTOM, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    SetWindowPos(w2, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    twice(w, TRUE, inside, "after the own z-order change");
    DestroyWindow(w2);

    ready = CreateEventA(NULL, TRUE, FALSE, NULL);
    done = CreateEventA(NULL, TRUE, FALSE, NULL);
    t = CreateThread(NULL, 0, other_thread, NULL, 0, NULL);
    WaitForSingleObject(ready, 10000);
    twice(other, TRUE, inside, "another thread's newer window");
    SetEvent(done);
    WaitForSingleObject(t, 10000);
    twice(other, FALSE, inside, "after the other thread destroyed it");
    twice(w, TRUE, inside, "ours again");

    SetWindowTextA(w, "kept");
    RedrawWindow(w, NULL, NULL, RDW_INVALIDATE);
    twice(w, TRUE, inside, "with kept requests");
    DestroyWindow(w);
}

static void bench(int n)
{
    HWND w = make(WS_POPUP | WS_VISIBLE, WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, 200, 200, NULL);
    LARGE_INTEGER f, a, b;
    MSG msg;
    int i;
    /* a message loop's first look attaches the process's msgq object, which holds the window-tree stamp the cache
     * reads (crates/vmmate-nt src/msgq/hit.rs stamp()); without one every lookup asks the server uncounted, as an
     * app that hit-tests before it ever pumps would (check() pumps the same way) */
    while (PeekMessageA(&msg, NULL, 0, 0, PM_REMOVE)) DispatchMessageA(&msg);
    QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&a);
    for (i = 0; i < n; i++) WindowFromPoint(inside);
    QueryPerformanceCounter(&b);
    printf("bench WindowFromPoint %.0f ns\n", (double)(b.QuadPart - a.QuadPart) * 1e9 / f.QuadPart / n);
    DestroyWindow(w);
}

int main(int argc, char **argv)
{
    WNDCLASSA wc = {0};
    wc.lpfnWndProc = proc;
    wc.hInstance = GetModuleHandleA(NULL);
    wc.lpszClassName = "hitcache";
    RegisterClassA(&wc);
    if (argc > 1 && !strcmp(argv[1], "bench")) bench(argc > 2 ? atoi(argv[2]) : 20000);
    else check();
    if (!failures) printf("PASSED\n");
    return failures != 0;
}
