/* gditext.exe <out file>: what GDI gives the faces Windows programs ask for by name:
 * per requested face and height, the face GDI picked
 * (GetTextFaceW), its text metrics and the extent of a sample string, plus a checksum of the
 * picked font's 'head' table (which file answered). scripts/gdi-text-ab.py runs it in an
 * environment without and with vmmate's font set: faces the Mac has (Arial, Tahoma, ...) must
 * give identical lines; only faces the Mac lacks (Calibri, Segoe UI, ...) may change. */
#include <windows.h>
#include <stdio.h>

static const WCHAR *faces[] = {
    L"MS Shell Dlg", L"MS Shell Dlg 2", L"Tahoma", L"Arial", L"Times New Roman", L"Courier New",
    L"Verdana", L"Georgia", L"Microsoft Sans Serif", L"Helvetica", L"System", L"Symbol", L"Marlett",
    L"Wingdings", L"Webdings", L"Segoe UI", L"Calibri", L"Cambria", L"Consolas", L"Lucida Console",
    L"Liberation Sans", L"Selawik", L"NoSuchFace",
};
static const int heights[] = { -12, -16, 24 };

int main(int argc, char **argv)
{
    static const WCHAR sample[] = L"The quick brown fox jumps 0123456789";
    FILE *out = fopen(argc > 1 ? argv[1] : "gditext.txt", "w");
    HDC dc = CreateCompatibleDC(NULL);
    unsigned i, j;
    if (!out || !dc) return 2;
    for (i = 0; i < sizeof(faces) / sizeof(faces[0]); i++)
        for (j = 0; j < sizeof(heights) / sizeof(heights[0]); j++)
        {
            LOGFONTW lf = { 0 };
            HFONT font, old;
            TEXTMETRICW tm;
            WCHAR got[LF_FACESIZE] = { 0 };
            SIZE sz = { 0 };
            DWORD sum = 0, n, k;
            BYTE head[64];
            lf.lfHeight = heights[j];
            lf.lfCharSet = DEFAULT_CHARSET;
            lstrcpynW(lf.lfFaceName, faces[i], LF_FACESIZE);
            font = CreateFontIndirectW(&lf);
            old = SelectObject(dc, font);
            GetTextFaceW(dc, LF_FACESIZE, got);
            GetTextMetricsW(dc, &tm);
            GetTextExtentPoint32W(dc, sample, lstrlenW(sample), &sz);
            n = GetFontData(dc, 0x64616568 /* 'head' */, 0, head, sizeof(head));
            if (n != GDI_ERROR)
                for (k = 0; k < n; k++) sum = sum * 31 + head[k];
            fprintf(out, "%ls %d -> %ls h=%ld asc=%ld avg=%ld max=%ld w=%ld ext=%ldx%ld head=%08lx\n",
                    faces[i], heights[j], got, tm.tmHeight, tm.tmAscent, tm.tmAveCharWidth,
                    tm.tmMaxCharWidth, tm.tmWeight, sz.cx, sz.cy, (unsigned long)sum);
            SelectObject(dc, old);
            DeleteObject(font);
        }
    fclose(out);
    DeleteDC(dc);
    return 0;
}
