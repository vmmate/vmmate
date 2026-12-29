/* CRT probe (scripts/module-harness.py test ucrtbase|msvcrt --probe tests/engine/crtprobe.c):
 * the answers of ucrtbase.dll's and msvcrt.dll's memory, string (search, copy), case-insensitive and bsearch
 * exports for a deterministic corpus, called through GetProcAddress (so no compiler builtin
 * replaces a call), printed as text; a run on Wine's CRTs and runs on vmmate's (Rust, kill
 * switches, verify) must print the same lines. Locales: "C", then English_United States.1252 and
 * Japanese_Japan.932 through each DLL's setlocale (the case-insensitive family declines there for
 * bytes/units >= 0x80 that differ). The last line names the Rust build that served
 * (vmmate_{ucrtbase,msvcrt}_{arm64,ec}.dll loaded) or "impl=wine".
 *
 *   crtprobe.exe          the corpus
 *   crtprobe.exe bench    ns per call of each export (both DLLs), no corpus
 * Built for aarch64 and x86-64 (an ARM64EC process on a native engine). */
#include <windows.h>
#include <stdio.h>
#include <string.h>
#include <locale.h>

typedef void *(__cdecl *pmem_t)(void *, const void *, size_t);
typedef void *(__cdecl *pset_t)(void *, int, size_t);
typedef int (__cdecl *pcmp_t)(const void *, const void *, size_t);
typedef void *(__cdecl *pchr_t)(const void *, int, size_t);
typedef size_t (__cdecl *plen_t)(const char *);
typedef size_t (__cdecl *pwlen_t)(const WCHAR *);
typedef int (__cdecl *ps2_t)(const char *, const char *);
typedef int (__cdecl *psn_t)(const char *, const char *, size_t);
typedef int (__cdecl *ps2l_t)(const char *, const char *, void *);
typedef int (__cdecl *psnl_t)(const char *, const char *, size_t, void *);
typedef int (__cdecl *pw2_t)(const WCHAR *, const WCHAR *);
typedef int (__cdecl *pwn_t)(const WCHAR *, const WCHAR *, size_t);
typedef int (__cdecl *pw2l_t)(const WCHAR *, const WCHAR *, void *);
typedef int (__cdecl *pwnl_t)(const WCHAR *, const WCHAR *, size_t, void *);
typedef WCHAR *(__cdecl *pwchr_t)(const WCHAR *, WCHAR);
typedef char *(__cdecl *pschr_t)(const char *, int);
typedef char *(__cdecl *pscpy_t)(char *, const char *);
typedef WCHAR *(__cdecl *pwcpy_t)(WCHAR *, const WCHAR *);
typedef void *(__cdecl *pbs_t)(const void *, const void *, size_t, size_t, int (__cdecl *)(const void *, const void *));
typedef char *(__cdecl *psetloc_t)(int, const char *);
typedef int (__cdecl *pvsp_t)(unsigned long long, char *, size_t, const char *, void *, va_list);
typedef int (__cdecl *pvsn_t)(char *, size_t, const char *, va_list);
typedef int (__cdecl *pvsc_t)(const char *, va_list);
typedef int (__cdecl *pvs_t)(char *, const char *, va_list);
typedef int (__cdecl *pvswp_t)(unsigned long long, WCHAR *, size_t, const WCHAR *, void *, va_list);
typedef int (__cdecl *pvsnw_t)(WCHAR *, size_t, const WCHAR *, va_list);
typedef int (__cdecl *pvscw_t)(const WCHAR *, va_list);

static const char *dlls[] = { "ucrtbase.dll", "msvcrt.dll" };
static unsigned rs = 12345;
static unsigned rnd(void) { rs = rs * 1103515245u + 12345u; return rs >> 8; }

struct crt
{
    pmem_t memcpy_, memmove_;
    pset_t memset_;
    pcmp_t memcmp_;
    pchr_t memchr_;
    plen_t strlen_;
    pwlen_t wcslen_;
    ps2_t strcmp_, stricmp_;
    psn_t strncmp_, strnicmp_;
    ps2l_t stricmp_l;
    psnl_t strnicmp_l;
    pw2_t wcscmp_, wcsicmp_;
    pwn_t wcsncmp_, wcsnicmp_;
    pw2l_t wcsicmp_l;
    pwnl_t wcsnicmp_l;
    pwchr_t wcschr_, wcsrchr_;
    pschr_t strchr_, strrchr_;
    pscpy_t strcpy_;
    pwcpy_t wcscpy_;
    pbs_t bsearch_;
    psetloc_t setlocale_;
    pvsp_t vsp_, vsp_s;
    pvswp_t vswp_;
    pvsnw_t vsnw_;
    pvscw_t vscw_;
    pvsn_t vsn_;
    pvsc_t vsc_;
    pvs_t vs_;
};

