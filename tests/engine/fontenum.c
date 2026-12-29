/* fontenum.exe: GDI font enumeration and metrics, byte for byte (engine patch 0041, the font
 * index).
 *
 *   fontenum.exe dump <out file>   binary dump of
 *     1. EnumFontFamiliesExW with no face name for every charset (incl. DEFAULT, OEM, MAC and
 *        two invalid ones) x pitch-and-family values: every entry's type, ENUMLOGFONTEXW and
 *        NEWTEXTMETRICEXW, raw;
 *     2. EnumFontFamiliesExW for every family name and every full name seen (DEFAULT_CHARSET and
 *        the face's own charset): every face of it, raw;
 *     3. for every face of 2 (first charset): GetTextMetricsW, GetOutlineTextMetricsW (whole
 *        buffer, strings included), GetTextFaceW and GetTextCharsetInfo of the font created from
 *        the enumerated LOGFONT at its enumerated height, at -12 and at 16 px.
 *   fontenum.exe bench             time per call (QueryPerformanceCounter) of the enumerations
 *                                  start-ups make: no name/DEFAULT_CHARSET (first, second, third
 *                                  call), ANSI_CHARSET, one family, then CreateFont + GetTextMetrics.
 * The probe runs the dump with the index (VMMATE_FONT_INDEX) and without it (Wine's path); the
 * files must be identical, 64-bit and WoW64. */
#include <windows.h>
#include <stdio.h>
#include <string.h>

static FILE *out;
static HDC dc;
static unsigned long entries;

struct entry
{
    DWORD type;
    ENUMLOGFONTEXW elf;
    NEWTEXTMETRICEXW ntm;
};

static int CALLBACK dump_entry(const LOGFONTW *lf, const TEXTMETRICW *tm, DWORD type, LPARAM param)
{
    struct entry e;
    memset(&e, 0, sizeof(e));
    e.type = type;
    e.elf = *(const ENUMLOGFONTEXW *)lf;
    /* elfScript is the script name gdi32 fills in; keep it (it is part of the answer) */
    e.ntm = *(const NEWTEXTMETRICEXW *)tm;
    fwrite(&e, sizeof(e), 1, out);
    entries++;
    return 1;
}

/* names to expand: every family and full name, with the face's charset */
#define MAX_NAMES 16384
static struct { WCHAR name[LF_FULLFACESIZE]; BYTE charset; } names[MAX_NAMES];
static int name_count;

static void add_name(const WCHAR *name, BYTE charset)
{
    int i;
    if (!name[0]) return;
    for (i = 0; i < name_count; i++)
        if (names[i].charset == charset && !lstrcmpW(names[i].name, name)) return;
    if (name_count == MAX_NAMES) return;
    lstrcpynW(names[name_count].name, name, LF_FULLFACESIZE);
    names[name_count].charset = charset;
    name_count++;
}

static int CALLBACK collect(const LOGFONTW *lf, const TEXTMETRICW *tm, DWORD type, LPARAM param)
{
    const ENUMLOGFONTEXW *elf = (const ENUMLOGFONTEXW *)lf;
    add_name(lf->lfFaceName, DEFAULT_CHARSET);
    add_name(elf->elfFullName, DEFAULT_CHARSET);
    add_name(lf->lfFaceName, lf->lfCharSet);
    return 1;
}

/* faces for metrics: one per (family, full name, style) at its first enumerated charset */
#define MAX_FACES 16384
static LOGFONTW faces[MAX_FACES];
static int face_count;

static int CALLBACK collect_face(const LOGFONTW *lf, const TEXTMETRICW *tm, DWORD type, LPARAM param)
{
    const ENUMLOGFONTEXW *elf = (const ENUMLOGFONTEXW *)lf;
    int i;
    for (i = 0; i < face_count; i++)
        if (!lstrcmpW(faces[i].lfFaceName, lf->lfFaceName) &&
            faces[i].lfWeight == lf->lfWeight && faces[i].lfItalic == lf->lfItalic &&
            faces[i].lfHeight == lf->lfHeight && faces[i].lfWidth == lf->lfWidth) return 1;
    (void)elf;
    if (face_count < MAX_FACES) faces[face_count++] = *lf;
    return 1;
}

