/* Engine probe (patch 0046, vmmate-server phase 2): the registry family under writes,
 * notifications, renames and deletes.
 *
 * regstress.exe <out.txt> seq <seed> <ops>
 *   one thread runs a seeded random sequence of registry operations on a private subtree
 *   (create/open/close keys, set/query/enumerate/delete values, delete/rename keys, duplicate
 *   handles, register and check notifications, flush) and logs every status and every read;
 *   LastWriteTime is never logged. Two runs with the same seed must give the same log on the
 *   native vmmate-server and on Wine's registry (VMMATE_REGSERVER=0).
 * regstress.exe <out.txt> mt <threads> <ms>
 *   threads write, read back, enumerate, rename and delete under their own keys while others
 *   wait on change notifications of a shared parent and a child process writes into it; every
 *   read-back must match and every notification must arrive; prints counts and "errors=N".
 * regstress.exe <out.txt> child <ms>   (the writer process of mt)
 * Exit 0 when the run itself had no errors. */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

NTSTATUS NTAPI NtRenameKey(HANDLE, UNICODE_STRING *);
NTSTATUS NTAPI NtDeleteKey(HANDLE);

static FILE *out;
static volatile LONG errors;
static const WCHAR base_path[] = L"Software\\vmmate-regstress";

static unsigned long long rng;
static unsigned rnd(unsigned n)
{
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17;
    return (unsigned)(rng % n);
}

/* ---- seq ---- */

#define NKEYS 24
#define NVALS 12

static void log_status(const char *op, int a, int b, LONG r)
{
    fprintf(out, "%s %d %d -> %ld\n", op, a, b, r);
}

/* DUPLICATE_CLOSE_SOURCE of freshly opened handles (local opens, registry.md: the source's
 * slot is freed once the server closed it), in place and into another process, more times
 * than a process has local handle slots; every status is logged */
static void dupclose(HKEY root)
{
    STARTUPINFOW si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    WCHAR exe[MAX_PATH], cmd[MAX_PATH + 32];
    HANDLE d;
    HKEY k;
    DWORD type, len, val, bad = 0, i;
    LONG r;

    r = RegCreateKeyExW(root, L"dupclose", 0, NULL, 0, KEY_ALL_ACCESS, NULL, &k, NULL);
    log_status("dupclose-create", 0, 0, r);
    if (r) return;
    val = 7;
    RegSetValueExW(k, L"v", 0, REG_DWORD, (BYTE *)&val, 4);
    RegCloseKey(k);
    /* in place: the new handle reads, the source is gone */
    r = RegOpenKeyExW(root, L"dupclose", 0, KEY_QUERY_VALUE, &k);
    log_status("dupclose-open", 0, 0, r);
    if (!r)
    {
        d = 0;
        r = DuplicateHandle(GetCurrentProcess(), k, GetCurrentProcess(), &d, 0, FALSE,
                            DUPLICATE_CLOSE_SOURCE | DUPLICATE_SAME_ACCESS) ? 0 : (LONG)GetLastError();
        log_status("dupclose-same", 0, 0, r);
        len = 4;
        r = d ? RegQueryValueExW((HKEY)d, L"v", NULL, &type, (BYTE *)&val, &len) : -1;
        log_status("dupclose-same-query", (int)val, 0, r);
        len = 4;  /* (the same value again is the source replaced in place: no key either way) */
        r = (HANDLE)k == d ? ERROR_INVALID_HANDLE : RegQueryValueExW(k, L"v", NULL, &type, (BYTE *)&val, &len);
        log_status("dupclose-src-query", 0, 0, r);
        if (d) log_status("dupclose-same-close", 0, 0, CloseHandle(d) ? 0 : (LONG)GetLastError());
    }
    /* into another process (suspended, then killed) */
    GetModuleFileNameW(NULL, exe, MAX_PATH);
    swprintf(cmd, MAX_PATH + 32, L"\"%ls\" x child 0", exe);
    if (!CreateProcessW(exe, cmd, NULL, NULL, FALSE, CREATE_SUSPENDED, NULL, NULL, &si, &pi))
    {
        log_status("dupclose-child", 0, 0, (LONG)GetLastError());
        errors++;
        return;
    }
    for (i = 0; i < 20000; i++)
    {
        if (RegOpenKeyExW(root, L"dupclose", 0, KEY_QUERY_VALUE, &k)) { bad++; continue; }
        d = 0;
        if (!DuplicateHandle(GetCurrentProcess(), k, pi.hProcess, &d, 0, FALSE,
                             DUPLICATE_CLOSE_SOURCE | DUPLICATE_SAME_ACCESS)) bad++;
        len = 4;
        /* the source is closed: its value is no key (or a later open's) */
        if (!RegQueryValueExW(k, L"v", NULL, &type, (BYTE *)&val, &len) && val != 7) bad++;
    }
    log_status("dupclose-other", (int)i, (int)bad, 0);
    if (bad) errors++;
    TerminateProcess(pi.hProcess, 0);
    WaitForSingleObject(pi.hProcess, INFINITE);
    CloseHandle(pi.hProcess);
    CloseHandle(pi.hThread);
    /* local opens still work after it */
    r = RegOpenKeyExW(root, L"dupclose", 0, KEY_QUERY_VALUE, &k);
    len = 4;
    if (!r) { r = RegQueryValueExW(k, L"v", NULL, &type, (BYTE *)&val, &len); RegCloseKey(k); }
    log_status("dupclose-after", (int)val, 0, r);
    if (r || val != 7) errors++;
    log_status("dupclose-delete", 0, 0, RegDeleteKeyW(root, L"dupclose"));
}