static void load(struct crt *c, HMODULE m)
{
#define P(f, n) c->f = (void *)GetProcAddress(m, n)
    P(memcpy_, "memcpy"); P(memmove_, "memmove"); P(memset_, "memset"); P(memcmp_, "memcmp");
    P(memchr_, "memchr"); P(strlen_, "strlen"); P(wcslen_, "wcslen"); P(strcmp_, "strcmp");
    P(stricmp_, "_stricmp"); P(strncmp_, "strncmp"); P(strnicmp_, "_strnicmp"); P(stricmp_l, "_stricmp_l");
    P(strnicmp_l, "_strnicmp_l"); P(wcscmp_, "wcscmp"); P(wcsicmp_, "_wcsicmp"); P(wcsncmp_, "wcsncmp");
    P(wcsnicmp_, "_wcsnicmp"); P(wcsicmp_l, "_wcsicmp_l"); P(wcsnicmp_l, "_wcsnicmp_l"); P(wcschr_, "wcschr");
    P(bsearch_, "bsearch"); P(setlocale_, "setlocale");
    P(vsp_, "__stdio_common_vsprintf"); P(vsp_s, "__stdio_common_vsprintf_s"); P(vsn_, "_vsnprintf");
    P(vsc_, "_vscprintf"); P(vs_, "vsprintf");
    P(vswp_, "__stdio_common_vswprintf"); P(vsnw_, "_vsnwprintf"); P(vscw_, "_vscwprintf");
    P(strchr_, "strchr"); P(strrchr_, "strrchr"); P(wcsrchr_, "wcsrchr"); P(strcpy_, "strcpy"); P(wcscpy_, "wcscpy");
#undef P
}

static unsigned hash(const unsigned char *p, size_t n)
{
    unsigned h = 2166136261u;
    while (n--) h = (h ^ *p++) * 16777619u;
    return h;
}

static int ncalls;
static int __cdecl cmp_int(const void *a, const void *b)
{
    ncalls++;
    return *(const int *)a - *(const int *)b;
}

static void memory(const char *dll, struct crt *c)
{
    static unsigned char a[9000], b[9000];
    unsigned h = 0;
    for (int i = 0; i < 9000; i++) a[i] = (unsigned char)(i * 13 + 1);
    for (size_t n = 0; n < 8200; n = n < 300 ? n + 1 : n * 5 / 4)
    {
        size_t off = n % 61, doff = n % 37;
        memset(b, 0x5a, sizeof b);
        c->memcpy_(b + doff, a + off, n);
        h = h * 31 + hash(b, n + 100);
        c->memmove_(b + doff + n % 13, b + doff, n);   /* overlap upwards */
        h = h * 31 + hash(b, n + 140);
        c->memmove_(b + doff, b + doff + n % 7, n);    /* downwards */
        h = h * 31 + hash(b, n + 140);
        c->memset_(b + off, (int)(n * 7 + 0x100), n);  /* only the low byte counts */
        h = h * 31 + hash(b, n + 140);
        if (n)
        {
            memcpy(b, a, n);
            b[(n * 3) / 4] ^= 0x81;
        }
        printf("mem %s %u %d %d %d", dll, (unsigned)n, c->memcmp_(a, b, n), c->memcmp_(b, a, n),
               c->memcmp_(a, a + 1, n));
        if (c->memchr_)
        {
            unsigned char *r = c->memchr_(a + off, a[off + n / 2], n);
            printf(" %d", r ? (int)(r - (a + off)) : -1);
            r = c->memchr_(a, 0x100 + a[n % 256], n);
            printf(" %d", r ? (int)(r - a) : -1);
        }
        printf(" %08x\n", h);
    }
    /* the return values */
    printf("ret %s %d %d\n", dll, c->memcpy_(b, a, 5) == b, c->memset_(b, 1, 0) == b);
}