static void metrics(const LOGFONTW *lf, LONG height)
{
    LOGFONTW l = *lf;
    HFONT font, old;
    TEXTMETRICW tm;
    FONTSIGNATURE fs;
    WCHAR face[LF_FACESIZE];
    UINT size;
    BYTE *otm;
    int charset, len;
    DWORD marker = 0x4d4d4d4d;

    l.lfHeight = height;
    fwrite(&marker, sizeof(marker), 1, out);
    fwrite(&l, sizeof(l), 1, out);
    if (!(font = CreateFontIndirectW(&l))) return;
    old = SelectObject(dc, font);
    memset(&tm, 0, sizeof(tm));
    GetTextMetricsW(dc, &tm);
    fwrite(&tm, sizeof(tm), 1, out);
    size = GetOutlineTextMetricsW(dc, 0, NULL);
    fwrite(&size, sizeof(size), 1, out);
    if (size && size < (1 << 20) && (otm = calloc(1, size)))
    {
        GetOutlineTextMetricsW(dc, size, (OUTLINETEXTMETRICW *)otm);
        fwrite(otm, 1, size, out);
        free(otm);
    }
    memset(face, 0, sizeof(face));
    len = GetTextFaceW(dc, LF_FACESIZE, face);
    fwrite(&len, sizeof(len), 1, out);
    fwrite(face, sizeof(face), 1, out);
    memset(&fs, 0, sizeof(fs));
    charset = GetTextCharsetInfo(dc, &fs, 0);
    fwrite(&charset, sizeof(charset), 1, out);
    fwrite(&fs, sizeof(fs), 1, out);
    SelectObject(dc, old);
    DeleteObject(font);
}

static const BYTE charsets[] = {
    DEFAULT_CHARSET, ANSI_CHARSET, SYMBOL_CHARSET, SHIFTJIS_CHARSET, HANGEUL_CHARSET, JOHAB_CHARSET,
    GB2312_CHARSET, CHINESEBIG5_CHARSET, GREEK_CHARSET, TURKISH_CHARSET, VIETNAMESE_CHARSET,
    HEBREW_CHARSET, ARABIC_CHARSET, BALTIC_CHARSET, RUSSIAN_CHARSET, THAI_CHARSET,
    EASTEUROPE_CHARSET, OEM_CHARSET, MAC_CHARSET, 3, 100,
};
static const BYTE pitches[] = {
    0, DEFAULT_PITCH | FF_DONTCARE, FIXED_PITCH | FF_MODERN, VARIABLE_PITCH | FF_SWISS,
    VARIABLE_PITCH | FF_ROMAN, FF_SCRIPT, FF_DECORATIVE, MONO_FONT,
};

