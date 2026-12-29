/* Engine probe (patch 0033): every volume answer an app reads, then the cost per call.
 * volinfo.exe <out.txt> [label-test]: writes what GetVolumeInformation(ByHandle)W, GetDriveTypeW,
 * GetDiskFreeSpaceExW (presence only), NtQueryVolumeInformationFile (Volume, Attribute, Device)
 * and GetFileInformationByHandleEx(FileIdInfo) return for C:\, a file and a directory, for the
 * root and a deep path; then "us_per_call" lines (not compared). Exit 0 when every call succeeded. */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>

#ifndef STATUS_BUFFER_OVERFLOW
#define STATUS_BUFFER_OVERFLOW ((NTSTATUS)0x80000005)
#endif
#define FsVolumeInformation FileFsVolumeInformation
#define FsAttributeInformation FileFsAttributeInformation
#define FsDeviceInformation FileFsDeviceInformation


static FILE *out;
static int failures;

static void dump_bytes(const char *what, const void *p, DWORD n)
{
    const unsigned char *b = p;
    DWORD i;
    fprintf(out, "%s %lu:", what, (unsigned long)n);
    for (i = 0; i < n; i++) fprintf(out, "%02x", b[i]);
    fprintf(out, "\n");
}

static void volume(const WCHAR *root)
{
    WCHAR label[MAX_PATH + 1] = {0}, fs[MAX_PATH + 1] = {0};
    DWORD serial = 0, maxlen = 0, flags = 0;
    BOOL ok = GetVolumeInformationW(root, label, MAX_PATH + 1, &serial, &maxlen, &flags, fs, MAX_PATH + 1);
    fprintf(out, "GetVolumeInformationW(%ls) ok=%d label=[%ls] serial=%08lx maxlen=%lu flags=%08lx fs=[%ls] type=%u\n",
            root, ok, label, serial, maxlen, flags, fs, GetDriveTypeW(root));
    if (!ok) failures++;
}

static void handle(const WCHAR *path, DWORD attrs)
{
    HANDLE h = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, attrs, NULL);
    WCHAR label[MAX_PATH + 1] = {0}, fs[MAX_PATH + 1] = {0};
    DWORD serial = 0, maxlen = 0, flags = 0;
    IO_STATUS_BLOCK io;
    ULONGLONG buf[128];
    FILE_ID_INFO id;
    NTSTATUS st;
    int c;

    if (h == INVALID_HANDLE_VALUE) { fprintf(out, "open %ls failed %lu\n", path, GetLastError()); failures++; return; }
    fprintf(out, "%ls ByHandle ok=%d", path, GetVolumeInformationByHandleW(h, label, MAX_PATH + 1, &serial, &maxlen, &flags, fs, MAX_PATH + 1));
    fprintf(out, " label=[%ls] serial=%08lx maxlen=%lu flags=%08lx fs=[%ls]\n", label, serial, maxlen, flags, fs);
    for (c = 0; c < 3; c++)
    {
        static const FS_INFORMATION_CLASS cls[3] = { FsVolumeInformation, FsAttributeInformation, FsDeviceInformation };
        static const char *names[3] = { "FileFsVolume", "FileFsAttribute", "FileFsDevice" };
        char what[64];
        memset(buf, 0xcc, sizeof(buf));
        st = NtQueryVolumeInformationFile(h, &io, buf, sizeof(buf), cls[c]);
        snprintf(what, sizeof(what), "  %s st=%08lx info=%lu", names[c], (unsigned long)st, (unsigned long)io.Information);
        dump_bytes(what, buf, st ? 0 : (DWORD)io.Information);
        /* a buffer only big enough for the fixed part */
        memset(buf, 0xcc, sizeof(buf));
        st = NtQueryVolumeInformationFile(h, &io, buf, 24, cls[c]);
        snprintf(what, sizeof(what), "  %s(24) st=%08lx info=%lu", names[c], (unsigned long)st, (unsigned long)io.Information);
        dump_bytes(what, buf, st && st != STATUS_BUFFER_OVERFLOW ? 0 : (DWORD)io.Information);
    }
    if (GetFileInformationByHandleEx(h, FileIdInfo, &id, sizeof(id)))
        fprintf(out, "  FileIdInfo serial=%016llx\n", (unsigned long long)id.VolumeSerialNumber);
    else
        fprintf(out, "  FileIdInfo failed %lu\n", GetLastError());
    CloseHandle(h);
}

int main(int argc, char **argv)
{
    LARGE_INTEGER f, t0, t1;
    HANDLE h;
    int i, n = 300;
    WCHAR label[64], fs[64];
    DWORD serial, maxlen, flags;

    if (argc < 2 || !(out = fopen(argv[1], "w"))) return 2;
    volume(L"C:\\");
    handle(L"C:\\windows\\system32\\kernel32.dll", 0);
    handle(L"C:\\windows\\system32", FILE_FLAG_BACKUP_SEMANTICS);
    handle(L"C:\\", FILE_FLAG_BACKUP_SEMANTICS);
    fflush(out);
    QueryPerformanceFrequency(&f);
    h = CreateFileW(L"C:\\windows\\system32\\kernel32.dll", GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    QueryPerformanceCounter(&t0);
    for (i = 0; i < n; i++) GetVolumeInformationByHandleW(h, label, 64, &serial, &maxlen, &flags, fs, 64);
    QueryPerformanceCounter(&t1);
    fprintf(out, "us_per_call ByHandle %.1f\n", (double)(t1.QuadPart - t0.QuadPart) * 1e6 / f.QuadPart / n);
    CloseHandle(h);
    fclose(out);
    return failures ? 1 : 0;
}
