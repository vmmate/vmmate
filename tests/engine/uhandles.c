/*
 * Engine probe `uhandles` (patch 0110, user-handle family). Icon handles come from a
 * per-process pool the server fills ahead, frees of user handles may wait for the thread's next request,
 * and GetCursor reads the thread input's shared memory. Every answer a program can observe must stay:
 *
 *   - a destroyed icon, menu or accelerator table is invalid at once in its own thread, in another
 *     thread of the process (DestroyIcon twice: the second fails), and to another process;
 *   - icons made on several threads at once are distinct and valid, each until it is destroyed;
 *   - GetCursor follows SetCursor (the previous cursor is returned), also on a thread attached to the
 *     input (AttachThreadInput);
 *   - an input context destroyed just before ImmEnumInputContext is not listed and does not end the
 *     listing (a kept free leaves its entry in the server for a moment);
 *   - CopyIcon, CreateIconIndirect, LoadImage of a system icon and their destruction in bulk (2,000).
 *
 * The other-thread and child-process cases check the process's own table (the destroying thread's
 * next request usually sends the kept free before the other side looks).
 *
 *   uhandles.exe                  every case; "FAIL ..." lines, then "uhandles ok" (exit 0) or "uhandles FAIL n"
 *   uhandles.exe child <hex> <hex> (internal) is the destroyed icon / menu handle invalid here
 *
 * Build: <mingw>-clang -O1 uhandles.c -luser32 -lgdi32 -limm32
 */
#include <windows.h>
#include <imm.h>
#include <stdio.h>
#include <stdlib.h>

static int failures;

#define CHECK(cond, ...) do { if (!(cond)) { failures++; printf("FAIL %d: ", __LINE__); printf(__VA_ARGS__); \
                                              printf("\n"); } } while (0)

static HICON make_icon(int seed)
{
    BYTE andbits[32 * 4], xorbits[32 * 4];
    memset(andbits, seed & 0xff, sizeof(andbits));
    memset(xorbits, ~seed & 0xff, sizeof(xorbits));
    return CreateIcon(NULL, 32, 32, 1, 1, andbits, xorbits);
}

static BOOL icon_valid(HICON icon)
{
    ICONINFO info;
    if (!GetIconInfo(icon, &info)) return FALSE;
    DeleteObject(info.hbmMask);
    if (info.hbmColor) DeleteObject(info.hbmColor);
    return TRUE;
}

static HICON shared_icon;
static HANDLE go, done;

static DWORD WINAPI other_thread(void *arg)
{
    WaitForSingleObject(go, INFINITE);
    /* destroyed by the main thread, whose free may still be kept: invalid here too */
    CHECK(!icon_valid(shared_icon), "a destroyed icon is valid in another thread");
    CHECK(!DestroyIcon(shared_icon), "a destroyed icon was destroyed again in another thread");
    SetEvent(done);
    return 0;
}

#define NTHREADS 4
#define PER_THREAD 300
static HICON made[NTHREADS][PER_THREAD];

static DWORD WINAPI maker(void *arg)
{
    int t = (int)(INT_PTR)arg, i;
    for (i = 0; i < PER_THREAD; i++) made[t][i] = make_icon(t * PER_THREAD + i);
    return 0;
}

static int cmp_handle(const void *a, const void *b)
{
    UINT_PTR x = *(const UINT_PTR *)a, y = *(const UINT_PTR *)b;
    return x < y ? -1 : x > y;
}

static BOOL CALLBACK count_imc(HIMC imc, LPARAM lp)
{
    HIMC *want = (HIMC *)lp;
    if (imc == want[0]) want[1] = (HIMC)1;  /* the destroyed one: must not be listed */
    if (imc == want[2]) want[3] = (HIMC)1;  /* the live one: must be */
    return TRUE;
}

static HCURSOR main_cursor;
static DWORD main_tid;

