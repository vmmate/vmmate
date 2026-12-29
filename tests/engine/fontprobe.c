/* Uniscribe probe on hard fonts: scripts/module-harness.py test gdi32 --probe
 * tests/engine/fontprobe.c --libs usp10,gdi32 --files ~/.vmmate/cache/shape-fonts
 * Loads the fonts from C:\probefiles (FR_PRIVATE) and prints, per font and sample, every run's
 * ScriptShape/ScriptPlace answers (glyphs, clusters, visual attributes, advances, offsets) and a
 * ScriptStringAnalyse summary (size, logical widths, Out hash), so a run on Wine's gdi32 and one
 * on vmmate's compare line for line. "hbrun" lines give the run's text, direction and script for
 * the HarfBuzz comparison (scripts/fontprobe-hb.py). The last line names the build that served. */
#include <windows.h>
#include <usp10.h>
#include <stdio.h>

static HDC dc;
static void *bits;
#define W 1024
#define H 96
#ifndef ARRAY_SIZE
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#endif

static unsigned hash(const void *p, size_t n)
{
    const unsigned char *b = p;
    unsigned h = 2166136261u;
    while (n--) h = (h ^ *b++) * 16777619u;
    return h;
}

static void words(const char *tag, const WORD *v, int n)
{
    int i;
    printf("  %s", tag);
    for (i = 0; i < n; i++) printf(" %x", v[i]);
    printf("\n");
}

static void ints(const char *tag, const int *v, int n)
{
    int i;
    printf("  %s", tag);
    for (i = 0; i < n; i++) printf(" %d", v[i]);
    printf("\n");
}

static void runs(const WCHAR *s, int len, SCRIPT_CACHE *sc)
{
    SCRIPT_ITEM items[256];
    SCRIPT_CONTROL ctl = {0};
    SCRIPT_STATE st = {0};
    int n = 0, i, k;
    HRESULT hr = ScriptItemize(s, len, 255, &ctl, &st, items, &n);
    printf("  itemize hr=%lx n=%d\n", hr, n);
    if (FAILED(hr)) return;
    for (i = 0; i < n; i++)
    {
        const WCHAR *t = s + items[i].iCharPos;
        int nc = items[i + 1].iCharPos - items[i].iCharPos, ng = 0, max = nc * 3 + 16;
        WORD glyphs[1024], clust[512];
        SCRIPT_VISATTR sva[1024];
        int adv[1024];
        GOFFSET go[1024];
        ABC abc;
        SCRIPT_ANALYSIS a = items[i].a;

        printf("  hbrun %d rtl=%d script=%d text", i, a.fRTL, a.eScript);
        for (k = 0; k < nc; k++) printf(" %04x", t[k]);
        printf("\n");
        hr = ScriptShape(dc, sc, t, nc, max, &a, glyphs, clust, sva, &ng);
        printf("  run %d shape hr=%lx ng=%d a=%04x\n", i, hr, ng, *(WORD *)&a);
        if (hr != S_OK) continue;
        words("glyphs", glyphs, ng);
        words("clust", clust, nc);
        words("sva", (WORD *)sva, ng);
        hr = ScriptPlace(dc, sc, glyphs, ng, sva, &a, adv, go, &abc);
        printf("  place hr=%lx abc=%d,%u,%d\n", hr, abc.abcA, abc.abcB, abc.abcC);
        if (hr != S_OK) continue;
        ints("adv", adv, ng);
        ints("goffset", (int *)go, ng * 2);
    }
}

static void strings(const WCHAR *s, int len)
{
    SCRIPT_STRING_ANALYSIS ssa = NULL;
    const SIZE *sz;
    int dx[512];
    HRESULT hr = ScriptStringAnalyse(dc, s, len, len * 3 / 2 + 16, -1, SSA_GLYPHS, -1, NULL, NULL, NULL,
                                     NULL, NULL, &ssa);
    printf("  ssa hr=%lx\n", hr);
    if (FAILED(hr)) return;
    sz = ScriptString_pSize(ssa);
    printf("  size %d,%d\n", sz ? sz->cx : -1, sz ? sz->cy : -1);
    hr = ScriptStringGetLogicalWidths(ssa, dx);
    printf("  slogw hr=%lx", hr);
    if (hr == S_OK) ints("", dx, len);
    else printf("\n");
    memset(bits, 0xff, W * H * 4);
    hr = ScriptStringOut(ssa, 2, 2, 0, NULL, 0, 0, FALSE);
    printf("  out hr=%lx bits=%08x\n", hr, hash(bits, W * H * 4));
    printf("  free hr=%lx\n", ScriptStringFree(&ssa));
}

