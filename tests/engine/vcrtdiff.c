/* SPDX-License-Identifier: LGPL-2.1-or-later
 * vcrtdiff (docs/designs/crt-complete.md section 7.2): one fixed and one seeded
 * random battery over the families vmmate's msvcr100/110/120 and vcruntime140 faces serve, printed
 * one line per call. scripts/crt-linux-wt.sh builds it per module (-DMOD="msvcr120") and runs it
 * with Wine's builtin DLL, then with the front (VMMATE_VCRT off and on); the outputs must be
 * identical. Every export is looked up with GetProcAddress, so a name the module lacks prints
 * "n/a". errno is the module's own _errno; the invalid-parameter handler is a no-op (Wine's
 * default for _MSVCR_VER >= 80 ends the process).
 */
#include <windows.h>
#include <stdio.h>
#include <stdarg.h>
#include <string.h>
#include <stdint.h>

#ifndef MOD
#define MOD "msvcr120"
#endif

static HMODULE dll;
static int *(__cdecl *errno_fn)(void);
static int *perr(void) { static int dummy; return errno_fn ? errno_fn() : &dummy; }
static void *sym(const char *n) { return (void *)GetProcAddress(dll, n); }
static void __cdecl noop_iph(const wchar_t *e, const wchar_t *f, const wchar_t *fi, unsigned l, uintptr_t r)
{ (void)e; (void)f; (void)fi; (void)l; (void)r; }

static void hexs(const unsigned char *p, size_t n) { for (size_t i = 0; i < n; i++) printf("%02x", p[i]); }

static uint64_t rng = 0x9e3779b97f4a7c15ull;
static uint64_t next(void) { rng ^= rng >> 12; rng ^= rng << 25; rng ^= rng >> 27; return rng * 0x2545f4914f6cdd1dull; }
static unsigned below(unsigned n) { return (unsigned)(next() % n); }

/* printf family through a va_list */
typedef int (__cdecl *vsn_t)(char *, size_t, const char *, va_list);
typedef int (__cdecl *vsnw_t)(wchar_t *, size_t, const wchar_t *, va_list);
static void pf(const char *name, size_t n, const char *fmt, ...)
{
    unsigned char buf[1024];
    va_list ap;
    int r;
    memset(buf, 0xaa, sizeof(buf));
    *perr() = 12345;
    va_start(ap, fmt);
    if (!strcmp(name, "_vscprintf")) { int (__cdecl *f)(const char *, va_list) = sym(name); r = f ? f(fmt, ap) : -999; n = 0; }
    else if (!strcmp(name, "vsprintf")) { int (__cdecl *f)(char *, const char *, va_list) = sym(name); r = f ? f((char *)buf, fmt, ap) : -999; n = 64; }
    else if (!strcmp(name, "_vsnprintf_s")) { int (__cdecl *f)(char *, size_t, size_t, const char *, va_list) = sym(name); r = f ? f((char *)buf, n, (size_t)-1, fmt, ap) : -999; }
    else if (!strcmp(name, "vsprintf_s")) { int (__cdecl *f)(char *, size_t, const char *, va_list) = sym(name); r = f ? f((char *)buf, n, fmt, ap) : -999; }
    else if (!strcmp(name, "_vsnprintf_l")) { int (__cdecl *f)(char *, size_t, const char *, void *, va_list) = sym(name); r = f ? f((char *)buf, n, fmt, NULL, ap) : -999; }
    else { vsn_t f = sym(name); r = f ? f((char *)buf, n, fmt, ap) : -999; }
    va_end(ap);
    printf("%s %u \"%s\" -> %d %d ", name, (unsigned)n, fmt, r, *perr());
    hexs(buf, n < 200 ? n + 1 : 201);
    printf("\n");
}
static void pfw(const char *name, size_t n, const wchar_t *fmt, ...)
{
    wchar_t buf[200];
    va_list ap;
    int r;
    memset(buf, 0xaa, sizeof(buf));
    *perr() = 12345;
    va_start(ap, fmt);
    if (!strcmp(name, "_vscwprintf")) { int (__cdecl *f)(const wchar_t *, va_list) = sym(name); r = f ? f(fmt, ap) : -999; n = 0; }
    else if (!strcmp(name, "_vswprintf")) { int (__cdecl *f)(wchar_t *, const wchar_t *, va_list) = sym(name); r = f ? f(buf, fmt, ap) : -999; n = 64; }
    else if (!strcmp(name, "_vsnwprintf_s")) { int (__cdecl *f)(wchar_t *, size_t, size_t, const wchar_t *, va_list) = sym(name); r = f ? f(buf, n, (size_t)-1, fmt, ap) : -999; }
    else { vsnw_t f = sym(name); r = f ? f(buf, n, fmt, ap) : -999; }
    va_end(ap);
    printf("%s %u w\"%ls\" -> %d %d ", name, (unsigned)n, fmt, r, *perr());
    hexs((unsigned char *)buf, 2 * (n < 120 ? n + 1 : 121));
    printf("\n");
}