static void strings(const char *dll, struct crt *c, const char *tag)
{
    static const char alpha[] = "aAbBmMzZ@[`{_09 \xc0\xe0\xc9\xe9\x80\xff";
    char s[2][80];
    WCHAR w[2][80];
    for (int i = 0; i < 2500; i++)
    {
        int n = rnd() % 70, cut = -1;
        size_t cnt;
        for (int k = 0; k < n; k++) s[0][k] = alpha[rnd() % (sizeof(alpha) - 1)];
        s[0][n] = 0;
        memcpy(s[1], s[0], sizeof s[0]);
        for (int k = 0; k < n; k++)
        {
            unsigned r = rnd() % 12;
            if (r == 0) s[1][k] ^= 0x20;
            else if (r == 1 && i % 3 == 0) s[1][k] = alpha[rnd() % (sizeof(alpha) - 1)];
        }
        if (i % 7 == 0 && n) s[1][cut = rnd() % n] = 0;
        for (int j = 0; j < 2; j++)
            for (int k = 0; k < 80; k++)
                w[j][k] = (WCHAR)(unsigned char)s[j][k] | (k % 9 == 4 && (unsigned char)s[j][k] >= 0x80 ? 0x100 : 0);
        cnt = (i % 5 == 0) ? (size_t)-1 : (i % 5 == 1) ? 0x80000000u : rnd() % 74;
        if (cnt > 0x7fffffff) cnt = 73;   /* above INT_MAX: the invalid-parameter handler's (not compared) */
        {
            const char *sa = s[0] + (i % 8 == 1), *sb = s[1] + (i % 8 == 1);
            printf("str %s %s %d %d %d %d %d,%d,%d,%d %d,%d", tag, dll, i, (int)c->strlen_(sa), (int)c->wcslen_(w[0] + (i & 1)),
                   c->strcmp_(sa, sb), c->strncmp_(sa, sb, cnt), c->wcscmp_(w[0], w[1]), c->wcsncmp_(w[0], w[1], cnt),
                   c->wcsncmp_(w[1], w[0], cnt), c->stricmp_(sa, sb), c->strnicmp_(sb, sa, cnt));
        }
        printf(" %d,%d", c->wcsicmp_(w[0], w[1]), c->wcsnicmp_(w[1], w[0], cnt));
        if (c->stricmp_l) printf(" %d,%d", c->stricmp_l(s[0], s[1], NULL), c->strnicmp_l(s[1], s[0], cnt, NULL));
        if (c->wcsicmp_l) printf(" %d,%d", c->wcsicmp_l(w[0], w[1], NULL), c->wcsnicmp_l(w[1], w[0], cnt, NULL));
        {
            WCHAR ch = w[0][n ? rnd() % n : 0];
            WCHAR *r = c->wcschr_(w[0] + (i & 1), ch), *z = c->wcschr_(w[0], 0), *q = c->wcschr_(w[0], 0x1234);
            printf(" %d %d %d", r ? (int)(r - w[0]) : -1, z ? (int)(z - w[0]) : -1, q ? (int)(q - w[0]) : -1);
        }
        {
            /* strchr/strrchr (int argument truncated to char: 0x100 | byte), wcsrchr, strcpy/wcscpy
               (including the in-place strcpy(p, p + k) old code does) */
            const char *sa = s[0] + (i & 7) % (n + 1);
            int ch = (unsigned char)s[0][n ? rnd() % n : 0] | (i % 4 == 0 ? 0x100 : 0);
            char *r1 = c->strchr_(sa, ch), *r2 = c->strrchr_(sa, ch), *r3 = c->strchr_(sa, 0), *r4 = c->strrchr_(sa, 0);
            char *r5 = c->strchr_(sa, 'q'), *r6 = c->strrchr_(sa, 'q');
            WCHAR wch = w[0][n ? rnd() % n : 0];
            WCHAR *r7 = c->wcsrchr_(w[0] + (i & 1), wch), *r8 = c->wcsrchr_(w[0], 0), *r9 = c->wcsrchr_(w[0], 0x1234);
            char cp[96];
            WCHAR wcp[96];
            int k = n ? rnd() % n : 0;
            memset(cp, 0x55, sizeof cp);
            memset(wcp, 0x55, sizeof wcp);
            printf(" %d,%d,%d,%d,%d,%d %d,%d,%d", r1 ? (int)(r1 - sa) : -1, r2 ? (int)(r2 - sa) : -1, r3 ? (int)(r3 - sa) : -1,
                   r4 ? (int)(r4 - sa) : -1, r5 ? (int)(r5 - sa) : -1, r6 ? (int)(r6 - sa) : -1,
                   r7 ? (int)(r7 - w[0]) : -1, r8 ? (int)(r8 - w[0]) : -1, r9 ? (int)(r9 - w[0]) : -1);
            printf(" %d", c->strcpy_(cp + (i & 3), s[0]) == cp + (i & 3));
            printf(",%d", c->wcscpy_(wcp + (i & 1), w[0]) == wcp + (i & 1));
            printf(",%08x,%08x", hash((unsigned char *)cp, sizeof cp), hash((unsigned char *)wcp, sizeof wcp));
            c->strcpy_(cp + (i & 3), cp + (i & 3) + k);
            printf(",%08x", hash((unsigned char *)cp, sizeof cp));
        }
        printf(" %d\n", cut);
    }
}