static void seq(unsigned seed, int ops)
{
    HKEY root, h[NKEYS] = {0};
    HANDLE ev[4];
    int i, nev = 0;
    WCHAR name[64], vname[32];
    DWORD disp;
    LONG r;

    rng = 0x9e3779b97f4a7c15ull ^ seed;
    RegDeleteTreeW(HKEY_CURRENT_USER, base_path);
    r = RegCreateKeyExW(HKEY_CURRENT_USER, base_path, 0, NULL, REG_OPTION_NON_VOLATILE, KEY_ALL_ACCESS, NULL, &root, &disp);
    log_status("root", 0, (int)disp, r);
    if (r) return;
    for (i = 0; i < 4; i++) ev[i] = CreateEventW(NULL, TRUE, FALSE, NULL);
    for (i = 0; i < ops; i++)
    {
        int k = rnd(NKEYS), v = rnd(NVALS), op = rnd(16);
        swprintf(name, 64, L"k%02d%ls", k % 12, (k / 12) ? L"\\sub" : L"");
        swprintf(vname, 32, L"v%d", v);
        switch (op)
        {
        case 0: case 1:  /* create/open */
            if (h[k]) { RegCloseKey(h[k]); h[k] = 0; }
            r = RegCreateKeyExW(root, name, 0, (op ? L"cls" : NULL), (rnd(4) ? 0 : REG_OPTION_VOLATILE) | (k / 12 ? REG_OPTION_VOLATILE : 0),
                                KEY_ALL_ACCESS, NULL, &h[k], &disp);
            log_status("create", k, r ? -1 : (int)disp, r);
            if (r) h[k] = 0;
            break;
        case 2:
            if (h[k]) { RegCloseKey(h[k]); h[k] = 0; }
            r = RegOpenKeyExW(root, name, 0, rnd(2) ? KEY_READ : KEY_ALL_ACCESS, &h[k]);
            log_status("open", k, 0, r);
            if (r) h[k] = 0;
            break;
        case 3: case 4: case 5:  /* set */
        {
            DWORD data[8], j, n = 1 + rnd(8);
            for (j = 0; j < n; j++) data[j] = rnd(1000);
            r = h[k] ? RegSetValueExW(h[k], vname, 0, rnd(2) ? REG_BINARY : REG_DWORD, (BYTE *)data, n == 1 ? 4 : n * 4) : -1;
            log_status("set", k, v, r);
            break;
        }
        case 6: case 7:  /* query */
        {
            BYTE data[64]; DWORD type = 0, len = sizeof(data), j;
            r = h[k] ? RegQueryValueExW(h[k], vname, NULL, &type, data, &len) : -1;
            fprintf(out, "query %d %d -> %ld type=%lu len=%lu ", k, v, r, type, r ? 0 : len);
            for (j = 0; !r && j < len; j++) fprintf(out, "%02x", data[j]);
            fprintf(out, "\n");
            break;
        }
        case 8:  /* enumerate values and subkeys */
        {
            DWORD idx, len, nsub = 0, nval = 0, maxv = 0;
            WCHAR n2[64];
            if (!h[k]) { log_status("enum", k, 0, -1); break; }
            r = RegQueryInfoKeyW(h[k], NULL, NULL, NULL, &nsub, NULL, NULL, &nval, &maxv, NULL, NULL, NULL);
            fprintf(out, "info %d -> %ld sub=%lu val=%lu maxv=%lu\n", k, r, nsub, nval, maxv);
            for (idx = 0;; idx++)
            {
                len = 64;
                if ((r = RegEnumValueW(h[k], idx, n2, &len, NULL, NULL, NULL, NULL))) break;
                fprintf(out, "  value %ls\n", n2);
            }
            for (idx = 0;; idx++)
            {
                len = 64;
                if ((r = RegEnumKeyExW(h[k], idx, n2, &len, NULL, NULL, NULL, NULL))) break;
                fprintf(out, "  key %ls\n", n2);
            }
            break;
        }
        case 9:  /* delete value */
            r = h[k] ? RegDeleteValueW(h[k], vname) : -1;
            log_status("delval", k, v, r);
            break;
        case 10:  /* delete key (with handles possibly open) */
            r = RegDeleteKeyW(root, name);
            log_status("delkey", k, 0, r);
            break;
        case 11:  /* rename */
        {
            UNICODE_STRING us;
            WCHAR nn[16];
            swprintf(nn, 16, L"k%02d", rnd(12));
            us.Buffer = nn; us.Length = us.MaximumLength = (USHORT)(wcslen(nn) * 2);
            r = h[k] ? (LONG)NtRenameKey(h[k], &us) : -1;
            log_status("rename", k, (int)wcstol(nn + 1, NULL, 10), r);
            break;
        }
        case 12:  /* notification on the root or a key */
        {
            int e = nev++ % 4;
            ResetEvent(ev[e]);
            r = RegNotifyChangeKeyValue(rnd(2) || !h[k] ? root : h[k], TRUE,
                                        REG_NOTIFY_CHANGE_LAST_SET | (rnd(2) ? REG_NOTIFY_CHANGE_NAME : 0), ev[e], TRUE);
            log_status("notify", k, e, r);
            break;
        }
        case 13:  /* which notifications fired */
            fprintf(out, "events %lu%lu%lu%lu\n", WaitForSingleObject(ev[0], 0), WaitForSingleObject(ev[1], 0),
                    WaitForSingleObject(ev[2], 0), WaitForSingleObject(ev[3], 0));
            break;
        case 14:  /* duplicate, use, close */
        {
            HANDLE d = 0;
            BYTE data[64]; DWORD type = 0, len = sizeof(data);
            if (!h[k] || !DuplicateHandle(GetCurrentProcess(), h[k], GetCurrentProcess(), &d, KEY_QUERY_VALUE, FALSE, 0))
            {
                log_status("dup", k, 0, -1);
                break;
            }
            r = RegQueryValueExW((HKEY)d, vname, NULL, &type, data, &len);
            log_status("dup-query", k, v, r);
            CloseHandle(d);
            break;
        }
        case 15:
            if (h[k]) { r = RegCloseKey(h[k]); h[k] = 0; log_status("close", k, 0, r); }
            else log_status("flush", k, 0, RegFlushKey(root));
            break;
        }
    }
    for (i = 0; i < NKEYS; i++) if (h[i]) RegCloseKey(h[i]);
    dupclose(root);
    fprintf(out, "final events %lu%lu%lu%lu\n", WaitForSingleObject(ev[0], 0), WaitForSingleObject(ev[1], 0),
            WaitForSingleObject(ev[2], 0), WaitForSingleObject(ev[3], 0));
    RegCloseKey(root);
    r = RegDeleteTreeW(HKEY_CURRENT_USER, base_path);
    log_status("cleanup", 0, 0, r);
}