struct font
{
    const WCHAR *file, *face;
    const WCHAR *samples[8];
};

static const struct font fonts[] = {
    {L"NotoSansArabic.ttf", L"Noto Sans Arabic",
     {L"\x0645\x0631\x062d\x0628\x0627 \x0628\x0627\x0644\x0639\x0627\x0644\x0645",
      L"\x0628\x0650\x0633\x0652\x0645\x0650 \x0671\x0644\x0644\x0651\x064e\x0647\x0650 \x0671\x0644\x0631\x0651\x064e\x062d\x0652\x0645\x064e\x0670\x0646\x0650",
      L"\x0644\x0627 \x0644\x0623 \x0644\x0622 \x0644\x0625 \x0640\x0644\x0627",
      L"\x0627\x0644\x0639\x0631\x0628\x064a\x0629 123 abc \x0661\x0662\x0663",
      L"\x0641\x064a \x0628\x064a\x062a \x0646\x0628\x064a \x0643\x062a\x0628"}},
    {L"Amiri-Regular.ttf", L"Amiri",
     {L"\x0645\x0631\x062d\x0628\x0627 \x0628\x0627\x0644\x0639\x0627\x0644\x0645",
      L"\x0628\x0650\x0633\x0652\x0645\x0650 \x0671\x0644\x0644\x0651\x064e\x0647\x0650 \x0671\x0644\x0631\x0651\x064e\x062d\x0652\x0645\x064e\x0670\x0646\x0650",
      L"\x0644\x0627 \x0644\x0645\x062d \x0645\x062d\x0645\x062f \x0628\x062d\x062c",
      L"\x0641\x064a \x0628\x064a\x062a \x0646\x0628\x064a \x0643\x062a\x0628"}},
    {L"NotoNastaliqUrdu.ttf", L"Noto Nastaliq Urdu",
     {L"\x0627\x0631\x062f\x0648 \x0627\x06cc\x06a9 \x0632\x0628\x0627\x0646 \x06c1\x06d2",
      L"\x067e\x0627\x06a9\x0633\x062a\x0627\x0646 \x0632\x0646\x062f\x06c1 \x0628\x0627\x062f",
      L"\x0646\x0633\x062a\x0639\x0644\x06cc\x0642 \x0628\x06c1\x062a \x062e\x0648\x0628\x0635\x0648\x0631\x062a \x06c1\x06d2",
      L"\x0628\x0628\x0628\x0628\x0628\x0628 \x0633\x0645\x062c\x06be"}},
    {L"NotoSerifHebrew.ttf", L"Noto Serif Hebrew",
     {L"\x05d1\x05bc\x05b0\x05e8\x05b5\x05d0\x05e9\x05c1\x05b4\x05d9\x05ea \x05d1\x05bc\x05b8\x05e8\x05b8\x05d0 \x05d0\x05b1\x05dc\x05b9\x05d4\x05b4\x05d9\x05dd",
      L"\x05e9\x05c1\x05b8\x05dc\x05d5\x05b9\x05dd \x05e2\x05d5\x05b9\x05dc\x05b8\x05dd",
      L"\x05e9\x05dc\x05d5\x05dd 123 abc \x05e2\x05d5\x05dc\x05dd",
      L"\x05d9\x05b0\x05d4\x05d5\x05b8\x05d4 \x05d5\x05bc\x05b0 \x05d4\x05b7\x05e9\x05bc\x05b8\x05de\x05b7\x05d9\x05b4\x05dd"}},
    {L"NotoSansDevanagari.ttf", L"Noto Sans Devanagari",
     {L"\x0928\x092e\x0938\x094d\x0924\x0947 \x0926\x0941\x0928\x093f\x092f\x093e",
      L"\x0915\x094d\x0937\x0924\x094d\x0930\x093f\x092f \x0939\x093f\x0928\x094d\x0926\x0940",
      L"\x0930\x094d\x0915 \x0915\x0930\x094d\x092e \x0936\x094d\x0930\x0940"}},
    {L"NotoSansThai.ttf", L"Noto Sans Thai",
     {L"\x0e2a\x0e27\x0e31\x0e2a\x0e14\x0e35\x0e04\x0e23\x0e31\x0e1a",
      L"\x0e19\x0e49\x0e33 \x0e17\x0e35\x0e48 \x0e1c\x0e39\x0e49\x0e43\x0e2b\x0e0d\x0e48",
      L"\x0e17\x0e33 \x0e01\x0e33 \x0e1b\x0e49\x0e33 \x0e1d\x0e35\x0e48 \x0e2c\x0e38",
      L"\x0e20\x0e32\x0e29\x0e32\x0e44\x0e17\x0e22 123"}},
    {L"NotoSansMyanmar.ttf", L"Noto Sans Myanmar",
     {L"\x1019\x103c\x1014\x103a\x1019\x102c\x1018\x102c\x101e\x102c",
      L"\x1000\x103b\x1031\x102c\x1004\x103a\x1038 \x101e\x1030"}},
    {L"Padauk-Regular.ttf", L"Padauk",
     {L"\x1019\x103c\x1014\x103a\x1019\x102c\x1018\x102c\x101e\x102c",
      L"\x1000\x103b\x1031\x102c\x1004\x103a\x1038 \x101e\x1030"}},
    {L"NotoSansKhmer.ttf", L"Noto Sans Khmer",
     {L"\x1797\x17b6\x179f\x17b6\x1781\x17d2\x1798\x17c2\x179a",
      L"\x179f\x17bd\x179f\x17d2\x178f\x17b8 \x1780\x17d2\x179a\x17bb\x1798"}},
    {L"NotoSansCJKsc-Regular.otf", L"Noto Sans CJK SC",
     {L"\x4e2d\x6587\x6d4b\x8bd5 \x65e5\x672c\x8a9e \xd55c\xad6d\xc5b4",
      L"\x300c\x4f60\x597d\x300d\x3001\x4e16\x754c\x3002\xff01\xff1f",
      L"fi fl office 0123 \x00e9 e\x0301",
      L"\x9f98\x9750\x9f49 \x2e80 \x3400\xd840\xdc00"}},
    {L"NotoColorEmoji.ttf", L"Noto Color Emoji",
     {L"\xd83d\xde00\xd83d\xdc4d\xd83c\xdffd",
      L"\xd83d\xdc68\x200d\xd83d\xdc69\x200d\xd83d\xdc67\x200d\xd83d\xdc66",
      L"\xd83c\xdff3\xfe0f\x200d\xd83c\xdf08 \xd83c\xddfa\xd83c\xdde6",
      L"\x263a\xfe0e\x263a\xfe0f #\xfe0f\x20e3 \x2764\xfe0f"}},
    /* scripts/text-bomb-font.py: ~266k lookup applications per 'a' (finite): one 'a' fits the
     * grown retry, eight do not and decline to Wine (VMMATE_TEXT_TRACE shows both) */
    {L"WX1FBomb.ttf", L"WX1F Bomb", {L"a", L"aaaaaaaa", L"ab aaaaaaaaaaaa c"}},
};

