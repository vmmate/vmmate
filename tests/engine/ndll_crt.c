/* N4 oracle (docs/designs/native-dlls.md): a deterministic corpus of CRT memory, string and
 * printf calls through every CRT DLL's exports. Each result is printed, so the output of a run
 * with VMMATE_X86_NDLL=1 must be byte-identical to one with VMMATE_X86_NDLL=0 (Wine's own
 * code); "time" lines (excluded from the diff) give the per-call cost.
 *
 *   ndll_crt.exe [bench|benchp]   (benchp: the printf family only)
 *
 * Build: i686-w64-mingw32-clang -O2 -o ndll_crt32.exe tests/engine/ndll_crt.c
 */
#include <windows.h>
#include <stdio.h>
#include <string.h>
#include <locale.h>

typedef void *(__cdecl *pmem_t)(void *, const void *, size_t);
typedef void *(__cdecl *pset_t)(void *, int, size_t);
typedef int (__cdecl *pcmp_t)(const void *, const void *, size_t);
typedef void *(__cdecl *pchr_t)(const void *, int, size_t);
typedef size_t (__cdecl *plen_t)(const char *);
typedef int (__cdecl *pscmp_t)(const char *, const char *);
typedef int (__cdecl *psncmp_t)(const char *, const char *, size_t);
typedef char *(__cdecl *psch_t)(const char *, int);
typedef char *(__cdecl *pscpy_t)(char *, const char *);
typedef int (__cdecl *pspf_t)(char *, const char *, ...);
typedef int (__cdecl *psnpf_t)(char *, size_t, const char *, ...);
typedef int (__cdecl *pvspf_t)(char *, const char *, va_list);
typedef int (__cdecl *pvsnpf_t)(char *, size_t, const char *, va_list);

static const char *dlls[] = { "msvcrt.dll", "msvcr70.dll", "msvcr71.dll", "msvcr80.dll", "msvcr90.dll",
                              "msvcr100.dll", "msvcr110.dll", "msvcr120.dll", "ucrtbase.dll", "ntdll.dll" };

static pvspf_t g_vspf;
static pvsnpf_t g_vsnpf;

static int vs(char *b, const char *f, ...)
{
    va_list a;
    int r;
    va_start(a, f);
    r = g_vspf(b, f, a);
    va_end(a);
    return r;
}

static int vsn(char *b, size_t n, const char *f, ...)
{
    va_list a;
    int r;
    va_start(a, f);
    r = g_vsnpf(b, n, f, a);
    va_end(a);
    return r;
}

/* ucrtbase has no sprintf export: the VS2015+ headers call __stdio_common_vsprintf */
typedef int (__cdecl *pcommon_t)(unsigned __int64, char *, size_t, const char *, void *, va_list);
static pcommon_t g_common;

static int __cdecl ucrt_sprintf(char *b, const char *f, ...)
{
    va_list a;
    int r;
    va_start(a, f);
    r = g_common(1 /* legacy vsprintf NUL termination */, b, (size_t)-1, f, NULL, a);
    va_end(a);
    return r;
}

static int __cdecl ucrt_snprintf(char *b, size_t n, const char *f, ...)
{
    va_list a;
    int r;
    va_start(a, f);
    r = g_common(2 /* standard snprintf */, b, n, f, NULL, a);
    va_end(a);
    return r;
}

static unsigned __int64 g_opt_f;
static int __cdecl ucrt_sprintf_opt(char *b, const char *f, ...)
{
    va_list a;
    int r;
    va_start(a, f);
    r = g_common(g_opt_f, b, (size_t)-1, f, NULL, a);
    va_end(a);
    return r;
}

static int __cdecl ucrt_count(const char *f, ...)
{
    va_list a;
    int r;
    va_start(a, f);
    r = g_common(2, NULL, 0, f, NULL, a);
    va_end(a);
    return r;
}

/* wide printf: legacy swprintf(buf, fmt, ...) (msvcrt..msvcr71 "swprintf", msvcr80+ "_swprintf"),
 * _snwprintf, ucrtbase's __stdio_common_vswprintf with options (4: legacy wide specifiers) */
typedef int (__cdecl *pswpf_t)(wchar_t *, const wchar_t *, ...);
typedef int (__cdecl *psnwpf_t)(wchar_t *, size_t, const wchar_t *, ...);
typedef int (__cdecl *pcommonw_t)(unsigned __int64, wchar_t *, size_t, const wchar_t *, void *, va_list);
static pcommonw_t g_commonw;
static unsigned __int64 g_wopt;

static int __cdecl ucrt_swprintf(wchar_t *b, const wchar_t *f, ...)
{
    va_list a;
    int r;
    va_start(a, f);
    r = g_commonw(g_wopt, b, (size_t)-1, f, NULL, a);
    va_end(a);
    return r;
}

static int __cdecl ucrt_snwprintf(wchar_t *b, size_t n, const wchar_t *f, ...)
{
    va_list a;
    int r;
    va_start(a, f);
    r = g_commonw(g_wopt | 2, b, n, f, NULL, a);
    va_end(a);
    return r;
}

/* a wide result as ASCII with \uXXXX escapes */
static void wshow(const char *tag, const char *spec, int r, const wchar_t *w)
{
    printf("%s [%s] -> %d [", tag, spec, r);
    for (int i = 0; r >= 0 && i < r && i < 400; i++)
        if (w[i] >= 0x20 && w[i] < 0x7f) putchar(w[i]);
        else printf("\\u%04x", w[i]);
    printf("]\n");
}

/* the float corpus: fixed values and specs, then random doubles and specs */
static const char *ffmts[] = { "%f", "%e", "%E", "%g", "%G", "%a", "%A", "%.0f", "%.1f", "%.2f", "%.3f", "%.10f",
    "%.17f", "%.20f", "%.30f", "%.0e", "%.3e", "%.15e", "%.20e", "%.0g", "%.1g", "%.3g", "%.10g", "%.17g",
    "%.20g", "%#.0f", "%#g", "%#.3g", "%#.0e", "%+f", "% f", "%10.3f", "%-10.3f|", "%010.3f", "%+012.4e",
    "%#a", "%.3a", "%.0a", "%.1a", "%lf", "%Lf", "%-12g|", "%012g", "%.40f", "%.60e", "%le", "%lg", "%-20a|",
    "%5.1f%%", "x%gy%ez" };
static double fvals[] = { 0.0, -0.0, 1.0, -1.0, 0.1, 0.5, 1.5, 2.5, 0.125, 1e-5, 123.456, 1e15, 1e16, 1e17, 1e21,
    1e22, 1e100, 1e300, 1.7976931348623157e308, 4.9406564584124654e-324, 2.2250738585072014e-308,
    1.0 / 3, 2.0 / 3, 9.5, 99.95, 0.05, 1e-300, 0, 0, 0, 0, 0.000123456789, 123456789.123456789, 4.35,
    2.675, 1.005, 1234.5678, 0.00001234, 100000, 1e6, 999999.5, 0.0001, 3.5, 0.35, 5e-5, 15.5, 0.9999999,
    6.02214076e23, -2.5e-7 };

