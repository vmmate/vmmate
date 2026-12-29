/* imgtail.exe <dir>: image section tails read as zero (patches-arm64/0023).
 *
 * The engine clears an image section's bytes past its file data only up to the end of the host page
 * the file data may have filled; the rest of the section is the view's fresh anonymous memory. This
 * probe writes PE images whose raw data ends mid-page with non-zero bytes after it in the file (the
 * next section's data and a 0xEE filler), maps each as SEC_IMAGE twice and checks every byte of the
 * view: headers past SizeOfHeaders, each section past SizeOfRawData up to its aligned virtual size,
 * and the gaps, read as zero, and the raw data as written. Then copy-on-write and sharing: a write
 * into a private section (raw part and tail) stays in its own view, a write into a shared writable
 * section shows in the other view, and a view mapped after both writes is clean again.
 * Images: A (SectionAlignment 0x1000: 4 KiB guest pages; its last section is mapped with mmap at the
 * view's end, which brings in a whole 16 KiB host page of the file) and B (SectionAlignment 0x10000,
 * a section ending mid 16 KiB page). An image the engine refuses to map (A with 16 KiB guest pages)
 * is reported SKIP. Prints BAD lines and exits 1 on any difference. */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <string.h>

typedef NTSTATUS (WINAPI *create_section_fn)(HANDLE *, ACCESS_MASK, OBJECT_ATTRIBUTES *, LARGE_INTEGER *, ULONG, ULONG, HANDLE);
typedef NTSTATUS (WINAPI *map_view_fn)(HANDLE, HANDLE, void **, ULONG_PTR, SIZE_T, LARGE_INTEGER *, SIZE_T *, DWORD, ULONG, ULONG);
typedef NTSTATUS (WINAPI *unmap_view_fn)(HANDLE, void *);

static create_section_fn pNtCreateSection;
static map_view_fn pNtMapViewOfSection;
static unmap_view_fn pNtUnmapViewOfSection;
static int bad;

#ifdef _WIN64
typedef IMAGE_NT_HEADERS64 NTH;
#define MAGIC IMAGE_NT_OPTIONAL_HDR64_MAGIC
#else
typedef IMAGE_NT_HEADERS32 NTH;
#define MAGIC IMAGE_NT_OPTIONAL_HDR32_MAGIC
#endif

static WORD machine(void)
{
#if defined(__aarch64__)
    return IMAGE_FILE_MACHINE_ARM64;
#elif defined(__x86_64__)
    return IMAGE_FILE_MACHINE_AMD64;
#else
    return IMAGE_FILE_MACHINE_I386;
#endif
}

struct sec { const char *name; DWORD va, vsize, raw, rawsize; BYTE fill; DWORD flags; };

#define DATA (IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE)
#define SHARED (DATA | IMAGE_SCN_MEM_SHARED)

struct image { const char *name; DWORD salign, imagesize, filesize; struct sec s[4]; int n; };

/* A: 4 KiB section alignment. s1's raw data is followed in the file by s2's; s3 (last, 16 KiB
 * aligned in file and view) ends 0x200 into a file whose next 0x3e00 bytes are 0xEE filler. */
static const struct image img_a = { "A", 0x1000, 0xd000, 0x8000, {
    { ".d1", 0x1000, 0x2800, 0x400, 0x600, 0x11, DATA },
    { ".d2", 0x4000, 0x3000, 0xa00, 0x400, 0x22, DATA },
    { ".sh", 0x8000, 0x4000, 0xe00, 0x200, 0x44, SHARED },  /* shared: host-page aligned */
    { ".d3", 0xc000, 0x1000, 0x4000, 0x200, 0x33, DATA } }, 4 };
/* B: 64 KiB section alignment (ARM64X modules). s1 ends at 0x14200, mid 16 KiB page, with s2's
 * data after it in the file; s2 is followed by 0xEE filler. */
static const struct image img_b = { "B", 0x10000, 0x40000, 0xc000, {
    { ".d1", 0x10000, 0x8000, 0x400, 0x4200, 0x55, DATA },
    { ".d2", 0x20000, 0x10000, 0x4600, 0x3a00, 0x66, DATA },
    { ".sh", 0x30000, 0x1000, 0x8000, 0x200, 0x77, SHARED } }, 3 };