/* ---- mt ---- */

static volatile LONG stop, writes, reads, notifies, renames;
static DWORD duration;

static DWORD WINAPI worker(void *arg)
{
    int id = (int)(INT_PTR)arg;
    WCHAR path[128], vname[32];
    unsigned long long seed = 0x1234567ull * (id + 1);
    HKEY k;
    DWORD n = 0;

    swprintf(path, 128, L"%ls\\shared\\w%d", base_path, id);
    while (!stop)
    {
        DWORD v = (DWORD)(seed = seed * 6364136223846793005ull + 1), back = 0, len = 4, type;
        if (RegCreateKeyExW(HKEY_CURRENT_USER, path, 0, NULL, 0, KEY_ALL_ACCESS, NULL, &k, NULL))
        {
            InterlockedIncrement(&errors);
            continue;
        }
        swprintf(vname, 32, L"v%lu", n % 7);
        if (RegSetValueExW(k, vname, 0, REG_DWORD, (BYTE *)&v, 4)) InterlockedIncrement(&errors);
        InterlockedIncrement(&writes);
        if (RegQueryValueExW(k, vname, NULL, &type, (BYTE *)&back, &len) || back != v || type != REG_DWORD)
            InterlockedIncrement(&errors);
        InterlockedIncrement(&reads);
        if (n % 13 == 0)
        {
            /* a subkey created, renamed and deleted */
            HKEY s;
            UNICODE_STRING us;
            WCHAR nn[16] = L"renamed";
            if (!RegCreateKeyExW(k, L"tmp", 0, NULL, REG_OPTION_VOLATILE, KEY_ALL_ACCESS, NULL, &s, NULL))
            {
                us.Buffer = nn; us.Length = us.MaximumLength = 14;
                if (NtRenameKey(s, &us)) InterlockedIncrement(&errors);
                else InterlockedIncrement(&renames);
                if (NtDeleteKey(s)) InterlockedIncrement(&errors);
                RegCloseKey(s);
            }
            else InterlockedIncrement(&errors);
        }
        RegCloseKey(k);
        n++;
    }
    return 0;
}

