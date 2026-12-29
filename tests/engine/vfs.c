/* Engine probe (patches 0036/0037, VFS phase 1): every answer Wine's file layer gives about a
 * generated tree, written one per line so a run with the VFS (default) and one with Wine's own
 * code (VMMATE_VFS=0, client and server) can be compared byte for byte. Built 64- and 32-bit.
 *
 * vfs.exe <out.txt> <root> [mutate]
 *   walk:   every directory under <root> listed with NtQueryDirectoryFile in each information class,
 *           with masks ("*", "*.txt", "?"-patterns, DOS wildcards '<' '>' '"', each entry's own
 *           name in upper and lower case, its short name), single-entry and in small buffers
 *           (overflow), restarted scans; for every entry: GetFileAttributes(Ex)W,
 *           NtQueryAttributesFile, NtQueryFullAttributesFile, an open (OPEN_EXISTING, backup
 *           semantics) with GetFileInformationByHandleEx (basic, standard, name, id, attribute tag),
 *           GetFinalPathNameByHandleW (both name forms; the server's unix name), the volume serial and
 *           FindFirstFileW on the name in other cases and by short name.
 *   lookups: names that do not exist at each depth (path vs name not found), trailing dots and
 *           spaces, reserved device names, long paths, \\?\ forms, ".." walks.
 *   mutate: (in <root>\mut, which must not exist) CreateDirectory/CreateFile CREATE_NEW and
 *           CREATE_ALWAYS on new and existing names, in missing parents, case-only renames, and
 *           FindFirstFile right after each change (a listing kept from before must not be used).
 * Access times are not written (reading a directory may move them). Exit 0 when the walk ran. */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <wchar.h>
#include <stdlib.h>

#ifndef FileIdExtdBothDirectoryInformation
#define FileIdExtdBothDirectoryInformation 63
#endif
#ifndef STATUS_BUFFER_OVERFLOW
#define STATUS_BUFFER_OVERFLOW ((NTSTATUS)0x80000005)
#endif

NTSTATUS WINAPI NtQueryDirectoryFile(HANDLE, HANDLE, PIO_APC_ROUTINE, void *, IO_STATUS_BLOCK *, void *, ULONG,
                                     FILE_INFORMATION_CLASS, BOOLEAN, UNICODE_STRING *, BOOLEAN);
NTSTATUS WINAPI NtQueryAttributesFile(const OBJECT_ATTRIBUTES *, FILE_BASIC_INFORMATION *);
NTSTATUS WINAPI NtQueryFullAttributesFile(const OBJECT_ATTRIBUTES *, void *);
NTSTATUS WINAPI NtOpenFile(HANDLE *, ACCESS_MASK, OBJECT_ATTRIBUTES *, IO_STATUS_BLOCK *, ULONG, ULONG);
NTSTATUS WINAPI RtlDosPathNameToNtPathName_U_WithStatus(const WCHAR *, UNICODE_STRING *, WCHAR **, void *);
void WINAPI RtlFreeUnicodeString(UNICODE_STRING *);

typedef struct { LARGE_INTEGER c, a, w, ch, eof, alloc; ULONG attr; } NETOPEN;

static FILE *out;
static int lines, no_times;  /* no_times: mutate mode (its files are new in every run) */

static void wstr(const WCHAR *s, int n)
{
    int i;
    for (i = 0; n < 0 ? s[i] != 0 : i < n; i++)
        fprintf(out, s[i] < 128 && s[i] >= 32 && s[i] != '%' ? "%c" : "%%%04x", s[i]);
}

static void line_end(void) { fputc('\n', out); lines++; }

static void put_time(const char *what, LONGLONG t) { if (!no_times) fprintf(out, " %s=%llx", what, (unsigned long long)t); }