static void printf_fixed(void)
{
    static const char *names[] = { "_vsnprintf", "_vsnprintf_l", "_vsnprintf_s", "vsprintf_s", "vsprintf", "_vscprintf" };
    for (int k = 0; k < 6; k++)
    {
        const char *nm = names[k];
        pf(nm, 100, "%d %i %u %x %X %o|%5d|%-5d|%05d|%+d|% d", 42, -42, 3000000000u, 0xbeef, 0xbeef, 8, 7, 7, 7, 7, 7);
        pf(nm, 100, "%zd|%td|%jd|%d", (size_t)8, (size_t)9, (long long)10, 11);
        pf(nm, 100, "%hhd|%hd|%ld|%lld|%I64d|%I32d|%Id", 300, 70000, 5L, -5LL, 1LL << 40, 77, (size_t)99);
        pf(nm, 100, "%e|%E|%g|%G|%f", 1e300, 1.5, 0.0001, 1e-10, 123456789.125);
        pf(nm, 100, "%.20e|%.17g|%.25f", 0.1, 0.1, 1e-5);
        pf(nm, 160, "%.0f|%f", 1e22, 1.7976931348623157e308);
        pf(nm, 100, "%a|%A|%.3a|%La", 1.0, -0.375, 3.14159, 2.5);
        pf(nm, 100, "%#x|%#o|%#g|%#.0f|%+.3e", 255, 8, 1.0, 2.0, -0.0);
        pf(nm, 100, "%*d|%-*d|%.*f|%*.*s", 6, 1, 6, 2, 3, 2.71828, 8, 3, "abcdef");
        pf(nm, 100, "%s|%.2s|%c|%hc|%hs|%ls|%ws|%S|%C", "str", "xyz", 'A', 'B', "hs", L"ls", L"ws", L"S", (int)L'C');
        pf(nm, 100, "%T|%k|%q|%5%|%", 1, 2, 3);
        pf(nm, 100, "%.3d|%.0d|%3.1x|%-08.3d", 5, 0, 0xab, -12);
        pf(nm, 100, "%Le|%Lg|%le|%lf", 1.25, 1e100, 2.5, 3.75);
        pf(nm, 5, "hello world %d", 1);
        pf(nm, 11, "hello world");
        pf(nm, 12, "hello world");
        pf(nm, 0, "abc");
    }
    static const char *wnames[] = { "_vsnwprintf", "_vsnwprintf_s", "_vswprintf", "_vscwprintf" };
    for (int k = 0; k < 4; k++)
    {
        const char *nm = wnames[k];
        pfw(nm, 100, L"%d|%x|%s|%S|%hs|%c|%C", 42, 255, L"wide", "narrow", "hs", (int)L'w', 'n');
        pfw(nm, 100, L"%zd|%td|%jd|%d", (size_t)8, (size_t)9, (long long)10, 11);
        pfw(nm, 100, L"%e|%g|%.20e|%a", 1e300, 0.0001, 0.1, 1.0);
        pfw(nm, 5, L"hello world");
        pfw(nm, 11, L"hello world");
    }
    int (__cdecl *setfmt)(unsigned) = sym("_set_output_format");
    if (setfmt)
    {
        setfmt(1);
        pf("_vsnprintf", 100, "two-digit %e|%E|%g", 1.5, 1e-5, 1e100);
        setfmt(0);
    }
    else printf("_set_output_format n/a\n");
}

static void printf_random(int n)
{
    static const char conv[] = "eEfgGaA";
    for (int i = 0; i < n; i++)
    {
        char fmt[32];
        double v;
        uint64_t bits = next();
        switch (below(4))
        {
        case 0: memcpy(&v, &bits, 8); if (v != v || v - v != 0) v = 1.0 / 3; break;
        case 1: v = (double)(int64_t)(bits >> 11) / 1024.0; break;
        case 2: v = (double)below(100000) * 1e-7; break;
        default: v = (double)(bits % 1000000007) * 1e12; break;
        }
        snprintf(fmt, sizeof(fmt), "%%%s%u.%u%c", below(3) ? "" : "#", below(25), below(30), conv[below(7)]);
        pf("_vsnprintf", 200, fmt, v);
    }
}