static DWORD WINAPI watcher(void *arg)
{
    WCHAR path[128];
    HKEY k;
    HANDLE ev = CreateEventW(NULL, FALSE, FALSE, NULL);

    (void)arg;
    swprintf(path, 128, L"%ls\\shared", base_path);
    if (RegOpenKeyExW(HKEY_CURRENT_USER, path, 0, KEY_NOTIFY | KEY_READ, &k)) { InterlockedIncrement(&errors); return 0; }
    while (!stop)
    {
        if (RegNotifyChangeKeyValue(k, TRUE, REG_NOTIFY_CHANGE_LAST_SET | REG_NOTIFY_CHANGE_NAME, ev, TRUE))
        {
            InterlockedIncrement(&errors);
            break;
        }
        /* writers are running: a change must be signalled within a second */
        if (WaitForSingleObject(ev, 1000) == WAIT_OBJECT_0) InterlockedIncrement(&notifies);
        else if (!stop) InterlockedIncrement(&errors);
    }
    RegCloseKey(k);
    CloseHandle(ev);
    return 0;
}

static void mt(const WCHAR *exe, int threads, DWORD ms)
{
    HANDLE th[64];
    HKEY k;
    int i, n = 0;
    WCHAR cmd[512];
    STARTUPINFOW si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    DWORD child_exit = 99;

    RegDeleteTreeW(HKEY_CURRENT_USER, base_path);
    swprintf(cmd, 512, L"%ls\\shared", base_path);
    if (RegCreateKeyExW(HKEY_CURRENT_USER, cmd, 0, NULL, 0, KEY_ALL_ACCESS, NULL, &k, NULL)) { errors++; return; }
    RegCloseKey(k);
    if (threads > 60) threads = 60;
    for (i = 0; i < threads; i++) th[n++] = CreateThread(NULL, 0, worker, (void *)(INT_PTR)i, 0, NULL);
    for (i = 0; i < 2; i++) th[n++] = CreateThread(NULL, 0, watcher, NULL, 0, NULL);
    swprintf(cmd, 512, L"\"%ls\" child.txt child %lu", exe, ms);
    if (!CreateProcessW(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) errors++;
    Sleep(ms);
    stop = 1;
    WaitForMultipleObjects(n, th, TRUE, INFINITE);
    if (pi.hProcess)
    {
        WaitForSingleObject(pi.hProcess, 30000);
        GetExitCodeProcess(pi.hProcess, &child_exit);
    }
    if (child_exit) errors++;
    fprintf(out, "threads=%d ms=%lu writes=%ld reads=%ld renames=%ld notifications=%ld child_exit=%lu errors=%ld\n",
            threads, ms, writes, reads, renames, notifies, child_exit, errors);
    RegDeleteTreeW(HKEY_CURRENT_USER, base_path);
}

static int child(DWORD ms)
{
    WCHAR path[128];
    HKEY k;
    DWORD t0 = GetTickCount(), n = 0, back, len, type;
    int err = 0;

    swprintf(path, 128, L"%ls\\shared\\child", base_path);
    while (GetTickCount() - t0 < ms)
    {
        if (RegCreateKeyExW(HKEY_CURRENT_USER, path, 0, NULL, 0, KEY_ALL_ACCESS, NULL, &k, NULL)) { err++; break; }
        n++;
        if (RegSetValueExW(k, L"n", 0, REG_DWORD, (BYTE *)&n, 4)) err++;
        len = 4;
        if (RegQueryValueExW(k, L"n", NULL, &type, (BYTE *)&back, &len) || back != n) err++;
        RegCloseKey(k);
    }
    return err ? 1 : 0;
}

int wmain(int argc, WCHAR **argv)
{
    const WCHAR *mode = argc > 2 ? argv[2] : L"seq";
    int rc;

    if (!wcscmp(mode, L"child")) return child(argc > 3 ? wcstoul(argv[3], NULL, 10) : 2000);
    out = _wfopen(argv[1], L"w");
    if (!out) return 1;
    if (!wcscmp(mode, L"seq")) seq(argc > 3 ? wcstoul(argv[3], NULL, 10) : 1, argc > 4 ? _wtoi(argv[4]) : 5000);
    else if (!wcscmp(mode, L"mt"))
    {
        WCHAR exe[MAX_PATH];
        GetModuleFileNameW(NULL, exe, MAX_PATH);
        duration = argc > 4 ? wcstoul(argv[4], NULL, 10) : 5000;
        mt(exe, argc > 3 ? _wtoi(argv[3]) : 8, duration);
    }
    rc = errors ? 1 : 0;
    fclose(out);
    return rc;
}
