/*
 * Engine probe `winlist` (engine patch 0259): window list requests
 * that name a window not yet in its parent's Z order. CreateWindowEx sends WM_NCCREATE before it links the
 * window (win32u create_window), so in WM_NCCREATE the window is on its parent's unlinked list. Two
 * server walks started from such a window followed the parent's children list from the window's own
 * list entry, i.e. along the unlinked list, whose head is no window: the wineserver spun forever in
 * get_window_list (the siblings of a window: NtUserBuildHwndList with a window and no children flag, as
 * user32's WIN_ListChildren sends) and in get_class_windows (FindWindowEx with that window as the child
 * to start after). Train 41's d3d-under-Wine hang (2026-11-04) was the first. A third: SetWindowPos of a
 * linked sibling to after such a window linked the sibling into the parent's unlinked list, marked
 * linked, and corrupted the children list.
 *
 * For a child and a top-level window, in WM_NCCREATE and again once created, the probe asks
 *   - NtUserBuildHwndList(0, hwnd, FALSE, ...): the window itself (unlinked), or itself and the siblings
 *     below it (linked: the next sibling created before it with the bottom insert of children);
 *   - FindWindowExW(parent, hwnd, ...): no window when unlinked; when linked, the sibling below it.
 * Then a third child's WM_NCCREATE moves the first child after it (SetWindowPos): afterwards the top-level
 * window lists exactly its three children, all windows, and the first child's siblings are finite.
 * A broken engine never answers (the wineserver spins): the probe's timeout is the failure.
 *
 *   winlist.exe     "FAIL ..." lines, then "winlist ok" (exit 0) or "winlist FAIL n"
 *
 * Build: <mingw>-gcc -O1 winlist.c -luser32
 */
#include <windows.h>
#include <stdio.h>

static int failures;

#define CHECK(cond, ...) do { if (!(cond)) { failures++; printf("FAIL %d: ", __LINE__); printf(__VA_ARGS__); \
                                              printf("\n"); fflush(stdout); } } while (0)

typedef LONG (WINAPI *build_list_fn)(HDESK, HWND, BOOL, BOOL, ULONG, ULONG, HWND *, ULONG *);
static build_list_fn build_list;
static HWND parent_of_next;
static HWND move_after_next;  /* SetWindowPos(this, <window in WM_NCCREATE>) when set */
static int asked;

/* the windows NtUserBuildHwndList lists from hwnd (siblings mode), HWND_BOTTOM excluded */
static ULONG siblings(HWND hwnd, HWND *out, ULONG max)
{
    ULONG size = 0;
    LONG st = build_list(0, hwnd, FALSE, TRUE, 0, max, out, &size);
    CHECK(!st, "NtUserBuildHwndList(%p) status %#lx", hwnd, (unsigned long)st);
    return st || !size ? 0 : size - 1;
}

static void ask(HWND hwnd, HWND parent, int linked, HWND below)
{
    HWND list[64];
    ULONG n = siblings(hwnd, list, 64);
    HWND next = FindWindowExW(parent, hwnd, NULL, NULL);

    CHECK(n >= 1 && list[0] == hwnd, "%s: siblings of %p start with %p (%lu)", linked ? "linked" : "unlinked",
          hwnd, n ? list[0] : NULL, (unsigned long)n);
    if (!linked)
    {
        CHECK(n == 1, "unlinked: %lu siblings listed", (unsigned long)n);
        CHECK(!next, "unlinked: FindWindowEx after it found %p", next);
    }
    else if (below)
    {
        CHECK(n >= 2 && list[1] == below, "linked: second sibling %p, not %p", n >= 2 ? list[1] : NULL, below);
        CHECK(next == below, "linked: FindWindowEx after it found %p, not %p", next, below);
    }
    asked++;
}