typedef double (__cdecl *strtod_t)(const char *, char **);
typedef double (__cdecl *wcstod_t)(const wchar_t *, wchar_t **);
static const char *numstr[] = {
    "1e5", "  -12.5e-3xyz", "inf", "-INFINITY", "nan", "nan(123)", "0x1p3", "0X1.8P-1", "1e400", "-1e-400",
    "4.9406564584124654e-324", "2.2250738585072011e-308", "9007199254740993", ".", "+", "", "0x", "1.e", "1e+",
    "99999999999", "-99999999999", "2147483648", "-2147483649", "4294967296", "123abc", "  +0010", "9223372036854775808",
    "18446744073709551616", "-1", "0x7fffffff", "010",
};
#define NNUM (sizeof(numstr) / sizeof(numstr[0]))

static void numbers(void)
{
    strtod_t sd = sym("strtod");
    wcstod_t wd = sym("wcstod");
    float (__cdecl *sf)(const char *, char **) = sym("strtof");
    float (__cdecl *wf)(const wchar_t *, wchar_t **) = sym("wcstof");
    int (__cdecl *ai)(const char *) = sym("atoi");
    long (__cdecl *al)(const char *) = sym("atol");
    long long (__cdecl *a64)(const char *) = sym("_atoi64");
    long long (__cdecl *all)(const char *) = sym("atoll");
    long long (__cdecl *wll)(const wchar_t *) = sym("_wtoll");
    const char *ll_names[] = { "strtoll", "strtoull", "_strtoi64", "_strtoui64", "strtol", "strtoul" };
    const char *wll_names[] = { "wcstoll", "wcstoull", "wcstol", "wcstoul" };
    for (size_t i = 0; i < NNUM; i++)
    {
        const char *s = numstr[i];
        wchar_t w[64];
        char *e;
        wchar_t *we;
        uint64_t b;
        uint32_t b32;
        MultiByteToWideChar(CP_ACP, 0, s, -1, w, 64);
        printf("num \"%s\":", s);
        if (sd) { double v; *perr() = 12345; v = sd(s, &e); memcpy(&b, &v, 8); printf(" strtod %016llx %d %d", (unsigned long long)b, (int)(e - s), *perr()); }
        if (wd) { double v; *perr() = 12345; v = wd(w, &we); memcpy(&b, &v, 8); printf(" wcstod %016llx %d %d", (unsigned long long)b, (int)(we - w), *perr()); }
        if (sf) { float v; *perr() = 12345; v = sf(s, &e); memcpy(&b32, &v, 4); printf(" strtof %08x %d %d", b32, (int)(e - s), *perr()); }
        if (wf) { float v; *perr() = 12345; v = wf(w, &we); memcpy(&b32, &v, 4); printf(" wcstof %08x %d %d", b32, (int)(we - w), *perr()); }
        if (ai) { int v; *perr() = 12345; v = ai(s); printf(" atoi %d %d", v, *perr()); }
        if (al) { long v; *perr() = 12345; v = al(s); printf(" atol %ld %d", v, *perr()); }
        if (a64) { long long v; *perr() = 12345; v = a64(s); printf(" _atoi64 %lld %d", v, *perr()); }
        if (all) { long long v; *perr() = 12345; v = all(s); printf(" atoll %lld %d", v, *perr()); }
        if (wll) { long long v; *perr() = 12345; v = wll(w); printf(" _wtoll %lld %d", v, *perr()); }
        for (int k = 0; k < 6; k++)
        {
            int bases[] = { 0, 10, 16 };
            for (int j = 0; j < 3; j++)
            {
                long long v;
                if (k >= 4) { long (__cdecl *f)(const char *, char **, int) = sym(ll_names[k]); if (!f) continue; *perr() = 12345; v = (long long)(unsigned long)f(s, &e, bases[j]); }
                else { long long (__cdecl *f)(const char *, char **, int) = sym(ll_names[k]); if (!f) continue; *perr() = 12345; v = f(s, &e, bases[j]); }
                printf(" %s/%d %llx %d %d", ll_names[k], bases[j], v, (int)(e - s), *perr());
            }
        }
        for (int k = 0; k < 4; k++)
        {
            long long v;
            if (k >= 2) { long (__cdecl *f)(const wchar_t *, wchar_t **, int) = sym(wll_names[k]); if (!f) continue; *perr() = 12345; v = (long long)(unsigned long)f(w, &we, 0); }
            else { long long (__cdecl *f)(const wchar_t *, wchar_t **, int) = sym(wll_names[k]); if (!f) continue; *perr() = 12345; v = f(w, &we, 0); }
            printf(" %s %llx %d %d", wll_names[k], v, (int)(we - w), *perr());
        }
        printf("\n");
    }
    for (int i = 0; i < 20000; i++)
    {
        char s[40];
        int n = 0, len = 1 + below(20);
        static const char pieces[] = "0123456789.eE+-x pnaif";
        for (int j = 0; j < len; j++) s[n++] = pieces[below(sizeof(pieces) - 1)];
        s[n] = 0;
        char *e;
        uint64_t b;
        if (sd) { double v; *perr() = 12345; v = sd(s, &e); memcpy(&b, &v, 8); printf("rnd strtod \"%s\" %016llx %d %d\n", s, (unsigned long long)b, (int)(e - s), *perr()); }
        if (ai) { int v; *perr() = 12345; v = ai(s); printf("rnd atoi \"%s\" %d %d\n", s, v, *perr()); }
    }
}

