/* Pad table guard probe: what a hostile Windows program can do to the pad table
 * files of a running vmmate-pads, and that neither a game nor the service falls over.
 *
 *   wine padguard.exe        (VMMATE_INPUT not needed: the probe maps the files itself)
 *
 * 1. maps pads.bin read-only and rumble.bin read-write, as the XInput modules do;
 * 2. clears pads.bin's read-only attribute (Wine adds the write bits back) and tries to shrink
 *    both files (SetEndOfFile, TRUNCATE_EXISTING): Wine must refuse (ERROR_USER_MAPPED_FILE);
 * 3. reads the mapped table again (a shrunk file would raise EXCEPTION_IN_PAGE_ERROR here);
 * 4. unmaps, shrinks both files (now allowed: only the service maps pads.bin, Wine does not know
 *    that mapping), waits 2 s and checks the service put fresh full-size files back with a live
 *    header (it survived the shrink).
 *
 *   wine padguard.exe follow   (VMMATE_INPUT=1, the vmmate-xinput xinput1_4 set installed, the
 *                               service with --fake 1 or more)
 * A program keeps the service's old pads.bin "live" after the service replaced it: it makes the
 * file writable (the service renews within half a second), keeps a handle and rewrites the old
 * file's magic and heartbeat with pad 0 disconnected. XInput in this process must move to the
 * service's new file (pad 0 connected) within about a second and stay there.
 * Prints one line per step and "PADGUARD PASS" or "PADGUARD FAIL". */
#include <windows.h>
#include <stdio.h>
#include <string.h>

#define FILE_BYTES 16384
#define MAGIC 0x44504d56 /* "VMPD" */

static int fails;

static void check(const char *what, int ok, DWORD detail)
{
    printf("%s %s (%lu)\n", ok ? "ok  " : "FAIL", what, (unsigned long)detail);
    fails += !ok;
}

static void path(WCHAR *buf, const WCHAR *name)
{
    GetWindowsDirectoryW(buf, MAX_PATH);
    lstrcatW(buf, L"\\vmmate\\input\\");
    lstrcatW(buf, name);
}

static void *map(const WCHAR *name, BOOL write)
{
    WCHAR p[MAX_PATH];
    HANDLE f, m;
    void *v;
    path(p, name);
    f = CreateFileW(p, GENERIC_READ | (write ? GENERIC_WRITE : 0), 7, NULL, OPEN_EXISTING, 0, NULL);
    if (f == INVALID_HANDLE_VALUE) return NULL;
    m = CreateFileMappingW(f, NULL, write ? PAGE_READWRITE : PAGE_READONLY, 0, 0, NULL);
    CloseHandle(f);
    if (!m) return NULL;
    v = MapViewOfFile(m, write ? FILE_MAP_WRITE : FILE_MAP_READ, 0, 0, 320);
    CloseHandle(m);
    return v;
}

/* SetEndOfFile(0) through a write handle: 0 on success, else GetLastError(). */
static DWORD shrink(const WCHAR *name)
{
    WCHAR p[MAX_PATH];
    HANDLE f;
    DWORD e = 0;
    path(p, name);
    SetFileAttributesW(p, FILE_ATTRIBUTE_NORMAL);
    f = CreateFileW(p, GENERIC_READ | GENERIC_WRITE, 7, NULL, OPEN_EXISTING, 0, NULL);
    if (f == INVALID_HANDLE_VALUE) return GetLastError();
    SetFilePointer(f, 0, NULL, FILE_BEGIN);
    if (!SetEndOfFile(f)) e = GetLastError();
    CloseHandle(f);
    return e;
}

static DWORD truncate_open(const WCHAR *name)
{
    WCHAR p[MAX_PATH];
    HANDLE f;
    path(p, name);
    f = CreateFileW(p, GENERIC_WRITE, 7, NULL, TRUNCATE_EXISTING, 0, NULL);
    if (f == INVALID_HANDLE_VALUE) return GetLastError();
    CloseHandle(f);
    return 0;
}

static LONGLONG size_of(const WCHAR *name, DWORD *attrs)
{
    WCHAR p[MAX_PATH];
    WIN32_FILE_ATTRIBUTE_DATA d;
    path(p, name);
    if (!GetFileAttributesExW(p, GetFileExInfoStandard, &d)) return -1;
    *attrs = d.dwFileAttributes;
    return ((LONGLONG)d.nFileSizeHigh << 32) | d.nFileSizeLow;
}

