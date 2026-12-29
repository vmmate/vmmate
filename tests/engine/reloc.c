/* reloc.exe: shared pre-relocated image pages (engine patch 0044).
 *
 *   reloc.exe <dll> <report>   parent: maps <dll> as an image (NtCreateSection SEC_IMAGE +
 *       NtMapViewOfSection, no PE loader: exactly what ntdll's image mapper leaves), keeps it
 *       mapped (so the server keeps its address) and dumps it; then starts two children of
 *       itself, one with Wine's relocation (VMMATE_RELOC_CACHE=0 promoted to the Unix
 *       environment through __CX_UNIX_) and one with the cache, each dumping its own view.
 *       Writes "<who> base <addr> pages <n> hash <h>" lines and the per-page differences to
 *       <report>; exit 0 if all three dumps are identical page for page (content of every
 *       readable page, state and protection of every page) and the image was relocated.
 *   reloc.exe child <dll> <dump>   map and dump only.
 */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

NTSTATUS NTAPI NtCreateSection(HANDLE *, ACCESS_MASK, OBJECT_ATTRIBUTES *, LARGE_INTEGER *, ULONG, ULONG, HANDLE);
NTSTATUS NTAPI NtMapViewOfSection(HANDLE, HANDLE, void **, ULONG_PTR, SIZE_T, LARGE_INTEGER *, SIZE_T *, ULONG, ULONG, ULONG);

static unsigned long long fnv(const unsigned char *p, SIZE_T n, unsigned long long h)
{
    SIZE_T i;
    for (i = 0; i < n; i++) h = (h ^ p[i]) * 0x100000001b3ULL;
    return h;
}

/* map the image; its base and size and the file's preferred base, or NULL */
static char *map_image(const char *dll, SIZE_T *size, ULONG_PTR *pref)
{
    HANDLE file, section;
    void *base = NULL;
    NTSTATUS status;
    IMAGE_NT_HEADERS *nt;
    char hdr[4096];
    DWORD got = 0;

    *size = 0;
    file = CreateFileA(dll, GENERIC_READ | GENERIC_EXECUTE, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    if (file == INVALID_HANDLE_VALUE) return NULL;
    /* the preferred base from the file: the mapped header says the address it was relocated to */
    if (!ReadFile(file, hdr, sizeof(hdr), &got, NULL) || got < sizeof(hdr) ||
        ((IMAGE_DOS_HEADER *)hdr)->e_lfanew > (LONG)sizeof(hdr) - (LONG)sizeof(IMAGE_NT_HEADERS64))
    {
        CloseHandle(file);
        return NULL;
    }
    nt = (IMAGE_NT_HEADERS *)(hdr + ((IMAGE_DOS_HEADER *)hdr)->e_lfanew);
    *pref = nt->FileHeader.SizeOfOptionalHeader == sizeof(IMAGE_OPTIONAL_HEADER64)
                ? (ULONG_PTR)((IMAGE_NT_HEADERS64 *)nt)->OptionalHeader.ImageBase
                : ((IMAGE_NT_HEADERS32 *)nt)->OptionalHeader.ImageBase;
    status = NtCreateSection(&section, SECTION_ALL_ACCESS, NULL, NULL, PAGE_EXECUTE_READ, SEC_IMAGE, file);
    CloseHandle(file);
    if (status) return NULL;
    status = NtMapViewOfSection(section, GetCurrentProcess(), &base, 0, 0, NULL, size, 1 /* ViewShare */, 0,
                                PAGE_EXECUTE_READ);
    CloseHandle(section);
    if (status && status != 0x40000003 /* STATUS_IMAGE_NOT_AT_BASE */) return NULL;
    return base;
}

/* one line per page: offset, state, protection, content hash (readable pages) */
static int dump(char *base, SIZE_T size, ULONG_PTR pref, const char *out_path)
{
    SIZE_T off;
    FILE *out;

    if (!base || !(out = fopen(out_path, "w"))) return 2;
    fprintf(out, "base %p size %lx header-base %lx\n", base, (unsigned long)size, (unsigned long)pref);
    for (off = 0; off < size; off += 4096)
    {
        MEMORY_BASIC_INFORMATION mbi;
        unsigned long long h = 0;
        VirtualQuery(base + off, &mbi, sizeof(mbi));
        if (mbi.State == MEM_COMMIT && !(mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)))
            h = fnv((const unsigned char *)base + off, 4096, 0xcbf29ce484222325ULL);
        fprintf(out, "%lx %lx %lx %016llx\n", (unsigned long)off, mbi.State, mbi.Protect, h);
    }
    fclose(out);
    return 0;
}