static void float_corpus(pspf_t spf, int rounds)
{
    static char out[2048];
    unsigned long long seed = 777;
    static const char fl[] = "-+ #0";
    static const char ty[] = "feEgGaA";
    volatile double big = 1e308;
    double inf = big * 10;
    fvals[27] = inf; fvals[28] = -inf; fvals[29] = inf - inf; fvals[30] = -(inf - inf);
    for (int f = 0; f < sizeof(ffmts) / sizeof(ffmts[0]); f++)
        for (int v = 0; v < sizeof(fvals) / sizeof(fvals[0]); v++)
        {
            int r = strstr(ffmts[f], "%g") && strstr(ffmts[f], "%e") ? spf(out, ffmts[f], fvals[v], fvals[v])
                                                                    : spf(out, ffmts[f], fvals[v]);
            printf("fpf [%s] %d -> %d [%s]\n", ffmts[f], v, r, out);
        }
    for (int k = 0; k < rounds; k++)
    {
        char spec[32];
        int n = 0, r;
        unsigned long long bits;
        double x;
        seed = seed * 6364136223846793005ULL + 1442695040888963407ULL;
        bits = seed;
        if (k % 3 == 0) bits = (bits & 0x800fffffffffffffULL) | ((unsigned long long)(1023 + (int)((seed >> 33) % 120) - 60) << 52);
        if (((bits >> 52) & 0x7ff) == 0x7ff) bits &= ~(1ULL << 62);
        if (k % 7 == 0) { x = (double)(long long)(seed >> 40) / 1000.0; memcpy(&bits, &x, 8); }
        memcpy(&x, &bits, 8);
        seed = seed * 6364136223846793005ULL + 1442695040888963407ULL;
        spec[n++] = '%';
        for (int j = 0; j < 5; j++) if ((seed >> (j * 3)) & 1 && (seed >> 20) % 3 == 0) spec[n++] = fl[j];
        if ((seed >> 24) % 3 == 0) n += sprintf(spec + n, "%d", (int)((seed >> 26) % 30));
        if ((seed >> 32) % 2) n += sprintf(spec + n, ".%d", (int)((seed >> 34) % 25));
        spec[n++] = ty[(seed >> 40) % 7];
        spec[n] = 0;
        r = spf(out, spec, x);
        printf("fpf [%s] %016llx -> %d [%s]\n", spec, bits, r, out);
    }
}

static void wide_corpus(pswpf_t swpf, psnwpf_t snwpf, int iso)
{
    static wchar_t out[1024];
    static const wchar_t *wvals[] = { L"", L"a", L"h\x00e9llo", L"\x263a smile", L"abc" };
    static const char *nvals[] = { "", "x", "narrow", "a\xe9" };
    /* (spec, argument kind): i int, S/w wide string, n/N narrow string, C/c wide char, h/H narrow
     * char, d double (S, N, C, H: the legacy meaning, swapped in ucrtbase's ISO mode) */
    static const struct { const wchar_t *f; const char *show; char kind; } specs[] = {
        { L"%d", "%d", 'i' }, { L"%5x|%-5u|%05d", "%5x|%-5u|%05d", '3' }, { L"%+d", "%+d", 'i' }, { L"%I64d", "%I64d", 'I' },
        { L"%s", "%s", 'S' }, { L"%ls", "%ls", 'w' }, { L"%ws", "%ws", 'w' }, { L"%hs", "%hs", 'n' }, { L"%S", "%S", 'N' },
        { L"%10s|", "%10s|", 'S' }, { L"%-10s|", "%-10s|", 'S' }, { L"%.2s", "%.2s", 'S' }, { L"%c", "%c", 'C' },
        { L"%lc", "%lc", 'c' }, { L"%hc", "%hc", 'h' }, { L"%C", "%C", 'H' }, { L"%3c|", "%3c|", 'C' }, { L"%f", "%f", 'd' },
        { L"%.3e", "%.3e", 'd' }, { L"%g", "%g", 'd' }, { L"%a", "%a", 'd' }, { L"%%|%p", "%%|%p", 'i' },
        { L"\x263a%d\x00e9", "\\u263a%d\\u00e9", 'i' } };
    static const int ivals[] = { 0, -1, 42, 0x7fffffff, 0xe9, 0x263a };
    for (int s = 0; s < sizeof(specs) / sizeof(specs[0]); s++)
        for (int v = 0; v < 6; v++)
        {
            int r = -9;
            char kind = specs[s].kind;
            if (iso && kind == 'S') kind = 'n';
            if (iso && kind == 'N') kind = 'w';
            if (iso && kind == 'C') kind = 'h';
            if (iso && kind == 'H') kind = 'c';
            switch (kind)
            {
            case 'i': r = swpf(out, specs[s].f, ivals[v], ivals[v]); break;
            case '3': r = swpf(out, specs[s].f, ivals[v], ivals[v], ivals[v]); break;
            case 'I': r = swpf(out, specs[s].f, (long long)ivals[v] * 1000003); break;
            case 'S': case 'w': r = swpf(out, specs[s].f, wvals[v % 5]); break;
            case 'n': case 'N': r = swpf(out, specs[s].f, nvals[v % 4]); break;
            case 'C': case 'c': r = swpf(out, specs[s].f, (wchar_t)ivals[v]); break;
            case 'h': case 'H': r = swpf(out, specs[s].f, (char)ivals[v]); break;
            case 'd': r = swpf(out, specs[s].f, fvals[(v * 7) % 27]); break;
            default: continue;
            }
            wshow("swpf", specs[s].show, r, out);
        }
    if (snwpf)
        for (int n = 0; n < 10; n++)
        {
            int r;
            for (int i = 0; i < 16; i++) out[i] = '#';
            out[15] = 0;
            r = iso ? snwpf(out, n, L"%d-%s", 1234, "ab") : snwpf(out, n, L"%d-%s", 1234, L"ab");
            wshow("snwpf", "%d-%s", 15, out);
            printf("snwpf %d -> %d\n", n, r);
        }
}

static LARGE_INTEGER freq;
static int gate;
static double now_ns(void)
{
    LARGE_INTEGER t;
    QueryPerformanceCounter(&t);
    return (double)t.QuadPart * 1e9 / (double)freq.QuadPart;
}

#define BENCH(name, n, body)                                           \
    do {                                                               \
        double best = 1e30;                                            \
        long iters = (n) / 20;                                         \
        for (int r = 0; r < 40; r++) {                                 \
            double t0 = now_ns();                                      \
            for (long i = 0; i < iters; i++) { body; }                 \
            double dt = (now_ns() - t0) / iters;                       \
            if (dt < best) best = dt;                                  \
        }                                                              \
        if (gate) printf("time %s!%s %.1f\n", dll, name, best);       \
        else printf("time %s %s %.1f\n", dll, name, best);            \
    } while (0)


/* N8 (native-dlls.md 4.8): kernelbase's string comparison. A corpus over locales, flags, counts and
 * strings (ASCII, non-ASCII, embedded NULs, NULL), lines "nls ..." compared between the modes, and
 * the gate's lines "kernel32.dll!<export>_<chars>". */
typedef int (WINAPI *pcsa_t)(LCID, DWORD, const char *, int, const char *, int);
typedef int (WINAPI *pcsw_t)(LCID, DWORD, const WCHAR *, int, const WCHAR *, int);
typedef int (WINAPI *pcsex_t)(const WCHAR *, DWORD, const WCHAR *, int, const WCHAR *, int, void *, void *, LPARAM);
typedef int (WINAPI *plsa_t)(const char *, const char *);
typedef int (WINAPI *plsw_t)(const WCHAR *, const WCHAR *);
static unsigned nls_rs = 12345;
static unsigned nls_rnd(void) { nls_rs = nls_rs * 1103515245u + 12345u; return nls_rs >> 8; }

