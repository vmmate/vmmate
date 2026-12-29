/* fontmetrics: the font metric facts our font index specification marks NEEDS-SOURCE (FONT-N1 to
 * FONT-N8, docs/specs/controller-font-index.md section 6.3), observed on real Windows
 * (scripts/win-oracle.py). Written from Microsoft's GDI documentation and the OpenType specification
 * only. For every TrueType/OpenType face EnumFontFamiliesExW reports (DEFAULT_CHARSET, every family), one line
 * holds the inputs (fields of the face's head, hhea, OS/2 and post tables, its cmap encodings, whether it has
 * VDMX, read with GetFontData) and the outputs (the enumerated NEWTEXTMETRICEXW, and GetTextMetricsW at the
 * enumerated height, at -12, at 16 and at -unitsPerEm). Numbers only; no font data is copied.
 *   fontmetrics.exe   one "font ..." line per face, then "done" */
#include <windows.h>
#include <stdio.h>
#include <string.h>

static HDC dc;
static WCHAR seen[4096][LF_FULLFACESIZE];
static int nseen;

static unsigned be16(const BYTE *p) { return p[0] << 8 | p[1]; }
static int s16(const BYTE *p) { return (short)be16(p); }
static unsigned long be32(const BYTE *p) { return (unsigned long)be16(p) << 16 | be16(p + 2); }

static DWORD table(const char *tag, BYTE *buf, DWORD cap)
{
    DWORD t = (DWORD)tag[0] | (DWORD)tag[1] << 8 | (DWORD)tag[2] << 16 | (DWORD)tag[3] << 24;
    DWORD n = GetFontData(dc, t, 0, buf, cap);
    return n == GDI_ERROR ? 0 : n;
}

static void tm_print(const char *k, const TEXTMETRICW *t)
{
    printf(" %s=%ld/%ld/%ld/%ld/%ld/%ld/%ld/%ld/%ld/%ld/%ld/%u/%u/%u/%u/%u/%u/%u/%02x/%u", k, t->tmHeight, t->tmAscent,
           t->tmDescent, t->tmInternalLeading, t->tmExternalLeading, t->tmAveCharWidth, t->tmMaxCharWidth,
           t->tmWeight, t->tmOverhang, t->tmDigitizedAspectX, t->tmDigitizedAspectY, t->tmFirstChar, t->tmLastChar,
           t->tmDefaultChar, t->tmBreakChar, t->tmItalic, t->tmUnderlined, t->tmStruckOut, t->tmPitchAndFamily,
           t->tmCharSet);
}

static void at(const LOGFONTW *lf, LONG h, const char *k)
{
    LOGFONTW l = *lf;
    TEXTMETRICW t;
    HFONT f, o;
    l.lfHeight = h;
    l.lfWidth = 0;
    f = CreateFontIndirectW(&l);
    o = SelectObject(dc, f);
    if (GetTextMetricsW(dc, &t)) tm_print(k, &t);
    SelectObject(dc, o);
    DeleteObject(f);
}

