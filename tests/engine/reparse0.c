/* reparse0 <dir>: patch 0066. ReparsePointTag must be 0 for entries that are not reparse points,
 * as Windows documents for FILE_ID_EXTD_DIR_INFORMATION and FILE_ID_EXTD_BOTH_DIR_INFORMATION
 * ("If the FileAttributes member includes FILE_ATTRIBUTE_REPARSE_POINT, this member specifies
 * the reparse point tag; otherwise this member is ignored", and NTFS/ReFS return 0). Wine's
 * path-based get_file_info() left the tag unwritten for plain files and directories, so the
 * listing returned whatever was on the stack.
 *
 * Creates <dir>\plain.txt and <dir>\sub, lists <dir> with FileIdExtdDirectoryInformation (60, reported
 * as unsupported when the engine answers STATUS_INVALID_INFO_CLASS, as Wine 11 does) and
 * FileIdExtdBothDirectoryInformation (63) into buffers prefilled with 0xcc, several times with
 * different stack contents in between, and checks every entry without
 * FILE_ATTRIBUTE_REPARSE_POINT reports ReparsePointTag 0. FileAttributeTagInformation of the
 * file and the directory must report ReparseTag 0 as well. Prints one line per entry and class;
 * exit 0 when all are 0, 1 otherwise, 2 on a setup error. */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <string.h>

#define CLASS_ID_EXTD 60       /* FileIdExtdDirectoryInformation */
#define CLASS_ID_EXTD_BOTH 63  /* FileIdExtdBothDirectoryInformation */
#define CLASS_ATTR_TAG 35      /* FileAttributeTagInformation */

typedef NTSTATUS (NTAPI *qdf_fn)(HANDLE, HANDLE, PIO_APC_ROUTINE, PVOID, PIO_STATUS_BLOCK, PVOID, ULONG,
                                 int, BOOLEAN, PUNICODE_STRING, BOOLEAN);
typedef NTSTATUS (NTAPI *qif_fn)(HANDLE, PIO_STATUS_BLOCK, PVOID, ULONG, int);

static qdf_fn qdf;
static qif_fn qif;
static int bad, seen, unsupported;

/* Leaves non-zero garbage on the stack where a callee's locals will sit next. */
static unsigned __attribute__((noinline)) dirty_stack(unsigned v)
{
    volatile unsigned buf[4096];
    for (int i = 0; i < 4096; i++) buf[i] = v + i;
    return buf[v & 4095];
}

static void list(const char *dir, int cls, int round)
{
    static BYTE buf[65536];
    IO_STATUS_BLOCK io;
    HANDLE h = CreateFileA(dir, FILE_LIST_DIRECTORY, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                           OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    BOOLEAN restart = TRUE;
    if (h == INVALID_HANDLE_VALUE) { printf("open %s failed %lu\n", dir, GetLastError()); bad++; return; }
    for (;;)
    {
        NTSTATUS st;
        BYTE *p = buf;
        memset(buf, 0xcc, sizeof(buf));
        dirty_stack(0x31e8a0 + round * 0x1000 + cls);
        st = qdf(h, NULL, NULL, NULL, &io, buf, sizeof(buf), cls, FALSE, NULL, restart);
        restart = FALSE;
        if (st == 0x80000006 /* STATUS_NO_MORE_FILES */) break;
        if (st == 0xc0000003 /* STATUS_INVALID_INFO_CLASS */ && cls == CLASS_ID_EXTD)
        {
            /* Wine 11 / CrossOver 26.3 do not implement FileIdExtdDirectoryInformation: nothing to check */
            if (!round) printf("unsupported class %d (STATUS_INVALID_INFO_CLASS)\n", cls);
            unsupported = 1;
            break;
        }
        if (st) { printf("class %d: status %08lx\n", cls, (unsigned long)st); bad++; break; }
        for (;;)
        {
            ULONG next = *(ULONG *)p, attr = *(ULONG *)(p + 0x38), tag = *(ULONG *)(p + 0x44);
            ULONG nlen = *(ULONG *)(p + 0x3c);
            WCHAR *name = (WCHAR *)(p + (cls == CLASS_ID_EXTD ? 0x58 : 0x72));
            int is_rp = (attr & FILE_ATTRIBUTE_REPARSE_POINT) != 0, ok = is_rp || tag == 0;
            printf("%s class %d round %d: %.*ls attr=%lx reparse=%lx\n", ok ? "ok " : "BAD", cls, round,
                   (int)(nlen / 2), name, (unsigned long)attr, (unsigned long)tag);
            bad += !ok;
            seen++;
            if (!next) break;
            p += next;
        }
    }
    CloseHandle(h);
}

static void attr_tag(const char *path)
{
    IO_STATUS_BLOCK io;
    struct { ULONG attr, tag; } info = { 0xcccccccc, 0xcccccccc };
    HANDLE h = CreateFileA(path, FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                           OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    NTSTATUS st;
    if (h == INVALID_HANDLE_VALUE) { printf("open %s failed %lu\n", path, GetLastError()); bad++; return; }
    st = qif(h, &io, &info, sizeof(info), CLASS_ATTR_TAG);
    printf("%s attribute tag %s: status %08lx attr=%lx reparse=%lx\n",
           !st && ((info.attr & FILE_ATTRIBUTE_REPARSE_POINT) || !info.tag) ? "ok " : "BAD", path,
           (unsigned long)st, (unsigned long)info.attr, (unsigned long)info.tag);
    bad += st || (!(info.attr & FILE_ATTRIBUTE_REPARSE_POINT) && info.tag);
    CloseHandle(h);
}

int main(int argc, char **argv)
{
    char dir[200], file[MAX_PATH], sub[MAX_PATH];
    HMODULE nt = GetModuleHandleA("ntdll.dll");
    HANDLE f;
    if (argc < 2) return 2;
    qdf = (qdf_fn)GetProcAddress(nt, "NtQueryDirectoryFile");
    qif = (qif_fn)GetProcAddress(nt, "NtQueryInformationFile");
    snprintf(dir, sizeof(dir), "%s", argv[1]);
    snprintf(file, sizeof(file), "%s\\plain.txt", dir);
    snprintf(sub, sizeof(sub), "%s\\sub", dir);
    CreateDirectoryA(dir, NULL);
    CreateDirectoryA(sub, NULL);
    f = CreateFileA(file, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    if (f == INVALID_HANDLE_VALUE) return 2;
    WriteFile(f, "x", 1, NULL, NULL);
    CloseHandle(f);
    for (int round = 0; round < 3; round++)
    {
        list(dir, CLASS_ID_EXTD, round);
        list(dir, CLASS_ID_EXTD_BOTH, round);
    }
    attr_tag(file);
    attr_tag(sub);
    printf("entries %d, bad %d\n", seen, bad);
    return bad || seen < (unsupported ? 12 : 24) ? 1 : 0;
}