static int dump(const char *path)
{
    LOGFONTW lf;
    unsigned int c, p, i, sections = 0;
    DWORD marker;

    if (!(out = fopen(path, "wb"))) return 2;
    /* 1. no name: every charset x pitch */
    for (c = 0; c < ARRAYSIZE(charsets); c++)
        for (p = 0; p < ARRAYSIZE(pitches); p++)
        {
            memset(&lf, 0, sizeof(lf));
            lf.lfCharSet = charsets[c];
            lf.lfPitchAndFamily = pitches[p];
            marker = 0x31000000 | (c << 8) | p;
            fwrite(&marker, sizeof(marker), 1, out);
            EnumFontFamiliesExW(dc, &lf, dump_entry, 0, 0);
            sections++;
        }
    /* the old entry points too (they go through the same call in gdi32) */
    marker = 0x31ffffff;
    fwrite(&marker, sizeof(marker), 1, out);
    EnumFontFamiliesW(dc, NULL, (FONTENUMPROCW)dump_entry, 0);
    EnumFontsW(dc, NULL, (FONTENUMPROCW)dump_entry, 0);

    /* 2. every family and full name */
    memset(&lf, 0, sizeof(lf));
    lf.lfCharSet = DEFAULT_CHARSET;
    EnumFontFamiliesExW(dc, &lf, collect, 0, 0);
    for (i = 0; i < (unsigned int)name_count; i++)
    {
        memset(&lf, 0, sizeof(lf));
        lf.lfCharSet = names[i].charset;
        lstrcpynW(lf.lfFaceName, names[i].name, LF_FACESIZE);
        marker = 0x32000000 | i;
        fwrite(&marker, sizeof(marker), 1, out);
        EnumFontFamiliesExW(dc, &lf, dump_entry, 0, 0);
        if (names[i].charset == DEFAULT_CHARSET) EnumFontFamiliesExW(dc, &lf, collect_face, 0, 0);
        sections++;
    }
    /* 3. metrics of every face */
    for (i = 0; i < (unsigned int)face_count; i++)
    {
        marker = 0x33000000 | i;
        fwrite(&marker, sizeof(marker), 1, out);
        metrics(&faces[i], faces[i].lfHeight);
        metrics(&faces[i], -12);
        metrics(&faces[i], 16);
    }
    fclose(out);
    printf("%lu entries, %u sections, %d names, %d faces\n", entries, sections, name_count, face_count);
    return entries > 100 ? 0 : 1;
}

static int CALLBACK count_entry(const LOGFONTW *lf, const TEXTMETRICW *tm, DWORD type, LPARAM param)
{
    (*(unsigned long *)param)++;
    return 1;
}

static double now_ms(void)
{
    static LARGE_INTEGER f;
    LARGE_INTEGER t;
    if (!f.QuadPart) QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&t);
    return t.QuadPart * 1000.0 / f.QuadPart;
}

static int bench(void)
{
    LOGFONTW lf;
    unsigned long n;
    double t;
    int i;
    HFONT font, old;
    TEXTMETRICW tm;

    for (i = 0; i < 3; i++)
    {
        memset(&lf, 0, sizeof(lf));
        lf.lfCharSet = DEFAULT_CHARSET;
        n = 0;
        t = now_ms();
        EnumFontFamiliesExW(dc, &lf, count_entry, (LPARAM)&n, 0);
        printf("enum-default-%d %.3f ms %lu\n", i + 1, now_ms() - t, n);
    }
    memset(&lf, 0, sizeof(lf));
    lf.lfCharSet = ANSI_CHARSET;
    n = 0;
    t = now_ms();
    EnumFontFamiliesExW(dc, &lf, count_entry, (LPARAM)&n, 0);
    printf("enum-ansi %.3f ms %lu\n", now_ms() - t, n);
    memset(&lf, 0, sizeof(lf));
    lf.lfCharSet = DEFAULT_CHARSET;
    lstrcpyW(lf.lfFaceName, L"Arial");
    n = 0;
    t = now_ms();
    EnumFontFamiliesExW(dc, &lf, count_entry, (LPARAM)&n, 0);
    printf("enum-arial %.3f ms %lu\n", now_ms() - t, n);
    memset(&lf, 0, sizeof(lf));
    lf.lfHeight = -12;
    lstrcpyW(lf.lfFaceName, L"Tahoma");
    t = now_ms();
    font = CreateFontIndirectW(&lf);
    old = SelectObject(dc, font);
    GetTextMetricsW(dc, &tm);
    SelectObject(dc, old);
    DeleteObject(font);
    printf("tahoma-metrics %.3f ms\n", now_ms() - t);
    return 0;
}

int main(int argc, char **argv)
{
    int ret;

    dc = CreateCompatibleDC(0);
    if (argc >= 3 && !strcmp(argv[1], "dump")) ret = dump(argv[2]);
    else if (argc >= 2 && !strcmp(argv[1], "bench")) ret = bench();
    else ret = 2;
    DeleteDC(dc);
    return ret;
}