static void strings(void)
{
    int (__cdecl *sn)(const char *, const char *, size_t) = sym("strncmp");
    static const char *pairs[][2] = { { "abc", "abd" }, { "abd", "abc" }, { "a\xff", "a\x01" }, { "a\x01", "a\xff" }, { "abz", "aba" }, { "same", "same" }, { "ab", "abc" }, { "", "x" } };
    for (int i = 0; i < 8; i++)
        for (size_t n = 0; n < 4; n++)
            printf("strncmp %d %u -> %d\n", i, (unsigned)n, sn ? sn(pairs[i][0], pairs[i][1], n) : -999);
    void *(__cdecl *mchr)(const void *, int, size_t) = sym("memchr");
    int (__cdecl *mcmp)(const void *, const void *, size_t) = sym("memcmp");
    void *(__cdecl *mcpy)(void *, const void *, size_t) = sym("memcpy");
    void *(__cdecl *mmov)(void *, const void *, size_t) = sym("memmove");
    void *(__cdecl *mset)(void *, int, size_t) = sym("memset");
    char *(__cdecl *schr)(const char *, int) = sym("strchr");
    char *(__cdecl *srchr)(const char *, int) = sym("strrchr");
    char *(__cdecl *sstr)(const char *, const char *) = sym("strstr");
    wchar_t *(__cdecl *wchr)(const wchar_t *, wchar_t) = sym("wcschr");
    wchar_t *(__cdecl *wrchr)(const wchar_t *, wchar_t) = sym("wcsrchr");
    wchar_t *(__cdecl *wstr)(const wchar_t *, const wchar_t *) = sym("wcsstr");
    for (int i = 0; i < 2000; i++)
    {
        unsigned char a[300], b[300];
        size_t n = below(260), o = below(20);
        for (int j = 0; j < 300; j++) { a[j] = (unsigned char)(below(4) + 'a'); b[j] = a[j]; }
        a[299] = b[299] = 0;
        if (below(2)) b[below(299)] ^= 1;
        int c = 'a' + below(5);
        printf("mem %d:", i);
        if (mchr) { void *p = mchr(a + o, c, n); printf(" memchr %d", p ? (int)((unsigned char *)p - a) : -1); }
        if (mcmp) { int r = mcmp(a, b, n); printf(" memcmp %d", r > 0 ? 1 : r < 0 ? -1 : 0); }
        if (mcpy) { unsigned char d[300]; memset(d, 0, 300); mcpy(d + o, a, n); printf(" memcpy %08lx", (unsigned long)(d[o] + 31u * d[o + n / 2] + 961u * d[299])); }
        if (mmov) { unsigned char d[300]; memcpy(d, a, 300); mmov(d + o, d, n < 280 ? n : 280); printf(" memmove %d", memcmp(d + o, a, n < 280 ? n : 280)); }
        if (mset) { unsigned char d[300]; memset(d, 0, 300); mset(d + o, c, n); printf(" memset %d", (int)d[o + n] + (int)d[o]); }
        if (schr) { char *p = schr((char *)a + o, c); printf(" strchr %d", p ? (int)((unsigned char *)p - a) : -1); }
        if (srchr) { char *p = srchr((char *)a + o, c); printf(" strrchr %d", p ? (int)((unsigned char *)p - a) : -1); }
        if (sstr) { char nd[4] = { (char)a[100], (char)a[101], (char)a[102], 0 }; char *p = sstr((char *)a + o, nd); printf(" strstr %d", p ? (int)((unsigned char *)p - a) : -1); }
        if (wchr) { wchar_t w[300]; for (int j = 0; j < 300; j++) w[j] = a[j]; wchar_t *p = wchr(w + o, (wchar_t)c); wchar_t *q = wrchr ? wrchr(w + o, (wchar_t)c) : NULL; wchar_t nd[3] = { w[50], w[51], 0 }; wchar_t *s3 = wstr ? wstr(w + o, nd) : NULL;
            printf(" wcschr %d wcsrchr %d wcsstr %d", p ? (int)(p - w) : -1, q ? (int)(q - w) : -1, s3 ? (int)(s3 - w) : -1); }
        printf("\n");
    }
}

