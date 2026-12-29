/* Uniscribe probe (scripts/module-harness.py test gdi32 --probe tests/engine/textprobe.c):
 * Uniscribe's answers for a set of strings in a set of fonts, printed as text, so a run on Wine's
 * gdi32 and runs on vmmate's (default, kill switches, verify mode) compare line for line.
 * Covers what apps and the edit controls call: ScriptItemize/Shape/Place/Break/GetCMap/CPtoX/XtoCP/
 * GetLogicalWidths/TextOut, the font properties, and ScriptStringAnalyse with the edit controls'
 * flags (+ Out into a DIB, hashed). Built for aarch64, x86-64 (ARM64EC on a native engine) and
 * i386. The last line names the Rust build that served, or "impl=wine". */
#include <windows.h>
#include <usp10.h>
#include <stdio.h>
#include <string.h>

static HDC dc;
static HBITMAP bmp;
static void *bits;
#define W 640
#ifndef ARRAY_SIZE
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#endif
#define H 64

static unsigned hash(const void *p, size_t n)
{
    const unsigned char *b = p;
    unsigned h = 2166136261u;
    while (n--) h = (h ^ *b++) * 16777619u;
    return h;
}

static void clear(void)
{
    memset(bits, 0xff, W * H * 4);
}

static void line_ints(const char *tag, const int *v, int n)
{
    int i;
    printf("  %s", tag);
    for (i = 0; i < n; i++) printf(" %d", v[i]);
    printf("\n");
}

static void line_words(const char *tag, const WORD *v, int n)
{
    int i;
    printf("  %s", tag);
    for (i = 0; i < n; i++) printf(" %x", v[i]);
    printf("\n");
}

static void runs(const WCHAR *s, int len, SCRIPT_CACHE *sc)
{
    SCRIPT_ITEM items[256];
    SCRIPT_CONTROL ctl = {0};
    SCRIPT_STATE st = {0};
    OPENTYPE_TAG tags[256];
    int n = 0, i, k;
    HRESULT hr = ScriptItemize(s, len, 255, &ctl, &st, items, &n);
    printf("  itemize hr=%lx n=%d\n", hr, n);
    if (FAILED(hr)) return;
    for (i = 0; i <= n; i++)
        printf("   item %d pos=%d a=%04x s=%04x\n", i, items[i].iCharPos, *(WORD *)&items[i].a, *(WORD *)&items[i].a.s);
    hr = ScriptItemizeOpenType(s, len, 255, &ctl, &st, items, tags, &n);
    printf("  itemizeot hr=%lx n=%d", hr, n);
    for (i = 0; i < n && SUCCEEDED(hr); i++) printf(" %08x", tags[i]);
    printf("\n");
    for (i = 0; i < n; i++)
    {
        const WCHAR *t = s + items[i].iCharPos;
        int nc = items[i + 1].iCharPos - items[i].iCharPos, ng = 0, max = nc * 3 / 2 + 16, x, tr;
        WORD glyphs[512], clust[512], cmap[512];
        SCRIPT_VISATTR sva[512];
        int adv[512], widths[512];
        GOFFSET go[512];
        ABC abc;
        SCRIPT_LOGATTR la[512];
        SCRIPT_ANALYSIS a = items[i].a;

        hr = ScriptShape(dc, sc, t, nc, max, &a, glyphs, clust, sva, &ng);
        printf("  run %d shape hr=%lx ng=%d a=%04x\n", i, hr, ng, *(WORD *)&a);
        if (hr == S_OK)
        {
            line_words("glyphs", glyphs, ng);
            line_words("clust", clust, nc);
            line_words("sva", (WORD *)sva, ng);
            hr = ScriptPlace(dc, sc, glyphs, ng, sva, &a, adv, go, &abc);
            printf("  place hr=%lx abc=%d,%u,%d\n", hr, abc.abcA, abc.abcB, abc.abcC);
            if (hr == S_OK)
            {
                line_ints("adv", adv, ng);
                line_ints("goffset", (int *)go, ng * 2);
                ScriptGetLogicalWidths(&a, nc, ng, adv, clust, sva, widths);
                line_ints("logw", widths, nc);
                printf("  cptox");
                for (k = 0; k <= nc; k++)
                {
                    ScriptCPtoX(k, FALSE, nc, ng, clust, sva, adv, &a, &x);
                    printf(" %d", x);
                    ScriptCPtoX(k, TRUE, nc, ng, clust, sva, adv, &a, &x);
                    printf("/%d", x);
                }
                printf("\n  xtocp");
                for (x = -2; x < abc.abcA + (int)abc.abcB + abc.abcC + 4; x += 3)
                {
                    int cp;
                    ScriptXtoCP(x, nc, ng, clust, sva, adv, &a, &cp, &tr);
                    printf(" %d:%d", cp, tr);
                }
                printf("\n");
                clear();
                hr = ScriptTextOut(dc, sc, 2, 2, 0, NULL, &a, NULL, 0, glyphs, ng, adv, NULL, go);
                printf("  textout hr=%lx bits=%08x\n", hr, hash(bits, W * H * 4));
            }
        }
        hr = ScriptBreak(t, nc, &items[i].a, la);
        printf("  break hr=%lx", hr);
        for (k = 0; k < nc && hr == S_OK; k++) printf(" %x", *(BYTE *)&la[k]);
        printf("\n");
        hr = ScriptGetCMap(dc, sc, t, nc, 0, cmap);
        printf("  cmap hr=%lx", hr);
        for (k = 0; k < nc; k++) printf(" %x", cmap[k]);
        printf("\n");
    }
}

