/*
 * Engine probe uhfull (engine patch arm64ec 0063): a full USER handle table fails the
 * allocation, never the wineserver. Patch 0270 bounds the table at MAX_USER_HANDLES (32,744); before 0063 the
 * first CreateWindowEx past the bound ran window_destroy on a half-made window (an uninitialised list entry
 * unlinked, the class reference released twice) and the wineserver died: every process of the prefix exited 71
 * (ImageGlass 10).
 *
 * The probe fills the table with menus (one handle each, no window), then
 *   - CreateWindowEx of a child of a live window and of a top-level window of a class with no other window fail
 *     with ERROR_NOT_ENOUGH_MEMORY (repeated 500 times: the server logs at most a line per 10 s);
 *   - the server still answers (the parent window and its text);
 *   - after the menus are destroyed a window is created, the empty class unregisters (its window count is 0, not
 *     below it), and a child process creates a window and exits 0.
 * A broken engine kills the wineserver at the first failing CreateWindowEx: the probe exits non-zero (71).
 *
 *   uhfull.exe        "FAIL ..." lines, then "uhfull ok" (exit 0) or "uhfull FAIL n"
 *   uhfull.exe child  (internal) creates and destroys a window, exit 0
 *
 * Build: <mingw>-clang -O1 uhfull.c -luser32
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int failures;

#define CHECK(cond, ...) do { if (!(cond)) { failures++; printf("FAIL %d: ", __LINE__); printf(__VA_ARGS__); \
                                              printf("\n"); } } while (0)

#define MAX_MENUS 40000

static ATOM register_class(const WCHAR *name)
{
    WNDCLASSW wc = {0};
    wc.lpfnWndProc = DefWindowProcW;
    wc.hInstance = GetModuleHandleW(NULL);
    wc.lpszClassName = name;
    return RegisterClassW(&wc);
}

static int child(void)
{
    HWND hwnd;
    if (!register_class(L"uhfull_child")) return 2;
    if (!(hwnd = CreateWindowExW(0, L"uhfull_child", L"uhfull child", WS_OVERLAPPEDWINDOW, 0, 0, 100, 100,
                                 NULL, NULL, GetModuleHandleW(NULL), NULL))) return 3;
    return DestroyWindow(hwnd) ? 0 : 4;
}

int main(int argc, char **argv)
{
    static HMENU menus[MAX_MENUS];
    WCHAR text[16];
    HWND top, hwnd;
    int n, i, fails = 0, wrong = 0;
    DWORD err = 0, first_wrong = 0;

    if (argc > 1 && !strcmp(argv[1], "child")) return child();
    setvbuf(stdout, NULL, _IONBF, 0);

    CHECK(register_class(L"uhfull"), "RegisterClass uhfull: %lu", GetLastError());
    CHECK(register_class(L"uhfull_empty"), "RegisterClass uhfull_empty: %lu", GetLastError());
    top = CreateWindowExW(0, L"uhfull", L"uhfull", WS_OVERLAPPEDWINDOW, 0, 0, 200, 200, NULL, NULL,
                          GetModuleHandleW(NULL), NULL);
    CHECK(top != NULL, "CreateWindowEx top: %lu", GetLastError());
    if (!top) { printf("uhfull FAIL %d\n", failures); return 1; }

    for (n = 0; n < MAX_MENUS; n++)
    {
        SetLastError(0xdeadbeef);
        if (!(menus[n] = CreateMenu())) { err = GetLastError(); break; }
    }
    printf("table full after %d menus, CreateMenu error %lu\n", n, err);
    CHECK(n < MAX_MENUS, "no allocation failed in %d menus (no bound?)", n);
    CHECK(err == ERROR_NOT_ENOUGH_MEMORY, "CreateMenu past the bound: error %lu, want %lu", err, (DWORD)ERROR_NOT_ENOUGH_MEMORY);

    for (i = 0; i < 500; i++)
    {
        SetLastError(0xdeadbeef);
        hwnd = CreateWindowExW(0, L"uhfull", NULL, WS_CHILD, 0, 0, 10, 10, top, NULL, GetModuleHandleW(NULL), NULL);
        if (hwnd) DestroyWindow(hwnd);
        else if ((err = GetLastError()) != ERROR_NOT_ENOUGH_MEMORY && !wrong++) first_wrong = err;
        fails += !hwnd;
        SetLastError(0xdeadbeef);
        hwnd = CreateWindowExW(0, L"uhfull_empty", NULL, WS_OVERLAPPEDWINDOW, 0, 0, 10, 10, NULL, NULL,
                               GetModuleHandleW(NULL), NULL);
        if (hwnd) DestroyWindow(hwnd);
        else if ((err = GetLastError()) != ERROR_NOT_ENOUGH_MEMORY && !wrong++) first_wrong = err;
        fails += !hwnd;
    }
    printf("%d of 1000 window creations failed past the bound\n", fails);
    CHECK(fails == 1000, "only %d of 1000 creations failed with the table full", fails);
    CHECK(!wrong, "%d failed creations had another error than %lu (first %lu)", wrong, (DWORD)ERROR_NOT_ENOUGH_MEMORY, first_wrong);

    CHECK(IsWindow(top), "the top-level window is gone");
    CHECK(SetWindowTextW(top, L"alive"), "SetWindowText after the failures: %lu", GetLastError());
    CHECK(GetWindowTextW(top, text, 16) == 5 && !wcscmp(text, L"alive"), "GetWindowText after the failures");

    for (i = 0; i < n; i++) DestroyMenu(menus[i]);
    hwnd = CreateWindowExW(0, L"uhfull", NULL, WS_CHILD, 0, 0, 10, 10, top, NULL, GetModuleHandleW(NULL), NULL);
    CHECK(hwnd != NULL, "CreateWindowEx after the menus were freed: %lu", GetLastError());
    CHECK(UnregisterClassW(L"uhfull_empty", GetModuleHandleW(NULL)), "UnregisterClass of the empty class: %lu",
          GetLastError());

    {
        STARTUPINFOA si = {sizeof(si)};
        PROCESS_INFORMATION pi;
        char cmd[MAX_PATH + 16];
        DWORD code = 99;
        GetModuleFileNameA(NULL, cmd + 1, MAX_PATH);
        cmd[0] = '"';
        strcat(cmd, "\" child");
        if (CreateProcessA(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
        {
            CHECK(WaitForSingleObject(pi.hProcess, 30000) == WAIT_OBJECT_0, "child process did not exit in 30 s");
            GetExitCodeProcess(pi.hProcess, &code);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            CHECK(code == 0, "child process exit %lu", code);
        }
        else CHECK(0, "CreateProcess child: %lu", GetLastError());
    }

    DestroyWindow(top);
    if (failures) { printf("uhfull FAIL %d\n", failures); return 1; }
    printf("uhfull ok\n");
    return 0;
}