static void nls(void)
{
    HMODULE k = GetModuleHandleA("kernel32.dll");
    pcsa_t csa = (pcsa_t)GetProcAddress(k, "CompareStringA");
    pcsw_t csw = (pcsw_t)GetProcAddress(k, "CompareStringW");
    pcsex_t csx = (pcsex_t)GetProcAddress(k, "CompareStringEx");
    plsa_t lsa = (plsa_t)GetProcAddress(k, "lstrcmpA"), lsia = (plsa_t)GetProcAddress(k, "lstrcmpiA");
    plsw_t lsw = (plsw_t)GetProcAddress(k, "lstrcmpW"), lsiw = (plsw_t)GetProcAddress(k, "lstrcmpiW");
    static const LCID lcids[] = { 0, 0x400, 0x800, 0x7f, 0x409, 0x809, 0x407, 0xc07, 0x40c, 0x410, 0x413, 0x416,
        0xc0a, 0x40a, 0x406, 0x414, 0x41f, 0x405, 0x40e, 0x427, 0x411, 0x40407, 0xc00, 0x9, 0x12345678,
        0xc09, 0x1009, 0x1409, 0x807, 0x80c, 0xc0c, 0x810, 0x813, 0x816, 0x80a, 0x2c0a, 0x7c09, 0x1807 };
    static const DWORD flags[] = { 0, 1, 2, 4, 5, 0x10, 0x20, 0x1000, 0x1001, 0x1005, 0x10000, 0x20000,
        0x8000000, 8, 9, 0x40000000, 0x80000000, 0x40, 0x100000 };
    static const WCHAR *names[] = { NULL, L"", L"en-US", L"EN-us", L"de-DE", L"es-ES", L"es-ES_tradnl", L"da-DK",
        L"en", L"fr-FR", L"de-DE_phoneb", L"x-y", L"en-GB", L"en-AU", L"en-CA", L"en-NZ", L"de-CH", L"de-AT",
        L"fr-BE", L"fr-CA", L"it-IT", L"it-CH", L"nl-NL", L"nl-BE", L"pt-BR", L"pt-PT", L"es-MX", L"es-AR", L"en-ZZ" };
    static const char alpha[] = "aAbBcChHlLzZ09-' _.,~!\x01\x1f\x7f\t\xe4\xc4";
    char s[2][24];
    WCHAR w[2][24];
    int n[2];
    if (!csa || !csw) return;
    for (int i = 0; i < 24000; i++)
    {
        for (int j = 0; j < 2; j++)
        {
            n[j] = nls_rnd() % 9;
            for (int c = 0; c < n[j]; c++)
                s[j][c] = (nls_rnd() % 64) ? alpha[nls_rnd() % (sizeof(alpha) - 1)] : (char)(nls_rnd() % 4 ? 0 : 0x80 + nls_rnd() % 128);
            s[j][n[j]] = 0;
            for (int c = 0; c <= n[j]; c++) w[j][c] = (unsigned char)s[j][c];
        }
        if (nls_rnd() % 3 == 0) { memcpy(s[1], s[0], sizeof s[0]); memcpy(w[1], w[0], sizeof w[0]); n[1] = n[0];
            if (n[1]) { int at = nls_rnd() % n[1]; s[1][at] = alpha[nls_rnd() % 12]; w[1][at] = (unsigned char)s[1][at]; } }
        LCID l = lcids[nls_rnd() % (sizeof(lcids) / sizeof(lcids[0]))];
        DWORD f = flags[nls_rnd() % (sizeof(flags) / sizeof(flags[0]))];
        int c0 = nls_rnd() % 4 ? -1 : n[0], c1 = nls_rnd() % 4 ? -1 : n[1];
        int api = nls_rnd() % 8, r = 0;
        const char *p0 = nls_rnd() % 200 ? s[0] : NULL;
        const WCHAR *q0 = p0 ? w[0] : NULL;
        SetLastError(77);
        switch (api)
        {
        case 0: case 1: r = csa(l, f, p0, c0, s[1], c1); break;
        case 2: case 3: r = csw(l, f, q0, c0, w[1], c1); break;
        case 4: r = csx ? csx(names[nls_rnd() % (sizeof(names) / sizeof(names[0]))], f, q0, c0, w[1], c1, NULL, NULL, nls_rnd() % 50 ? 0 : 1) : -9; break;
        case 5: r = (nls_rnd() % 2 ? lsia : lsa)(p0, s[1]); break;
        case 6: r = (nls_rnd() % 2 ? lsiw : lsw)(q0, w[1]); break;
        case 7: r = csa(l, f, p0, c0, p0 ? s[0] : s[1], c0); break;
        }
        printf("nls %d %d %d\n", i, r, (int)GetLastError());
    }
    /* lstrcmp(i) follow the thread locale, LOCALE_USER_DEFAULT does not (Danish "aa", Turkish "I") */
    {
        static const LCID tl[] = { 0x406, 0x41f };
        static const char *pairs[][2] = { { "aa", "z" }, { "AA", "zz" }, { "I", "i" }, { "Istanbul", "istanbul" },
            { "ch", "d" }, { "ll", "m" }, { "TreeView", "treeview" } };
        LCID old = GetThreadLocale();
        for (int t = 0; t < 2; t++)
        {
            SetThreadLocale(tl[t]);
            for (int k = 0; k < (int)(sizeof(pairs) / sizeof(pairs[0])); k++)
            {
                WCHAR w0[16], w1[16];
                MultiByteToWideChar(CP_ACP, 0, pairs[k][0], -1, w0, 16);
                MultiByteToWideChar(CP_ACP, 0, pairs[k][1], -1, w1, 16);
                printf("nlstl %lx %d: %d %d %d %d %d %d %d %d\n", tl[t], k, lsa(pairs[k][0], pairs[k][1]),
                       lsia(pairs[k][0], pairs[k][1]), lsw(w0, w1), lsiw(w0, w1),
                       csa(LOCALE_USER_DEFAULT, 1, pairs[k][0], -1, pairs[k][1], -1),
                       csa(0, 0, pairs[k][0], -1, pairs[k][1], -1),
                       csw(LOCALE_SYSTEM_DEFAULT, 1, w0, -1, w1, -1),
                       csa(tl[t], 1, pairs[k][0], -1, pairs[k][1], -1));
            }
        }
        SetThreadLocale(old);
    }
    /* a user-locale change after start (NtSetDefaultLocale) is not seen by kernelbase's comparisons
     * (they keep the start-up locale): the native snapshot must agree */
    {
        typedef LONG (WINAPI *psdl_t)(BOOLEAN, LCID);
        typedef LONG (WINAPI *pqdl_t)(BOOLEAN, LCID *);
        HMODULE nt = GetModuleHandleA("ntdll.dll");
        psdl_t sdl = (psdl_t)GetProcAddress(nt, "NtSetDefaultLocale");
        pqdl_t qdl = (pqdl_t)GetProcAddress(nt, "NtQueryDefaultLocale");
        LCID u = 0;
        if (sdl && qdl && !qdl(TRUE, &u))
        {
            LONG st = sdl(TRUE, 0x406);
            printf("nlsuser %ld: %d %d %d %d\n", st, csa(LOCALE_USER_DEFAULT, 0, "aa", -1, "z", -1),
                   csa(0, 0, "aa", -1, "z", -1), lsa("aa", "z"), csw(LOCALE_USER_DEFAULT, 1, L"aa", -1, L"Z", -1));
            sdl(TRUE, u);
        }
    }
}

/* N9 (native-dlls.md 4.10): the wide-string functions of every CRT DLL and ntdll, CompareStringOrdinal and
 * RtlCompareUnicodeStrings over random pairs (ASCII and not, counts), lines "wcs ..." compared between the modes */
typedef int (__cdecl *pwc2_t)(const WCHAR *, const WCHAR *);
typedef int (__cdecl *pwcn_t)(const WCHAR *, const WCHAR *, size_t);
typedef size_t (__cdecl *pwl_t)(const WCHAR *);
typedef int (WINAPI *pcso_t)(const WCHAR *, int, const WCHAR *, int, BOOL);
typedef LONG (WINAPI *prcus_t)(const WCHAR *, SIZE_T, const WCHAR *, SIZE_T, BOOLEAN);

