/*
 * Engine probe `wmtrims` (vmmate patch 0129, window-manager round trips). Two
 * answers win32u now gives without the wineserver, which must stay the server's:
 *
 *   - RegisterClassEx of a class the process already has (same name and instance, same scope) fails
 *     with ERROR_CLASS_ALREADY_EXISTS (in any case of the name); a global class may still be registered
 *     under a local one's name; after UnregisterClass the name is free;
 *   - GetLayeredWindowAttributes of an own window without WS_EX_LAYERED fails with
 *     ERROR_INVALID_WINDOW_HANDLE; with the style and SetLayeredWindowAttributes it answers the values set;
 *     dropping the style makes it fail again.
 *
 *   wmtrims.exe     "FAIL ..." lines, then "wmtrims ok" (exit 0) or "wmtrims FAIL n"
 *
 * Not covered: a registration racing another thread's UnregisterClass of the class. The first version of
 * the shortcut read the class's shared object there and spun (explorer.exe /desktop); the shortcut now
 * reads only copies kept in the CLASS. A two-thread churn loop is no test of it: Wine's unfair user lock
 * lets one thread starve the other for minutes, on the engine without the patch too.
 *
 * Build: <mingw>-clang -O1 wmtrims.c -luser32
 */
#include <windows.h>
#include <stdio.h>

static int failures;

#define CHECK(cond, ...) do { if (!(cond)) { failures++; printf("FAIL %d: ", __LINE__); printf(__VA_ARGS__); \
                                              printf("\n"); } } while (0)

static LRESULT CALLBACK wp(HWND h, UINT m, WPARAM w, LPARAM l) { return DefWindowProcW(h, m, w, l); }

static ATOM reg(const WCHAR *name, UINT style, HINSTANCE inst)
{
    WNDCLASSEXW wc = { sizeof(wc) };
    wc.lpfnWndProc = wp;
    wc.hInstance = inst;
    wc.style = style;
    wc.lpszClassName = name;
    SetLastError(0xdeadbeef);
    return RegisterClassExW(&wc);
}

static HWND other_hwnd;
static HANDLE made, done_ev, th;

static DWORD WINAPI other_window(void *arg)
{
    MSG msg;
    other_hwnd = CreateWindowExW(0, L"static", L"o", WS_POPUP, 0, 0, 5, 5, 0, 0, GetModuleHandleW(NULL), 0);
    SetEvent(made);
    while (MsgWaitForMultipleObjects(1, &done_ev, FALSE, 10000, QS_ALLINPUT) == WAIT_OBJECT_0 + 1)
        while (PeekMessageW(&msg, 0, 0, 0, PM_REMOVE)) DispatchMessageW(&msg);
    DestroyWindow(other_hwnd);
    return 0;
}