static void searches(const char *dll, struct crt *c)
{
    int t[300];
    for (int i = 0; i < 300; i++) t[i] = (i / 3) * 2;   /* duplicates: which one is found matters */
    for (int k = -1; k < 202; k += 1)
    {
        int *r;
        ncalls = 0;
        r = c->bsearch_(&k, t, 300 - (k & 3), sizeof(int), cmp_int);
        printf("bsearch %s %d %d %d\n", dll, k, r ? (int)(r - t) : -1, ncalls);
    }
}

/* printf family: the argument list is built as 8-byte slots and passed as the
 * va_list (a char * to such slots on aarch64 and x64 alike), so any format can take any values. */
static char pf_str[16] __attribute__((aligned(8))) = "hello world\0\0";
static WCHAR pf_wstr[] = L"wide \x263a\xe9 str";
static unsigned long long pf_slots[8];
static double pf_d = 1.5;

/* one call of each export this DLL has; output hashed with the return value */
static unsigned pf_call(struct crt *c, int fn, unsigned long long opt, size_t len, const char *fmt)
{
    char buf[96 + 32];   /* Wine's sprintf_s writes count + 1 bytes on an exact fit: the slack keeps the stack */
    int r = -99;
    memset(buf, 0x55, sizeof buf);
    switch (fn)
    {
    case 0: if (c->vsp_) r = c->vsp_(opt, len == 999 ? NULL : buf, len == 999 ? 0 : len, fmt, NULL, (va_list)pf_slots); break;
    case 1:
        if (c->vsp_s && len && len != 999)
        {
            r = c->vsp_s(opt, buf, len, fmt, NULL, (va_list)pf_slots);
            /* an error or an output that does not fit: Wine's copy keeps the truncated text, writes
               buf[len] and returns len on an exact fit; the UCRT (and vmmate) empty the buffer, call the
               invalid-parameter handler and return -1. Wine also "succeeds" after writing past
               count when a %c's padding did not fit (the ignored conversion error). Only "failed" is
               compared. */
            if (r < 0 || (size_t)r >= len || (unsigned char)buf[len] != 0x55) return 0xfa11edu;
        }
        break;
    case 2: if (c->vsn_) r = c->vsn_(len == 999 ? NULL : buf, len == 999 ? 0 : len, fmt, (va_list)pf_slots); break;
    case 3: if (c->vsc_) r = c->vsc_(fmt, (va_list)pf_slots); break;
    default:
    {
        /* the wide exports: the same format widened (ASCII) */
        WCHAR wbuf[96], wf[64];
        int i = 0;
        for (; fmt[i] && i < 63; i++) wf[i] = (unsigned char)fmt[i];
        wf[i] = 0;
        memset(wbuf, 0x55, sizeof wbuf);
        if (fn == 4 && c->vswp_) r = c->vswp_(opt, len == 999 ? NULL : wbuf, len == 999 ? 0 : len, wf, NULL, (va_list)pf_slots);
        if (fn == 5 && c->vsnw_) r = c->vsnw_(len == 999 ? NULL : wbuf, len == 999 ? 0 : len, wf, (va_list)pf_slots);
        if (fn == 6 && c->vscw_) r = c->vscw_(wf, (va_list)pf_slots);
        return hash((unsigned char *)wbuf, sizeof wbuf) * 31 + (unsigned)r;
    }
    }
    return hash((unsigned char *)buf, 97) * 31 + (unsigned)r;
}