static int CALLBACK face(const LOGFONTW *lf, const TEXTMETRICW *tm, DWORD type, LPARAM p)
{
    const ENUMLOGFONTEXW *e = (const ENUMLOGFONTEXW *)lf;
    const NEWTEXTMETRICEXW *n = (const NEWTEXTMETRICEXW *)tm;
    static BYTE b[65536];
    HFONT f, o;
    DWORD sz, i;
    unsigned upem = 0;
    (void)p;
    if (!(type & TRUETYPE_FONTTYPE)) return 1;
    for (i = 0; i < (DWORD)nseen; i++)
        if (!lstrcmpW(seen[i], e->elfFullName)) return 1;
    if (nseen < 4096) lstrcpynW(seen[nseen++], e->elfFullName, LF_FULLFACESIZE);
    printf("font full=\"%ls\" family=\"%ls\" style=\"%ls\" type=%lu charset=%u", e->elfFullName, lf->lfFaceName,
           e->elfStyle, type, lf->lfCharSet);
    printf(" lf=%ld/%ld/%ld/%u/%u/%02x", lf->lfHeight, lf->lfWidth, lf->lfWeight, lf->lfItalic, lf->lfCharSet,
           lf->lfPitchAndFamily);
    tm_print("ntm", (const TEXTMETRICW *)tm);
    printf(" ntmFlags=%08lx sizeEM=%u cellHeight=%u avgWidth=%u csb=%08lx/%08lx usb=%08lx/%08lx/%08lx/%08lx",
           n->ntmTm.ntmFlags, n->ntmTm.ntmSizeEM, n->ntmTm.ntmCellHeight, n->ntmTm.ntmAvgWidth,
           n->ntmFontSig.fsCsb[0], n->ntmFontSig.fsCsb[1], n->ntmFontSig.fsUsb[0], n->ntmFontSig.fsUsb[1],
           n->ntmFontSig.fsUsb[2], n->ntmFontSig.fsUsb[3]);
    {
        LOGFONTW l = *lf;
        l.lfHeight = -(LONG)(n->ntmTm.ntmSizeEM ? n->ntmTm.ntmSizeEM : 2048);
        l.lfWidth = 0;
        f = CreateFontIndirectW(&l);
    }
    o = SelectObject(dc, f);
    if ((sz = table("head", b, sizeof(b))) >= 54)
    {
        upem = be16(b + 18);
        printf(" head=upem:%u,bbox:%d/%d/%d/%d,macStyle:%04x", upem, s16(b + 36), s16(b + 38), s16(b + 40), s16(b + 42),
               be16(b + 44));
    }
    if ((sz = table("hhea", b, sizeof(b))) >= 36)
        printf(" hhea=asc:%d,desc:%d,gap:%d,advMax:%u,nMetrics:%u", s16(b + 4), s16(b + 6), s16(b + 8), be16(b + 10),
               be16(b + 34));
    if ((sz = table("OS/2", b, sizeof(b))) >= 78)
    {
        unsigned v = be16(b);
        printf(" os2=v:%u,avg:%d,wt:%u,fsType:%04x,panose:", v, s16(b + 2), be16(b + 4), be16(b + 8));
        for (i = 0; i < 10; i++) printf("%02x", b[32 + i]);
        printf(",fsSel:%04x,first:%04x,last:%04x,typo:%d/%d/%d,win:%u/%u", be16(b + 62), be16(b + 64), be16(b + 66),
               s16(b + 68), s16(b + 70), s16(b + 72), be16(b + 74), be16(b + 76));
        if (sz >= 86) printf(",cp:%08lx/%08lx", be32(b + 78), be32(b + 82));
        if (v >= 2 && sz >= 96) printf(",xh:%d,cap:%d,defc:%04x,brk:%04x", s16(b + 86), s16(b + 88), be16(b + 90), be16(b + 92));
    }
    if ((sz = table("post", b, sizeof(b))) >= 16) printf(" post=fixed:%lu", be32(b + 12));
    if ((sz = table("cmap", b, sizeof(b))) >= 4)
    {
        unsigned nt = be16(b + 2);
        printf(" cmap=");
        for (i = 0; i < nt && 4 + i * 8 + 8 <= sz; i++) printf("%s%u.%u", i ? "," : "", be16(b + 4 + i * 8), be16(b + 6 + i * 8));
    }
    printf(" vdmx=%lu", (unsigned long)table("VDMX", NULL, 0));
    SelectObject(dc, o);
    DeleteObject(f);
    at(lf, lf->lfHeight, "tmEnum");
    at(lf, -12, "tm-12");
    at(lf, 16, "tm16");
    if (upem) at(lf, -(LONG)upem, "tmUpem");
    printf("\n");
    return 1;
}

static int CALLBACK family(const LOGFONTW *lf, const TEXTMETRICW *tm, DWORD type, LPARAM p)
{
    LOGFONTW l;
    (void)tm; (void)type; (void)p;
    memset(&l, 0, sizeof(l));
    l.lfCharSet = DEFAULT_CHARSET;
    lstrcpynW(l.lfFaceName, lf->lfFaceName, LF_FACESIZE);
    EnumFontFamiliesExW(dc, &l, face, 0, 0);
    return 1;
}

int main(void)
{
    LOGFONTW l;
    setvbuf(stdout, NULL, _IOFBF, 1 << 16);
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    dc = CreateCompatibleDC(NULL);
    printf("fontmetrics %d-bit logpixelsy %d\n", (int)sizeof(void *) * 8, GetDeviceCaps(dc, LOGPIXELSY));
    memset(&l, 0, sizeof(l));
    l.lfCharSet = DEFAULT_CHARSET;
    EnumFontFamiliesExW(dc, &l, family, 0, 0);
    printf("faces %d\ndone\n", nseen);
    fflush(stdout);
    return 0;
}