static int run_child(const char *self, const char *dll, const char *dump_path, const char *env_value)
{
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    char cmd[3 * MAX_PATH];
    DWORD code = 1;

    SetEnvironmentVariableA("__CX_UNIX_VMMATE_RELOC_CACHE", env_value);
    snprintf(cmd, sizeof(cmd), "\"%s\" child \"%s\" \"%s\"", self, dll, dump_path);
    if (!CreateProcessA(self, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) return 1;
    WaitForSingleObject(pi.hProcess, INFINITE);
    GetExitCodeProcess(pi.hProcess, &code);
    CloseHandle(pi.hProcess);
    CloseHandle(pi.hThread);
    SetEnvironmentVariableA("__CX_UNIX_VMMATE_RELOC_CACHE", NULL);
    return code;
}

static char *slurp(const char *path)
{
    FILE *f = fopen(path, "rb");
    long n;
    char *buf;
    if (!f) return NULL;
    fseek(f, 0, SEEK_END);
    n = ftell(f);
    fseek(f, 0, SEEK_SET);
    buf = malloc(n + 1);
    buf[fread(buf, 1, n, f)] = 0;
    fclose(f);
    return buf;
}

/* number of differing lines, the first few written to out */
static int compare(FILE *out, const char *tag, const char *a, const char *b)
{
    int diffs = 0, line = 0;
    while (*a || *b)
    {
        const char *ea = strchr(a, '\n'), *eb = strchr(b, '\n');
        size_t la = ea ? (size_t)(ea - a) : strlen(a), lb = eb ? (size_t)(eb - b) : strlen(b);
        if (la != lb || memcmp(a, b, la))
        {
            if (diffs++ < 5) fprintf(out, "%s line %d: %.*s | %.*s\n", tag, line, (int)la, a, (int)lb, b);
        }
        a += la + (ea ? 1 : 0);
        b += lb + (eb ? 1 : 0);
        line++;
    }
    return diffs;
}

int main(int argc, char **argv)
{
    char self[MAX_PATH], d0[MAX_PATH], d1[MAX_PATH], d2[MAX_PATH], *t0, *t1, *t2;
    SIZE_T size;
    ULONG_PTR pref;
    char *held;
    FILE *out;
    int fails = 0, r1, r2;

    if (argc > 3 && !strcmp(argv[1], "child"))
    {
        held = map_image(argv[2], &size, &pref);
        return dump(held, size, pref, argv[3]);
    }
    if (argc < 3 || !(out = fopen(argv[2], "w"))) return 2;
    GetModuleFileNameA(NULL, self, sizeof(self));
    snprintf(d0, sizeof(d0), "%s.parent", argv[2]);
    snprintf(d1, sizeof(d1), "%s.wine", argv[2]);
    snprintf(d2, sizeof(d2), "%s.cache", argv[2]);
    /* the parent's own view stays mapped while the children map theirs: same server address */
    held = map_image(argv[1], &size, &pref);
    if (!held || dump(held, size, pref, d0)) { fprintf(out, "map FAIL\n"); fclose(out); return 1; }
    r1 = run_child(self, argv[1], d1, "0");
    r2 = run_child(self, argv[1], d2, "1");
    t0 = slurp(d0);
    t1 = slurp(d1);
    t2 = slurp(d2);
    if (r1 || r2 || !t0 || !t1 || !t2) { fprintf(out, "children FAIL %d %d\n", r1, r2); fclose(out); return 1; }
    fprintf(out, "held base %p preferred %lx size %lx relocated %s\n", held, (unsigned long)pref,
            (unsigned long)size, (ULONG_PTR)held != pref ? "yes" : "NO");
    fails += (ULONG_PTR)held == pref;
    fails += compare(out, "parent/wine", t0, t1);
    fails += compare(out, "wine/cache", t1, t2);
    fprintf(out, "pages %d result %s\n", (int)(size / 4096), fails ? "FAIL" : "ok");
    fclose(out);
    return fails ? 1 : 0;
}