static void strings(const WCHAR *s, int len, DWORD flags)
{
    SCRIPT_STRING_ANALYSIS ssa = NULL;
    SCRIPT_TABDEF tab = {0};
    int stops[1] = {4};
    const SIZE *sz;
    const int *oc;
    const SCRIPT_LOGATTR *la;
    int dx[512], k, x, cp, tr;
    UINT order[1024];
    RECT rc = {0, 0, W, H};
    HRESULT hr;

    tab.cTabStops = 1;
    tab.pTabStops = stops;
    hr = ScriptStringAnalyse(dc, s, len, len * 3 / 2 + 16, -1, flags, -1, NULL, NULL, NULL, &tab, NULL, &ssa);
    printf("  ssa %x hr=%lx\n", flags, hr);
    if (FAILED(hr)) return;
    sz = ScriptString_pSize(ssa);
    oc = ScriptString_pcOutChars(ssa);
    la = ScriptString_pLogAttr(ssa);
    printf("  size %d,%d out %d\n", sz ? sz->cx : -1, sz ? sz->cy : -1, oc ? *oc : -1);
    if (la)
    {
        printf("  logattr");
        for (k = 0; k < len; k++) printf(" %x", *(BYTE *)&la[k]);
        printf("\n");
    }
    hr = ScriptStringGetLogicalWidths(ssa, dx);
    printf("  slogw hr=%lx", hr);
    for (k = 0; k < len && hr == S_OK; k++) printf(" %d", dx[k]);
    printf("\n  scptox");
    for (k = -1; k <= len; k++)
    {
        x = -7;
        hr = ScriptStringCPtoX(ssa, k, FALSE, &x);
        printf(" %lx:%d", hr, x);
        x = -7;
        hr = ScriptStringCPtoX(ssa, k, TRUE, &x);
        printf("/%lx:%d", hr, x);
    }
    printf("\n  sxtocp");
    for (x = -3; sz && x < sz->cx + 5; x += 2)
    {
        hr = ScriptStringXtoCP(ssa, x, &cp, &tr);
        printf(" %d:%d", cp, tr);
    }
    printf("\n");
    hr = ScriptStringGetOrder(ssa, order);
    printf("  order hr=%lx valid=%lx\n", hr, ScriptStringValidate(ssa));
    clear();
    hr = ScriptStringOut(ssa, 1, 1, 0, NULL, 0, 0, FALSE);
    printf("  out hr=%lx bits=%08x\n", hr, hash(bits, W * H * 4));
    clear();
    /* a rectangle: with NULL, Wine's SS_ItemOut fills with an uninitialised RECT (run-dependent bits) */
    hr = ScriptStringOut(ssa, 1, 1, ETO_OPAQUE, &rc, 1, len > 2 ? len - 1 : 1, FALSE);
    printf("  outsel hr=%lx bits=%08x\n", hr, hash(bits, W * H * 4));
    printf("  free hr=%lx\n", ScriptStringFree(&ssa));
}