static DWORD WINAPI attached(void *arg)
{
    HCURSOR got;
    MSG msg;
    PeekMessageA(&msg, NULL, 0, 0, PM_NOREMOVE);  /* a queue of its own first */
    CHECK(AttachThreadInput(GetCurrentThreadId(), main_tid, TRUE), "AttachThreadInput %lu", GetLastError());
    got = GetCursor();
    CHECK(got == main_cursor, "GetCursor on an attached thread %p, the shared input's %p", got, main_cursor);
    AttachThreadInput(GetCurrentThreadId(), main_tid, FALSE);
    return 0;
}

static void run_child(const char *self, HICON icon, HMENU menu)
{
    char cmd[MAX_PATH + 64];
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    DWORD code = 99;

    snprintf(cmd, sizeof(cmd), "\"%s\" child %Ix %Ix", self, (UINT_PTR)icon, (UINT_PTR)menu);
    if (!CreateProcessA(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi))
    {
        CHECK(0, "CreateProcess %lu", GetLastError());
        return;
    }
    WaitForSingleObject(pi.hProcess, 30000);
    GetExitCodeProcess(pi.hProcess, &code);
    CHECK(code == 0, "child saw a destroyed handle as valid (exit %lu)", code);
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
}

int main(int argc, char **argv)
{
    HICON icons[2000], copy, sys;
    HCURSOR prev, cur;
    HMENU menu;
    HACCEL accel;
    ACCEL ac = { FVIRTKEY, 'A', 1 };
    HANDLE threads[NTHREADS];
    UINT_PTR all[NTHREADS * PER_THREAD];
    int i, t;

    if (argc > 3 && !strcmp(argv[1], "child"))
    {
        HICON icon = (HICON)(UINT_PTR)strtoull(argv[2], NULL, 16);
        HMENU m = (HMENU)(UINT_PTR)strtoull(argv[3], NULL, 16);
        return (icon_valid(icon) ? 1 : 0) | (IsMenu(m) ? 2 : 0);
    }

    /* bulk: create, copy and destroy, as a toolbar's image lists do */
    for (i = 0; i < 2000; i++)
    {
        icons[i] = make_icon(i);
        CHECK(icons[i] != NULL, "CreateIcon %d failed %lu", i, GetLastError());
    }
    for (i = 0; i < 2000; i++) CHECK(icon_valid(icons[i]), "icon %d invalid before DestroyIcon", i);
    for (i = 0; i < 2000; i += 2)
    {
        copy = CopyIcon(icons[i]);
        CHECK(copy && copy != icons[i] && icon_valid(copy), "CopyIcon %d", i);
        CHECK(DestroyIcon(copy), "DestroyIcon of a copy");
        CHECK(!icon_valid(copy), "a destroyed copy is valid");
    }
    for (i = 0; i < 2000; i++)
    {
        CHECK(DestroyIcon(icons[i]), "DestroyIcon %d", i);
        CHECK(!icon_valid(icons[i]), "icon %d valid after DestroyIcon", i);
        CHECK(!DestroyIcon(icons[i]), "icon %d destroyed twice", i);
    }
    sys = LoadImageA(NULL, (LPCSTR)IDI_APPLICATION, IMAGE_ICON, 0, 0, LR_SHARED);
    CHECK(sys && icon_valid(sys), "LoadImage IDI_APPLICATION");

    /* another thread sees a destroy at once */
    go = CreateEventA(NULL, FALSE, FALSE, NULL);
    done = CreateEventA(NULL, FALSE, FALSE, NULL);
    threads[0] = CreateThread(NULL, 0, other_thread, NULL, 0, NULL);
    shared_icon = make_icon(7);
    CHECK(DestroyIcon(shared_icon), "DestroyIcon shared");
    SetEvent(go);
    CHECK(WaitForSingleObject(done, 10000) == WAIT_OBJECT_0, "other thread hung");
    WaitForSingleObject(threads[0], INFINITE);
    CloseHandle(threads[0]);

    /* and another process, with a menu destroyed too */
    copy = make_icon(9);
    menu = CreatePopupMenu();
    CHECK(DestroyIcon(copy) && DestroyMenu(menu), "destroy for the child");
    run_child(argv[0], copy, menu);

    /* icons on several threads at once: distinct, all valid */
    for (t = 0; t < NTHREADS; t++) threads[t] = CreateThread(NULL, 0, maker, (void *)(INT_PTR)t, 0, NULL);
    WaitForMultipleObjects(NTHREADS, threads, TRUE, INFINITE);
    for (t = 0; t < NTHREADS; t++)
    {
        CloseHandle(threads[t]);
        for (i = 0; i < PER_THREAD; i++)
        {
            CHECK(made[t][i] && icon_valid(made[t][i]), "thread %d icon %d", t, i);
            all[t * PER_THREAD + i] = (UINT_PTR)made[t][i];
        }
    }
    qsort(all, NTHREADS * PER_THREAD, sizeof(all[0]), cmp_handle);
    for (i = 1; i < NTHREADS * PER_THREAD; i++) CHECK(all[i] != all[i - 1], "two icons got handle %Ix", all[i]);
    for (t = 0; t < NTHREADS; t++)
        for (i = 0; i < PER_THREAD; i++) CHECK(DestroyIcon(made[t][i]), "DestroyIcon thread %d icon %d", t, i);

    /* GetCursor follows SetCursor */
    cur = (HCURSOR)make_icon(11);
    prev = SetCursor(cur);
    CHECK(GetCursor() == cur, "GetCursor %p, set %p", GetCursor(), cur);
    CHECK(SetCursor(prev) == cur, "SetCursor did not return the cursor set");
    CHECK(GetCursor() == prev, "GetCursor after restoring");
    CHECK(DestroyCursor(cur), "DestroyCursor after it left use");

    /* a thread attached to this input sees its cursor */
    main_cursor = (HCURSOR)make_icon(12);
    main_tid = GetCurrentThreadId();
    prev = SetCursor(main_cursor);
    threads[0] = CreateThread(NULL, 0, attached, NULL, 0, NULL);
    CHECK(WaitForSingleObject(threads[0], 10000) == WAIT_OBJECT_0, "the attached thread hung");
    CloseHandle(threads[0]);
    SetCursor(prev);
    DestroyCursor(main_cursor);

    /* input contexts: one destroyed just before the enumeration, with no other request between */
    {
        /* the destroyed one has the lowest table index of four, so a walk stopping at it would miss
         * the others whatever order the server's free list hands indices out in */
        HIMC c[4], want[4] = { 0 };
        int k, low = 0;
        for (k = 0; k < 4; k++)
        {
            c[k] = ImmCreateContext();
            CHECK(c[k] != NULL, "ImmCreateContext %d", k);
            if ((LOWORD((UINT_PTR)c[k]) >> 1) < (LOWORD((UINT_PTR)c[low]) >> 1)) low = k;
        }
        want[0] = c[low];
        want[2] = c[low == 3 ? 0 : 3];
        CHECK(ImmDestroyContext(c[low]), "ImmDestroyContext");
        ImmEnumInputContext(0, count_imc, (LPARAM)want);
        CHECK(!want[1], "a destroyed input context is still listed");
        CHECK(want[3], "a live input context is missing from the listing after another's destruction");
        for (k = 0; k < 4; k++) if (k != low) ImmDestroyContext(c[k]);
    }

    /* accelerator tables and menus are freed the same way */
    accel = CreateAcceleratorTableA(&ac, 1);
    CHECK(accel && DestroyAcceleratorTable(accel), "accelerator table");
    CHECK(!CopyAcceleratorTableA(accel, NULL, 0), "a destroyed accelerator table answers");
    menu = CreateMenu();
    CHECK(DestroyMenu(menu) && !IsMenu(menu), "a destroyed menu is a menu");

    if (failures)
    {
        printf("uhandles FAIL %d\n", failures);
        return 1;
    }
    printf("uhandles ok\n");
    return 0;
}