static LRESULT CALLBACK wp(HWND h, UINT m, WPARAM w, LPARAM l)
{
    if (m == WM_NCCREATE) ask(h, parent_of_next, 0, NULL);
    if (m == WM_NCCREATE && move_after_next)
    {
        /* insert a linked sibling after this unlinked window: the server put it on the parent's
         * unlinked list, marked linked, and the parent's children list was corrupt */
        SetWindowPos(move_after_next, h, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        move_after_next = NULL;
    }
    return DefWindowProcW(h, m, w, l);
}

int main(void)
{
    WNDCLASSW wc = { 0 };
    HWND top, first, second, other;

    build_list = (build_list_fn)GetProcAddress(GetModuleHandleW(L"win32u.dll"), "NtUserBuildHwndList");
    if (!build_list) build_list = (build_list_fn)GetProcAddress(LoadLibraryW(L"win32u.dll"), "NtUserBuildHwndList");
    if (!build_list)
    {
        printf("winlist FAIL no NtUserBuildHwndList\n");
        return 1;
    }
    wc.lpfnWndProc = wp;
    wc.hInstance = GetModuleHandleW(NULL);
    wc.lpszClassName = L"VmmWinlist";
    if (!RegisterClassW(&wc))
    {
        printf("winlist FAIL RegisterClass %lu\n", GetLastError());
        return 1;
    }
    /* a top-level window: its parent is the desktop (FindWindowEx with a null parent) */
    parent_of_next = NULL;
    top = CreateWindowExW(0, L"VmmWinlist", L"winlist", WS_OVERLAPPEDWINDOW, 0, 0, 100, 100, NULL, NULL, NULL, NULL);
    CHECK(top != NULL, "top-level window %lu", GetLastError());
    /* children: each WM_NCCREATE asks about an unlinked window beside linked siblings */
    parent_of_next = top;
    first = CreateWindowExW(0, L"VmmWinlist", NULL, WS_CHILD, 0, 0, 10, 10, top, NULL, NULL, NULL);
    second = CreateWindowExW(0, L"VmmWinlist", NULL, WS_CHILD, 0, 0, 10, 10, top, NULL, NULL, NULL);
    CHECK(first && second, "children %p %p", first, second);
    if (first && second)
    {
        /* children go to the bottom: first, then second below it */
        ask(first, top, 1, second);
        ask(second, top, 1, NULL);
    }
    if (first && second)
    {
        HWND third, list[64];
        ULONG n, i, size = 0;
        int seen = 0;

        move_after_next = first;
        third = CreateWindowExW(0, L"VmmWinlist", NULL, WS_CHILD, 0, 0, 10, 10, top, NULL, NULL, NULL);
        CHECK(third != NULL, "third child %lu", GetLastError());
        CHECK(!build_list(0, top, TRUE, TRUE, 0, 64, list, &size), "children of the top-level window");
        n = size ? size - 1 : 0;
        for (i = 0; i < n; i++)
        {
            CHECK(IsWindow(list[i]), "child %lu of %lu: %p is no window", (unsigned long)i, (unsigned long)n, list[i]);
            seen |= (list[i] == first) | (list[i] == second) << 1 | (list[i] == third) << 2;
        }
        CHECK(n == 3 && seen == 7, "children after SetWindowPos during WM_NCCREATE: %lu, seen %#x", (unsigned long)n, seen);
        n = siblings(first, list, 64);
        CHECK(n >= 1 && n <= 3 && list[0] == first, "siblings of the moved window: %lu", (unsigned long)n);
        asked++;
    }
    parent_of_next = NULL;
    other = CreateWindowExW(0, L"VmmWinlist", L"winlist2", WS_OVERLAPPEDWINDOW, 0, 0, 100, 100, NULL, NULL, NULL, NULL);
    CHECK(other != NULL, "second top-level window %lu", GetLastError());
    if (other) ask(other, NULL, 1, NULL);
    CHECK(asked == 9, "asked %d times", asked);
    if (other) DestroyWindow(other);
    if (top) DestroyWindow(top);
    if (failures) printf("winlist FAIL %d\n", failures);
    else printf("winlist ok\n");
    return failures != 0;
}