static void pf_args(char conv, char size, int star_w, int star_p, int v)
{
    static const long long ints[] = { 0, 1, -1, 42, 0x7fffffff, -0x7fffffffLL - 1, 0x123456789abcdefLL, -1234567890123LL };
    int k = 0;
    if (star_w) pf_slots[k++] = (unsigned long long)(long long)(v & 1 ? -7 : 5);
    if (star_p) pf_slots[k++] = (unsigned long long)(long long)(v & 2 ? -1 : 2);
    if (conv == 's' || conv == 'S') pf_slots[k++] = v == 5 ? (ULONG_PTR)pf_wstr : v % 3 == 0 ? (ULONG_PTR)pf_str : v % 3 == 1 ? 0 : (ULONG_PTR)(pf_str + 12);
    else if (conv == 'c' || conv == 'C') pf_slots[k++] = v % 3 == 0 ? 'A' : v % 3 == 1 ? 0x1ff7a : 0;
    else if (strchr("aAeEfFgG", conv)) memcpy(&pf_slots[k++], &pf_d, 8);
    else pf_slots[k++] = (unsigned long long)ints[v % 8];
    (void)size;
    while (k < 8) pf_slots[k++] = 0;
}

static void printfs(const char *dll, struct crt *c)
{
    static const char *flags[] = { "", "-", "0", "+", " ", "#", "-0", "+0", "#0", "-#", "+ ", "0#-" };
    static const char *widths[] = { "", "1", "8", "*", "*3" };
    static const char *precs[] = { "", ".", ".0", ".3", ".*", ".20" };
    static const char *sizes[] = { "", "h", "l", "ll", "I64", "I", "I32", "z", "t", "j", "T", "w", "F", "N", "L", "hh", "Iq" };
    static const char convs[] = "diouxXpscSCfgy%";
    /* format, argument kinds: i int, w small int (width/precision), s string, c char, n int *, d double */
    static const char *fixed[][2] = {
        { "", "" }, { "plain text", "" }, { "%", "" }, { "%%", "" }, { "abc%", "" }, { "x=%d y=%d", "ii" },
        { "%s=%s", "ss" }, { "[%5s|%-5s]", "ss" }, { "%08x%08X", "ii" }, { "%#.0o", "i" }, { "%+.0d", "i" },
        { "%-#012x", "i" }, { "%0*d", "wi" }, { "%-0*.*d", "wwi" }, { "%c%c%c", "ccc" }, { "%lc", "c" },
        { "%hc", "c" }, { "%hs", "s" }, { "%ws", "s" }, { "%Ts", "s" }, { "%I64d %I32d", "ii" },
        { "%zd %td %jd", "iii" }, { "%Fs", "s" }, { "%Ns", "s" }, { "%lls", "s" }, { "%e", "d" }, { "%n", "n" },
        { "%3$d", "i" }, { "%.500d", "i" }, { "%2000d", "i" }, { "%.2000s", "s" }, { "%.400x", "i" },
        { "%*.*s", "wws" }, { "%q%d", "i" }, { "%-*s|%*c", "wsww" }, { "%I", "" }, { "%I6d", "i" }, { "%l", "" },
    };
    char fmt[64];
    int nfn = 0;
    for (int fn = 0; fn < 7; fn++)
    {
        static const int lens[] = { 999, 0, 1, 3, 8, 16, 40, 96 };
        static const unsigned long long opts[] = { 0, 1, 2, 3, 4, 8, 0x14, 0x20, 0x100 };
        if (!(fn == 0 ? (void *)c->vsp_ : fn == 1 ? (void *)c->vsp_s : fn == 2 ? (void *)c->vsn_ : fn == 3 ? (void *)c->vsc_
              : fn == 4 ? (void *)c->vswp_ : fn == 5 ? (void *)c->vsnw_ : (void *)c->vscw_)) continue;
        nfn++;
        /* the count-only exports (_vscprintf, _vscwprintf) are _vsnprintf with NULL: the fixed formats cover them */
        for (int f = 0; f < 12 && fn != 3 && fn != 6; f++)
            for (int w = 0; w < 5; w++)
                for (int p = 0; p < 6; p++)
                {
                    unsigned h = 0;
                    for (int s = 0; s < 17; s++)
                        for (const char *cv = convs; *cv; cv++)
                        {
                            /* ucrtbase hh + integer: the UCRT's char (vmmate) vs Wine's short */
                            if (!strcmp(sizes[s], "hh") && strchr("diouxX", *cv) && !strcmp(dll, "ucrtbase.dll")) continue;
                            snprintf(fmt, sizeof fmt, "<%%%s%s%s%s%c>", flags[f], widths[w], precs[p], sizes[s], *cv);
                            /* half the values per format on ucrtbase, a quarter on msvcrt (Wine's msvcrt pads one
                               character per callback: the reference run must stay under the harness's 180 s) */
                            for (int v = (f + w + p + s) & (fn < 2 || fn == 4 ? 1 : 3); v < 8; v += (fn < 2 || fn == 4 ? 2 : 4))
                            {
                                pf_args(*cv, 0, w >= 3, p == 4, v);
                                h = h * 33 + pf_call(c, fn, (unsigned long long)(v & 1) * 8 + (unsigned long long)(v & 2) * 2, 96, fmt);
                            }
                        }
                    printf("printf %s fn%d %s|%s|%s %08x\n", dll, fn, flags[f], widths[w], precs[p], h);
                }
        for (int i = 0; i < (int)(sizeof fixed / sizeof *fixed); i++)
            for (int l = 0; l < 8; l++)
            {
                unsigned h = 0;
                for (int o = 0; o < 9; o++)
                    for (int v = 0; v < 8; v++)
                    {
                        static const long long ints[] = { 0, 1, -1, 42, 0x7fffffff, -0x7fffffffLL - 1, 0x123456789abcdefLL, -9 };
                        int dummy = 0;
                        for (int k = 0; k < 8; k++)
                        {
                            char t = fixed[i][1][k < (int)strlen(fixed[i][1]) ? k : 0];
                            int u = (v + k) % 8;
                            pf_slots[k] = t == 'w' ? (unsigned long long)(long long)(u & 1 ? -u : u * 3)
                                        : t == 's' ? (u % 3 == 0 ? (ULONG_PTR)pf_str : u % 3 == 1 ? 0 : (ULONG_PTR)(pf_str + 12))
                                        : t == 'c' ? (unsigned long long)(u % 3 == 0 ? 'A' : u % 3 == 1 ? 0x1ff7a : 0)
                                        : t == 'n' ? (ULONG_PTR)&dummy
                                        : t == 'd' ? 0x3ff8000000000000ULL : (unsigned long long)ints[u];
                        }
                        /* Wine's wide printf allocates max_len bytes for max_len units: an integer precision
                           over ~21 overflows its heap; not on the wide exports */
                        if (fn >= 4 && (strstr(fixed[i][0], ".500") || strstr(fixed[i][0], ".400"))) continue;
                        h = h * 33 + pf_call(c, fn, opts[o], lens[l], fixed[i][0]) + dummy;
                    }
                printf("printf %s fn%d fixed%d len%d %08x\n", dll, fn, i, lens[l], h);
            }
        {
            char out[96];
            pf_slots[0] = 42; pf_slots[1] = (ULONG_PTR)pf_str; pf_slots[2] = 0x7f; pf_slots[3] = (ULONG_PTR)-5;
            memset(out, 0, sizeof out);
            if (fn == 0) c->vsp_(0, out, sizeof out, "a%05d|%-12s|%#x|%+i|%p", NULL, (va_list)pf_slots);
            else if (fn == 1) c->vsp_s(0, out, sizeof out, "a%05d|%-12s|%#x|%+i|%p", NULL, (va_list)pf_slots);
            else if (fn == 2) c->vsn_(out, sizeof out, "a%05d|%-12s|%#x|%+i|%p", (va_list)pf_slots);
            printf("printf %s fn%d text '%s'\n", dll, fn, out);
            if (fn == 2 && c->vs_)
            {
                static const char *vf[] = { "a%05d|%-12s|%#x|%+i|%p", "%s", "%c%3c", "%y%s", "%e", "%ls" };
                for (int i = 0; i < 6; i++)
                {
                    int r;
                    memset(out, 0x55, sizeof out);
                    pf_slots[0] = i == 1 || i == 3 || i == 5 ? (ULONG_PTR)pf_str : 42;
                    r = c->vs_(out, vf[i], (va_list)pf_slots);
                    printf("printf %s vsprintf %d %d %08x\n", dll, i, r, hash((unsigned char *)out, sizeof out));
                }
            }
        }
    }
    printf("printf %s fns %d\n", dll, nfn);
}

