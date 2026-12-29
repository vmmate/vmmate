/* ntmem [child]: Windows virtual-memory semantics over vmmate-ntmem (engine patch 0014).
 *
 * Page-protection table (sparse, crates/vmmate-ntmem vprot.rs):
 *   - a 1 TiB MEM_RESERVE is one reserved region (VirtualQuery);
 *   - one committed page in its middle splits it into three regions with the right states;
 *   - PAGE_GUARD on that page raises STATUS_GUARD_PAGE_VIOLATION once, then the page reads;
 *   - decommit and release give back one reserved region, then a free one.
 * MEM_LARGE_PAGES without SeLockMemoryPrivilege fails with ERROR_PRIVILEGE_NOT_HELD (1314), as on
 * Windows, not ERROR_INVALID_PARAMETER.
 * Shared image layouts (image.rs): this exe has FileAlignment 0x200 and a 2 MiB .rdata and a
 * 1 MiB .data, so its sections are mapped from <prefix>/.vmmate-images:
 *   - both read back exactly as linked;
 *   - a write to .data stays private: a child process (same image) still sees the original.
 * Exit 0 if everything holds; prints the first failure otherwise.
 */
#include <windows.h>
#include <stdio.h>
#include <string.h>

#define RDATA_SIZE (2 << 20)
#define DATA_SIZE (1 << 20)
static const unsigned char rdata_big[RDATA_SIZE] = { [0 ... RDATA_SIZE - 1] = 0xA5 };
static unsigned char data_big[DATA_SIZE] = { [0 ... DATA_SIZE - 1] = 0x3C };

static LONG guard_hits;

static LONG CALLBACK on_exception(EXCEPTION_POINTERS *e)
{
    if (e->ExceptionRecord->ExceptionCode != STATUS_GUARD_PAGE_VIOLATION) return EXCEPTION_CONTINUE_SEARCH;
    guard_hits++;
    return EXCEPTION_CONTINUE_EXECUTION;  /* the guard bit is gone: the access is retried */
}

#define CHECK(cond, ...) do { if (!(cond)) { printf("FAIL line %d: ", __LINE__); printf(__VA_ARGS__); printf("\n"); return 1; } } while (0)

static int check_image(unsigned char want_data)
{
    SIZE_T i;
    for (i = 0; i < RDATA_SIZE; i++) CHECK(rdata_big[i] == 0xA5, ".rdata[%#zx] = %#x", (size_t)i, rdata_big[i]);
    for (i = 0; i < DATA_SIZE; i++) CHECK(data_big[i] == want_data, ".data[%#zx] = %#x", (size_t)i, data_big[i]);
    return 0;
}

static int region(void *p, DWORD state, SIZE_T size, const char *what)
{
    MEMORY_BASIC_INFORMATION mbi;
    CHECK(VirtualQuery(p, &mbi, sizeof(mbi)) == sizeof(mbi), "VirtualQuery %s", what);
    CHECK(mbi.State == state, "%s: state %#lx, want %#lx", what, mbi.State, state);
    CHECK(mbi.RegionSize == size, "%s: size %#zx, want %#zx", what, (size_t)mbi.RegionSize, (size_t)size);
    return 0;
}

int main(int argc, char **argv)
{
    SIZE_T size = (SIZE_T)1 << 40, off = 0x123456000;
    volatile unsigned char *page;
    unsigned char *base;
    DWORD old;
    char cmd[MAX_PATH + 16];
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    DWORD code = 1;

    if (argc > 1 && !strcmp(argv[1], "child")) return check_image(0x3C);

    /* image: as linked, then a private write */
    if (check_image(0x3C)) return 1;
    memset(data_big, 0x77, DATA_SIZE);
    if (check_image(0x77)) return 1;

    /* a child mapping the same image sees the original .data */
    GetModuleFileNameA(NULL, cmd + 1, MAX_PATH);
    cmd[0] = '"';
    strcat(cmd, "\" child");
    CHECK(CreateProcessA(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi), "CreateProcess %lu", GetLastError());
    WaitForSingleObject(pi.hProcess, 60000);
    GetExitCodeProcess(pi.hProcess, &code);
    CHECK(code == 0, "child saw a modified image (exit %lu)", code);

    /* 1 TiB reservation */
    base = VirtualAlloc(NULL, size, MEM_RESERVE, PAGE_NOACCESS);
    CHECK(base != NULL, "reserve 1 TiB: %lu", GetLastError());
    if (region(base, MEM_RESERVE, size, "reservation")) return 1;

    page = base + off;
    CHECK(VirtualAlloc((void *)page, 0x1000, MEM_COMMIT, PAGE_READWRITE) == page, "commit %lu", GetLastError());
    page[0] = 0x5a;
    page[0xfff] = 0x5b;
    if (region(base, MEM_RESERVE, off, "below the page")) return 1;
    if (region((void *)page, MEM_COMMIT, 0x1000, "the page")) return 1;
    if (region((void *)(page + 0x1000), MEM_RESERVE, size - off - 0x1000, "above the page")) return 1;

    AddVectoredExceptionHandler(1, on_exception);
    CHECK(VirtualProtect((void *)page, 0x1000, PAGE_READWRITE | PAGE_GUARD, &old), "guard %lu", GetLastError());
    CHECK(page[0] == 0x5a && page[0xfff] == 0x5b, "guarded page contents");
    CHECK(guard_hits == 1, "guard hits %ld, want 1", guard_hits);

    CHECK(VirtualFree((void *)page, 0x1000, MEM_DECOMMIT), "decommit %lu", GetLastError());
    /* Wine (before and after patch 0014) keeps a decommitted page's protection, so it stays
     * a region of its own; only its state is checked. */
    {
        MEMORY_BASIC_INFORMATION mbi;
        CHECK(VirtualQuery((void *)page, &mbi, sizeof(mbi)) && mbi.State == MEM_RESERVE,
              "decommitted: state %#lx", mbi.State);
    }
    if (region(base, MEM_RESERVE, off, "below the page after decommit")) return 1;
    CHECK(VirtualFree(base, 0, MEM_RELEASE), "release %lu", GetLastError());
    {
        MEMORY_BASIC_INFORMATION mbi;
        CHECK(VirtualQuery(base, &mbi, sizeof(mbi)) && mbi.State == MEM_FREE, "released: state %#lx", mbi.State);
    }

    {
        void *lp;
        DWORD err;
        SetLastError(0);
        lp = VirtualAlloc(NULL, 2 << 20, MEM_RESERVE | MEM_COMMIT | MEM_LARGE_PAGES, PAGE_READWRITE);
        err = GetLastError();
        CHECK(!lp && err == ERROR_PRIVILEGE_NOT_HELD, "large pages without the privilege: %p error %lu, want NULL 1314", lp, err);
    }
    printf("ok: image sections as linked and private, 1 TiB reserve/commit/guard/decommit/release, large pages refused\n");
    return 0;
}