/* the part of every directory record before the class-specific fields */
static void dir_common(const FILE_DIRECTORY_INFORMATION *d)
{
    put_time("c", d->CreationTime.QuadPart);
    put_time("w", d->LastWriteTime.QuadPart);
    put_time("ch", d->ChangeTime.QuadPart);
    fprintf(out, " eof=%llx alloc=%llx attr=%lx", (unsigned long long)d->EndOfFile.QuadPart,
            (unsigned long long)d->AllocationSize.QuadPart, (unsigned long)d->FileAttributes);
}

static void list_class(HANDLE dir, FILE_INFORMATION_CLASS cls, const WCHAR *mask, ULONG buflen, BOOLEAN single)
{
    static BYTE buf[65536];
    IO_STATUS_BLOCK io;
    UNICODE_STRING m, *pm = NULL;
    BOOLEAN restart = TRUE;
    int rounds = 0;
    NTSTATUS st;

    if (mask) { m.Buffer = (WCHAR *)mask; m.Length = m.MaximumLength = wcslen(mask) * sizeof(WCHAR); pm = &m; }
    fprintf(out, "list cls=%d mask=", cls);
    if (mask) wstr(mask, -1); else fputs("(null)", out);
    fprintf(out, " buf=%lu single=%d", buflen, single);
    line_end();
    for (;;)
    {
        BYTE *p = buf;
        memset(buf, 0xcc, buflen);
        io.Status = 0xdeadbeef;
        io.Information = 0xdeadbeef;
        st = NtQueryDirectoryFile(dir, NULL, NULL, NULL, &io, buf, buflen, cls, single, pm, restart);
        restart = FALSE;
        fprintf(out, "  status=%lx info=%lx iostatus=%lx", (unsigned long)st, (unsigned long)io.Information,
                (unsigned long)io.Status);
        line_end();
        if (st && st != STATUS_BUFFER_OVERFLOW) break;
        for (;;)
        {
            ULONG next = *(ULONG *)p;
            fputs("   ", out);
            switch ((int)cls)
            {
            case FileDirectoryInformation:
            {
                FILE_DIRECTORY_INFORMATION *d = (void *)p;
                dir_common(d);
                fputs(" n=", out);
                wstr(d->FileName, d->FileNameLength / 2);
                break;
            }
            case FileFullDirectoryInformation:
            {
                FILE_FULL_DIR_INFORMATION *d = (void *)p;
                dir_common((void *)d);
                fprintf(out, " ea=%lx n=", (unsigned long)d->EaSize);
                wstr(d->FileName, d->FileNameLength / 2);
                break;
            }
            case FileBothDirectoryInformation:
            {
                FILE_BOTH_DIR_INFORMATION *d = (void *)p;
                dir_common((void *)d);
                fputs(" s=", out);
                wstr(d->ShortName, d->ShortNameLength / 2);
                fputs(" n=", out);
                wstr(d->FileName, d->FileNameLength / 2);
                break;
            }
            case FileIdBothDirectoryInformation:
            {
                FILE_ID_BOTH_DIR_INFORMATION *d = (void *)p;
                dir_common((void *)d);
                fprintf(out, " id=%llx s=", (unsigned long long)d->FileId.QuadPart);
                wstr(d->ShortName, d->ShortNameLength / 2);
                fputs(" n=", out);
                wstr(d->FileName, d->FileNameLength / 2);
                break;
            }
            case FileIdFullDirectoryInformation:
            {
                FILE_ID_FULL_DIR_INFORMATION *d = (void *)p;
                dir_common((void *)d);
                fprintf(out, " id=%llx n=", (unsigned long long)d->FileId.QuadPart);
                wstr(d->FileName, d->FileNameLength / 2);
                break;
            }
            case FileNamesInformation:
            {
                FILE_NAMES_INFORMATION *d = (void *)p;
                fputs(" n=", out);
                wstr(d->FileName, d->FileNameLength / 2);
                break;
            }
            default:  /* FileIdExtdBothDirectoryInformation: 128-bit id, reparse tag, short name */
            {
                BYTE *d = p;
                dir_common((void *)d);
                fprintf(out, " reparse=%lx id=%llx%016llx s=", (unsigned long)*(ULONG *)(d + 0x44),
                        (unsigned long long)*(ULONGLONG *)(d + 0x50), (unsigned long long)*(ULONGLONG *)(d + 0x48));
                wstr((WCHAR *)(d + 0x5a), *(BYTE *)(d + 0x58) / 2);
                fputs(" n=", out);
                wstr((WCHAR *)(d + 0x72), *(ULONG *)(d + 0x3c) / 2);
                break;
            }
            }
            line_end();
            if (!next) break;
            p += next;
        }
        if (++rounds > 20000) break;
    }
}

