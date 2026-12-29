/* theme.exe <out file>: what an app reads from the active visual style, one value per line:
 * IsThemeActive, the theme name, for common control classes every part/state's colors, sizes,
 * margins, enums, booleans and image file names, the theme's system colors/sizes/fonts/bools,
 * and the system colors and non-client metrics uxtheme applied. Engine patch 0028 (uxtheme
 * reads the metrics only when it uses them and parses the theme on first use)
 * must not change a byte of it: the probe compares it with the engine's Wine behaviour. */
#include <windows.h>
#include <uxtheme.h>
#include <vssym32.h>
#include <stdio.h>

static FILE *out;

static void wstr(const WCHAR *s)
{
    for (; *s; s++) fprintf(out, *s < 128 && *s >= 32 ? "%c" : "\\u%04x", *s);
}

int main(int argc, char **argv)
{
    static const WCHAR *classes[] = { L"BUTTON", L"EDIT", L"SCROLLBAR", L"WINDOW", L"TOOLBAR", L"TAB", L"PROGRESS",
        L"LISTVIEW", L"HEADER", L"MENU", L"TREEVIEW", L"REBAR", L"STATUS", L"COMBOBOX", L"TOOLTIP", L"TRACKBAR",
        L"SPIN", L"EXPLORERBAR", L"STARTPANEL", L"TASKBAND", L"DATEPICKER", L"NoSuchClass" };
    static const int colors[] = { TMT_FILLCOLOR, TMT_TEXTCOLOR, TMT_BORDERCOLOR, TMT_EDGELIGHTCOLOR, TMT_EDGESHADOWCOLOR,
        TMT_GLOWCOLOR, TMT_ACCENTCOLORHINT, TMT_FILLCOLORHINT };
    static const int ints[] = { TMT_BORDERSIZE, TMT_IMAGECOUNT, TMT_ALPHATHRESHOLD, TMT_WIDTH, TMT_HEIGHT,
        TMT_TRUESIZESTRETCHMARK, TMT_PROGRESSCHUNKSIZE, TMT_PROGRESSSPACESIZE };
    static const int enums[] = { TMT_BGTYPE, TMT_BORDERTYPE, TMT_FILLTYPE, TMT_SIZINGTYPE, TMT_HALIGN, TMT_VALIGN,
        TMT_IMAGESELECTTYPE, TMT_GLYPHTYPE };
    static const int bools[] = { TMT_TRANSPARENT, TMT_BORDERONLY, TMT_UNIFORMSIZING, TMT_INTEGRALSIZING,
        TMT_SOURCEGROW, TMT_SOURCESHRINK };
    NONCLIENTMETRICSW ncm = { sizeof(ncm) };
    WCHAR name[MAX_PATH], color[MAX_PATH], size[MAX_PATH], file[MAX_PATH];
    HDC dc = GetDC(NULL);
    unsigned int c, p, s, i;

    if (argc < 2 || !(out = fopen(argv[1], "w"))) return 2;
    fprintf(out, "active %d app %d\n", IsThemeActive(), IsAppThemed());
    if (GetCurrentThemeName(name, MAX_PATH, color, MAX_PATH, size, MAX_PATH) == S_OK)
    {
        fprintf(out, "theme "); wstr(name); fprintf(out, " | "); wstr(color); fprintf(out, " | "); wstr(size); fprintf(out, "\n");
    }
    for (c = 0; c < ARRAYSIZE(classes); c++)
    {
        HTHEME th = OpenThemeData(NULL, classes[c]);
        fprintf(out, "class "); wstr(classes[c]); fprintf(out, " %s\n", th ? "open" : "none");
        if (!th) continue;
        for (p = 0; p <= 12; p++)
            for (s = 0; s <= 8; s++)
            {
                COLORREF col; int v; BOOL b; MARGINS m; SIZE sz;
                if (!IsThemePartDefined(th, p, s) && s) continue;
                fprintf(out, " %u.%u defined %d", p, s, IsThemePartDefined(th, p, s));
                for (i = 0; i < ARRAYSIZE(colors); i++)
                    if (GetThemeColor(th, p, s, colors[i], &col) == S_OK) fprintf(out, " c%d=%06lx", colors[i], col);
                for (i = 0; i < ARRAYSIZE(ints); i++)
                    if (GetThemeInt(th, p, s, ints[i], &v) == S_OK) fprintf(out, " i%d=%d", ints[i], v);
                for (i = 0; i < ARRAYSIZE(enums); i++)
                    if (GetThemeEnumValue(th, p, s, enums[i], &v) == S_OK) fprintf(out, " e%d=%d", enums[i], v);
                for (i = 0; i < ARRAYSIZE(bools); i++)
                    if (GetThemeBool(th, p, s, bools[i], &b) == S_OK) fprintf(out, " b%d=%d", bools[i], b);
                if (GetThemeMargins(th, NULL, p, s, TMT_SIZINGMARGINS, NULL, &m) == S_OK)
                    fprintf(out, " m=%d,%d,%d,%d", m.cxLeftWidth, m.cxRightWidth, m.cyTopHeight, m.cyBottomHeight);
                if (GetThemePartSize(th, dc, p, s, NULL, TS_TRUE, &sz) == S_OK) fprintf(out, " size=%ldx%ld", sz.cx, sz.cy);
                if (GetThemeFilename(th, p, s, TMT_IMAGEFILE, file, MAX_PATH) == S_OK) { fprintf(out, " img="); wstr(file); }
                fprintf(out, "\n");
            }
        if (c == 3)  /* WINDOW: the theme's system values */
        {
            LOGFONTW lf;
            for (i = 0; i <= COLOR_MENUBAR; i++) fprintf(out, " syscolor%u=%06lx", i, GetThemeSysColor(th, i));
            fprintf(out, "\n");
            for (i = TMT_FIRSTFONT; i <= TMT_LASTFONT; i++)
                if (GetThemeSysFont(th, i, &lf) == S_OK) { fprintf(out, " font%u=%ld,%ld ", i, lf.lfHeight, lf.lfWeight); wstr(lf.lfFaceName); }
            fprintf(out, "\n");
            for (i = 0; i <= 10; i++) fprintf(out, " sysize%u=%d", i, GetThemeSysSize(th, i));
            fprintf(out, " flatmenus=%d\n", GetThemeSysBool(th, TMT_FLATMENUS));
        }
        CloseThemeData(th);
    }
    for (i = 0; i <= COLOR_MENUBAR; i++) fprintf(out, "GetSysColor%u=%06lx\n", i, GetSysColor(i));
    if (SystemParametersInfoW(SPI_GETNONCLIENTMETRICS, sizeof(ncm), &ncm, 0))
    {
        fprintf(out, "ncm border %d scroll %d,%d caption %d,%d menu %d,%d ", ncm.iBorderWidth, ncm.iScrollWidth,
                ncm.iScrollHeight, ncm.iCaptionWidth, ncm.iCaptionHeight, ncm.iMenuWidth, ncm.iMenuHeight);
        wstr(ncm.lfCaptionFont.lfFaceName); fprintf(out, " %ld ", ncm.lfCaptionFont.lfHeight);
        wstr(ncm.lfMenuFont.lfFaceName); fprintf(out, " %ld ", ncm.lfMenuFont.lfHeight);
        wstr(ncm.lfMessageFont.lfFaceName); fprintf(out, " %ld\n", ncm.lfMessageFont.lfHeight);
    }
    ReleaseDC(NULL, dc);
    fclose(out);
    return 0;
}