int main(void)
{
    HINSTANCE me = GetModuleHandleW(NULL);
    HWND hwnd;

    made = CreateEventW(NULL, FALSE, FALSE, NULL);
    done_ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    COLORREF key;
    BYTE alpha;
    DWORD flags;
    int i;

    CHECK(reg(L"vmmate-local", 0, me), "first local registration %lu", GetLastError());
    for (i = 0; i < 3; i++)
        CHECK(!reg(L"vmmate-local", 0, me) && GetLastError() == ERROR_CLASS_ALREADY_EXISTS,
              "a second local registration: error %lu", GetLastError());
    CHECK(!reg(L"VMMATE-LOCAL", 0, me) && GetLastError() == ERROR_CLASS_ALREADY_EXISTS,
          "another case of the name: error %lu", GetLastError());
    /* a global class of the same name is another scope */
    CHECK(reg(L"vmmate-local", CS_GLOBALCLASS, me) != 0, "global under a local's name: error %lu", GetLastError());
    CHECK(UnregisterClassW(L"vmmate-local", me), "unregister 1 %lu", GetLastError());
    CHECK(UnregisterClassW(L"vmmate-local", me), "unregister 2 %lu", GetLastError());
    /* a global class alone, registered twice */
    CHECK(reg(L"vmmate-global", CS_GLOBALCLASS, me) != 0, "global registration: error %lu", GetLastError());
    CHECK(!reg(L"vmmate-global", CS_GLOBALCLASS, me) && GetLastError() == ERROR_CLASS_ALREADY_EXISTS,
          "a second global registration: error %lu", GetLastError());
    CHECK(UnregisterClassW(L"vmmate-global", me), "unregister global %lu", GetLastError());
    CHECK(reg(L"vmmate-local", 0, me) != 0, "registration after unregister: error %lu", GetLastError());
    CHECK(UnregisterClassW(L"vmmate-local", me), "unregister 3 %lu", GetLastError());

    /* another module's instance is another local class; SetClassLongPtr(GCLP_HMODULE) moves the class */
    {
        HINSTANCE other = (HINSTANCE)((UINT_PTR)me ^ 0x10000000);  /* upper 16 bits differ: another module */
        HWND w;
        CHECK(reg(L"vmmate-mod", 0, me) != 0, "local in this module: %lu", GetLastError());
        CHECK(reg(L"vmmate-mod", 0, other) != 0, "the same name in another module: error %lu", GetLastError());
        CHECK(UnregisterClassW(L"vmmate-mod", other), "unregister other %lu", GetLastError());
        w = CreateWindowExW(0, L"vmmate-mod", L"m", WS_POPUP, 0, 0, 1, 1, 0, 0, me, 0);
        CHECK(w != NULL, "window of vmmate-mod %lu", GetLastError());
        SetClassLongPtrW(w, GCLP_HMODULE, (LONG_PTR)other);
        CHECK(reg(L"vmmate-mod", 0, me) != 0, "after GCLP_HMODULE the old instance is free: error %lu", GetLastError());
        CHECK(!reg(L"vmmate-mod", 0, other) && GetLastError() == ERROR_CLASS_ALREADY_EXISTS,
              "after GCLP_HMODULE the new instance has it: error %lu", GetLastError());
        DestroyWindow(w);
        UnregisterClassW(L"vmmate-mod", me);
        UnregisterClassW(L"vmmate-mod", other);
    }

    hwnd = CreateWindowExW(0, L"static", L"x", WS_POPUP, 0, 0, 10, 10, 0, 0, me, 0);
    CHECK(hwnd != NULL, "CreateWindow %lu", GetLastError());
    SetLastError(0xdeadbeef);
    CHECK(!GetLayeredWindowAttributes(hwnd, &key, &alpha, &flags) && GetLastError() == ERROR_INVALID_WINDOW_HANDLE,
          "not layered: error %lu", GetLastError());
    SetWindowLongW(hwnd, GWL_EXSTYLE, WS_EX_LAYERED);
    SetLastError(0xdeadbeef);
    CHECK(!GetLayeredWindowAttributes(hwnd, &key, &alpha, &flags), "layered without attributes answered");
    CHECK(SetLayeredWindowAttributes(hwnd, RGB(1, 2, 3), 77, LWA_ALPHA | LWA_COLORKEY), "SetLayered %lu", GetLastError());
    key = 0; alpha = 0; flags = 0;
    CHECK(GetLayeredWindowAttributes(hwnd, &key, &alpha, &flags) && key == RGB(1, 2, 3) && alpha == 77 &&
          flags == (LWA_ALPHA | LWA_COLORKEY), "layered: %lx %u %lx", key, alpha, flags);
    SetWindowLongW(hwnd, GWL_EXSTYLE, 0);
    SetLastError(0xdeadbeef);
    CHECK(!GetLayeredWindowAttributes(hwnd, &key, &alpha, &flags) && GetLastError() == ERROR_INVALID_WINDOW_HANDLE,
          "style dropped: error %lu", GetLastError());
    /* a child window, and a window of another thread of this process */
    {
        HWND child = CreateWindowExW(0, L"static", L"c", WS_CHILD, 0, 0, 5, 5, hwnd, 0, me, 0);
        SetLastError(0xdeadbeef);
        CHECK(!GetLayeredWindowAttributes(child, &key, &alpha, &flags) && GetLastError() == ERROR_INVALID_WINDOW_HANDLE,
              "child: error %lu", GetLastError());
        DestroyWindow(child);
        other_hwnd = 0;
        th = CreateThread(NULL, 0, other_window, NULL, 0, NULL);
        WaitForSingleObject(made, 10000);
        SetLastError(0xdeadbeef);
        CHECK(other_hwnd && !GetLayeredWindowAttributes(other_hwnd, &key, &alpha, &flags) &&
              GetLastError() == ERROR_INVALID_WINDOW_HANDLE, "another thread's window: error %lu", GetLastError());
        SetEvent(done_ev);
        CHECK(WaitForSingleObject(th, 10000) == WAIT_OBJECT_0, "the window thread hung");
        CloseHandle(th);
    }
    DestroyWindow(hwnd);
    SetLastError(0xdeadbeef);
    CHECK(!GetLayeredWindowAttributes(hwnd, &key, &alpha, &flags) && GetLastError() == ERROR_INVALID_WINDOW_HANDLE,
          "destroyed window: error %lu", GetLastError());

    if (failures)
    {
        printf("wmtrims FAIL %d\n", failures);
        return 1;
    }
    printf("wmtrims ok\n");
    return 0;
}