static void attrs_of(const WCHAR *path)
{
    WIN32_FILE_ATTRIBUTE_DATA fad;
    UNICODE_STRING nt;
    OBJECT_ATTRIBUTES oa;
    FILE_BASIC_INFORMATION bi;
    NETOPEN no;
    DWORD a = GetFileAttributesW(path);
    BOOL ok;

    fputs("attr ", out);
    wstr(path, -1);
    fprintf(out, " GetFileAttributesW=%lx err=%lu", (unsigned long)a, a == INVALID_FILE_ATTRIBUTES ? GetLastError() : 0);
    ok = GetFileAttributesExW(path, GetFileExInfoStandard, &fad);
    fprintf(out, " Ex=%d", ok);
    if (ok)
    {
        put_time("c", ((LONGLONG)fad.ftCreationTime.dwHighDateTime << 32) | fad.ftCreationTime.dwLowDateTime);
        put_time("w", ((LONGLONG)fad.ftLastWriteTime.dwHighDateTime << 32) | fad.ftLastWriteTime.dwLowDateTime);
        fprintf(out, " size=%lx:%lx a=%lx", fad.nFileSizeHigh, fad.nFileSizeLow, fad.dwFileAttributes);
    }
    else fprintf(out, " err=%lu", GetLastError());
    if (!RtlDosPathNameToNtPathName_U_WithStatus(path, &nt, NULL, NULL))
    {
        InitializeObjectAttributes(&oa, &nt, OBJ_CASE_INSENSITIVE, NULL, NULL);
        fprintf(out, " NtQueryAttributesFile=%lx", (unsigned long)NtQueryAttributesFile(&oa, &bi));
        fprintf(out, " Full=%lx", (unsigned long)NtQueryFullAttributesFile(&oa, &no));
        RtlFreeUnicodeString(&nt);
    }
    line_end();
}