static double now_ns(void)
{
    static LARGE_INTEGER f;
    LARGE_INTEGER c;
    if (!f.QuadPart) QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&c);
    return (double)c.QuadPart * 1e9 / (double)f.QuadPart;
}

#define BENCH(name, n, body)                                                 \
    do {                                                                     \
        double best = 1e30;                                                  \
        long iters = (n) / 20;                                               \
        for (int r = 0; r < 30; r++) {                                       \
            double t0 = now_ns();                                            \
            for (long i = 0; i < iters; i++) { body; }                       \
            double dt = (now_ns() - t0) / iters;                             \
            if (dt < best) best = dt;                                        \
        }                                                                    \
        printf("time %s %s %.1f\n", dll, name, best);                       \
    } while (0)

static void bench(const char *dll, struct crt *c)
{
    static char a[1 << 20], b[1 << 20];
    static WCHAR wl[64] = L"C:\\Program Files\\Endless Sky\\data\\ships.txt";
    volatile size_t sink = 0;
    int t[1024];
    for (int i = 0; i < 1024; i++) t[i] = i;
    memset(a, 'x', sizeof a - 1);
    BENCH("memcpy_16", 400000, c->memcpy_(b, a, 16));
    BENCH("memcpy_256", 400000, c->memcpy_(b, a, 256));
    BENCH("memcpy_4096", 100000, c->memcpy_(b, a, 4096));
    BENCH("memcpy_65536", 10000, c->memcpy_(b, a, 65536));
    BENCH("memcpy_1M", 400, c->memcpy_(b, a, 1 << 20));
    BENCH("memmove_4096_overlap", 100000, c->memmove_(b + 1, b, 4096));
    BENCH("memset_256", 400000, c->memset_(b, 1, 256));
    BENCH("memset_65536", 10000, c->memset_(b, 1, 65536));
    BENCH("memset0_4096", 100000, c->memset_(b, 0, 4096));
    BENCH("memset0_65536", 10000, c->memset_(b, 0, 65536));
    BENCH("memcmp_256", 400000, sink += c->memcmp_(a, a + 1, 256));
    a[200] = 0;
    BENCH("strlen_200", 400000, sink += c->strlen_(a));
    BENCH("strcmp_200", 200000, sink += c->strcmp_(a, a + 1));
    a[200] = 'x';
    BENCH("wcslen_44", 400000, sink += c->wcslen_(wl));
    BENCH("wcschr_44", 400000, sink += (size_t)c->wcschr_(wl, L't'));
    BENCH("wcsrchr_44", 400000, sink += (size_t)c->wcsrchr_(wl, L'\\'));
    {
        static char path[64] = "C:\\Program Files\\Endless Sky\\data\\ships.txt", cp[64];
        static WCHAR wcp[64];
        BENCH("strchr_44", 400000, sink += (size_t)c->strchr_(path, 't'));
        BENCH("strrchr_44", 400000, sink += (size_t)c->strrchr_(path, '\\'));
        BENCH("strcpy_44", 400000, sink += (size_t)c->strcpy_(cp, path));
        BENCH("wcscpy_44", 400000, sink += (size_t)c->wcscpy_(wcp, wl));
        a[200] = 0;
        BENCH("strchr_200", 200000, sink += (size_t)c->strchr_(a, 'q'));
        a[200] = 'x';
    }
    BENCH("_stricmp_8", 400000, sink += c->stricmp_("TreeView", "treeview"));
    BENCH("_strnicmp_32", 400000, sink += c->strnicmp_("Software\\Microsoft\\Windows\\Cur", "SOFTWARE\\MICROSOFT\\WINDOWS\\CUR", 32));
    BENCH("_wcsicmp_8", 400000, sink += c->wcsicmp_(L"TreeView", L"treeview"));
    BENCH("_wcsnicmp_44", 200000, sink += c->wcsnicmp_(wl, L"c:\\program files\\endless sky\\data\\ships.txt", 44));
    {
        /* A long path, non-ASCII differences in "C" and in German (the NLS table) */
        static const WCHAR p1[] = L"C:\\Users\\Public\\Documents\\Endless Sky\\Plugins\\Data\\Ships\\x.txt";
        static const WCHAR p2[] = L"c:\\users\\public\\documents\\endless sky\\plugins\\data\\ships\\X.TXT";
        static const WCHAR u1[] = L"Data\\\x00dc" L"bersicht\\\x0421\x043f\x0438\x0441\x043e\x043a.txt";
        static const WCHAR u2[] = L"data\\\x00fc" L"bersicht\\\x0441\x043f\x0438\x0441\x043e\x043a.TXT";
        BENCH("_wcsicmp_path64", 200000, sink += c->wcsicmp_(p1, p2));
        BENCH("_wcsicmp_nonascii_c", 200000, sink += c->wcsicmp_(u1, u2));
        if (c->setlocale_ && c->setlocale_(LC_ALL, "German_Germany.1252"))
        {
            BENCH("_wcsicmp_nonascii_de", 200000, sink += c->wcsicmp_(u1, u2));
            BENCH("_wcsicmp_8_de", 400000, sink += c->wcsicmp_(L"TreeView", L"treeview"));
            c->setlocale_(LC_ALL, "C");
        }
    }
    {
        int k = 777;
        BENCH("bsearch_1024", 400000, sink += (size_t)c->bsearch_(&k, t, 1024, sizeof(int), cmp_int));
    }
    {
        static char out[256];
        pf_slots[0] = 1234; pf_slots[1] = (ULONG_PTR)pf_str; pf_slots[2] = 0xbeef; pf_slots[3] = (ULONG_PTR)-77;
        if (c->vsp_)
        {
            BENCH("vsprintf_d", 200000, sink += c->vsp_(0, out, sizeof out, "%d", NULL, (va_list)pf_slots));
            BENCH("vsprintf_mix", 100000, sink += c->vsp_(0, out, sizeof out, "id=%d name=%s at %08x (%+d)", NULL, (va_list)pf_slots));
            BENCH("vsprintf_s_mix", 100000, sink += c->vsp_s(0, out, sizeof out, "id=%d name=%s at %08x (%+d)", NULL, (va_list)pf_slots));
            BENCH("vsprintf_count", 100000, sink += c->vsp_(2, NULL, 0, "%s/%d/%x", NULL, (va_list)(pf_slots + 1)));
        }
        if (c->vswp_)
        {
            static WCHAR wout[256];
            pf_slots[1] = (ULONG_PTR)pf_wstr;
            BENCH("vswprintf_mix", 100000, sink += c->vswp_(4, wout, 256, L"id=%d name=%s at %08x (%+d)", NULL, (va_list)pf_slots));
            pf_slots[1] = (ULONG_PTR)pf_str;
        }
        if (c->vsn_)
        {
            BENCH("vsnprintf_d", 200000, sink += c->vsn_(out, sizeof out, "%d", (va_list)pf_slots));
            BENCH("vsnprintf_mix", 100000, sink += c->vsn_(out, sizeof out, "id=%d name=%s at %08x (%+d)", (va_list)pf_slots));
            BENCH("vsnprintf_pad", 100000, sink += c->vsn_(out, sizeof out, "%-40s|%20d", (va_list)(pf_slots + 1)));
        }
    }
}

