/* GDI differential fuzz target (scripts/diff-fuzz.py; protocol: dfz.h): vmmate's GDI engine
 * (crates/vmmate-gdi: the DIB primitives with VMMATE_GDI=1, the DC/object table with VMMATE_GDI_DC=1) against
 * Wine's dibdrv and handle table (both 0), in separate processes.
 * A case makes two DIB sections (1, 4, 8, 16 555/565, 24, 32 and 32-bit bitfields; top-down or bottom-up; a
 * random colour table; random contents), selects one into a memory DC and runs a random sequence of fills,
 * blits (all ROP3s), StretchBlt modes (HALFTONE included), AlphaBlend, GradientFill, pens, brushes (solid,
 * hatch, pattern, DIB pattern), ROP2s, shapes, polygons, regions and clipping, SetDIBitsToDevice, text in the
 * stock fonts, SaveDC/RestoreDC and object-table calls with wrong or stale handles. The record holds every
 * return value and, at the end, the hash of both DIBs' bits and how many bytes changed. */
#define DFZ_CASE_LEN 320
#include "dfz.h"

static void dfz_init(void) {}

typedef struct { BITMAPINFOHEADER h; union { RGBQUAD c[256]; DWORD m[3]; } u; } BMI;

static HBITMAP mkdib(dfz_in *in, BMI *bi, void **bits, int *size)
{
    static const int BPP[] = { 1, 4, 8, 16, 16, 24, 32, 32 };
    int k = dfz_pick(in, 8), w = 1 + dfz_pick(in, 48), h = 1 + dfz_pick(in, 40), i, stride;
    HBITMAP bm;
    memset(bi, 0, sizeof(*bi));
    bi->h.biSize = sizeof(bi->h);
    bi->h.biWidth = w;
    bi->h.biHeight = (dfz_u8(in) & 1) ? -h : h;
    bi->h.biPlanes = 1;
    bi->h.biBitCount = BPP[k];
    if (k == 4) { bi->h.biCompression = BI_BITFIELDS; bi->u.m[0] = 0xf800; bi->u.m[1] = 0x07e0; bi->u.m[2] = 0x001f; }
    else if (k == 7)
    {
        static const DWORD M[][3] = { { 0xff0000, 0xff00, 0xff }, { 0xff, 0xff00, 0xff0000 }, { 0x3ff00000, 0xffc00, 0x3ff } };
        int j = dfz_pick(in, 3);
        bi->h.biCompression = BI_BITFIELDS;
        memcpy(bi->u.m, M[j], sizeof(M[j]));
    }
    if (BPP[k] <= 8)
    {
        int n = 1 << BPP[k];
        for (i = 0; i < n; i++)
        {
            bi->u.c[i].rgbRed = dfz_u8(in); bi->u.c[i].rgbGreen = dfz_u8(in); bi->u.c[i].rgbBlue = dfz_u8(in);
        }
    }
    bm = CreateDIBSection(NULL, (BITMAPINFO *)bi, DIB_RGB_COLORS, bits, NULL, 0);
    stride = ((w * BPP[k] + 31) / 32) * 4;
    *size = stride * h;
    if (bm && *bits)
    {
        uint8_t *p = *bits, v = dfz_u8(in), st = dfz_u8(in) | 1;
        for (i = 0; i < *size; i++) p[i] = v + (uint8_t)(i * st);
    }
    return bm;
}

static COLORREF color(dfz_in *in)
{
    uint32_t r = dfz_u8(in);
    if (r < 16) return PALETTEINDEX(dfz_u8(in));
    if (r < 32) return 0x01000000 | dfz_u8(in); /* DIBINDEX */
    return RGB(dfz_u8(in), dfz_u8(in), dfz_u8(in));
}

static int coord(dfz_in *in) { return (int)dfz_pick(in, 64) - 8; }
/* an extent: mostly positive and inside the DIBs, sometimes negative (mirrored blits) */
static int ext(dfz_in *in) { uint32_t r = dfz_u8(in); return r < 224 ? 1 + (int)(r % 40) : -1 - (int)(r % 16); }