static void handle_of(const WCHAR *path)
{
    HANDLE h = CreateFileW(path, FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                           OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    FILE_STANDARD_INFO si;
    FILE_ID_INFO idi;
    FILE_ATTRIBUTE_TAG_INFO tag;
    BYTE nb[4096];
    WCHAR fin[4096];
    DWORD n, serial = 0;

    fputs("open ", out);
    wstr(path, -1);
    if (h == INVALID_HANDLE_VALUE)
    {
        fprintf(out, " err=%lu", GetLastError());
        line_end();
        return;
    }
    if (GetFileInformationByHandleEx(h, FileStandardInfo, &si, sizeof(si)))
        fprintf(out, " eof=%llx links=%lu dir=%d", (unsigned long long)si.EndOfFile.QuadPart, si.NumberOfLinks, si.Directory);
    if (GetFileInformationByHandleEx(h, FileAttributeTagInfo, &tag, sizeof(tag)))
        fprintf(out, " attr=%lx tag=%lx", tag.FileAttributes, tag.ReparseTag);
    if (GetFileInformationByHandleEx(h, FileIdInfo, &idi, sizeof(idi)))
        fprintf(out, " vol=%llx", (unsigned long long)idi.VolumeSerialNumber);
    if (GetFileInformationByHandleEx(h, FileNameInfo, nb, sizeof(nb)))
    {
        fputs(" name=", out);
        wstr(((FILE_NAME_INFO *)nb)->FileName, ((FILE_NAME_INFO *)nb)->FileNameLength / 2);
    }
    else fprintf(out, " nameerr=%lu", GetLastError());
    n = GetFinalPathNameByHandleW(h, fin, 4096, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    fputs(" final=", out);
    if (n && n < 4096) wstr(fin, n); else fprintf(out, "err%lu", GetLastError());
    n = GetFinalPathNameByHandleW(h, fin, 4096, FILE_NAME_OPENED | VOLUME_NAME_NT);
    fputs(" finalnt=", out);
    if (n && n < 4096) wstr(fin, n); else fprintf(out, "err%lu", GetLastError());
    if (GetVolumeInformationByHandleW(h, NULL, 0, &serial, NULL, NULL, NULL, 0)) fprintf(out, " serial=%lx", serial);
    else fprintf(out, " serialerr=%lu", GetLastError());
    CloseHandle(h);
    line_end();
}

static void find_of(const WCHAR *path)
{
    WIN32_FIND_DATAW fd;
    HANDLE h = FindFirstFileW(path, &fd);
    int n = 0;

    fputs("find ", out);
    wstr(path, -1);
    if (h == INVALID_HANDLE_VALUE) fprintf(out, " err=%lu", GetLastError());
    else
    {
        do
        {
            fputs(" [", out);
            wstr(fd.cFileName, -1);
            fputc('|', out);
            wstr(fd.cAlternateFileName, -1);
            fprintf(out, "|%lx]", fd.dwFileAttributes);
        } while (++n < 64 && FindNextFileW(h, &fd));
        fprintf(out, " next_err=%lu", GetLastError());
        FindClose(h);
    }
    line_end();
}

static void upper(WCHAR *s) { for (; *s; s++) *s = towupper(*s); }
static void lower(WCHAR *s) { for (; *s; s++) *s = towlower(*s); }

static void walk(const WCHAR *dirpath, int depth)
{
    static const FILE_INFORMATION_CLASS classes[] = { FileDirectoryInformation, FileFullDirectoryInformation,
        FileBothDirectoryInformation, FileNamesInformation, FileIdBothDirectoryInformation,
        FileIdFullDirectoryInformation, FileIdExtdBothDirectoryInformation };
    static const WCHAR *masks[] = { L"*", L"*.txt", L"?.*", L"file??.*", L"<.TXT", L"*\"", L"A*", L"*~*", L"nosuchname" };
    WCHAR (*names)[MAX_PATH] = malloc(512 * sizeof(*names)), (*shorts)[14] = malloc(512 * sizeof(*shorts));
    int count = 0, i, c;
    UNICODE_STRING nt;
    OBJECT_ATTRIBUTES oa;
    IO_STATUS_BLOCK io;
    HANDLE dir;
    NTSTATUS st;
    WIN32_FIND_DATAW fd;
    WCHAR path[2048];
    HANDLE fh;

    fputs("dir ", out);
    wstr(dirpath, -1);
    line_end();
    if (RtlDosPathNameToNtPathName_U_WithStatus(dirpath, &nt, NULL, NULL)) { free(names); free(shorts); return; }
    InitializeObjectAttributes(&oa, &nt, OBJ_CASE_INSENSITIVE, NULL, NULL);
    st = NtOpenFile(&dir, FILE_LIST_DIRECTORY | SYNCHRONIZE, &oa, &io, FILE_SHARE_READ | FILE_SHARE_WRITE,
                    FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT);
    RtlFreeUnicodeString(&nt);
    fprintf(out, " open=%lx", (unsigned long)st);
    line_end();
    if (st) { free(names); free(shorts); return; }
    for (c = 0; c < (int)(sizeof(classes) / sizeof(classes[0])); c++) list_class(dir, classes[c], NULL, 65536, FALSE);
    list_class(dir, FileBothDirectoryInformation, NULL, 200, FALSE);   /* overflow: one entry per call */
    list_class(dir, FileBothDirectoryInformation, NULL, 65536, TRUE);  /* single entry */
    list_class(dir, FileNamesInformation, NULL, 0x50, FALSE);          /* truncated names */
    for (i = 0; i < (int)(sizeof(masks) / sizeof(masks[0])); i++) list_class(dir, FileBothDirectoryInformation, masks[i], 65536, FALSE);
    CloseHandle(dir);

    swprintf(path, 2048, L"%ls\\*", dirpath);
    if ((fh = FindFirstFileW(path, &fd)) != INVALID_HANDLE_VALUE)
    {
        do
        {
            if (count < 512 && wcscmp(fd.cFileName, L".") && wcscmp(fd.cFileName, L".."))
            {
                wcscpy(names[count], fd.cFileName);
                wcscpy(shorts[count], fd.cAlternateFileName);
                count++;
            }
        } while (FindNextFileW(fh, &fd));
        FindClose(fh);
    }
    for (i = 0; i < count && i < 150; i++)  /* a 1500-entry directory: its listings cover the rest */
    {
        WCHAR alt[MAX_PATH];
        swprintf(path, 2048, L"%ls\\%ls", dirpath, names[i]);
        attrs_of(path);
        handle_of(path);
        if (i < 40)  /* a dir with thousands of entries: the first ones are enough here */
        {
            wcscpy(alt, names[i]); upper(alt);
            swprintf(path, 2048, L"%ls\\%ls", dirpath, alt); find_of(path); attrs_of(path);
            wcscpy(alt, names[i]); lower(alt);
            swprintf(path, 2048, L"%ls\\%ls", dirpath, alt); find_of(path);
            if (shorts[i][0]) { swprintf(path, 2048, L"%ls\\%ls", dirpath, shorts[i]); find_of(path); attrs_of(path); handle_of(path); }
            /* the same directory through a mask on its listing (FindFirstFile with a wildcard) */
            swprintf(path, 2048, L"%ls\\%.*ls*", dirpath, (int)(wcslen(names[i]) > 3 ? 3 : wcslen(names[i])), names[i]);
            find_of(path);
        }
    }
    if (depth < 12)
        for (i = 0; i < count; i++)
        {
            DWORD a;
            swprintf(path, 2048, L"%ls\\%ls", dirpath, names[i]);
            a = GetFileAttributesW(path);
            if (a != INVALID_FILE_ATTRIBUTES && (a & FILE_ATTRIBUTE_DIRECTORY) && !(a & FILE_ATTRIBUTE_REPARSE_POINT))
                walk(path, depth + 1);
        }
    free(names);
    free(shorts);
}

static void lookups(const WCHAR *root)
{
    static const WCHAR *rel[] = { L"no-such", L"no-such\\deeper", L"no\\such\\deep\\path.txt", L"Mixed\\NoSuch.txt",
        L"MIXED\\SUB\\NoSuch.txt", L"mixed\\sub\\..\\sub\\Leaf.TXT", L"trailing.", L"trailing. .", L"trailing ",
        L"CON", L"nul.txt", L"aux\\x", L"COM1", L"lpt9.log", L"Mixed\\.", L"Mixed\\..\\Mixed", L"Mixed\\\\sub",
        L"a*b", L"q?", L"Mixed\\sub\\Leaf.TXT\\", L"Mixed\\sub\\Leaf.TXT\\x", L"linkdir\\Leaf.TXT", L"brokenlink",
        L"looplink", L"hard1.txt", L"hard2.txt", L"Unicode\\Caf\x00e9.txt", L"Unicode\\CAFE\x0301.TXT",
        L"Unicode\\\x0131.txt", L"Unicode\\I.TXT", L"Unicode\\\x00df.txt", L"Unicode\\SS.TXT",
        L"Unicode\\\x03a3\x0399\x03a3.txt", L"Unicode\\\x03c3\x03b9\x03c2.txt", L"Unicode\\K.TXT", L"Unicode\\\x212a.txt" };
    WCHAR path[4096];
    int i;

    for (i = 0; i < (int)(sizeof(rel) / sizeof(rel[0])); i++)
    {
        swprintf(path, 4096, L"%ls\\%ls", root, rel[i]);
        attrs_of(path);
        find_of(path);
        handle_of(path);
        swprintf(path, 4096, L"\\\\?\\%ls\\%ls", root, rel[i]);
        attrs_of(path);
    }
    /* a long path (> MAX_PATH) */
    swprintf(path, 4096, L"\\\\?\\%ls\\long", root);
    for (i = 0; i < 30; i++) wcscat(path, L"\\segment-of-a-long-path");
    attrs_of(path);
    wcscat(path, L"\\end.txt");
    attrs_of(path);
    handle_of(path);
    find_of(path);
}

static void mutate(const WCHAR *root)
{
    WCHAR m[MAX_PATH], p[MAX_PATH], q[MAX_PATH];
    HANDLE h;
    int i;

    swprintf(m, MAX_PATH, L"%ls\\mut", root);
    fprintf(out, "mkdir=%d", CreateDirectoryW(m, NULL)); line_end();
    for (i = 0; i < 40; i++)
    {
        swprintf(p, MAX_PATH, L"%ls\\x%02d.txt", m, i);
        find_of(p);
        h = CreateFileW(p, GENERIC_WRITE, 0, NULL, i % 2 ? CREATE_NEW : CREATE_ALWAYS, 0, NULL);
        fprintf(out, "create %d ok=%d err=%lu", i, h != INVALID_HANDLE_VALUE, h == INVALID_HANDLE_VALUE ? GetLastError() : 0);
        line_end();
        if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
        find_of(p);
        swprintf(q, MAX_PATH, L"%ls\\X%02d.TXT", m, i);
        find_of(q);
        swprintf(q, MAX_PATH, L"%ls\\x*", m);
        find_of(q);
    }
    swprintf(p, MAX_PATH, L"%ls\\x05.txt", m);
    h = CreateFileW(p, GENERIC_WRITE, 0, NULL, CREATE_NEW, 0, NULL);
    fprintf(out, "create existing new: ok=%d err=%lu", h != INVALID_HANDLE_VALUE, GetLastError()); line_end();
    if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
    swprintf(p, MAX_PATH, L"%ls\\nodir\\x.txt", m);
    h = CreateFileW(p, GENERIC_WRITE, 0, NULL, CREATE_NEW, 0, NULL);
    fprintf(out, "create in missing dir: ok=%d err=%lu", h != INVALID_HANDLE_VALUE, GetLastError()); line_end();
    swprintf(p, MAX_PATH, L"%ls\\x06.txt", m);
    swprintf(q, MAX_PATH, L"%ls\\X06.TXT", m);
    fprintf(out, "case rename=%d", MoveFileW(p, q)); line_end();
    swprintf(q, MAX_PATH, L"%ls\\*06*", m);
    find_of(q);
    swprintf(p, MAX_PATH, L"%ls\\x07.txt", m);
    fprintf(out, "delete=%d", DeleteFileW(p)); line_end();
    find_of(p);
    swprintf(q, MAX_PATH, L"%ls\\*", m);
    find_of(q);
    swprintf(p, MAX_PATH, L"%ls\\x08.txt", m);
    fprintf(out, "hide=%d", SetFileAttributesW(p, FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM)); line_end();
    attrs_of(p);
    find_of(q);
    for (i = 0; i < 40; i++)
    {
        swprintf(p, MAX_PATH, L"%ls\\%ls%02d.txt", m, i == 6 ? L"X" : L"x", i);
        if (i == 6) wcscpy(p + wcslen(p) - 4, L".TXT");
        SetFileAttributesW(p, FILE_ATTRIBUTE_NORMAL);
        DeleteFileW(p);
    }
    fprintf(out, "rmdir=%d", RemoveDirectoryW(m)); line_end();
}

int wmain(int argc, WCHAR **argv)
{
    if (argc < 3) return 2;
    if (!(out = _wfopen(argv[1], L"w"))) return 3;
    if (argc > 3 && !wcscmp(argv[3], L"mutate")) { no_times = 1; mutate(argv[2]); }
    else
    {
        walk(argv[2], 0);
        lookups(argv[2]);
    }
    fprintf(out, "lines %d\n", lines);
    fclose(out);
    return 0;
}