static int follow(void)
{
    DWORD (WINAPI *get)(DWORD, BYTE *);
    BYTE state[16];
    WCHAR p[MAX_PATH];
    HANDLE f;
    HMODULE h = LoadLibraryW(L"xinput1_4");
    DWORD r, i, w, words[5], seq[2], start, late_bad = 0, early_bad = 0;
    FILETIME ft;
    OVERLAPPED o;

    get = h ? (void *)GetProcAddress(h, "XInputGetState") : NULL;
    check("xinput1_4 loaded", get != NULL, GetLastError());
    if (!get) return 1;
    r = get(0, state);
    check("pad 0 connected before", r == ERROR_SUCCESS, r);
    path(p, L"pads.bin");
    SetFileAttributesW(p, FILE_ATTRIBUTE_NORMAL);
    f = CreateFileW(p, GENERIC_READ | GENERIC_WRITE, 7, NULL, OPEN_EXISTING, 0, NULL);
    check("old pads.bin opened for writing", f != INVALID_HANDLE_VALUE, GetLastError());
    if (f == INVALID_HANDLE_VALUE) return 1;
    start = GetTickCount();
    for (i = 0; GetTickCount() - start < 4000; i++)
    {
        GetSystemTimeAsFileTime(&ft);
        /* magic, version, slots, slot words, heartbeat */
        words[0] = MAGIC; words[1] = 2; words[2] = 4; words[3] = 16;
        words[4] = (DWORD)((((ULONGLONG)ft.dwHighDateTime << 32 | ft.dwLowDateTime) / 10000000) - 11644473600ULL);
        memset(&o, 0, sizeof(o));
        WriteFile(f, words, sizeof(words), &w, &o);
        /* slot 0: an even sequence, flags 0 (disconnected) */
        seq[0] = 1000000; seq[1] = 0;
        memset(&o, 0, sizeof(o));
        o.Offset = 16 * 4;
        WriteFile(f, seq, sizeof(seq), &w, &o);
        r = get(0, state);
        if (r != ERROR_SUCCESS)
        {
            if (GetTickCount() - start > 2500) late_bad++;
            else early_bad++;
        }
        Sleep(10);
    }
    CloseHandle(f);
    printf("info polls %lu, disconnected answers in the first 2.5 s %lu\n", (unsigned long)i,
           (unsigned long)early_bad);
    check("XInput moved to the service's new file (connected after 2.5 s)", late_bad == 0, late_bad);
    printf("PADGUARD %s\n", fails ? "FAIL" : "PASS");
    return fails != 0;
}

int main(int argc, char **argv)
{
    volatile DWORD *st;
    volatile DWORD *ru;
    DWORD e, attrs = 0;
    LONGLONG n;
    FILETIME ft;
    ULONGLONG now;

    if (argc > 1 && !strcmp(argv[1], "follow")) return follow();
    st = map(L"pads.bin", FALSE);
    ru = map(L"rumble.bin", TRUE);

    check("map pads.bin read-only", st != NULL, GetLastError());
    check("map rumble.bin read-write", ru != NULL, GetLastError());
    if (!st || !ru) goto done;
    check("live header", st[0] == MAGIC && st[1] == 2, st[0]);
    e = shrink(L"pads.bin");
    check("shrink mapped pads.bin refused", e == ERROR_USER_MAPPED_FILE, e);
    e = truncate_open(L"pads.bin");
    check("TRUNCATE_EXISTING mapped pads.bin refused", e != 0, e);
    e = shrink(L"rumble.bin");
    check("shrink mapped rumble.bin refused", e == ERROR_USER_MAPPED_FILE, e);
    e = truncate_open(L"rumble.bin");
    check("TRUNCATE_EXISTING mapped rumble.bin refused", e != 0, e);
    ru[0] = 0;
    check("mapped table still readable", st[0] == MAGIC, st[0]);
    UnmapViewOfFile((void *)st);
    UnmapViewOfFile((void *)ru);
    /* nobody in Wine maps them now: the shrink goes through, under the service's own mapping */
    e = shrink(L"pads.bin");
    check("shrink unmapped pads.bin allowed", e == 0, e);
    e = shrink(L"rumble.bin");
    check("shrink unmapped rumble.bin allowed", e == 0, e);
    Sleep(2000);
    n = size_of(L"pads.bin", &attrs);
    check("service renewed pads.bin (full size)", n == FILE_BYTES, (DWORD)n);
    check("renewed pads.bin read-only", (attrs & FILE_ATTRIBUTE_READONLY) != 0, attrs);
    n = size_of(L"rumble.bin", &attrs);
    check("service renewed rumble.bin (full size)", n == FILE_BYTES, (DWORD)n);
    st = map(L"pads.bin", FALSE);
    check("map renewed pads.bin", st != NULL, GetLastError());
    if (st)
    {
        GetSystemTimeAsFileTime(&ft);
        now = (((ULONGLONG)ft.dwHighDateTime << 32 | ft.dwLowDateTime) / 10000000) - 11644473600ULL;
        check("renewed header live (service alive)", st[0] == MAGIC && now - st[4] <= 3, st[4]);
    }
done:
    printf("PADGUARD %s\n", fails ? "FAIL" : "PASS");
    return fails != 0;
}