static void dfz_case(dfz_in *in)
{
    static BMI bi[2];
    static const DWORD ROPS[] = { SRCCOPY, SRCPAINT, SRCAND, SRCINVERT, SRCERASE, NOTSRCCOPY, NOTSRCERASE,
                                  MERGECOPY, MERGEPAINT, PATCOPY, PATPAINT, PATINVERT, DSTINVERT, BLACKNESS,
                                  WHITENESS, 0x00b8074a };
    void *bits[2] = { 0 };
    uint8_t *before[2] = { 0 };
    int size[2] = { 0 }, ops = 0, i;
    HBITMAP bm[2], old[2] = { 0 };
    HDC dc[2];
    HGDIOBJ objs[16];
    int nobj = 0;
    bm[0] = mkdib(in, &bi[0], &bits[0], &size[0]);
    bm[1] = mkdib(in, &bi[1], &bits[1], &size[1]);
    dfz_rec("dib %ldx%ld/%u %ldx%ld/%u h%d h%d", bi[0].h.biWidth, bi[0].h.biHeight, bi[0].h.biBitCount,
            bi[1].h.biWidth, bi[1].h.biHeight, bi[1].h.biBitCount, !!bm[0], !!bm[1]);
    if (!bm[0] || !bm[1]) goto out;
    for (i = 0; i < 2; i++)
    {
        dc[i] = CreateCompatibleDC(NULL);
        old[i] = SelectObject(dc[i], bm[i]);
        before[i] = malloc(size[i]);
        if (before[i]) memcpy(before[i], bits[i], size[i]);
    }
    while (dfz_more(in) && ops++ < 24)
    {
        int d = dfz_u8(in) & 1, s = !d, x = coord(in), y = coord(in), w = ext(in), h = ext(in);
        uint32_t op = dfz_pick(in, 22);
        BOOL r;
        GdiFlush();
        switch (op)
        {
        case 0: r = PatBlt(dc[d], x, y, w, h, ROPS[9 + dfz_pick(in, 7)]); dfz_rec("patblt %d", r); break;
        case 1: case 2: {
            DWORD rop = dfz_u8(in) < 128 ? ROPS[dfz_pick(in, 16)] : (DWORD)dfz_u8(in) << 16;
            r = BitBlt(dc[d], x, y, w, h, dc[s], coord(in), coord(in), rop);
            dfz_rec("bitblt %lx %d", rop, r); break; }
        case 3: case 4: {
            int mode = 1 + dfz_pick(in, 4), sw = ext(in), sh = ext(in);
            DWORD rop = dfz_u8(in) < 160 ? SRCCOPY : ROPS[dfz_pick(in, 16)];
            SetStretchBltMode(dc[d], mode);
            if (mode == HALFTONE) SetBrushOrgEx(dc[d], 0, 0, NULL);
            r = StretchBlt(dc[d], x, y, w, h, dc[s], coord(in), coord(in), sw, sh, rop);
            dfz_rec("stretch m%d %lx %d", mode, rop, r); break; }
        case 5: {
            BLENDFUNCTION bf = { AC_SRC_OVER, 0, (BYTE)dfz_u8(in), (BYTE)((dfz_u8(in) & 1) ? AC_SRC_ALPHA : 0) };
            r = AlphaBlend(dc[d], x, y, w, h, dc[s], dfz_pick(in, 16), dfz_pick(in, 16), 1 + dfz_pick(in, 24), 1 + dfz_pick(in, 24), bf);
            dfz_rec("alpha %u %u %d", bf.SourceConstantAlpha, bf.AlphaFormat, r); break; }
        case 6: {
            TRIVERTEX v[3];
            GRADIENT_TRIANGLE t = { 0, 1, 2 };
            GRADIENT_RECT gr = { 0, 1 };
            int tri = dfz_u8(in) & 1;
            for (i = 0; i < 3; i++)
            {
                v[i].x = coord(in); v[i].y = coord(in);
                v[i].Red = dfz_u16(in); v[i].Green = dfz_u16(in); v[i].Blue = dfz_u16(in); v[i].Alpha = dfz_u16(in);
            }
            r = GradientFill(dc[d], v, 3, tri ? (void *)&t : (void *)&gr, 1,
                             tri ? GRADIENT_FILL_TRIANGLE : (dfz_u8(in) & 1) ? GRADIENT_FILL_RECT_V : GRADIENT_FILL_RECT_H);
            dfz_rec("gradient %d %d", tri, r); break; }
        case 7: { /* a brush */
            HBRUSH b;
            uint32_t k = dfz_pick(in, 4);
            if (k == 0) b = CreateSolidBrush(color(in));
            else if (k == 1) b = CreateHatchBrush(dfz_pick(in, 7), color(in));
            else if (k == 2) b = CreatePatternBrush(bm[s]);
            else
            {
                struct { BITMAPINFOHEADER h; RGBQUAD c[2]; DWORD px[8]; } pb;
                memset(&pb, 0, sizeof(pb));
                pb.h.biSize = sizeof(pb.h); pb.h.biWidth = 8; pb.h.biHeight = 8; pb.h.biPlanes = 1;
                pb.h.biBitCount = 1; pb.c[1].rgbRed = dfz_u8(in); pb.c[1].rgbBlue = dfz_u8(in);
                dfz_bytes(in, pb.px, sizeof(pb.px));
                b = CreateDIBPatternBrushPt(&pb, DIB_RGB_COLORS);
            }
            if (b && nobj < 16) objs[nobj++] = b;
            dfz_rec("brush %u h%d sel %d", k, !!b, dfz_h(SelectObject(dc[d], b)) > 0);
            SetBrushOrgEx(dc[d], dfz_pick(in, 8), dfz_pick(in, 8), NULL);
            break; }
        case 8: { /* a pen */
            HPEN p;
            int style = dfz_pick(in, 7), width = dfz_pick(in, 6);
            if (dfz_u8(in) & 1) p = CreatePen(style, width, color(in));
            else
            {
                LOGBRUSH lb = { BS_SOLID, color(in), 0 };
                DWORD ps = PS_GEOMETRIC | style | (dfz_pick(in, 3) << 8) | (dfz_pick(in, 3) << 12);
                p = ExtCreatePen(ps, width + 1, &lb, 0, NULL);
            }
            if (p && nobj < 16) objs[nobj++] = p;
            dfz_rec("pen %d %d h%d", style, width, !!p);
            SelectObject(dc[d], p);
            break; }
        case 9: dfz_rec("rop2 %d", SetROP2(dc[d], 1 + dfz_pick(in, 16))); break;
        case 10: SetBkMode(dc[d], 1 + dfz_pick(in, 2)); SetBkColor(dc[d], color(in)); SetTextColor(dc[d], color(in));
            dfz_rec("bk"); break;
        case 11: r = Rectangle(dc[d], x, y, x + w, y + h); dfz_rec("rect %d", r); break;
        case 12: r = Ellipse(dc[d], x, y, x + w, y + h); dfz_rec("ellipse %d", r); break;
        case 13: r = RoundRect(dc[d], x, y, x + w, y + h, dfz_pick(in, 20), dfz_pick(in, 20)); dfz_rec("rrect %d", r); break;
        case 14: {
            POINT pt[8];
            int n = 2 + dfz_pick(in, 7);
            for (i = 0; i < n; i++) { pt[i].x = coord(in); pt[i].y = coord(in); }
            SetPolyFillMode(dc[d], 1 + dfz_pick(in, 2));
            r = (dfz_u8(in) & 1) ? Polygon(dc[d], pt, n) : Polyline(dc[d], pt, n);
            dfz_rec("poly %d %d", n, r); break; }
        case 15: MoveToEx(dc[d], x, y, NULL); r = LineTo(dc[d], w, h); dfz_rec("line %d", r); break;
        case 16: {
            COLORREF c = color(in), g;
            SetPixel(dc[d], x, y, c);
            g = GetPixel(dc[d], w, h);
            dfz_rec("pixel %lx", g); break; }
        case 17: { /* regions: fill, frame, clip */
            HRGN rg = (dfz_u8(in) & 1) ? CreateRectRgn(x, y, x + w, y + h) : CreateEllipticRgn(x, y, x + w, y + h);
            HBRUSH b = CreateSolidBrush(color(in));
            uint32_t k = dfz_pick(in, 4);
            int rr = 0;
            if (k == 0) rr = FillRgn(dc[d], rg, b);
            else if (k == 1) rr = FrameRgn(dc[d], rg, b, 1 + dfz_pick(in, 3), 1 + dfz_pick(in, 3));
            else if (k == 2) rr = SelectClipRgn(dc[d], rg);
            else rr = SelectClipRgn(dc[d], NULL);
            dfz_rec("rgn %u %d", k, rr);
            DeleteObject(b);
            DeleteObject(rg);
            break; }
        case 18: {
            UCHAR px[256];
            struct { BITMAPINFOHEADER h; RGBQUAD c[256]; } sb;
            int bpp = (dfz_u8(in) & 1) ? 8 : 24;
            memset(&sb, 0, sizeof(sb));
            sb.h.biSize = sizeof(sb.h); sb.h.biWidth = 1 + dfz_pick(in, 8); sb.h.biHeight = 1 + dfz_pick(in, 8);
            sb.h.biPlanes = 1; sb.h.biBitCount = bpp;
            dfz_bytes(in, sb.c, 64);
            dfz_bytes(in, px, sizeof(px));
            if ((dfz_u8(in) & 1))
                r = SetDIBitsToDevice(dc[d], x, y, sb.h.biWidth, sb.h.biHeight, 0, 0, 0, sb.h.biHeight, px,
                                      (BITMAPINFO *)&sb, DIB_RGB_COLORS);
            else
                r = StretchDIBits(dc[d], x, y, w, h, 0, 0, sb.h.biWidth, sb.h.biHeight, px, (BITMAPINFO *)&sb,
                                  DIB_RGB_COLORS, (dfz_u8(in) & 1) ? SRCCOPY : SRCINVERT);
            dfz_rec("setdib %d %d", bpp, r); break; }
        case 19: {
            WCHAR txt[8];
            int n = 1 + dfz_pick(in, 7);
            for (i = 0; i < n; i++) txt[i] = 0x20 + dfz_pick(in, 95);
            SelectObject(dc[d], GetStockObject((dfz_u8(in) & 1) ? DEFAULT_GUI_FONT : SYSTEM_FONT));
            r = ExtTextOutW(dc[d], x, y, (dfz_u8(in) & 1) ? ETO_OPAQUE : 0, NULL, txt, n, NULL);
            dfz_rec("text %d %d", n, r); break; }
        case 20: { /* the DC / object table: levels, wrong kinds, stale handles */
            uint32_t k = dfz_pick(in, 6);
            if (k == 0) dfz_rec("save %d", SaveDC(dc[d]));
            else if (k == 1) dfz_rec("restore %d", RestoreDC(dc[d], (int)dfz_pick(in, 5) - 2));
            else if (k == 2) dfz_rec("type %lu %lu", GetObjectType(dc[d]), GetObjectType(bm[s]));
            else if (k == 3)
            {
                HBRUSH b = CreateSolidBrush(0);
                DeleteObject(b);
                /* a stale handle: only its type and the selection's failure are compared */
                dfz_rec("stale %lu sel %d", GetObjectType(b), SelectObject(dc[d], b) != NULL);
            }
            else if (k == 4) dfz_rec("cur %lu", GetObjectType(GetCurrentObject(dc[d], 1 + dfz_pick(in, 7))));
            else dfz_rec("selwrong %d", SelectObject(dc[d], dc[s]) != NULL);
            break; }
        case 21: dfz_rec("caps %d %d", GetDeviceCaps(dc[d], BITSPIXEL), GetDeviceCaps(dc[d], NUMCOLORS)); break;
        }
    }
    GdiFlush();
    for (i = 0; i < 2; i++)
    {
        int j, chg = 0;
        for (j = 0; before[i] && j < size[i]; j++) chg += ((uint8_t *)bits[i])[j] != before[i][j];
        dfz_rec("bits%d %d chg=%d #%016llx", i, size[i], chg,
                (unsigned long long)dfz_fnv(DFZ_FNV0, bits[i], size[i]));
        SelectObject(dc[i], GetStockObject(BLACK_PEN));
        SelectObject(dc[i], GetStockObject(WHITE_BRUSH));
        SelectObject(dc[i], old[i]);
        dfz_rec("deldc %d", DeleteDC(dc[i]));
        free(before[i]);
    }
    for (i = 0; i < nobj; i++) DeleteObject(objs[i]);
out:
    for (i = 0; i < 2; i++) if (bm[i]) DeleteObject(bm[i]);
}
