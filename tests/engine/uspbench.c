/* Uniscribe micro-bench: the edit controls' per-keystroke work (ScriptStringAnalyse with
 * SSA_LINK|SSA_FALLBACK|SSA_GLYPHS|SSA_TAB, a caret ScriptStringCPtoX, ScriptStringFree) and a
 * shaping loop on a kept cache (ScriptItemize + ScriptShape + ScriptPlace), in us per call.
 * Run with Wine's gdi32 and with vmmate's (VMMATE_GDI32_WINE=* routes every call to Wine). */
#include <windows.h>
#include <usp10.h>
#include <stdio.h>
#include <stdlib.h>

static double now(void)
{
    LARGE_INTEGER c, f;
    QueryPerformanceCounter(&c);
    QueryPerformanceFrequency(&f);
    return (double)c.QuadPart * 1e6 / (double)f.QuadPart;
}

int main(int argc, char **argv)
{
    fprintf(stderr, "pid=%lu\n", (unsigned long)GetCurrentProcessId()); /* module-harness: this process's counters */
    static const WCHAR *texts[] = {L"The quick brown fox jumps over the lazy dog, 0123456789 AV To Wa",
                                   L"C:\\Program Files\\7-Zip\\7zFM.exe",
                                   L"\x041f\x0440\x0438\x0432\x0435\x0442 \x043c\x0438\x0440 \x0393\x03b5\x03b9\x03ac"};
    HDC dc = CreateCompatibleDC(NULL);
    HFONT font = CreateFontW(-13, 0, 0, 0, FW_NORMAL, 0, 0, 0, DEFAULT_CHARSET, 0, 0, 0, 0, L"Tahoma");
    SCRIPT_TABDEF tab = {0};
    int t, i, n = argc > 1 ? atoi(argv[1]) : 2000, x;
    static WCHAR long_text[1001];
    for (i = 0; i < 1000; i++) long_text[i] = (i % 7 == 6) ? L' ' : (WCHAR)(L'a' + i % 26);
    SelectObject(dc, font);
    for (t = 0; t < 4; t++)
    {
        const WCHAR *s = t < 3 ? texts[t] : long_text; /* text 3: a 1000-character line (WX-1i) */
        int len = lstrlenW(s);
        double t0 = now(), t1;
        SCRIPT_CACHE sc = NULL;
        for (i = 0; i < n; i++)
        {
            SCRIPT_STRING_ANALYSIS ssa;
            ScriptStringAnalyse(dc, s, len, len * 3 / 2 + 16, -1, SSA_LINK | SSA_FALLBACK | SSA_GLYPHS | SSA_TAB, -1,
                                NULL, NULL, NULL, &tab, NULL, &ssa);
            ScriptStringCPtoX(ssa, len / 2, FALSE, &x);
            ScriptStringFree(&ssa);
        }
        t1 = now();
        printf("text %d: string analyse+cptox+free %.2f us\n", t, (t1 - t0) / n);
        /* An edit control's paint of the line (Wine's edit.c asks a caret position for
         * every character, both edges, on each repaint) */
        t0 = now();
        for (i = 0; i < n / 10 + 1; i++)
        {
            SCRIPT_STRING_ANALYSIS ssa;
            int c;
            ScriptStringAnalyse(dc, s, len, len * 3 / 2 + 16, -1, SSA_LINK | SSA_FALLBACK | SSA_GLYPHS | SSA_TAB, -1,
                                NULL, NULL, NULL, &tab, NULL, &ssa);
            for (c = 0; c < len; c++)
            {
                ScriptStringCPtoX(ssa, c, FALSE, &x);
                ScriptStringCPtoX(ssa, c, TRUE, &x);
            }
            ScriptStringFree(&ssa);
        }
        t1 = now();
        printf("text %d: line paint (analyse + 2 cptox per char) %.2f us\n", t, (t1 - t0) / (n / 10 + 1));
        if (t == 3) /* the shaping loop's fixed buffers hold 63 items / 256 glyphs */
            break;
        t0 = now();
        for (i = 0; i < n; i++)
        {
            SCRIPT_ITEM items[64];
            WORD glyphs[256], clust[256];
            SCRIPT_VISATTR sva[256];
            int adv[256], ni, k, ng;
            GOFFSET go[256];
            ABC abc;
            ScriptItemize(s, len, 63, NULL, NULL, items, &ni);
            for (k = 0; k < ni; k++)
            {
                int nc = items[k + 1].iCharPos - items[k].iCharPos;
                ScriptShape(dc, &sc, s + items[k].iCharPos, nc, 256, &items[k].a, glyphs, clust, sva, &ng);
                ScriptPlace(dc, &sc, glyphs, ng, sva, &items[k].a, adv, go, &abc);
            }
        }
        t1 = now();
        printf("text %d: itemize+shape+place %.2f us\n", t, (t1 - t0) / n);
        ScriptFreeCache(&sc);
    }
    /* Typing into one line (wine-share's driver): every keystroke re-analyses the
     * growing line and asks the caret position */
    {
        static const WCHAR typed[] = L"The quick brown fox jumps over the lazy dog 0123456789 ";
        static WCHAR line[4001];
        int len, nt = lstrlenW(typed);
        double t0 = now(), t1;
        for (len = 1; len <= 4000; len++)
        {
            SCRIPT_STRING_ANALYSIS ssa;
            line[len - 1] = typed[(len - 1) % nt];
            ScriptStringAnalyse(dc, line, len, len * 3 / 2 + 16, -1, SSA_LINK | SSA_FALLBACK | SSA_GLYPHS, -1, NULL,
                                NULL, NULL, NULL, NULL, &ssa);
            ScriptStringCPtoX(ssa, len, FALSE, &x);
            ScriptStringCPtoX(ssa, len - 1, TRUE, &x);
            ScriptStringFree(&ssa);
        }
        t1 = now();
        printf("typing: 4000 keystrokes into one line %.2f us per keystroke\n", (t1 - t0) / 4000);
    }
    printf("impl=%s\n", GetModuleHandleW(L"vmmate_gdi32_arm64.dll") ? "arm64"
                        : GetModuleHandleW(L"vmmate_gdi32_ec.dll")  ? "ec"
                        : GetModuleHandleW(L"vmmate_gdi32_x86.dll") ? "x86" : "wine");
    return 0;
}