static int qcalls;
static int __cdecl qcmp(const void *a, const void *b) { qcalls++; return *(const int *)a - *(const int *)b; }
static void sorting(void)
{
    void (__cdecl *qs)(void *, size_t, size_t, int (__cdecl *)(const void *, const void *)) = sym("qsort");
    void *(__cdecl *bs)(const void *, const void *, size_t, size_t, int (__cdecl *)(const void *, const void *)) = sym("bsearch");
    if (!qs) { printf("qsort n/a\n"); return; }
    for (int t = 0; t < 30; t++)
    {
        int v[200];
        size_t n = below(200);
        unsigned h = 0;
        for (size_t i = 0; i < n; i++) v[i] = (int)below(t % 3 ? 50 : 100000);
        qcalls = 0;
        qs(v, n, sizeof(int), qcmp);
        for (size_t i = 0; i < n; i++) h = h * 31 + (unsigned)v[i];
        int key = n ? v[n / 2] : 0;
        int *p = bs ? bs(&key, v, n, sizeof(int), qcmp) : NULL;
        printf("qsort %u calls %d hash %08x bsearch %d\n", (unsigned)n, qcalls, h, p ? *p == key : -1);
    }
}

struct tm9 { int sec, min, hour, mday, mon, year, wday, yday, isdst; };
static void times(void)
{
    size_t (__cdecl *sft)(char *, size_t, const char *, const struct tm9 *) = sym("strftime");
    size_t (__cdecl *sftl)(char *, size_t, const char *, const struct tm9 *, void *) = sym("_strftime_l");
    size_t (__cdecl *wft)(wchar_t *, size_t, const wchar_t *, const struct tm9 *) = sym("wcsftime");
    int (__cdecl *gm64s)(struct tm9 *, const long long *) = sym("_gmtime64_s");
    struct tm9 *(__cdecl *gm64)(const long long *) = sym("_gmtime64");
    static const char *fmts[] = { "%a", "%A", "%b", "%B", "%c", "%#c", "%d", "%#d", "%H", "%I", "%j", "%m", "%M", "%p", "%S", "%U", "%w", "%W",
        "%x", "%#x", "%X", "%y", "%Y", "%z", "%%", "%C", "%D", "%e", "%F", "%g", "%G", "%h", "%n", "%r", "%R", "%t", "%T", "%u", "%V",
        "%Ec", "%Oy", "%Q", "%", "abc %Y-%m-%d %H:%M:%S", "%5Y" };
    static const struct tm9 tms[] = {
        { 5, 4, 3, 2, 0, 126, 5, 1, 0 }, { 59, 59, 23, 31, 11, 99, 5, 364, 1 }, { 60, 0, 12, 29, 1, 100, 2, 59, 0 },
        { 61, 0, 0, 1, 0, 70, 4, 0, 0 }, { 0, 0, 0, 1, 0, -1900, 0, 0, 0 }, { 0, 0, 0, 1, 0, 8100, 0, 0, 0 },
        { 0, 0, 24, 1, 12, 126, 7, 366, 0 }, { -1, -1, -1, 0, -1, -1901, -1, -1, -1 }, { 0, 0, 13, 15, 6, 200, 3, 196, 0 },
    };
    for (size_t t = 0; t < sizeof(tms) / sizeof(tms[0]); t++)
        for (size_t f = 0; f < sizeof(fmts) / sizeof(fmts[0]); f++)
        {
            char out[64];
            wchar_t wout[64], wf[16];
            memset(out, 0xaa, sizeof(out));
            if (sft) { *perr() = 12345; size_t r = sft(out, 40, fmts[f], &tms[t]); printf("strftime %u \"%s\" -> %d %d \"%.*s\"\n", (unsigned)t, fmts[f], (int)r, *perr(), (int)(r < 40 ? r : 0), out); }
            if (sftl) { *perr() = 12345; size_t r = sftl(out, 40, fmts[f], &tms[t], NULL); printf("_strftime_l %u \"%s\" -> %d %d \"%.*s\"\n", (unsigned)t, fmts[f], (int)r, *perr(), (int)(r < 40 ? r : 0), out); }
            if (wft) { MultiByteToWideChar(CP_ACP, 0, fmts[f], -1, wf, 16); *perr() = 12345; size_t r = wft(wout, 40, wf, &tms[t]); printf("wcsftime %u \"%s\" -> %d %d \"%.*ls\"\n", (unsigned)t, fmts[f], (int)r, *perr(), (int)(r < 40 ? r : 0), wout); }
        }
    if (sft) { char out[8]; memset(out, 0xaa, 8); *perr() = 12345; size_t r = sft(out, 4, "%Y-%m", &tms[0]); printf("strftime small -> %d %d ", (int)r, *perr()); hexs((unsigned char *)out, 8); printf("\n"); }
    static const long long ts[] = { -43201, -43200, -1, 0, 1, 2147483647, 2147483648LL, 32535244799LL, 32535244799LL + 46800, 32535244799LL + 46801, 32535244799LL + 1605600 };
    for (size_t i = 0; i < sizeof(ts) / sizeof(ts[0]); i++)
    {
        if (gm64s) { struct tm9 r; memset(&r, 0x55, sizeof(r)); *perr() = 12345; int e = gm64s(&r, &ts[i]);
            printf("_gmtime64_s %lld -> %d %d %d %d %d %d %d %d %d %d %d\n", ts[i], e, *perr(), r.year, r.mon, r.mday, r.hour, r.min, r.sec, r.wday, r.yday, r.isdst); }
        if (gm64) { *perr() = 12345; struct tm9 *r = gm64(&ts[i]);
            if (r) printf("_gmtime64 %lld -> %d %d %d %d %d\n", ts[i], *perr(), r->year, r->yday, r->hour, r->sec); else printf("_gmtime64 %lld -> NULL %d\n", ts[i], *perr()); }
    }
}