static void wcs_corpus(void)
{
    static const WCHAR alpha[] = L"aAbBzZ@[`{_-09 \x7f\x80\xe4\xc4\x100\x130\x131\xff\x178";
    WCHAR s[2][12];
    pcso_t cso = (pcso_t)GetProcAddress(GetModuleHandleA("kernel32.dll"), "CompareStringOrdinal");
    prcus_t rcus = (prcus_t)GetProcAddress(GetModuleHandleA("ntdll.dll"), "RtlCompareUnicodeStrings");
    for (int i = 0; i < 4000; i++)
    {
        int n[2];
        size_t cnt;
        for (int j = 0; j < 2; j++)
        {
            n[j] = nls_rnd() % 7;
            for (int c = 0; c < n[j]; c++) s[j][c] = alpha[nls_rnd() % (sizeof(alpha) / 2 - 1)];
            s[j][n[j]] = 0;
        }
        if (nls_rnd() % 3 == 0) { memcpy(s[1], s[0], sizeof s[0]); n[1] = n[0]; if (n[1]) s[1][nls_rnd() % n[1]] ^= 0x20; }
        cnt = nls_rnd() % 8;
        printf("wcs %d", i);
        for (int d = 0; d < (int)(sizeof(dlls) / sizeof(dlls[0])); d++)
        {
            HMODULE m = GetModuleHandleA(dlls[d]);
            pwc2_t wc = m ? (pwc2_t)GetProcAddress(m, "wcscmp") : 0, wi = m ? (pwc2_t)GetProcAddress(m, "_wcsicmp") : 0;
            pwcn_t wn = m ? (pwcn_t)GetProcAddress(m, "_wcsnicmp") : 0, wnc = m ? (pwcn_t)GetProcAddress(m, "wcsncmp") : 0;
            pwl_t wl = m ? (pwl_t)GetProcAddress(m, "wcslen") : 0;
            printf(" %d,%d,%d,%d,%d", wc ? wc(s[0], s[1]) : 99, wi ? wi(s[0], s[1]) : 99, wn ? wn(s[0], s[1], cnt) : 99,
                   wnc ? wnc(s[0], s[1], cnt) : 99, wl ? (int)wl(s[0]) : 99);
        }
        SetLastError(77);
        if (cso)
        {
            /* counts past the NUL compare it too; any nonzero BOOL ignores case */
            int r = cso(s[0], (i & 2) ? -1 : n[0] + (i & 8 ? 1 : 0), s[1], (i & 4) ? -1 : (int)cnt % (n[1] + 2),
                        (i & 1) ? ((i & 16) ? 7 : 1) : 0);
            printf(" | %d %lu", r, GetLastError());
        }
        if (rcus) printf(" %ld %ld %ld", rcus(s[0], n[0], s[1], n[1], TRUE), rcus(s[0], n[0], s[1], cnt % (n[1] + 1), FALSE),
                         rcus(NULL, 0, s[1], n[1], i & 1));
        if (cso && i % 50 == 0)
        {
            SetLastError(77);
            printf(" %d %lu", cso(s[0], -2, s[1], -1, 0), GetLastError());
        }
        printf("\n");
    }
}

static void wcs_gate(void)
{
    static const char *gd[] = { "ntdll.dll", "msvcrt.dll", "ucrtbase.dll" };
    volatile int sink = 0;
    for (int d = 0; d < 3; d++)
    {
        const char *dll = gd[d];
        HMODULE m = GetModuleHandleA(dll);
        pwc2_t wc = m ? (pwc2_t)GetProcAddress(m, "wcscmp") : 0, wi = m ? (pwc2_t)GetProcAddress(m, "_wcsicmp") : 0;
        pwcn_t wn = m ? (pwcn_t)GetProcAddress(m, "_wcsnicmp") : 0;
        pwl_t wl = m ? (pwl_t)GetProcAddress(m, "wcslen") : 0;
        if (wl) BENCH("wcslen_8", 200000, sink += wl(L"TreeView"));
        if (wc) BENCH("wcscmp_8", 200000, sink += wc(L"TreeView", L"TreeVieW"));
        if (wi) BENCH("_wcsicmp_8", 200000, sink += wi(L"TreeView", L"treeview"));
        if (wn) BENCH("_wcsnicmp_8", 200000, sink += wn(L"TreeView", L"treeview", 8));
    }
    {
        const char *dll = "kernel32.dll";
        pcso_t cso = (pcso_t)GetProcAddress(GetModuleHandleA(dll), "CompareStringOrdinal");
        if (cso) BENCH("CompareStringOrdinal_8", 200000, sink += cso(L"TreeView", 8, L"treeview", 8, TRUE));
    }
    {
        const char *dll = "ntdll.dll";
        prcus_t rcus = (prcus_t)GetProcAddress(GetModuleHandleA(dll), "RtlCompareUnicodeStrings");
        if (rcus) BENCH("RtlCompareUnicodeStrings_8", 200000, sink += rcus(L"TreeView", 8, L"treeview", 8, TRUE));
    }
}


/* N10 (native-dlls.md 4.11): kernel32's INI reads over files of the observation corpus (ASCII ones,
 * UTF-16 and a non-ASCII one), A and W, sizes and defaults, GetPrivateProfileInt, plus writes and
 * outside changes between reads: lines "ini ..." compared between the modes */
static const char *ini_files[] = {
    "[Main]\r\nName=Value\r\nNum=42\r\n[Other]\r\nKey=Two\r\n",
    "  [ Spaced ]  \r\n  key one  =  value one  \r\nTabbed\t=\tv\t\r\n=novalue\r\nnoequals\r\nempty=\r\n",
    "[Q]\r\na=\"quoted\"\r\nb='single'\r\nc=\"unbalanced\r\nd=\" spaced \"\r\ne=\"\"\r\nf=x\"y\"\r\n",
    "; comment\r\n# hash\r\n[C]\r\n;k=commented\r\nk=v ; trailing\r\n#h=1\r\n x=1\r\n",
    "[Dup]\r\nk=first\r\nK=second\r\n[dup]\r\nk=third\r\nother=o\r\n",
    "[L]\nA=1\nB=2\n[M]\nC=3",
    "orphan=1\r\n[Open\r\nk=1\r\n[Good]\r\nk=2\r\n[]\r\nk=3\r\n[X]]\r\nk=4\r\n[Empty]\r\n[Bare]\r\nbare\r\n",
    "[N]\r\na=123\r\nb= 42 \r\nc=0x10\r\nd=-5\r\ne=12abc\r\nf=\r\ng=4294967297\r\nh=+7\r\ni=010\r\nj=  -0  \r\nk=1234567890\r\n",
    "[S\xe9]\r\nk\xe9y=v\xe4l\r\n[A]\r\nk=v\r\n",
    "",
};

/* the last error, with ERROR_NOT_ENOUGH_MEMORY (8) read as 0: Wine's own code leaves it behind
 * now and then on a successful read (two runs with bindings off differ there) */
static DWORD ini_err(void)
{
    DWORD e = GetLastError();
    return e == 8 ? 0 : e;
}