/* An edit control's keystrokes on a long line (typed at the end, inserted, deleted,
 * replaced), each a fresh ScriptStringAnalyse as the edit control makes; compact answers */
static void edits(DWORD flags)
{
    static const WCHAR typed[] = L"The quick brown fox jumps over the lazy dog 0123456789 AVATAR To\tWa fi ";
    WCHAR line[600];
    int dx[600], len = 0, step, k, x, n = lstrlenW(typed);
    unsigned acc;

    for (k = 0; k < 130; k++) line[len++] = typed[k % n];
    for (step = 0; step < 48; step++)
    {
        SCRIPT_STRING_ANALYSIS ssa = NULL;
        SCRIPT_TABDEF tab = {0};
        int stops[1] = {4};
        const SIZE *sz;
        HRESULT hr;

        switch (step % 6)
        {
        case 0: case 1: case 2: line[len] = typed[(len * 7) % n]; len++; break;
        case 3: memmove(line + 41, line + 40, (len - 40) * sizeof(WCHAR)); line[40] = typed[step % n]; len++; break;
        case 4: memmove(line + 70, line + 72, (len - 72) * sizeof(WCHAR)); len -= 2; break;
        default: line[len / 2] = typed[(step * 3) % n]; break;
        }
        tab.cTabStops = 1;
        tab.pTabStops = stops;
        hr = ScriptStringAnalyse(dc, line, len, len * 3 / 2 + 16, -1, flags, -1, NULL, NULL, NULL,
                                 (flags & SSA_TAB) ? &tab : NULL, NULL, &ssa);
        if (FAILED(hr)) { printf("  edit %d hr=%lx\n", step, hr); continue; }
        sz = ScriptString_pSize(ssa);
        acc = 0;
        if (ScriptStringGetLogicalWidths(ssa, dx) == S_OK) acc = hash(dx, len * sizeof(int));
        for (k = 0; k <= len; k++)
        {
            x = -7;
            ScriptStringCPtoX(ssa, k, FALSE, &x);
            acc = acc * 31 + x;
            ScriptStringCPtoX(ssa, k, TRUE, &x);
            acc = acc * 31 + x;
        }
        for (x = -3; sz && x < sz->cx + 5; x += 7)
        {
            int cp = 0, tr = 0;
            ScriptStringXtoCP(ssa, x, &cp, &tr);
            acc = acc * 31 + cp * 2 + tr;
        }
        clear();
        ScriptStringOut(ssa, 1, 1, 0, NULL, 0, 0, FALSE);
        printf("  edit %x %d len %d size %d answers %08x bits %08x\n", flags, step, len, sz ? sz->cx : -1, acc,
               hash(bits, W * H * 4));
        ScriptStringFree(&ssa);
    }
}

static const WCHAR *samples[] = {
    L"Hello, World!",
    L"The quick brown fox jumps over the lazy dog 0123456789",
    L"AV To Wa Yo fi fl ffi ffl LT",
    L"a\tb\tc\ttab",
    L"\x041f\x0440\x0438\x0432\x0435\x0442 \x043c\x0438\x0440",
    L"\x0393\x03b5\x03b9\x03ac \x03c3\x03bf\x03c5",
    L"\x4e2d\x6587\x6d4b\x8bd5 \x65e5\x672c\x8a9e \xd55c\xad6d\xc5b4",
    L"\x00e9 \x00e8 \x00ea \x00e7 \x00f1 \x00fc e\x0301 a\x0308",
    L"\xd835\xdc00\xd835\xdc01 x",
    L"\x0645\x0631\x062d\x0628\x0627 \x0628\x0627\x0644\x0639\x0627\x0644\x0645",
    L"\x05e9\x05dc\x05d5\x05dd \x05e2\x05d5\x05dc\x05dd 123",
    L"abc \x05e9\x05dc\x05d5\x05dd 123 def",
    L"\x0928\x092e\x0938\x094d\x0924\x0947",
    L"\x0e2a\x0e27\x0e31\x0e2a\x0e14\x0e35",
    L"a\x200b" L"b\x200d" L"c\x200c" L"d",
    L"line1\r\nline2",
    L" ",
    L"1234.56 -7,8 $9 10%",
    L"#$&',;<>?@\\^_`{|}~",
    L"C:\\Program Files\\7-Zip\\7zFM.exe",
};