static void maths(void)
{
    static const char *d1[] = { "exp2", "log2", "cbrt", "trunc", "round" };
    static const char *f1[] = { "exp2f", "log2f", "cbrtf", "truncf", "roundf" };
    static const double xs[] = { 0.0, -0.0, 0.5, -0.5, 1.5, 2.5, -2.5, 1024, 1025, -1074, -1075, 1e308, -1e308, 3.0, 27.0, -8.0, 1e-310, 4503599627370497.0 };
    for (int k = 0; k < 5; k++)
    {
        double (__cdecl *f)(double) = sym(d1[k]);
        float (__cdecl *g)(float) = sym(f1[k]);
        if (!f) { printf("%s n/a\n", d1[k]); }
        if (!g) { printf("%s n/a\n", f1[k]); }
        for (size_t i = 0; i < sizeof(xs) / sizeof(xs[0]); i++)
        {
            if (f) { uint64_t b; *perr() = 12345; double v = f(xs[i]); memcpy(&b, &v, 8); printf("%s %.17g -> %016llx %d\n", d1[k], xs[i], (unsigned long long)b, *perr()); }
            if (g) { uint32_t b; *perr() = 12345; float v = g((float)xs[i]); memcpy(&b, &v, 4); printf("%s %.9g -> %08x %d\n", f1[k], (float)xs[i], b, *perr()); }
        }
    }
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    dll = LoadLibraryA(MOD ".dll");
    if (!dll) { printf("ERR load " MOD "\n"); return 1; }
    errno_fn = sym("_errno");
    void *(__cdecl *seth)(void *) = sym("_set_invalid_parameter_handler");
    if (seth) seth((void *)noop_iph);
    printf("module " MOD " errno %s\n", errno_fn ? "yes" : "no");
    strings();
    if (strcmp(MOD, "vcruntime140"))
    {
        printf_fixed();
        printf_random(20000);
        numbers();
        sorting();
        times();
        maths();
    }
    printf("vcrtdiff done\n");
    fflush(stdout);
    return 0;
}