int main(void)
{
    fprintf(stderr, "pid=%lu\n", (unsigned long)GetCurrentProcessId()); /* module-harness: this process's counters */
    BITMAPINFO bi = {{sizeof(BITMAPINFOHEADER), W, -H, 1, 32, BI_RGB}};
    WCHAR face[64], path[MAX_PATH];
    int f, i, h;

    dc = CreateCompatibleDC(NULL);
    SelectObject(dc, CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &bits, NULL, 0));
    for (f = 0; f < (int)ARRAY_SIZE(fonts); f++)
    {
        swprintf(path, MAX_PATH, L"C:\\probefiles\\%ls", fonts[f].file);
        printf("load %ls %d\n", fonts[f].file, AddFontResourceExW(path, FR_PRIVATE, 0));
    }
    for (f = 0; f < (int)ARRAY_SIZE(fonts); f++)
        for (h = -32; h >= -32; h -= 11)
        {
            HFONT font = CreateFontW(h, 0, 0, 0, FW_NORMAL, 0, 0, 0, DEFAULT_CHARSET, 0, 0, 0, 0, fonts[f].face);
            HFONT old = SelectObject(dc, font);
            SCRIPT_CACHE sc = NULL;
            GetTextFaceW(dc, 64, face);
            printf("font %ls %d -> %ls\n", fonts[f].face, h, face);
            for (i = 0; i < (int)ARRAY_SIZE(fonts[f].samples) && fonts[f].samples[i]; i++)
            {
                int len = lstrlenW(fonts[f].samples[i]);
                printf(" sample %d\n", i);
                runs(fonts[f].samples[i], len, &sc);
                strings(fonts[f].samples[i], len);
            }
            printf(" freecache hr=%lx\n", ScriptFreeCache(&sc));
            SelectObject(dc, old);
            DeleteObject(font);
        }
    printf("impl=%s\n", GetModuleHandleW(L"vmmate_gdi32_arm64.dll") ? "arm64"
                        : GetModuleHandleW(L"vmmate_gdi32_ec.dll")  ? "ec"
                        : GetModuleHandleW(L"vmmate_gdi32_x86.dll") ? "x86" : "wine");
    return 0;
}