static void ini_write(const char *name, const void *data, int n)
{
    HANDLE h = CreateFileA(name, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    DWORD w;
    WriteFile(h, data, n, &w, NULL);
    CloseHandle(h);
}

static void ini_corpus(void)
{
    static const char *secs[] = { "Main", "main", "Other", " Spaced ", "Spaced", "Q", "C", "Dup", "dup", "L", "M", "Open",
        "Good", "", "X]", "E", "N", "A", "Empty", "Bare", "W", "Missing", NULL };
    static const char *keys[] = { "Name", "name", "Num", "Key", "key one", "Tabbed", "", "noequals", "empty", "a", "b", "c", "d",
        "e", "f", "k", "K", "x", "orphan", "A", "B", "C", "g", "h", "i", "j", "n", "bare", "missing", NULL };
    /* (no size 1: Wine's own code then sets a last error that depends on whether its profile
     * cache already holds the file, which differs once native reads serve the others) */
    static const int sizes[] = { 0, 2, 3, 5, 9, 256 };
    static const char *defs[] = { "def", "  d e  ", NULL };
    char name[64], buf[300];
    WCHAR wname[64], wbuf[300], ws[64], wk[64], wd[64];
    unsigned nf = sizeof(ini_files) / sizeof(ini_files[0]);
    CreateDirectoryA("C:\\ndllini", NULL);
    for (unsigned f = 0; f < nf; f++)
    {
        sprintf(name, "C:\\ndllini\\f%u.ini", f);
        ini_write(name, ini_files[f], (int)strlen(ini_files[f]));
    }
    {
        static const WCHAR w[] = L"\xfeff[W]\r\nk=wide\r\nn=7\r\n";
        ini_write("C:\\ndllini\\f10.ini", w, sizeof(w) - 2);
        ini_write("C:\\ndllini\\f11.ini", "\xef\xbb\xbf[A]\r\nk=v\r\n", 15);
    }
    for (unsigned f = 0; f < nf + 3; f++)
    {
        sprintf(name, f == nf + 2 ? "C:\\ndllini\\none.ini" : "C:\\ndllini\\f%u.ini", f);
        MultiByteToWideChar(CP_ACP, 0, name, -1, wname, 64);
        for (int si = 0; si < (int)(sizeof secs / sizeof *secs); si++)
            for (int ki = 0; ki < (int)(sizeof keys / sizeof *keys); ki++)
            {
                const char *sc = secs[si], *k = keys[ki];
                if (!sc && k) continue;
                for (int zi = 0; zi < (int)(sizeof sizes / sizeof *sizes); zi++)
                    for (int di = 0; di < 3; di++)
                    {
                        int z = sizes[zi];
                        DWORD r;
                        if (di && z != 256) continue;
                        memset(buf, '#', sizeof buf);
                        SetLastError(77);
                        r = GetPrivateProfileStringA(sc, k, defs[di], buf, z, name);
                        printf("ini A %u %d %d %d %d %lu %lu ", f, si, ki, z, di, r, ini_err());
                        for (DWORD i = 0; i < (r + 2 < (DWORD)z ? r + 2 : (DWORD)z); i++) printf("%02x", (unsigned char)buf[i]);
                        printf("\n");
                        if (sc) MultiByteToWideChar(CP_ACP, 0, sc, -1, ws, 64);
                        if (k) MultiByteToWideChar(CP_ACP, 0, k, -1, wk, 64);
                        if (defs[di]) MultiByteToWideChar(CP_ACP, 0, defs[di], -1, wd, 64);
                        for (int i = 0; i < 300; i++) wbuf[i] = 0x2323;
                        SetLastError(77);
                        r = GetPrivateProfileStringW(sc ? ws : NULL, k ? wk : NULL, defs[di] ? wd : NULL, wbuf, z, wname);
                        printf("ini W %u %d %d %d %d %lu %lu ", f, si, ki, z, di, r, ini_err());
                        for (DWORD i = 0; i < (r + 2 < (DWORD)z ? r + 2 : (DWORD)z); i++) printf("%04x", wbuf[i]);
                        printf("\n");
                    }
                if (sc && k)
                {
                    SetLastError(77);
                    UINT v = GetPrivateProfileIntA(sc, k, -3, name);
                    printf("ini I %u %d %d %u %lu", f, si, ki, v, ini_err());
                    MultiByteToWideChar(CP_ACP, 0, sc, -1, ws, 64);
                    MultiByteToWideChar(CP_ACP, 0, k, -1, wk, 64);
                    SetLastError(77);
                    v = GetPrivateProfileIntW(ws, wk, 9, wname);
                    printf(" %u %lu\n", v, ini_err());
                }
            }
    }
    /* writes and outside changes between reads */
    {
        const char *fn = "C:\\ndllini\\w.ini";
        DeleteFileA(fn);
        for (int i = 0; i < 40; i++)
        {
            char v[16], k[8];
            sprintf(v, "v%d", i);
            sprintf(k, "k%d", i % 7);
            WritePrivateProfileStringA(i % 3 ? "S" : "T", k, v, fn);
            buf[0] = 0;
            DWORD r = GetPrivateProfileStringA("S", k, "-", buf, 64, fn);
            printf("ini rw %d %lu %s %u\n", i, r, buf, GetPrivateProfileIntA("T", "k0", 5, fn));
            if (i % 9 == 4)
            {
                ini_write(fn, "[S]\r\nk1=out\r\n", 13);
                r = GetPrivateProfileStringA("S", "k1", "-", buf, 64, fn);
                printf("ini rw-out %d %lu %s\n", i, r, buf);
            }
        }
        WritePrivateProfileStringA("S", NULL, NULL, fn);
        printf("ini rw-del %lu\n", GetPrivateProfileStringA("S", "k1", "-", buf, 64, fn));
        DeleteFileA(fn);
        printf("ini rw-gone %lu %lu\n", GetPrivateProfileStringA("S", "k1", "-", buf, 64, fn), GetLastError());
    }
}

static void ini_gate(void)
{
    const char *dll = "kernel32.dll";
    char buf[128];
    volatile int sink = 0;
    FILE *fp = fopen("C:\\ndllini_gate.ini", "w");
    for (int s = 0; s < 10; s++)
    {
        fprintf(fp, "[Section%d]\n", s);
        for (int k = 0; k < 20; k++) fprintf(fp, "Key%d=Value number %d of section %d\n", k, k, s);
    }
    fclose(fp);
    BENCH("GetPrivateProfileStringA_200", 20000, sink += GetPrivateProfileStringA("Section7", "Key13", "", buf, sizeof buf, "C:\\ndllini_gate.ini"));
    BENCH("GetPrivateProfileIntA_200", 20000, sink += GetPrivateProfileIntA("Section7", "Key13", 3, "C:\\ndllini_gate.ini"));
}

static void nls_gate(void)
{
    HMODULE k = GetModuleHandleA("kernel32.dll");
    pcsa_t csa = (pcsa_t)GetProcAddress(k, "CompareStringA");
    pcsw_t csw = (pcsw_t)GetProcAddress(k, "CompareStringW");
    pcsex_t csx = (pcsex_t)GetProcAddress(k, "CompareStringEx");
    plsa_t lsia = (plsa_t)GetProcAddress(k, "lstrcmpiA");
    plsw_t lsw = (plsw_t)GetProcAddress(k, "lstrcmpW");
    const char *dll = "kernel32.dll";
    volatile int sink = 0;
    if (!csa || !csw) return;
    BENCH("CompareStringA_8", 100000, sink += csa(LOCALE_USER_DEFAULT, NORM_IGNORECASE, "TreeView", 8, "treeview", 8));
    BENCH("CompareStringA_24", 50000, sink += csa(LOCALE_USER_DEFAULT, 0, "ApplicationSettingsItem1", -1, "ApplicationSettingsItem2", -1));
    BENCH("CompareStringW_8", 100000, sink += csw(LOCALE_USER_DEFAULT, NORM_IGNORECASE, L"TreeView", 8, L"treeview", 8));
    if (csx) BENCH("CompareStringEx_8", 100000, sink += csx(NULL, 0, L"TreeView", -1, L"TreeVieW", -1, NULL, NULL, 0));
    if (lsia) BENCH("lstrcmpiA_8", 100000, sink += lsia("TreeView", "treeview"));
    if (lsw) BENCH("lstrcmpW_8", 100000, sink += lsw(L"TreeView", L"treeview"));
}

/* WX-2: the CRTs' case-insensitive narrow comparison (_stricmp, _strnicmp and their _l forms) in
 * the "C" locale, then (same process) after setlocale(LC_ALL, "English_United States.1252") and
 * in a multi-byte locale (.932): served for ASCII, declined where a byte >= 0x80 differs */
typedef int (__cdecl *psi_t)(const char *, const char *);
typedef int (__cdecl *psni_t)(const char *, const char *, size_t);
typedef int (__cdecl *psil_t)(const char *, const char *, void *);
typedef int (__cdecl *psnil_t)(const char *, const char *, size_t, void *);
typedef char *(__cdecl *psetloc_t)(int, const char *);

static void stri_round(const char *tag)
{
    static const char alpha[] = "aAbBmMzZ@[`{_09 \xc0\xe0\xc9\xe9\x80\xff";
    char s[2][40];
    for (int i = 0; i < 3000; i++)
    {
        int n = nls_rnd() % 30;
        size_t cnt;
        for (int c = 0; c < n; c++) s[0][c] = alpha[nls_rnd() % (sizeof(alpha) - 1)];
        s[0][n] = 0;
        memcpy(s[1], s[0], sizeof s[0]);
        for (int c = 0; c < n; c++)
        {
            unsigned r = nls_rnd() % 10;
            if (r == 0) s[1][c] ^= 0x20;
            else if (r == 1 && i % 4 == 0) s[1][c] = alpha[nls_rnd() % (sizeof(alpha) - 1)];
        }
        if (i % 7 == 0 && n) s[1][nls_rnd() % n] = 0;
        cnt = (i % 5 == 0) ? (size_t)-1 : (i % 5 == 1) ? 0x80000000u : nls_rnd() % 34;
        printf("stri %s %d", tag, i);
        for (int d = 0; d < (int)(sizeof(dlls) / sizeof(dlls[0])); d++)
        {
            HMODULE m = GetModuleHandleA(dlls[d]);
            psi_t si = m ? (psi_t)GetProcAddress(m, "_stricmp") : 0, sci = m ? (psi_t)GetProcAddress(m, "_strcmpi") : 0;
            psni_t sni = m ? (psni_t)GetProcAddress(m, "_strnicmp") : 0;
            psil_t sil = m ? (psil_t)GetProcAddress(m, "_stricmp_l") : 0;
            psnil_t snil = m ? (psnil_t)GetProcAddress(m, "_strnicmp_l") : 0;
            size_t c = cnt;
            if (!strcmp(dlls[d], "ntdll.dll")) continue; /* its own -1/0/1 contract; not bound */
            /* counts above INT_MAX go to the invalid-parameter handler of msvcr80+: the old ones only */
            if (c > 0x7fffffff && strcmp(dlls[d], "msvcrt.dll") && strcmp(dlls[d], "msvcr70.dll") && strcmp(dlls[d], "msvcr71.dll"))
                c = 33;
            printf(" %d,%d,%d,%d,%d", si ? si(s[0], s[1]) : 99, sci ? sci(s[1], s[0]) : 99, sni ? sni(s[0], s[1], c) : 99,
                   sil ? sil(s[0], s[1], NULL) : 99, snil ? snil(s[1], s[0], c, NULL) : 99);
        }
        printf("\n");
    }
}

static void stri_corpus(void)
{
    static const char *locs[] = { "English_United States.1252", "Japanese_Japan.932" };
    stri_round("C");
    for (int l = 0; l < 2; l++)
    {
        for (int d = 0; d < (int)(sizeof(dlls) / sizeof(dlls[0])); d++)
        {
            HMODULE m = GetModuleHandleA(dlls[d]);
            psetloc_t sl = m ? (psetloc_t)GetProcAddress(m, "setlocale") : 0;
            if (sl && strcmp(dlls[d], "ntdll.dll")) printf("setlocale %s %s\n", dlls[d], sl(LC_ALL, locs[l]) ? "ok" : "fail");
        }
        stri_round(locs[l]);
    }
}

static void stri_gate(void)
{
    static const char *gd[] = { "msvcrt.dll", "ucrtbase.dll" };
    volatile int sink = 0;
    for (int d = 0; d < 2; d++)
    {
        const char *dll = gd[d];
        HMODULE m = GetModuleHandleA(dll);
        psi_t si = m ? (psi_t)GetProcAddress(m, "_stricmp") : 0;
        psni_t sni = m ? (psni_t)GetProcAddress(m, "_strnicmp") : 0;
        if (si) BENCH("_stricmp_8", 200000, sink += si("TreeView", "treeview"));
        if (si) BENCH("_stricmp_32", 100000, sink += si("Software\\Microsoft\\Windows\\Cur", "SOFTWARE\\MICROSOFT\\WINDOWS\\CUR"));
        if (sni) BENCH("_strnicmp_8", 200000, sink += sni("MAP01ABC", "map01abc", 8));
        if (sni) BENCH("_strnicmp_0", 200000, sink += sni("A", "B", 0));
    }
}

int main(int argc, char **argv)
{
    static char a[4096], b[4096], out[8192];
    static const char *ints[] = { "%d", "%i", "%u", "%x", "%X", "%o", "%5d", "%-5d|", "%05d", "%+d", "% d", "%#x",
        "%#X", "%#o", "%.0d", "%.3d", "%8.3x", "%-8.3u|", "%hd", "%hu", "%hx", "%ld", "%lu", "%lx", "%I32d", "%Id",
        "%Ix", "%*d", "%-*d|", "%.*d", "%+5d", "% 05d", "%#08x", "%#10o", "%+.0d", "%-+6d|", "%c", "%3c", "%-3c|",
        "%p", "%%", "a%db%xc", "%10.4d", "%-#8x|", "%+u", "% u", "%+x" };
    static const char *strs[] = { "%s", "%5s", "%-5s|", "%.2s", "%8.3s", "%-8.3s|", "%hs", "%.0s", "%.*s", "%*s" };
    static const char *i64s[] = { "%I64d", "%I64u", "%I64x", "%I64X", "%20I64d", "%-+20I64d|", "%#I64x", "%.3I64d" };
    static const char *declined[] = { "%f", "%.3e", "%g", "%lld", "%zd", "%hhd", "%ls", "%S", "%08.3d", "%5p", "%C",
        "%llu", "%jd", "%Lf", "%n" };
    static const int vals[] = { 0, 1, -1, 7, -42, 255, 65535, 70000, 0x7fffffff, (int)0x80000000, 123456789 };
    static const char *svals[] = { "", "a", "abc", "hello world", "\xb0\xc2" };
    static const long long lvals[] = { 0, -1, 0x123456789abcdefLL, (long long)0x8000000000000000ULL, 42 };
    int bench = argc > 1 && !strncmp(argv[1], "bench", 5), benchp = argc > 1 && !strcmp(argv[1], "benchp");
    /* gate: the perf gate's lines ("time <dll>!<export>_<size> ns", scripts/ndll-perf-gate.sh) for
     * the exports bound by default, msvcrt and ucrtbase, shorter rounds */
    gate = argc > 1 && !strcmp(argv[1], "gate");
    if (argc > 1 && !strcmp(argv[1], "nls"))
    {
        setvbuf(stdout, NULL, _IONBF, 0);
        for (int d = 0; d < (int)(sizeof(dlls) / sizeof(dlls[0])); d++) LoadLibraryA(dlls[d]);
        nls();
        wcs_corpus();
        ini_corpus();
        stri_corpus();
        return 0;
    }
    if (gate) bench = 1;

    QueryPerformanceFrequency(&freq);
    setvbuf(stdout, NULL, _IONBF, 0);
    for (int d = 0; d < sizeof(dlls) / sizeof(dlls[0]); d++)
    {
        const char *dll = dlls[d];
        HMODULE m = LoadLibraryA(dll);
        if (!m) { printf("%s absent\n", dll); continue; }
        pmem_t pmemcpy = (pmem_t)GetProcAddress(m, "memcpy"), pmemmove = (pmem_t)GetProcAddress(m, "memmove");
        pset_t pmemset = (pset_t)GetProcAddress(m, "memset");
        pcmp_t pmemcmp = (pcmp_t)GetProcAddress(m, "memcmp");
        pchr_t pmemchr = (pchr_t)GetProcAddress(m, "memchr");
        plen_t pstrlen = (plen_t)GetProcAddress(m, "strlen");
        pscmp_t pstrcmp = (pscmp_t)GetProcAddress(m, "strcmp");
        psncmp_t pstrncmp = (psncmp_t)GetProcAddress(m, "strncmp");
        psch_t pstrchr = (psch_t)GetProcAddress(m, "strchr"), pstrrchr = (psch_t)GetProcAddress(m, "strrchr");
        pscpy_t pstrcpy = (pscpy_t)GetProcAddress(m, "strcpy"), pstrcat = (pscpy_t)GetProcAddress(m, "strcat");
        pspf_t psprintf = (pspf_t)GetProcAddress(m, "sprintf");
        psnpf_t psnprintf = (psnpf_t)GetProcAddress(m, "_snprintf");
        g_vspf = (pvspf_t)GetProcAddress(m, "vsprintf");
        g_vsnpf = (pvsnpf_t)GetProcAddress(m, "_vsnprintf");
        if (!psprintf && (g_common = (pcommon_t)GetProcAddress(m, "__stdio_common_vsprintf")))
        {
            psprintf = ucrt_sprintf;
            psnprintf = ucrt_snprintf;
            printf("count %d\n", ucrt_count("%d-%s|%5x", 12345, "abc", 0xbeef));
        }

        printf("== %s\n", dll);
        /* memory */
        for (int i = 0; i < 4096; i++) a[i] = (char)(i * 13 + 1), b[i] = a[i];
        for (int n = 0; n < 300; n += 7)
        {
            b[n] ^= 0x80;
            if (pmemcmp) printf("memcmp %d %d %d\n", n, pmemcmp(a, b, n), pmemcmp(a, b, n + 1));
            b[n] ^= 0x80;
            if (pmemchr) { void *r = pmemchr(a, a[n], 300); printf("memchr %d %d\n", n, r ? (int)((char *)r - a) : -1); }
        }
        if (pmemcpy && pmemmove && pmemset)
        {
            unsigned h = 0;
            for (int n = 0; n < 2000; n += 37)
            {
                pmemset(out, n, n + 100);
                pmemcpy(out + 3, a + (n & 15), n);
                pmemmove(out + 5, out + 1, n);  /* overlap */
                pmemcpy(out + 9, out + 2, n);   /* overlap through memcpy */
                for (int i = 0; i < n + 100; i++) h = h * 31 + (unsigned char)out[i];
            }
            printf("memops %08x %p\n", h, pmemset(out, 0, 0) == out ? (void *)1 : NULL);
        }
        /* strings */
        {
            static const char *ss[] = { "", "a", "abc", "abcd", "ab\xa0", "ab\xb0", "ab\xc2", "hello world, a longer string!",
                                        "hello world, a longer string?", "0123456789abcdef0123456789abcdef" };
            int ns = sizeof(ss) / sizeof(ss[0]);
            for (int i = 0; i < ns; i++)
            {
                if (pstrlen) printf("strlen %d %d\n", i, (int)pstrlen(ss[i]));
                for (int j = 0; j < ns; j++)
                {
                    if (pstrcmp) printf("strcmp %d %d %d\n", i, j, pstrcmp(ss[i], ss[j]));
                    if (pstrncmp) for (int n = 0; n < 40; n += 3) printf("strncmp %d %d %d %d\n", i, j, n, pstrncmp(ss[i], ss[j], n));
                }
                for (int c = 0; c < 0x300; c += 0x31)
                {
                    if (pstrchr) { char *r = pstrchr(ss[i], c); printf("strchr %d %x %d\n", i, c, r ? (int)(r - ss[i]) : -1); }
                    if (pstrrchr) { char *r = pstrrchr(ss[i], c); printf("strrchr %d %x %d\n", i, c, r ? (int)(r - ss[i]) : -1); }
                }
                if (pstrchr) { char *r = pstrchr(ss[i], 0); printf("strchr0 %d %d\n", i, (int)(r - ss[i])); }
                if (pstrcpy && pstrcat)
                {
                    pstrcpy(out, ss[i]);
                    pstrcat(out, ss[(i + 3) % ns]);
                    printf("strcpycat %d [%s] %d\n", i, out, pstrcpy(out, "x") == out);
                }
            }
        }
        /* printf */
        if (psprintf)
        {
            for (int f = 0; f < sizeof(ints) / sizeof(ints[0]); f++)
                for (int v = 0; v < sizeof(vals) / sizeof(vals[0]); v++)
                {
                    int r = psprintf(out, ints[f], ints[f][1] == '*' || ints[f][2] == '*' ? 6 : vals[v], vals[v], vals[v]);
                    printf("spf [%s] %d -> %d [%s]\n", ints[f], vals[v], r, out);
                }
            for (int f = 0; f < sizeof(strs) / sizeof(strs[0]); f++)
                for (int v = 0; v < sizeof(svals) / sizeof(svals[0]); v++)
                {
                    int r = strchr(strs[f], '*') ? psprintf(out, strs[f], 4, svals[v]) : psprintf(out, strs[f], svals[v]);
                    printf("spf [%s] %d -> %d [%s]\n", strs[f], v, r, out);
                }
            for (int f = 0; f < sizeof(i64s) / sizeof(i64s[0]); f++)
                for (int v = 0; v < sizeof(lvals) / sizeof(lvals[0]); v++)
                {
                    int r = psprintf(out, i64s[f], lvals[v]);
                    printf("spf [%s] %d -> %d [%s]\n", i64s[f], v, r, out);
                }
            for (int f = 0; f < sizeof(declined) / sizeof(declined[0]); f++)
            {
                int dummy = 0;
                int r = !strcmp(declined[f], "%n") ? 0 : psprintf(out, declined[f], 1.5, 2, &dummy);
                printf("spf [%s] -> %d\n", declined[f], r);
            }
            {
                int r = psprintf(out, "%d:%s:%c:%x:%I64d:%5.2s|%%|%-4u|", -3, "str", 'Z', 0xbeef, 1234567890123LL, "xyz", 9u);
                printf("spf mixed -> %d [%s]\n", r, out);
            }
        }
        if (g_vspf) { int r = vs(out, "v%d-%s-%04x", 5, "q", 0xab); printf("vsprintf -> %d [%s]\n", r, out); }
        /* floating point: fixed specs and values, random specs and doubles */
        if (psprintf && strcmp(dll, "ntdll.dll") && !bench)
        {
            float_corpus(psprintf, 1500);
            if (g_common)
            {
                /* ucrtbase's three-digit-exponent, msvcrt-compatibility and standard-rounding options */
                static const unsigned __int64 fopts[] = { 1 | 0x10, 1 | 0x8, 1 | 0x20 };
                for (int o = 0; o < 3; o++)
                {
                    printf("ucrt option %llx\n", fopts[o]);
                    for (int f = 0; f < sizeof(ffmts) / sizeof(ffmts[0]); f++)
                        for (int v = 0; v < sizeof(fvals) / sizeof(fvals[0]); v += 3)
                        {
                            int r;
                            g_opt_f = fopts[o];
                            r = ucrt_sprintf_opt(out, ffmts[f], fvals[v], fvals[v]);
                            printf("fpfo [%s] %d -> %d [%s]\n", ffmts[f], v, r, out);
                        }
                }
            }
        }
        /* wide (the swprintf family) */
        if (strcmp(dll, "ntdll.dll") && !bench)
        {
            pswpf_t pswpf = (pswpf_t)GetProcAddress(m, "_swprintf");
            psnwpf_t psnwpf = (psnwpf_t)GetProcAddress(m, "_snwprintf");
            if (!pswpf) pswpf = (pswpf_t)GetProcAddress(m, "swprintf");
            if (!pswpf && (g_commonw = (pcommonw_t)GetProcAddress(m, "__stdio_common_vswprintf")))
            {
                pswpf = ucrt_swprintf;
                psnwpf = ucrt_snwprintf;
            }
            if (g_commonw)
            {
                g_wopt = 1 | 4;
                wide_corpus(pswpf, psnwpf, 0);
                printf("ucrt wide iso\n");
                g_wopt = 1;
                wide_corpus(pswpf, psnwpf, 1);
                g_commonw = NULL;
            }
            else if (pswpf)
                wide_corpus(pswpf, psnwpf, 0);
        }
        if (psnprintf)
        {
            for (int n = 0; n < 12; n++)
            {
                memset(out, '#', 16);
                out[15] = 0;
                int r = psnprintf(out, n, "%d-%s", 1234, "ab");
                printf("snprintf %d -> %d [%s]\n", n, r, out);
            }
        }
        if (g_vsnpf)
        {
            memset(out, '#', 16);
            out[15] = 0;
            int r = vsn(out, 9, "%x|%s", 0xfeed, "abc");
            printf("vsnprintf -> %d [%s]\n", r, out);
        }

        if (bench)
        {
            /* every export at small, medium and large sizes: "time <dll> <export>_<size> <ns>"
             * (the regression gate compares these between VMMATE_X86_NDLL=0 and 1) */
            static const int sizes[] = { 0, 4, 16, 64, 256, 1024, 4096 };
            static char s1[4200], s2[4200], dst[8400];
            char name[64];
            char *buf = out;
            if (strcmp(dll, "msvcrt.dll") && strcmp(dll, "msvcr100.dll") && strcmp(dll, "ucrtbase.dll") && strcmp(dll, "ntdll.dll"))
                continue;
            if (gate && strcmp(dll, "msvcrt.dll") && strcmp(dll, "ucrtbase.dll")) continue;
            for (int k = 0; !benchp && k < sizeof(sizes) / sizeof(sizes[0]); k++)
            {
                int n = sizes[k];
                long reps = (n >= 1024 ? 200000 : 1000000) / (gate ? 4 : 1);
                memset(s1, 'a', n); s1[n] = 0;
                memset(s2, 'a', n); s2[n] = 0;
                s1[n ? n - 1 : 0] = n ? 'v' : 0;
                s2[n ? n - 1 : 0] = n ? 'v' : 0;
#define SW(fn, call) do { sprintf(name, "%s_%d", fn, n); BENCH(name, reps, call); } while (0)
                if (pmemcpy) SW("memcpy", pmemcpy(dst, s1, n));
                if (pmemmove) SW("memmove", pmemmove(dst + 1, dst, n));
                if (pmemset) SW("memset", pmemset(dst, 1, n));
                if (pmemcmp) SW("memcmp", pmemcmp(s1, s2, n));
                if (pmemchr) SW("memchr", pmemchr(s1, 'v', n));
                if (pstrlen) SW("strlen", pstrlen(s1));
                if (pstrcmp) SW("strcmp", pstrcmp(s1, s2));
                if (pstrncmp) SW("strncmp", pstrncmp(s1, s2, n));
                /* lane B inlines these completely (short and long inputs); memchr n != 0 is native T1 */
                if (pstrchr) SW("strchr", pstrchr(s1, 'v'));
                if (pstrrchr) SW("strrchr", pstrrchr(s1, 'a'));
                if (pstrcpy) SW("strcpy", pstrcpy(dst, s1));
                if (pstrcat) SW("strcat", (dst[0] = 0, pstrcat(dst, s1)));
#undef SW
            }
            if (psprintf) BENCH("sprintf_int_str", 200000, psprintf(buf, "%d %s %x", (int)i, "abc", 0x1234));
            if (psprintf) BENCH("sprintf_d", 200000, psprintf(buf, "%d", (int)i));
            if (psprintf) BENCH("sprintf_empty", 200000, psprintf(buf, ""));
            if (psprintf) BENCH("sprintf_lit", 200000, psprintf(buf, "x"));
            if (psprintf) BENCH("sprintf_c", 200000, psprintf(buf, "%c", 'q'));
            if (psprintf) BENCH("sprintf_s64", 200000, psprintf(buf, "%s", s1));
            if (psprintf) BENCH("sprintf_long", 100000, psprintf(buf, "%08x %-12s %5u %I64d %c|%p", (int)i, "name", 77u, (long long)i * 1000003, 'q', buf));
            if (psnprintf) BENCH("snprintf_d", 200000, psnprintf(buf, 64, "%d", (int)i));
            /* floating point and wide */
            if (psprintf) BENCH("sprintf_f", 100000, psprintf(buf, "%f", 1.5));
            if (psprintf) BENCH("sprintf_g_e", 100000, psprintf(buf, "%g %.3e", 123.456 + i, 0.000123));
            if (psprintf) BENCH("sprintf_f300", 20000, psprintf(buf, "%.0f", 1e300));
            {
                pswpf_t pswpf = (pswpf_t)GetProcAddress(m, "_swprintf");
                static wchar_t wbuf[256];
                if (!pswpf) pswpf = (pswpf_t)GetProcAddress(m, "swprintf");
                if (!pswpf && (g_commonw = (pcommonw_t)GetProcAddress(m, "__stdio_common_vswprintf")))
                {
                    g_wopt = 1 | 4;
                    pswpf = ucrt_swprintf;
                }
                if (pswpf) BENCH("swprintf_d_s", 200000, pswpf(wbuf, L"%d %s", (int)i, L"abc"));
                g_commonw = NULL;
            }
            /* last: a mostly-declining conversion (%f of infinity: the x86 code spells it) gets
             * the export unbound for the rest of the process (adaptive) */
            {
                volatile double big = 1e308;
                double inf = big * 10;
                if (psprintf) BENCH("sprintf_declined_inf", 100000, psprintf(buf, "%f", inf));
            }
        }
    }
    /* N8's corpus runs on its own ("ndll_crt nls", with VMMATE_X86_NDLL_ADAPT=0 in the gate: most
     * of its calls decline by design, which would unbind the exports for the rest of the process) */
    if (argc == 1) nls();
    if (gate) nls_gate();
    if (gate) wcs_gate();
    if (gate) ini_gate();
    if (gate) stri_gate();
    /* last (it turns the native float conversions off for the process): a numeric locale
     * other than "C" set through each CRT (msvcr70 first), then a float through that CRT */
    if (!(argc > 1))
        for (int k = 0; k < sizeof(dlls) / sizeof(dlls[0]); k++)
        {
            typedef char *(__cdecl *psetloc_t)(int, const char *);
            /* msvcr70 first (the observer must be bound there too), then the rest */
            int d = k == 0 ? 1 : k == 1 ? 0 : k;
            HMODULE m = LoadLibraryA(dlls[d]);
            psetloc_t setloc = m ? (psetloc_t)GetProcAddress(m, "setlocale") : NULL;
            pspf_t spf = m ? (pspf_t)GetProcAddress(m, "sprintf") : NULL;
            char *r;
            if (!setloc || !spf || !strcmp(dlls[d], "ntdll.dll")) continue;
            r = setloc(LC_ALL, "German");
            spf(out, "%.1f|%e", 1.5, 2.5);
            printf("locale %s %s -> [%s]\n", dlls[d], r ? "set" : "refused", out);
            setloc(LC_ALL, "C");
        }
    return 0;
}