static const WCHAR *fonts[] = {L"Tahoma", L"MS Shell Dlg", L"Arial", L"Times New Roman", L"Courier New",
                               L"Microsoft Sans Serif", L"Segoe UI", L"Symbol"};

int main(void)
{
    fprintf(stderr, "pid=%lu\n", (unsigned long)GetCurrentProcessId()); /* module-harness: this process's counters */
    BITMAPINFO bi = {{sizeof(BITMAPINFOHEADER), W, -H, 1, 32, BI_RGB}};
    const SCRIPT_PROPERTIES **props;
    int nprops = 0, f, i, h;
    WCHAR face[64];

    dc = CreateCompatibleDC(NULL);
    bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &bits, NULL, 0);
    SelectObject(dc, bmp);
    ScriptGetProperties(&props, &nprops);
    printf("props %d", nprops);
    for (i = 0; i < nprops; i++) printf(" %08x%08x", ((DWORD *)props[i])[0], ((DWORD *)props[i])[1]);
    printf("\n");
    for (i = 0; i < (int)ARRAY_SIZE(samples); i++)
        printf("complex %d: %lx %lx %lx\n", i, ScriptIsComplex(samples[i], lstrlenW(samples[i]), SIC_COMPLEX),
               ScriptIsComplex(samples[i], lstrlenW(samples[i]), SIC_ASCIIDIGIT),
               ScriptIsComplex(samples[i], lstrlenW(samples[i]), SIC_NEUTRAL));
    for (f = 0; f < (int)ARRAY_SIZE(fonts); f++)
        for (h = -13; h >= -24; h -= 11)
        {
            HFONT font = CreateFontW(h, 0, 0, 0, FW_NORMAL, 0, 0, 0, DEFAULT_CHARSET, 0, 0, 0, 0, fonts[f]);
            HFONT old = SelectObject(dc, font);
            SCRIPT_CACHE sc = NULL;
            SCRIPT_FONTPROPERTIES fp = {sizeof(fp)};
            LONG height = 0;
            ABC abc;
            HRESULT hr;

            GetTextFaceW(dc, 64, face);
            printf("font %ls %d -> %ls\n", fonts[f], h, face);
            hr = ScriptGetFontProperties(dc, &sc, &fp);
            printf(" fontprops hr=%lx %x %x %x %x %d\n", hr, fp.wgBlank, fp.wgDefault, fp.wgInvalid, fp.wgKashida, fp.iKashidaWidth);
            hr = ScriptCacheGetHeight(dc, &sc, &height);
            printf(" height hr=%lx %ld\n", hr, height);
            hr = ScriptGetGlyphABCWidth(dc, &sc, 3, &abc);
            printf(" abc3 hr=%lx %d,%u,%d\n", hr, abc.abcA, abc.abcB, abc.abcC);
            for (i = 0; i < (int)ARRAY_SIZE(samples); i++)
            {
                int len = lstrlenW(samples[i]);
                printf(" sample %d\n", i);
                runs(samples[i], len, &sc);
                strings(samples[i], len, SSA_LINK | SSA_FALLBACK | SSA_GLYPHS | SSA_TAB);
                strings(samples[i], len, SSA_GLYPHS | SSA_BREAK);
                if (i < 2) strings(samples[i], len, SSA_GLYPHS | SSA_PASSWORD);
            }
            if (f < 3)
            {
                edits(SSA_LINK | SSA_FALLBACK | SSA_GLYPHS);
                edits(SSA_LINK | SSA_FALLBACK | SSA_GLYPHS | SSA_TAB);
            }
            printf(" freecache hr=%lx %p\n", ScriptFreeCache(&sc), sc);
            SelectObject(dc, old);
            DeleteObject(font);
        }
    printf("impl=%s\n", GetModuleHandleW(L"vmmate_gdi32_arm64.dll") ? "arm64"
                        : GetModuleHandleW(L"vmmate_gdi32_ec.dll")  ? "ec"
                        : GetModuleHandleW(L"vmmate_gdi32_x86.dll") ? "x86" : "wine");
    return 0;
}
