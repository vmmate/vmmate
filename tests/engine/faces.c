/* faces.exe <out file>: every face GDI enumerates (EnumFontFamiliesExW, DEFAULT_CHARSET), one
 * line each: family | full name | style | script | charset | type | ntm flags | weight |
 * signature | file (GetFontFileInfo of the face realized at 16 px). Engine patch 0018 (the
 * host font face cache) must not change a single line: the probe runs once
 * with the cache and once without (VMMATE_FONT_FACES unset) and the outputs are compared. */
#include <windows.h>
#include <stdio.h>

struct realization_info
{
    DWORD size, flags, cache_num, instance_id, file_count;
    WORD face_index, simulations;
};

typedef BOOL (WINAPI *realization_fn)(HDC, struct realization_info *);
typedef BOOL (WINAPI *file_info_fn)(DWORD, DWORD, void *, SIZE_T, SIZE_T *);

static FILE *out;
static HDC dc;
static realization_fn get_realization;
static file_info_fn get_file_info;
static int count;

static void face_file(const LOGFONTW *lf, WCHAR *path, DWORD len)
{
    LOGFONTW l = *lf;
    struct realization_info ri = { sizeof(ri) };
    BYTE buf[sizeof(FILETIME) + sizeof(LARGE_INTEGER) + MAX_PATH * 2 * sizeof(WCHAR)];
    SIZE_T needed = 0;
    HFONT font, old;

    path[0] = 0;
    l.lfHeight = -16;
    l.lfWidth = 0;
    if (!get_realization || !get_file_info || !(font = CreateFontIndirectW(&l))) return;
    old = SelectObject(dc, font);
    if (get_realization(dc, &ri) && get_file_info(ri.instance_id, 0, buf, sizeof(buf), &needed))
        lstrcpynW(path, (WCHAR *)(buf + sizeof(FILETIME) + sizeof(LARGE_INTEGER)), len);
    SelectObject(dc, old);
    DeleteObject(font);
}

static int CALLBACK face(const LOGFONTW *lf, const TEXTMETRICW *tm, DWORD type, LPARAM param)
{
    const ENUMLOGFONTEXW *elf = (const ENUMLOGFONTEXW *)lf;
    const NEWTEXTMETRICEXW *ntm = (const NEWTEXTMETRICEXW *)tm;
    const FONTSIGNATURE *fs = &ntm->ntmFontSig;
    WCHAR path[MAX_PATH * 2];

    face_file(lf, path, ARRAYSIZE(path));
    fwprintf(out, L"%ls|%ls|%ls|%ls|%u|%lu|%08lx|%ld|%08lx %08lx %08lx %08lx %08lx %08lx|%ls\n",
             lf->lfFaceName, elf->elfFullName, elf->elfStyle, elf->elfScript, lf->lfCharSet, type,
             ntm->ntmTm.ntmFlags, tm->tmWeight, fs->fsUsb[0], fs->fsUsb[1], fs->fsUsb[2],
             fs->fsUsb[3], fs->fsCsb[0], fs->fsCsb[1], path);
    count++;
    return 1;
}

/* then every face of each family (all styles and charsets), each family expanded once */
static WCHAR seen[4096][LF_FACESIZE];
static int seen_count;

static int CALLBACK family(const LOGFONTW *lf, const TEXTMETRICW *tm, DWORD type, LPARAM param)
{
    LOGFONTW l = { 0 };
    int i;

    for (i = 0; i < seen_count; i++) if (!lstrcmpW(seen[i], lf->lfFaceName)) return 1;
    if (seen_count == ARRAYSIZE(seen)) return 0;
    lstrcpynW(seen[seen_count++], lf->lfFaceName, LF_FACESIZE);
    lstrcpynW(l.lfFaceName, lf->lfFaceName, LF_FACESIZE);
    l.lfCharSet = DEFAULT_CHARSET;
    EnumFontFamiliesExW(dc, &l, face, 0, 0);
    return 1;
}

int main(int argc, char **argv)
{
    HMODULE gdi32 = GetModuleHandleA("gdi32.dll");
    LOGFONTW lf = { 0 };

    if (argc < 2 || !(out = fopen(argv[1], "w, ccs=UTF-8"))) return 2;
    get_realization = (realization_fn)GetProcAddress(gdi32, "GetFontRealizationInfo");
    get_file_info = (file_info_fn)GetProcAddress(gdi32, "GetFontFileInfo");
    dc = CreateCompatibleDC(0);
    lf.lfCharSet = DEFAULT_CHARSET;
    EnumFontFamiliesExW(dc, &lf, face, 0, 0);
    fwprintf(out, L"--- every face of each family\n");
    EnumFontFamiliesExW(dc, &lf, family, 0, 0);
    DeleteDC(dc);
    fclose(out);
    printf("%d entries, %d families\n", count, seen_count);
    return count > 0 ? 0 : 1;
}