static void __cdecl ipm_quiet(const wchar_t *e, const wchar_t *f, const wchar_t *fn, unsigned line, uintptr_t r)
{
    (void)e; (void)f; (void)fn; (void)line; (void)r;
}

int main(int argc, char **argv)
{
    fprintf(stderr, "pid=%lu\n", (unsigned long)GetCurrentProcessId()); /* module-harness: this process's counters */
    static const char *locs[] = { "English_United States.1252", "Japanese_Japan.932" };
    struct crt c[2];
    int dobench = argc > 1 && !strcmp(argv[1], "bench");
    setvbuf(stdout, NULL, _IONBF, 0);
    for (int d = 0; d < 2; d++)
    {
        HMODULE m = LoadLibraryA(dlls[d]);
        if (!m) { printf("%s absent\n", dlls[d]); return 1; }
        load(&c[d], m);
        {
            /* the printf corpus reaches the invalid-parameter handler (sprintf_s, bad conversions) */
            typedef void *(__cdecl *pipm_t)(void *);
            pipm_t set = (pipm_t)GetProcAddress(m, "_set_invalid_parameter_handler");
            if (set) set((void *)ipm_quiet);
        }
        if (!c[d].memcpy_ || !c[d].stricmp_ || !c[d].bsearch_) { printf("%s: exports missing\n", dlls[d]); return 1; }
    }
    for (int d = 0; d < 2; d++)
    {
        if (dobench) { bench(dlls[d], &c[d]); continue; }
        memory(dlls[d], &c[d]);
        strings(dlls[d], &c[d], "C");
        searches(dlls[d], &c[d]);
        printfs(dlls[d], &c[d]);
    }
    if (!dobench)
        for (int l = 0; l < 2; l++)
            for (int d = 0; d < 2; d++)
            {
                printf("setlocale %s %s\n", dlls[d], c[d].setlocale_(LC_ALL, locs[l]) ? "ok" : "fail");
                strings(dlls[d], &c[d], locs[l]);
            }
    printf("impl=%s\n", GetModuleHandleA("vmmate_ucrtbase_arm64.dll") || GetModuleHandleA("vmmate_msvcrt_arm64.dll") ? "arm64"
                        : GetModuleHandleA("vmmate_ucrtbase_ec.dll") || GetModuleHandleA("vmmate_msvcrt_ec.dll") ? "ec"
                        : "wine");
    return 0;
}