static BOOL write_image(const struct image *im, const char *path)
{
    static BYTE file[0x10000];
    IMAGE_DOS_HEADER *dos = (IMAGE_DOS_HEADER *)file;
    NTH *nt;
    IMAGE_SECTION_HEADER *sh;
    HANDLE h;
    DWORD done;
    int i;

    memset(file, 0xee, sizeof(file));  /* filler: anything not written below is non-zero */
    memset(file, 0, 0x400);
    dos->e_magic = IMAGE_DOS_SIGNATURE;
    dos->e_lfanew = 0x80;
    nt = (NTH *)(file + 0x80);
    nt->Signature = IMAGE_NT_SIGNATURE;
    nt->FileHeader.Machine = machine();
    nt->FileHeader.NumberOfSections = im->n;
    nt->FileHeader.SizeOfOptionalHeader = sizeof(nt->OptionalHeader);
    nt->FileHeader.Characteristics = IMAGE_FILE_EXECUTABLE_IMAGE | IMAGE_FILE_DLL |
#ifndef _WIN64
                                     IMAGE_FILE_32BIT_MACHINE |
#endif
                                     0;
    nt->OptionalHeader.Magic = MAGIC;
#ifdef _WIN64
    nt->OptionalHeader.ImageBase = 0x7f1230000000ull;
#else
    nt->OptionalHeader.ImageBase = 0x51230000;
#endif
    nt->OptionalHeader.SectionAlignment = im->salign;
    nt->OptionalHeader.FileAlignment = 0x200;
    nt->OptionalHeader.MajorOperatingSystemVersion = 6;
    nt->OptionalHeader.MajorSubsystemVersion = 6;
    nt->OptionalHeader.SizeOfImage = im->imagesize;
    nt->OptionalHeader.SizeOfHeaders = 0x400;
    nt->OptionalHeader.Subsystem = IMAGE_SUBSYSTEM_WINDOWS_CUI;
    nt->OptionalHeader.DllCharacteristics = IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE | IMAGE_DLLCHARACTERISTICS_NX_COMPAT;
    nt->OptionalHeader.SizeOfStackReserve = 0x100000;
    nt->OptionalHeader.SizeOfStackCommit = 0x1000;
    nt->OptionalHeader.SizeOfHeapReserve = 0x100000;
    nt->OptionalHeader.SizeOfHeapCommit = 0x1000;
    nt->OptionalHeader.NumberOfRvaAndSizes = IMAGE_NUMBEROF_DIRECTORY_ENTRIES;
    sh = IMAGE_FIRST_SECTION(nt);
    for (i = 0; i < im->n; i++)
    {
        memcpy(sh[i].Name, im->s[i].name, strlen(im->s[i].name));
        sh[i].Misc.VirtualSize = im->s[i].vsize;
        sh[i].VirtualAddress = im->s[i].va;
        sh[i].SizeOfRawData = im->s[i].rawsize;
        sh[i].PointerToRawData = im->s[i].raw;
        sh[i].Characteristics = im->s[i].flags;
        memset(file + im->s[i].raw, im->s[i].fill, im->s[i].rawsize);
    }
    h = CreateFileA(path, GENERIC_READ | GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    if (h == INVALID_HANDLE_VALUE) return FALSE;
    WriteFile(h, file, im->filesize, &done, NULL);
    CloseHandle(h);
    return done == im->filesize;
}

static BYTE *map_image(HANDLE section, NTSTATUS *status)
{
    void *base = NULL;
    SIZE_T size = 0;
    *status = pNtMapViewOfSection(section, GetCurrentProcess(), &base, 0, 0, NULL, &size, 1 /* ViewShare */, 0, PAGE_READWRITE);
    if (*status && *status != 0x40000003 /* STATUS_IMAGE_NOT_AT_BASE */) return NULL;
    return base;
}

/* expected byte at view offset off, after the writes listed */
static int expect(const struct image *im, DWORD off)
{
    int i;
    for (i = 0; i < im->n; i++)
        if (off >= im->s[i].va && off < im->s[i].va + im->s[i].rawsize) return im->s[i].fill;
    return 0;
}

static void check_view(const struct image *im, const BYTE *v, const char *what, DWORD skip_lo, DWORD skip_hi)
{
    DWORD off;
    int reported = 0;
    /* past the headers: from SizeOfHeaders to the end of the image */
    for (off = 0x400; off < im->imagesize; off++)
    {
        int want;
        if (off >= skip_lo && off < skip_hi) continue;
        want = expect(im, off);
        if (v[off] != want)
        {
            if (reported++ < 4)
                printf("BAD image %s %s: offset %#lx is %#x, expected %#x\n", im->name, what, off, v[off], want);
            bad++;
        }
    }
}

static void run(const struct image *im, const char *dir)
{
    char path[MAX_PATH];
    HANDLE file, section;
    NTSTATUS status;
    BYTE *v1, *v2, *v3;
    const struct sec *priv = &im->s[0], *shared = NULL;
    DWORD tail;
    int i;

    for (i = 0; i < im->n; i++) if (im->s[i].flags & IMAGE_SCN_MEM_SHARED) shared = &im->s[i];
    snprintf(path, sizeof(path), "%s\\imgtail-%s.dll", dir, im->name);
    if (!write_image(im, path)) { printf("BAD image %s: cannot write %s\n", im->name, path); bad++; return; }
    file = CreateFileA(path, GENERIC_READ | GENERIC_EXECUTE, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    status = pNtCreateSection(&section, SECTION_ALL_ACCESS, NULL, NULL, PAGE_READONLY, SEC_IMAGE, file);
    CloseHandle(file);
    if (status)
    {
        printf("SKIP image %s: NtCreateSection %#lx\n", im->name, status);
        return;
    }
    if (!(v1 = map_image(section, &status)))
    {
        printf("SKIP image %s: NtMapViewOfSection %#lx\n", im->name, status);
        CloseHandle(section);
        return;
    }
    v2 = map_image(section, &status);
    if (!v2) { printf("BAD image %s: second view %#lx\n", im->name, status); bad++; return; }
    if (memcmp(v1, "MZ", 2)) { printf("BAD image %s: no MZ\n", im->name); bad++; }
    check_view(im, v1, "first view", 0, 0);
    check_view(im, v2, "second view", 0, 0);

    /* copy-on-write: a private section's raw part and tail written in view 1 only */
    tail = priv->va + priv->rawsize + 0x10;
    v1[priv->va] = 0x5a;
    v1[tail] = 0x5a;
    if (v2[priv->va] != priv->fill || v2[tail] != 0)
    {
        printf("BAD image %s: a private write in view 1 shows in view 2 (%#x %#x)\n", im->name, v2[priv->va], v2[tail]);
        bad++;
    }
    if (v1[priv->va] != 0x5a || v1[tail] != 0x5a) { printf("BAD image %s: private write lost\n", im->name); bad++; }
    /* the shared writable section: one copy for every view of the section */
    if (shared)
    {
        v1[shared->va + 4] = 0xa5;
        if (v2[shared->va + 4] != 0xa5)
        {
            printf("BAD image %s: a write to the shared section is not in view 2 (%#x)\n", im->name, v2[shared->va + 4]);
            bad++;
        }
    }
    /* a later view: private pages clean, the shared section with the write */
    v3 = map_image(section, &status);
    if (!v3) { printf("BAD image %s: third view %#lx\n", im->name, status); bad++; }
    else
    {
        check_view(im, v3, "third view", shared ? shared->va + 4 : 0, shared ? shared->va + 5 : 0);
        if (shared && v3[shared->va + 4] != 0xa5) { printf("BAD image %s: shared write not in view 3\n", im->name); bad++; }
        pNtUnmapViewOfSection(GetCurrentProcess(), v3);
    }
    if (shared) v1[shared->va + 4] = shared->fill;
    check_view(im, v2, "second view after the writes", 0, 0);
    pNtUnmapViewOfSection(GetCurrentProcess(), v1);
    pNtUnmapViewOfSection(GetCurrentProcess(), v2);
    CloseHandle(section);
    printf("image %s: checked %#lx bytes in three views\n", im->name, im->imagesize);
}

int main(int argc, char **argv)
{
    HMODULE ntdll = GetModuleHandleA("ntdll.dll");
    const char *dir = argc > 1 ? argv[1] : "C:\\";
    pNtCreateSection = (create_section_fn)GetProcAddress(ntdll, "NtCreateSection");
    pNtMapViewOfSection = (map_view_fn)GetProcAddress(ntdll, "NtMapViewOfSection");
    pNtUnmapViewOfSection = (unmap_view_fn)GetProcAddress(ntdll, "NtUnmapViewOfSection");
    run(&img_a, dir);
    run(&img_b, dir);
    printf("imgtail: %d bad bytes or checks\n", bad);
    return bad ? 1 : 0;
}
