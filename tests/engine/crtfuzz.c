/* CRT differential fuzzer (scripts/crt-fuzz.py): random calls to every export
 * vmmate-crt serves (memory, string, case-insensitive, bsearch, the printf family with random
 * formats and arguments) under random locales, made on vmmate's DLL (ucrtbase.dll,
 * msvcrt.dll) and on Wine's copy (ucrtbase_wine.dll, msvcrt_wine.dll) in the same process
 * with identical inputs. Compared: the return value, every output byte (and the bytes after
 * it), errno and the invalid-parameter-handler calls.
 *
 *   crtfuzz.exe diff SEED ITERS    native faces: ours against Wine's copy (Wine's copy absent:
 *                                  the DLL against itself, the harness's reference run)
 *   crtfuzz.exe trace SEED ITERS   one DLL, a hash per 1000 cases (i386: two runs, e.g. the
 *                                  emulator's native CRT binding on and off, must print the same)
 *   crtfuzz.exe heapprobe          does Wine's copy still overrun the heap on a wide integer wider
 *                                  than 32 characters (engine patch 0218)? Without
 *                                  CRTFUZZ_WINE_WIDE_INT_HEAP=0, such calls run on ours only.
 * Every heap of the process is validated after each case ("HEAPBAD <dll> case N", exit 3).
 *
 * Output: "fuzz <dll> <family> execs N mismatches M", "known <dll> <class> N" (Wine's
 * documented divergences from Microsoft's behaviour, where vmmate follows Microsoft), one
 * "MISMATCH ..." line per mismatch (the first 40 per family), "done".
 * Built for aarch64, x86-64 (ARM64EC) and i386. */
#include <windows.h>
#include <stdio.h>
#include <string.h>
#include <stdarg.h>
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
typedef int (__cdecl *cmpfn_t)(const void *, const void *);
typedef void *(__cdecl *pbs_t)(const void *, const void *, size_t, size_t, cmpfn_t);
typedef char *(__cdecl *psetloc_t)(int, const char *);
typedef void *(__cdecl *pcreloc_t)(int, const char *);
typedef void (__cdecl *pfreeloc_t)(void *);
typedef int *(__cdecl *perrno_t)(void);
typedef void (__cdecl *iph_t)(const wchar_t *, const wchar_t *, const wchar_t *, unsigned, uintptr_t);
typedef iph_t (__cdecl *psetiph_t)(iph_t);
typedef unsigned (__cdecl *pseto_t)(unsigned);
typedef int (__cdecl *pvsp_t)(unsigned long long, char *, size_t, const char *, void *, va_list);
typedef int (__cdecl *pvswp_t)(unsigned long long, WCHAR *, size_t, const WCHAR *, void *, va_list);
typedef int (__cdecl *pvsn_t)(char *, size_t, const char *, va_list);
typedef int (__cdecl *pvsnl_t)(char *, size_t, const char *, void *, va_list);
typedef int (__cdecl *pvs_t)(char *, const char *, va_list);
typedef int (__cdecl *pvsc_t)(const char *, va_list);
typedef int (__cdecl *pvsnw_t)(WCHAR *, size_t, const WCHAR *, va_list);
typedef int (__cdecl *pvsnwl_t)(WCHAR *, size_t, const WCHAR *, void *, va_list);
typedef int (__cdecl *pvsw_t)(WCHAR *, const WCHAR *, va_list);
typedef int (__cdecl *pvscw_t)(const WCHAR *, va_list);

struct crt
{
    HMODULE m;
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
    pcreloc_t create_locale_;
    pfreeloc_t free_locale_;
    perrno_t errno_;
    psetiph_t setiph;
    pseto_t set_output_format;
    /* ucrtbase */
    pvsp_t vsp, vsp_s;
    pvswp_t vswp;
    /* msvcrt */
    pvsn_t vsn, vsn2;
    pvsnl_t vsnl;
    pvs_t vs;
    pvsc_t vsc;
    pvsnw_t vsnw;
    pvsnwl_t vsnwl;
    pvsw_t vsw1, vsw2;
    pvscw_t vscw;
};

static void load(struct crt *c, HMODULE m)
{
    memset(c, 0, sizeof *c);
    c->m = m;
#define P(f, n) c->f = (void *)GetProcAddress(m, n)
    P(memcpy_, "memcpy"); P(memmove_, "memmove"); P(memset_, "memset"); P(memcmp_, "memcmp");
    P(memchr_, "memchr"); P(strlen_, "strlen"); P(wcslen_, "wcslen"); P(strcmp_, "strcmp");
    P(stricmp_, "_stricmp"); P(strncmp_, "strncmp"); P(strnicmp_, "_strnicmp"); P(stricmp_l, "_stricmp_l");
    P(strnicmp_l, "_strnicmp_l"); P(wcscmp_, "wcscmp"); P(wcsicmp_, "_wcsicmp"); P(wcsncmp_, "wcsncmp");
    P(wcsnicmp_, "_wcsnicmp"); P(wcsicmp_l, "_wcsicmp_l"); P(wcsnicmp_l, "_wcsnicmp_l"); P(wcschr_, "wcschr");
    P(wcsrchr_, "wcsrchr"); P(strchr_, "strchr"); P(strrchr_, "strrchr"); P(strcpy_, "strcpy");
    P(wcscpy_, "wcscpy"); P(bsearch_, "bsearch"); P(setlocale_, "setlocale"); P(create_locale_, "_create_locale"); P(free_locale_, "_free_locale"); P(errno_, "_errno");
    P(setiph, "_set_invalid_parameter_handler"); P(set_output_format, "_set_output_format");
    P(vsp, "__stdio_common_vsprintf"); P(vsp_s, "__stdio_common_vsprintf_s"); P(vswp, "__stdio_common_vswprintf");
    P(vsn, "_vsnprintf"); P(vsn2, "vsnprintf"); P(vsnl, "_vsnprintf_l"); P(vs, "vsprintf"); P(vsc, "_vscprintf");
    P(vsnw, "_vsnwprintf"); P(vsnwl, "_vsnwprintf_l"); P(vsw1, "_vswprintf"); P(vsw2, "vswprintf");
    P(vscw, "_vscwprintf");
#undef P
}

/* ---- random ---- */
static unsigned long long rs;
static unsigned long long r64(void)
{
    rs ^= rs >> 12; rs ^= rs << 25; rs ^= rs >> 27;
    return rs * 2685821657736338717ULL;
}
static unsigned rn(unsigned n) { return n ? (unsigned)((r64() >> 33) % n) : 0; }
static int chance(unsigned pct) { return rn(100) < pct; }

static unsigned fnv(const void *p, size_t n, unsigned h)
{
    const unsigned char *b = p;
    while (n--) h = (h ^ *b++) * 16777619u;
    return h;
}

/* ---- the call record ---- */
#define OUTSZ 40000
struct res
{
    long long ret;
    int err, ipm, nval;
    size_t outlen; /* bytes of out compared */
    unsigned char out[OUTSZ];
};
static int ipm_calls;
static void __cdecl ipm_count(const wchar_t *e, const wchar_t *f, const wchar_t *fn, unsigned line, uintptr_t r)
{
    (void)e; (void)f; (void)fn; (void)line; (void)r;
    ipm_calls++;
}

static int trace_mode, verbose, dry;
static long long skip_to; /* debugging: cases before this index are generated, not run */
static unsigned trace_hash = 2166136261u;
static struct res R[2];
static struct crt *errno_crt;

static void begin(struct res *r)
{
    ipm_calls = 0;
    *errno_crt->errno_() = 0x1234;
    r->nval = -7;
}
static void end(struct res *r)
{
    r->err = *errno_crt->errno_();
    r->ipm = ipm_calls;
}

/* ---- mismatch reporting ---- */
#define NFAM 3
static const char *famname[NFAM] = { "mem", "str", "printf" };
static long long execs[NFAM], mism[NFAM], printed[NFAM];
static const char *dllname;
#define NKNOWN 9
static const char *knownname[NKNOWN] = { "sign-only", "sprintf_s-wine-overrun", "nullbuf-count", "hh-char",
                                         "negative-float-precision", "msvcrt-17-digits", "turkish-i", "wine-wide-int-heap",
                                         "wine-char-pad-count" };
static long long known[NKNOWN];

static void esc(const unsigned char *p, size_t n, int wide)
{
    for (size_t i = 0; i < n; i += wide ? 2 : 1)
    {
        unsigned c = wide ? (unsigned)(p[i] | p[i + 1] << 8) : p[i];
        if (c >= 0x20 && c < 0x7f && c != '\\' && c != '|') putchar((int)c);
        else if (wide && c > 0xff) printf("\\u%04x", c);
        else printf("\\x%02x", c);
    }
}

static char what[512];

/* compare R[0] (ours) with R[1] (Wine's); returns 1 when equal */
static int same(void)
{
    return R[0].ret == R[1].ret && R[0].err == R[1].err && R[0].ipm == R[1].ipm && R[0].nval == R[1].nval
           && R[0].outlen == R[1].outlen && !memcmp(R[0].out, R[1].out, R[0].outlen);
}

static void report(int fam, int wide)
{
    size_t k = 0;
    mism[fam]++;
    if (printed[fam]++ >= 40) return;
    while (k < R[0].outlen && R[0].out[k] == R[1].out[k]) k++;
    printf("MISMATCH %s %s %s | ours ret=%lld errno=%d ipm=%d n=%d | wine ret=%lld errno=%d ipm=%d n=%d | at %u",
           dllname, famname[fam], what, R[0].ret, R[0].err, R[0].ipm, R[0].nval, R[1].ret, R[1].err, R[1].ipm,
           R[1].nval, (unsigned)k);
    if (k < R[0].outlen)
    {
        size_t s = k > 16 ? k - 16 : 0, e = k + 48 < R[0].outlen ? k + 48 : R[0].outlen;
        if (wide) s &= ~(size_t)1, e &= ~(size_t)1;
        printf(" | ours '");
        esc(R[0].out + s, e - s, wide);
        printf("' | wine '");
        esc(R[1].out + s, e - s, wide);
        printf("'");
    }
    printf("\n");
}

static void finish(int fam, int wide)
{
    execs[fam]++;
    if (trace_mode)
    {
        trace_hash = fnv(&R[0].ret, sizeof R[0].ret, trace_hash);
        trace_hash = fnv(&R[0].err, sizeof(int) * 3, trace_hash);
        trace_hash = fnv(R[0].out, R[0].outlen, trace_hash);
        return;
    }
    if (!same()) report(fam, wide);
}

/* ---- memory and string family ---- */
static const char alpha[] = "aAbBiIzZmM09 _@[`{~\x80\xc0\xe0\xc9\xe9\xdd\xfd\xff\xa1\x8a\x9a";
static const WCHAR walpha[] = { 'a', 'A', 'b', 'I', 'i', 'z', 'Z', '0', ' ', '@', '[', '`', '{', 0xc0, 0xe0, 0xc9, 0xe9,
                                0xff, 0x178, 0x130, 0x131, 0x391, 0x3b1, 0x410, 0x430, 0xff21, 0xff41, 0x263a, 0xd800, 0 };

static unsigned char sa[2][700], sdst[2][2400];
static WCHAR wa[2][700];
static int key_calls;
static int __cdecl cmp_int(const void *a, const void *b)
{
    key_calls++;
    return *(const int *)a - *(const int *)b;
}

static void fill_strings(void)
{
    int n = (int)rn(chance(10) ? 600 : 80);
    for (int k = 0; k < 700; k++) sa[0][k] = (unsigned char)alpha[rn(sizeof alpha - 1)];
    for (int k = 0; k < 700; k++) wa[0][k] = walpha[rn(sizeof walpha / sizeof *walpha - 1)];
    sa[0][n] = 0;
    wa[0][n] = 0;
    memcpy(sa[1], sa[0], sizeof sa[0]);
    memcpy(wa[1], wa[0], sizeof wa[0]);
    /* the second string: case flips, substitutions, a cut */
    for (int k = 0; k < n; k++)
    {
        unsigned r = rn(14);
        if (r == 0) sa[1][k] ^= 0x20, wa[1][k] ^= 0x20;
        else if (r == 1) sa[1][k] = (unsigned char)alpha[rn(sizeof alpha - 1)], wa[1][k] = walpha[rn(29)];
    }
    if (chance(15) && n) sa[1][rn(n)] = 0, wa[1][rn(n)] = 0;
    if (chance(5)) sa[1][n] = 'x', sa[1][n + 1 + rn(50)] = 0, wa[1][n] = 'x', wa[1][n + 1 + rn(50)] = 0;
    sa[0][699] = sa[1][699] = 0;
    wa[0][699] = wa[1][699] = 0;
}

static size_t rcount(void)
{
    switch (rn(8))
    {
    case 0: return 0;
    case 1: return (size_t)-1 >> (chance(50) ? 1 : 0) >> (sizeof(size_t) == 8 ? 33 : 1); /* INT_MAX-ish */
    case 2: return chance(20) ? (size_t)0x80000000u : (size_t)INT_MAX;
    default: return rn(90);
    }
}

#define PTR_OFF(p, base) ((p) ? (long long)((const char *)(p) - (const char *)(base)) : -1LL)

/* a locale of Wine's copy that is not the thread's, for the wide _l forms */
static void *case_loc;

static void strmem_case(struct crt *c[2], int nc)
{
    int fn = (int)rn(27);
    int fam = fn < 6 ? 0 : 1;
    size_t cnt = rcount();
    int o1 = (int)rn(8), o2 = (int)rn(8), ch = 0;
    int nulls = chance(4) ? 1 + (int)rn(2) : 0;
    fill_strings();
    if (fn >= 6 && fn < 14 && chance(5)) cnt = 0x80000000u + rn(5); /* above INT_MAX */
    ch = chance(70) ? sa[0][rn(80)] : (int)rn(0x400);
    /* every random draw before the calls: both sides see the same inputs */
    int ra = chance(50) ? (int)rn(30) : 0, rb = (int)rn(3) << 8, rk = (int)rn(40);
    WCHAR wch = (WCHAR)(chance(60) ? wa[0][rn(80)] : rn(0x10000));
    int bk = (int)rn(300) - 5, bn = (int)rn(300), bsz = chance(3) ? 0 : 4, bdiv = 1 + (int)rn(4);
    snprintf(what, sizeof what, "fn%d cnt=%llu o=%d,%d ch=%#x nulls=%d s='%.40s'", fn, (unsigned long long)cnt, o1, o2, ch,
             nulls, (const char *)sa[0]);
    if (dry) return;
    if (verbose) printf("case %s\n", what);
    for (int i = 0; i < nc; i++)
    {
        struct crt *x = c[i];
        struct res *r = &R[i];
        const char *a = (const char *)sa[0] + o1 % 3, *b = (const char *)sa[1] + o2 % 3;
        const WCHAR *wa0 = wa[0] + o1 % 3, *wb = wa[1] + o2 % 3;
        unsigned char *d = sdst[i];
        size_t n = cnt > 650 ? 650 : cnt;
        memset(d, 0xa5, sizeof sdst[i]);
        memcpy(d, sa[0], 700);
        memcpy(d + 700, wa[0], 600);
        r->outlen = 0;
        begin(r);
        r->ret = 0;
        if (nulls == 1) a = NULL, wa0 = NULL;
        if (nulls == 2) b = NULL, wb = NULL;
        switch (fn)
        {
        /* memory: always valid ranges (no NULL) */
        case 0: r->ret = PTR_OFF(x->memcpy_(d + o1, d + 300 + o2 * 7 % 41, n), d); r->outlen = 2400; break;
        case 1: r->ret = PTR_OFF(x->memmove_(d + o1 + ra, d + o2 * 3, n), d); r->outlen = 2400; break;
        case 2: r->ret = PTR_OFF(x->memset_(d + o1, ch | rb, n), d); r->outlen = 2400; break;
        case 3: r->ret = x->memcmp_(sa[0] + o1, sa[1] + o1, n > 690 ? 690 : n); break;
        case 4: r->ret = PTR_OFF(x->memchr_(sa[0] + o1, ch, n > 690 ? 690 : n), sa[0]); break;
        case 5: r->ret = (long long)x->strlen_((const char *)sa[0] + o1) * 1000 + (long long)x->wcslen_(wa[0] + o2); break;
        /* case-insensitive family: NULLs and huge counts allowed (the invalid-parameter handler's) */
        case 6: r->ret = x->stricmp_(a, b); break;
        case 7: r->ret = x->strnicmp_(a, b, cnt); break;
        case 8: r->ret = x->stricmp_l ? x->stricmp_l(a, b, NULL) : 0; break;
        case 9: r->ret = x->strnicmp_l ? x->strnicmp_l(a, b, cnt, NULL) : 0; break;
        case 10: r->ret = x->wcsicmp_(wa0, wb); break;
        case 11: r->ret = x->wcsnicmp_(wa0, wb, cnt); break;
        /* the wide _l forms: the thread's locale (NULL) or another one */
        case 12: r->ret = x->wcsicmp_l ? x->wcsicmp_l(wa0, wb, rk & 1 ? case_loc : NULL) : 0; break;
        case 13: r->ret = x->wcsnicmp_l ? x->wcsnicmp_l(wa0, wb, cnt, rk & 1 ? case_loc : NULL) : 0; break;
        /* the rest: valid strings */
        case 14: r->ret = x->strcmp_((const char *)sa[0] + o1 % 3, (const char *)sa[1] + o2 % 3); break;
        case 15: r->ret = x->strncmp_((const char *)sa[0] + o1 % 3, (const char *)sa[1] + o2 % 3, cnt); break;
        case 16: r->ret = x->wcscmp_(wa[0] + o1 % 3, wa[1] + o2 % 3); break;
        case 17: r->ret = x->wcsncmp_(wa[0] + o1 % 3, wa[1] + o2 % 3, cnt); break;
        case 18: r->ret = PTR_OFF(x->wcschr_(wa[0] + o1, wch), wa[0]); break;
        case 19: r->ret = PTR_OFF(x->wcsrchr_(wa[0] + o1, wch), wa[0]); break;
        case 20: r->ret = PTR_OFF(x->strchr_((const char *)sa[0] + o1, ch), sa[0]); break;
        case 21: r->ret = PTR_OFF(x->strrchr_((const char *)sa[0] + o1, ch), sa[0]); break;
        case 22: r->ret = PTR_OFF(x->strcpy_((char *)d + 800 + o1, (const char *)sa[0] + o2), d); r->outlen = 2400; break;
        case 23: r->ret = PTR_OFF(x->wcscpy_((WCHAR *)(d + 700) + o1, wa[1] + o2), d); r->outlen = 2400; break;
        case 24: /* in place, forwards (old code's strcpy(p, p + k)) */
            r->ret = PTR_OFF(x->strcpy_((char *)d + o1, (char *)d + o1 + rk), d); r->outlen = 2400; break;
        case 25:
        case 26:
        {
            static int t[400];
            int k = bk, nn = bn, sz = bsz;
            /* never a NULL comparator: Wine's bsearch wraps it for bsearch_s and calls NULL (the
               CRT's documented answer is the invalid-parameter handler and NULL; vmmate declines
               it to Wine) */
            cmpfn_t cf = cmp_int;
            for (int j = 0; j < 400; j++) t[j] = (j / bdiv) * 2;
            key_calls = 0;
            r->ret = PTR_OFF(x->bsearch_(&k, t, (size_t)nn, (size_t)sz, cf), t) * 10000 + key_calls;
            snprintf(what, sizeof what, "bsearch key=%d n=%d size=%d cmp=%d", k, nn, sz, cf != NULL);
            break;
        }
        }
        end(r);
        memcpy(r->out, d, r->outlen);
    }
    if (!trace_mode && nc == 2 && !same() && R[0].outlen == R[1].outlen && !memcmp(R[0].out, R[1].out, R[0].outlen)
        && R[0].err == R[1].err && R[0].ipm == R[1].ipm
        && ((R[0].ret < 0 && R[1].ret < 0) || (R[0].ret > 0 && R[1].ret > 0)) && (fn == 3 || (fn >= 6 && fn <= 17)))
    {
        /* the comparison functions: Microsoft documents only the sign */
        known[0]++;
        execs[fam]++;
        return;
    }
    finish(fam, 0);
}

/* ---- printf family ---- */

/* argument kinds the format consumes, in order (a mirror of the CRT parser: Wine's pf_printf) */
enum { K_INT, K_I64, K_DBL, K_STR, K_NPTR, K_PTR };
struct spec { int kind[64]; int n; int hh_int, negprec_float, has_float, star_slot[64];
              /* integer conversions, as Wine's parser reads them: the field length and precision
                 (literal, or the star argument's slot), the flags that turn %#0x's width into a
                 precision (Wine's wide-integer heap overrun, wine_int_heap) */
              int nint, i_wslot[64], i_wlit[64], i_wnd[64], i_pslot[64], i_plit[64], i_hex_alt_pad[64], i_left[64];
              /* every valid conversion: its '%' and end in the format, its argument slots, a float
                 (piece_equiv); partial: the parse stopped before the format's end */
              int nconv, c_pct[64], c_end[64], c_slot0[64], c_slot1[64], c_float[64], partial;
              /* a conversion vmmate may hand to Wine whole (a string or char, %n, an invalid one) */
              int may_decline; };

static void parse_kinds(const WCHAR *f, int ucrt, int legacy_compat, struct spec *s)
{
    const WCHAR *p = f;
    memset(s, 0, sizeof *s);
    while (*p)
    {
        int idouble = 0, inative = 0, hh = 0, prec_slot = -1, wslot = -1, wlit = 0, plit = -1;
        int alt = 0, pad = 0, left = 0, wnd = 0, pct = (int)(p - f), slot0 = s->n;
        if (*p != '%') { p++; continue; }
        p++;
        if (*p == '%') { p++; continue; }
        while (*p == '+' || *p == ' ' || *p == '-' || *p == '0' || *p == '#')
        {
            alt |= *p == '#', pad |= *p == '0', left |= *p == '-';
            p++;
        }
        if (*p == '*') { p++; wslot = s->n; s->star_slot[s->n] = 1; s->kind[s->n++] = K_INT; }
        /* digits after '*': msvcrt appends them to the star's value, the UCRT starts over */
        if (ucrt && *p >= '0' && *p <= '9') wslot = -1;
        while (*p >= '0' && *p <= '9') wnd++, wlit = wlit * 10 + (*p++ - '0'), wlit = wlit > 100000 ? 100000 : wlit;
        if (*p == '.')
        {
            p++;
            plit = 0;
            if (*p == '*') { p++; prec_slot = s->n; s->star_slot[s->n] = 2; s->kind[s->n++] = K_INT; }
            else while (*p >= '0' && *p <= '9') plit = plit * 10 + (*p++ - '0'), plit = plit > 100000 ? 100000 : plit;
        }
        while (*p)
        {
            if (p[0] == 'l' && p[1] == 'l') { idouble = 1; p++; }
            else if (*p == 'l') ;
            else if (*p == 'h' && ucrt && p[1] == 'h') { hh = 1; p++; }
            else if (*p == 'h') ;
            else if (*p == 'I')
            {
                if (p[1] == '6' && p[2] == '4') { idouble = 1; p += 2; }
                else if (p[1] == '3' && p[2] == '2') p += 2;
                else if (p[1] && wcschr(L"diouxX", p[1])) inative = 1;
                else break;
            }
            else if (*p == 'w') ;
            else if ((*p == 'z' || *p == 't') && p[1] && wcschr(L"diouxX", p[1])) inative = 1;
            else if (*p == 'j') idouble = 1;
            else if (ucrt && *p == 'T') ;
            else if (*p != 'L' && ((*p != 'F' && *p != 'N') || !legacy_compat)) break;
            p++;
        }
        if (!*p) break;
        int nk = s->n;
        if (wcschr(L"sS", *p)) s->kind[s->n++] = K_STR, s->may_decline = 1;
        else if (wcschr(L"cC", *p)) s->kind[s->n++] = K_INT, s->may_decline = 1;
        else if (*p == 'p') s->kind[s->n++] = K_PTR;
        else if (*p == 'n') s->kind[s->n++] = K_NPTR, s->may_decline = 1;
        else if (wcschr(L"diouxX", *p))
        {
            int k = s->nint++;
            s->i_wslot[k] = wslot;
            s->i_wlit[k] = wlit;
            s->i_wnd[k] = wnd;
            s->i_pslot[k] = prec_slot;
            s->i_plit[k] = plit;
            s->i_hex_alt_pad[k] = (*p == 'x' || *p == 'X') && alt && pad;
            s->i_left[k] = left;
            s->kind[s->n++] = (idouble || (inative && sizeof(void *) == 8)) ? K_I64 : K_INT;
            if (hh) s->hh_int = 1;
        }
        else if (wcschr(L"aAeEfFgG", *p))
        {
            s->kind[s->n++] = K_DBL;
            s->has_float = 1;
            if (prec_slot >= 0) s->star_slot[prec_slot] = 3; /* a float's precision */
        }
        else { s->may_decline = 1; continue; } /* invalid: skipped, the character is text */
        p++;
        if (s->nconv < 64)
        {
            int k = s->nconv++;
            s->c_pct[k] = pct;
            s->c_end[k] = (int)(p - f);
            s->c_slot0[k] = slot0;
            s->c_slot1[k] = s->n;
            s->c_float[k] = s->kind[nk] == K_DBL;
        }
        else s->partial = 1;
        if (s->n > 56) { s->partial = 1; break; }
    }
}

/* strings valid both as narrow and as wide (NUL bytes in pairs) */
static const char *strpool[] = {
    "hello\0\0\0", "\0\0\0", "A\0B\0C\0\0\0\0", "\xe9t\xe9 caf\xe9\0\0\0", "%s%d%n\0\0\0",
    "long string with some words in it, long enough for precisions and widths alike....\0\0\0",
    "a\0\0\0", "\x82\xa0\x82\xa2\0\0\0",
};
static int nsink[2];

static double rdouble(void)
{
    static const double v[] = { 0.0, 1.0, 0.5, 1.5, 2.5, 0.125, 0.1, 0.3, 9.995, 999999.5, 1e-5, 0.0001, 1e15, 1e16, 1e17,
                                1e21, 1e22, 1e23, 123456789.0, 3.141592653589793, 2.718281828459045, 1e100, 1e-100,
                                1.7976931348623157e308, 2.2250738585072014e-308, 4.9e-324, 1.0 / 3.0, 2.0 / 3.0, 65536.0,
                                0.05, 0.15, 0.25, 0.35, 5e-5, 9.5, 99.5, 0.95, 0.995 };
    union { double d; unsigned long long u; } x;
    switch (rn(10))
    {
    case 0: x.u = r64(); break;                                         /* any bits */
    case 1: x.u = r64() & 0x800fffffffffffffULL; break;                 /* subnormal */
    case 2: x.u = 0x7ff0000000000000ULL | (r64() & 0x800fffffffffffffULL) * chance(70); break; /* inf / nan */
    case 3: { double p = 1; int e = (int)rn(40) - 20; while (e > 0) p *= 10, e--; while (e < 0) p /= 10, e++;
              x.d = p; x.u += (unsigned long long)rn(3) - 1; break; }  /* powers of ten, one ulp apart */
    case 4: x.d = (double)(long long)(r64() >> rn(60)) / (double)(1ULL << rn(40)); break;
    case 5: x.d = (double)rn(100000) / 1000.0; break;
    default: x.d = v[rn(sizeof v / sizeof *v)];
    }
    if (chance(30)) x.u ^= 0x8000000000000000ULL;
    return x.d;
}

static int wnum(WCHAR *f, int v)
{
    char t[12];
    int n = snprintf(t, sizeof t, "%d", v);
    for (int i = 0; i < n; i++) f[i] = (WCHAR)t[i];
    return n;
}

static void gen_format(WCHAR *f, int max, int wide_api, int ucrt)
{
    static const char *sizes[] = { "", "", "", "", "h", "hh", "l", "ll", "L", "I", "I32", "I64", "z", "t", "j", "w", "T",
                                   "F", "N", "lh", "q" };
    static const char convs[] = "ddiouxXpcsCSeEfFgGaAeffgg%nyZk";
    int n = 0, k = 0, nconv = 1 + (int)rn(5);
    while (k < nconv && n < max - 40)
    {
        int lit = (int)rn(4);
        while (lit-- > 0 && n < max - 40)
        {
            unsigned r = rn(30);
            f[n++] = r < 24 ? (WCHAR)('a' + r) : r == 24 ? ' ' : r == 25 ? (WCHAR)(wide_api ? 0x263a : 0xe9)
                     : r == 26 ? (WCHAR)0xa0 : r == 27 ? '|' : r == 28 ? '-' : '.';
        }
        WCHAR cv = (WCHAR)convs[rn(sizeof convs - 1)];
        /* Wine's wide integer conversion overflows its heap buffer when width or precision
           exceeds 21: keep those small on the wide exports */
        int small = wide_api && cv < 0x80 && strchr("diouxX", (char)cv);
        f[n++] = '%';
        {
            int nf = (int)rn(4);
            while (nf-- > 0) f[n++] = (WCHAR)"-+ 0#"[rn(5)];
        }
        switch (rn(6))
        {
        case 0: f[n++] = '*'; break;
        case 1: case 2: n += wnum(f + n, (int)rn(wide_api ? 22 : (chance(10) ? 300 : 30))); break;
        case 3: if (ucrt && chance(30)) { f[n++] = '*'; f[n++] = '3'; } break;
        default: break;
        }
        switch (rn(6))
        {
        case 0: f[n++] = '.'; break;
        case 1: f[n++] = '.'; f[n++] = '*'; break;
        case 2: case 3: f[n++] = '.'; n += wnum(f + n, (int)rn(small ? 22 : chance(10) ? 400 : 25)); break;
        default: break;
        }
        {
            const char *sz = sizes[rn(sizeof sizes / sizeof *sizes)];
            while (*sz) f[n++] = (WCHAR)*sz++;
        }
        f[n++] = cv;
        k++;
    }
    if (chance(30)) f[n++] = 'z';
    f[n] = 0;
}

/* builds the va_list for the kinds; star/precision values small; returns the arg block */
static unsigned char argblk[64 * 8 + 16] __attribute__((aligned(16)));
static double argd[64];

static void build_args(struct spec *s, int wide_api, int ni)
{
    unsigned char *p = argblk;
    for (int i = 0; i < s->n; i++)
    {
        int k = s->kind[i];
        if (k == K_DBL)
        {
            double d = rdouble();
            argd[i] = d;
            memcpy(p, &d, 8);
            p += 8;
            continue;
        }
        if (k == K_I64)
        {
            unsigned long long v = chance(50) ? r64() : (unsigned long long)(long long)((int)rn(2000) - 1000);
            memcpy(p, &v, 8);
            p += 8;
            continue;
        }
        if (k == K_STR || k == K_NPTR || k == K_PTR)
        {
            void *v = k == K_NPTR ? (void *)&nsink[ni]
                      : k == K_PTR ? (void *)(ULONG_PTR)r64()
                      : chance(8) ? NULL : (void *)strpool[rn(sizeof strpool / sizeof *strpool)];
            memset(p, 0, sizeof(void *) == 8 ? 8 : 4);
            memcpy(p, &v, sizeof v);
            p += sizeof(void *);
            continue;
        }
        {
            int v;
            if (s->star_slot[i] == 1) v = (int)rn(wide_api ? 43 : 81) - (wide_api ? 21 : 40);
            else if (s->star_slot[i] == 2) v = (int)rn(wide_api ? 22 : 40) - 3;
            else if (s->star_slot[i] == 3) v = (int)rn(60) - 10; /* a float precision, negative ones too */
            else v = chance(50) ? (int)r64() : (int)rn(300) - 100;
            if (s->star_slot[i] == 3 && v < 0) s->negprec_float = 1;
            memset(p, 0, sizeof(void *) == 8 ? 8 : 4);
            memcpy(p, &v, 4);
            p += sizeof(void *) == 8 ? 8 : 4;
        }
    }
}

/* the offset of va_list slot i in argblk (build_args' layout) */
static int arg_off(const struct spec *s, int slot)
{
    int off = 0;
    for (int j = 0; j < slot; j++)
        off += (s->kind[j] == K_DBL || s->kind[j] == K_I64 || sizeof(void *) == 8) ? 8 : 4;
    return off;
}

/* the int argument in va_list slot i */
static long long arg_int(const struct spec *s, int slot)
{
    int v;
    memcpy(&v, argblk + arg_off(s, slot), 4);
    return v;
}

/* Wine's printf before engine patch 0218 sized the heap buffer of an integer wider than its
   32-character stack buffer in bytes, not characters: on the wide exports (swprintf family,
   __stdio_common_vswprintf) any such conversion overran the process heap (the seed-12 crash).
   1 when this format takes that path in Wine (as its parser reads the
   field length and precision: msvcrt appends a width's digits to a star's value; %#0x's width
   becomes a precision). */
static int wine_int_heap(const struct spec *s, int ucrt)
{
    for (int k = 0; k < s->nint; k++)
    {
        long long fl = 0, pr = s->i_pslot[k] >= 0 ? arg_int(s, s->i_pslot[k]) : s->i_plit[k];
        int left = s->i_left[k];
        if (s->i_wslot[k] >= 0)
        {
            fl = arg_int(s, s->i_wslot[k]);
            if (fl < 0) left = 1, fl = -fl;
            if (!ucrt)
                for (int d = 0; d < s->i_wnd[k] && fl < 100000000; d++) fl *= 10;
        }
        fl += s->i_wlit[k];
        if (s->i_hex_alt_pad[k] && !left && pr < fl - 2) pr = fl - 2;
        if ((fl > pr ? fl : pr) + 10 > 32) return 1;
    }
    return 0;
}

static WCHAR wfmt[256];
static char nfmt[256];
static unsigned char outbuf[2][OUTSZ + 64];

static int is_ucrt;
/* Wine's copy still has the wide-integer heap overrun (wine_int_heap): those calls run on ours
   only. CRTFUZZ_WINE_WIDE_INT_HEAP=0 (scripts/crt-fuzz.py, after `crtfuzz heapprobe` found
   Wine's copy fixed) compares them too. */
static int wine_wide_int_heap = 1;

static int unit_at(const unsigned char *p, size_t i, int wide)
{
    return wide ? p[2 * i] | p[2 * i + 1] << 8 : p[i];
}
static int numch(int c) { return (c >= '0' && c <= '9') || c == '.' || c == ','; }

/* msvcrt.dll's 17 significant digits: two outputs that differ only from the 17th significant
   digit of a number on (padding and %g's trimmed length may differ with it) */
static int ms17_equiv(const unsigned char *a, const unsigned char *b, size_t max, int wide)
{
    size_t i = 0, j = 0, lim = wide ? max / 2 : max;
    int differ = 0;
    for (;;)
    {
        int x = i < lim ? unit_at(a, i, wide) : 0, y = j < lim ? unit_at(b, j, wide) : 0;
        if (x == ' ' || y == ' ')
        {
            while (i < lim && unit_at(a, i, wide) == ' ') i++;
            while (j < lim && unit_at(b, j, wide) == ' ') j++;
            continue;
        }
        if (numch(x) && numch(y))
        {
            char da[700], db[700];
            /* significant digits, and the integer part's length (the magnitude must agree) */
            int na = 0, nb = 0, k, ia = 0, ib = 0, pa = 0, pb = 0;
            for (; i < lim && numch(unit_at(a, i, wide)); i++)
            {
                int c = unit_at(a, i, wide);
                if (c == '.' || c == ',') pa = 1;
                else if (!pa && (na || c != '0')) ia++;
                if (c >= '0' && c <= '9' && na < 699 && (na || c != '0')) da[na++] = (char)c;
            }
            for (; j < lim && numch(unit_at(b, j, wide)); j++)
            {
                int c = unit_at(b, j, wide);
                if (c == '.' || c == ',') pb = 1;
                else if (!pb && (nb || c != '0')) ib++;
                if (c >= '0' && c <= '9' && nb < 699 && (nb || c != '0')) db[nb++] = (char)c;
            }
            /* the same digits: equal as they are (integers longer than 17 digits are not
               rounded: only a float's digits are) */
            if (na == nb && ia == ib && !memcmp(da, db, (size_t)na)) continue;
            {
                /* Wine's digits rounded half-up to 17: ours must be those, then zeros. Wine's
                   digits are themselves rounded at its precision, so a tail of exactly "5" (then
                   zeros) after the 17th may come from 4.5..5.5: then the rounding down is
                   accepted too (double rounding; ours rounds the exact value) */
                int ok = 0, tie = nb > 17 && db[17] == '5';
                for (k = 18; tie && k < nb; k++) tie = db[k] == '0';
                for (int down = 0; down <= tie && !ok; down++)
                {
                    char r[700];
                    int carry = 0, ir = ib;
                    memcpy(r, db, (size_t)nb);
                    if (nb > 17)
                    {
                        carry = !down && r[17] >= '5';
                        for (k = 16; k >= 0 && carry; k--)
                            if (r[k] == '9') r[k] = '0';
                            else r[k]++, carry = 0;
                        if (carry) { memmove(r + 1, r, 17); r[0] = '1'; ir++; }
                        for (k = 17; k < nb; k++) r[k] = '0';
                    }
                    if (ia != ib && !(carry && ia == ir)) continue;
                    ok = 1;
                    for (k = 0; k < na || k < nb; k++)
                    {
                        char ca = k < na ? da[k] : '0', cb = k < nb ? r[k] : '0';
                        if (ca != cb) { ok = 0; break; }
                    }
                }
                if (!ok) return 0;
                if (nb > 17) differ = 1;
            }
            continue;
        }
        if (x != y) return 0;
        if (!x) break;
        i++, j++;
    }
    return differ;
}

/* one float rendering in a msvcrt.dll printf: ours (a) has 17 significant digits, Wine's (b) the
   exact ones; 1 when a is b rounded half-up to 17 significant digits (sign, digits without
   trailing zeros, decimal magnitude; padding and %g's trimming aside) and b had more than 17 */
static int num17(const unsigned char *a, int na, const unsigned char *b, int nb, int wide)
{
    char d[2][800];
    int nd[2], mag[2], neg[2], plus[2], emark[2];
    for (int t = 0; t < 2; t++)
    {
        const unsigned char *x = t ? b : a;
        int n = t ? nb : na, k = 0, intd = 0, point = 0, z = 0, e = 0, esign = 1, inexp = 0, any = 0;
        neg[t] = plus[t] = emark[t] = 0;
        for (int i = 0; i < n; i++)
        {
            int ch = unit_at(x, (size_t)i, wide);
            if (inexp)
            {
                if (ch == '-' && inexp == 1) esign = -1;
                else if (ch >= '0' && ch <= '9' && inexp == 1) e = e * 10 + ch - '0';
                else if (ch == ' ') inexp = 2; /* a left-justified field's padding: nothing else after */
                else if (ch != '+' || inexp == 2) return 0;
            }
            else if (ch >= '0' && ch <= '9')
            {
                any = 1;
                if (!k && ch == '0') { if (!point) intd++, z++; else z++; continue; }
                if (k < 799) d[t][k++] = (char)ch;
                if (!point) intd++;
            }
            else if (ch == '.' || ch == ',') point = 1;
            else if (ch == 'e' || ch == 'E') inexp = 1, emark[t] = ch;
            else if (ch == '-') neg[t] = 1;
            else if (ch == '+') plus[t] = 1;
            else if (ch != ' ') return 0; /* specials, hex, text: exact only */
        }
        if (!any) return 0;
        /* 0.d1d2... x 10^mag */
        mag[t] = k ? intd - z + esign * e : 0;
        nd[t] = k;
    }
    while (nd[0] && d[0][nd[0] - 1] == '0') nd[0]--; /* ours: 17 digits, then zeros */
    if (nd[1] <= 17 || nd[0] > 17) return 0;
    /* Wine's digits rounded half-up to 17; a tail of exactly "5" (then zeros) may itself be
       Wine's rounding of 4.5..5.5, so then the rounding down is accepted too (see ms17_equiv) */
    int tie = d[1][17] == '5';
    for (int k = 18; tie && k < nd[1]; k++) tie = d[1][k] == '0';
    for (int down = 0; down <= tie; down++)
    {
        char r[800];
        int carry = !down && d[1][17] >= '5', k, nr = 17, mr = mag[1];
        memcpy(r, d[1], 17);
        for (k = 16; k >= 0 && carry; k--)
            if (r[k] == '9') r[k] = '0';
            else r[k]++, carry = 0;
        if (carry) { r[0] = '1'; nr = 1; mr++; }
        while (nr && r[nr - 1] == '0') nr--;
        /* the same skeleton: sign, '+' flag, e/f style and its marker (padding may differ: the
           lengths differ) */
        if (neg[0] == neg[1] && plus[0] == plus[1] && emark[0] == emark[1] && mag[0] == mr && nd[0] == nr
            && !memcmp(d[0], r, (size_t)nr))
            return 1;
    }
    return 0;
}

/* msvcrt.dll only: renders the format piece by piece on both sides (the text and invalid specs
   before a conversion, the conversion, the text after the last), each into a large buffer with
   _vsnprintf/_vsnwprintf; 1 when every piece is equal or a float piece passes num17, at least one
   did, and ours' whole call agrees with ours' pieces (output, or the count). Isolates numbers that
   touch other digits in the whole output, %g/%e carries and truncated calls. */
static unsigned char piecebuf[2][2][OUTSZ];
static int piece_equiv(struct crt *c[2], const struct spec *s, int fn, int wide, size_t count, int nullbuf)
{
    WCHAR wsub[256];
    char nsub[256];
    int used17 = 0, total = 0, len = (int)wcslen(wfmt);
    if (s->partial) return 0;
    for (int j = 0; j < s->n; j++)
        if (s->kind[j] == K_NPTR) return 0; /* %n counts what came before: not piecewise */
    for (int k = 0; k <= 2 * s->nconv; k++)
    {
        /* even k: the text before conversion k/2 (or after the last); odd k: conversion k/2 */
        int cv = k / 2, from, to, slot0, slot1, fl = 0, r[2];
        if (k % 2 == 0)
        {
            from = cv ? s->c_end[cv - 1] : 0;
            to = cv < s->nconv ? s->c_pct[cv] : len;
            slot0 = cv ? s->c_slot1[cv - 1] : 0;
            slot1 = cv < s->nconv ? s->c_slot0[cv] : s->n;
        }
        else
        {
            from = s->c_pct[cv], to = s->c_end[cv], slot0 = s->c_slot0[cv], slot1 = s->c_slot1[cv];
            fl = s->c_float[cv];
        }
        (void)slot1;
        if (to <= from) continue;
        for (int i = 0; i < to - from; i++) wsub[i] = wfmt[from + i], nsub[i] = nfmt[from + i];
        wsub[to - from] = 0, nsub[to - from] = 0;
        for (int i = 0; i < 2; i++)
        {
            va_list ap = (va_list)(argblk + arg_off(s, slot0));
            memset(piecebuf[i][0], 0, sizeof piecebuf[i][0]);
            r[i] = wide ? c[i]->vsnw((WCHAR *)piecebuf[i][0], OUTSZ / 2 - 8, wsub, ap)
                        : c[i]->vsn((char *)piecebuf[i][0], OUTSZ - 8, nsub, ap);
        }
        if (r[0] < 0 || r[1] < 0) return 0;
        if (r[0] == r[1] && !memcmp(piecebuf[0][0], piecebuf[1][0], (size_t)r[0] * (wide ? 2 : 1)))
            ;
        else if (fl && num17(piecebuf[0][0], r[0], piecebuf[1][0], r[1], wide)) used17 = 1;
        else return 0;
        /* ours' pieces, concatenated */
        if (total + r[0] >= (int)(sizeof piecebuf[0][1] / (wide ? 2 : 1)) - 2) return 0;
        memcpy(piecebuf[0][1] + total * (wide ? 2 : 1), piecebuf[0][0], (size_t)r[0] * (wide ? 2 : 1));
        total += r[0];
    }
    if (!used17) return 0;
    /* ours' whole call against ours' pieces */
    if (fn == 7 || fn == 12) return R[0].ret == total;
    if (nullbuf) return R[0].ret == total || R[0].ret == -1;
    {
        size_t unit = wide ? 2 : 1, lim = (fn == 6 || fn == 10 || fn == 11) ? (size_t)-1 : count;
        size_t shown = (size_t)total < lim ? (size_t)total : lim;
        if ((size_t)total < lim ? R[0].ret != total : R[0].ret != (total == (long long)lim ? total : -1)) return 0;
        if (shown * unit > OUTSZ - 2 * unit || memcmp(R[0].out, piecebuf[0][1], shown * unit)) return 0;
        /* nothing written past the text: its NUL then the guard bytes, or the guard at count */
        if ((size_t)total < lim)
            return !unit_at(R[0].out, shown, wide) && unit_at(R[0].out, shown + 1, wide) == (wide ? 0xaaaa : 0xaa);
        return unit_at(R[0].out, shown, wide) == (wide ? 0xaaaa : 0xaa);
    }
}

static void printf_case(struct crt *c[2], int nc)
{
    /* the export: ucrtbase 0..2, msvcrt 3..12 */
    int fn = is_ucrt ? (int)rn(3) : 3 + (int)rn(10);
    int wide = is_ucrt ? fn == 2 : fn >= 8;
    unsigned long long opt = 0;
    size_t count;
    int nullbuf = 0;
    struct spec s;
    if (is_ucrt)
    {
        opt = r64() & 0x3f;
        if (chance(30)) opt &= ~0x8ULL;
        if (wide && chance(70)) opt |= 4;           /* legacy wide specifiers: MSVC's default */
        if (chance(5)) opt |= r64() & 0xffffff00ULL; /* bits the UCRT ignores */
    }
    gen_format(wfmt, 200, wide, is_ucrt);
    for (int i = 0; wfmt[i] || (nfmt[i] = 0); i++) nfmt[i] = (char)wfmt[i]; /* narrow: the low byte */
    parse_kinds(wfmt, is_ucrt, is_ucrt ? (opt & 8) != 0 : 1, &s);
    build_args(&s, wide, 0);
    count = chance(60) ? OUTSZ / (wide ? 2 : 1) - 8 : rn(chance(50) ? 20 : 400);
    /* not into sprintf_s: Wine's writes str[len - 1] through a NULL buffer (a crash; the UCRT
       reports EINVAL, vmmate too: covered by the crate's tests) */
    if (fn != 1 && chance(4)) nullbuf = 1;
    if (is_ucrt && nullbuf && chance(80)) count = 0;
    snprintf(what, sizeof what, "fn%d opt=%#llx count=%u null=%d fmt='", fn, opt, (unsigned)count, nullbuf);
    {
        size_t l = strlen(what);
        for (int i = 0; nfmt[i] && l < sizeof what - 40; i++)
        {
            unsigned ch = wide ? wfmt[i] : (unsigned char)nfmt[i];
            l += snprintf(what + l, sizeof what - l, ch >= 0x20 && ch < 0x7f && ch != '\'' ? "%c" : "\\x%02x", ch);
        }
        l += snprintf(what + l, sizeof what - l, "' args");
        for (int i = 0; i < s.n && l < sizeof what - 24; i++)
        {
            if (s.kind[i] == K_DBL) l += snprintf(what + l, sizeof what - l, " %a", argd[i]);
            else if (s.star_slot[i]) l += snprintf(what + l, sizeof what - l, " *%lld", arg_int(&s, i));
            else l += snprintf(what + l, sizeof what - l, " k%d", s.kind[i]);
        }
    }
    if (dry) return;
    if (verbose) printf("case %s\n", what);
    /* never into Wine's heap overrun: ours alone, counted as known (not compared) */
    int ours_only = !trace_mode && nc == 2 && wide && wine_wide_int_heap && wine_int_heap(&s, is_ucrt);
    if (ours_only && s.may_decline)
    {
        /* ours may hand this call to Wine's copy whole (it declines %n, strings and chars of the
           other width, invalid conversions): Wine's overrun again (seeds 25/27). Not run */
        known[7]++;
        execs[2]++;
        return;
    }
    for (int i = 0; i < (ours_only ? 1 : nc); i++)
    {
        struct crt *x = c[i];
        struct res *r = &R[i];
        unsigned char *ob = outbuf[i];
        char *nb = nullbuf ? NULL : (char *)ob;
        WCHAR *wb = nullbuf ? NULL : (WCHAR *)ob;
        va_list ap;
        memset(ob, 0xaa, OUTSZ + 64);
        nsink[i] = -7;
        /* the same arguments for both: %n's pointer is this side's */
        for (int j = 0, off = 0; j < s.n; j++)
        {
            if (s.kind[j] == K_NPTR)
            {
                void *v = &nsink[i];
                memcpy(argblk + off, &v, sizeof v);
            }
            off += (s.kind[j] == K_DBL || s.kind[j] == K_I64 || sizeof(void *) == 8) ? 8 : 4;
        }
        ap = (va_list)argblk;
        begin(r);
        switch (fn)
        {
        case 0: r->ret = x->vsp ? x->vsp(opt, nb, count, nfmt, NULL, ap) : -99; break;
        case 1: r->ret = x->vsp_s ? x->vsp_s(opt, nb, count, nfmt, NULL, ap) : -99; break;
        case 2: r->ret = x->vswp ? x->vswp(opt, wb, count, wfmt, NULL, ap) : -99; break;
        case 3: r->ret = x->vsn ? x->vsn(nb, count, nfmt, ap) : -99; break;
        case 4: r->ret = x->vsn2 ? x->vsn2(nb, count, nfmt, ap) : -99; break;
        case 5: r->ret = x->vsnl ? x->vsnl(nb, count, nfmt, NULL, ap) : -99; break;
        case 6: r->ret = x->vs ? x->vs((char *)ob, nfmt, ap) : -99; break;
        case 7: r->ret = x->vsc ? x->vsc(nfmt, ap) : -99; break;
        case 8: r->ret = x->vsnw ? x->vsnw(wb, count, wfmt, ap) : -99; break;
        case 9: r->ret = x->vsnwl ? x->vsnwl(wb, count, wfmt, NULL, ap) : -99; break;
        case 10: r->ret = x->vsw1 ? x->vsw1((WCHAR *)ob, wfmt, ap) : -99; break;
        case 11: r->ret = x->vsw2 ? x->vsw2((WCHAR *)ob, wfmt, ap) : -99; break;
        default: r->ret = x->vscw ? x->vscw(wfmt, ap) : -99; break;
        }
        end(r);
        r->nval = nsink[i];
        r->outlen = OUTSZ + 64;
        memcpy(r->out, ob, OUTSZ < sizeof r->out ? OUTSZ : sizeof r->out);
        r->outlen = OUTSZ;
    }
    if (ours_only)
    {
        known[7]++;
        execs[2]++;
        return;
    }
    if (!trace_mode && nc == 2 && !same())
    {
        /* Wine's divergences from Microsoft's documented behaviour, where vmmate follows Microsoft */
        int cls = -1;
        if (fn == 1 && R[0].ret == -1 && (nullbuf || count == 0 || R[0].out[0] == 0)
            && (R[0].err == 34 || R[0].err == 22 || R[0].err == 42)
            /* ... where Wine failed too, or did not fit, or wrote past count */
            && (count == 0 || R[1].ret < 0 || (unsigned long long)R[1].ret >= count
                || (count < OUTSZ && R[1].out[count] != 0xaa)))
            cls = 1; /* sprintf_s: an empty buffer, -1, ERANGE/EINVAL (Wine: buf[count], truncated text) */
        else if (fn == 1 && R[0].ret == -1 && R[0].err == 42 && R[0].out[0] == 0 && R[1].err == 42 && R[1].ret >= 0
                 && (unsigned long long)R[1].ret < count && count <= OUTSZ && R[1].out[R[1].ret] != 0)
            cls = 8; /* sprintf_s: Wine "ignored" a %c/%C it could not convert after writing its padding,
                        which its count leaves out (text past it); vmmate fails the call with EILSEQ */
        else if (is_ucrt && fn != 1 && nullbuf && count != 0 && R[0].ret == -1 && R[0].err == 22 && R[0].ipm == 1)
            cls = 2; /* NULL buffer with count != 0: the UCRT's EINVAL (Wine measures) */
        else if (is_ucrt && s.hh_int)
            cls = 3; /* hh: char in the UCRT (Wine: short) */
        else if (s.negprec_float)
            cls = 4; /* a negative precision is "as if omitted" (Wine: used as is) */
        else if (!is_ucrt && s.has_float && R[0].err == R[1].err && R[0].ipm == R[1].ipm
                 && ms17_equiv(R[0].out, R[1].out, R[0].outlen, wide))
            cls = 5; /* msvcrt.dll prints 17 significant digits then zeros (Wine: the exact digits) */
        else if (!is_ucrt && s.has_float && (fn == 7 || fn == 12 || nullbuf) && R[0].err == R[1].err
                 && R[0].ipm == R[1].ipm)
        {
            /* a count only: render both into a buffer (_vsnprintf/_vsnwprintf) and compare those */
            int w = fn == 12 || fn >= 8, rr[2];
            for (int i = 0; i < 2; i++)
            {
                memset(outbuf[i], 0xaa, OUTSZ + 64);
                nsink[i] = -7;
                rr[i] = w ? c[i]->vsnw((WCHAR *)outbuf[i], OUTSZ / 2 - 8, wfmt, (va_list)argblk)
                          : c[i]->vsn((char *)outbuf[i], OUTSZ - 8, nfmt, (va_list)argblk);
            }
            if (rr[0] == R[0].ret && rr[1] == R[1].ret && ms17_equiv(outbuf[0], outbuf[1], OUTSZ, w)) cls = 5;
        }
        if (cls < 0 && !is_ucrt && s.has_float && R[0].err == R[1].err && R[0].ipm == R[1].ipm
            && piece_equiv(c, &s, fn, wide, count, nullbuf))
            cls = 5;
        if (cls >= 0)
        {
            known[cls]++;
            execs[2]++;
            return;
        }
    }
    finish(2, wide);
}

/* every heap of the process intact (HeapValidate): a CRT that overruns a heap block is caught at
   the case that did it, not as a crash thousands of cases later (seed 12) */
static int heaps_ok(void)
{
    HANDLE h[64];
    DWORD n = GetProcessHeaps(64, h);
    if (n > 64) n = 64;
    for (DWORD i = 0; i < n; i++)
        if (!HeapValidate(h[i], 0, NULL)) return 0;
    return 1;
}

/* `crtfuzz heapprobe`: does Wine's copy still overrun the heap on a wide integer wider than 32
   characters (wine_int_heap)? Prints "heapprobe <dll> overrun|ok" per CRT, then ends at once
   (the heap may be broken). */
static int heapprobe(void)
{
    const char *dlls[2][2] = { { "ucrtbase_wine.dll", "ucrtbase.dll" }, { "msvcrt_wine.dll", "msvcrt.dll" } };
    static WCHAR out[1024];
    for (int d = 0; d < 2; d++)
    {
        HMODULE m = LoadLibraryA(dlls[d][0]);
        const char *name = dlls[d][0];
        int ret = -99, ok;
        if (!m) m = LoadLibraryA(dlls[d][1]), name = dlls[d][1];
        if (!m) { printf("heapprobe %s absent\n", dlls[d][1]); continue; }
        if (d == 0)
        {
            pvswp_t f = (pvswp_t)GetProcAddress(m, "__stdio_common_vswprintf");
            int v[2] = { 7, 0 };
            if (f) ret = f(0, out, 1024, L"%.292d", NULL, (va_list)v);
        }
        else
        {
            pvsnw_t f = (pvsnw_t)GetProcAddress(m, "_vsnwprintf");
            int v[2] = { 7, 0 };
            if (f) ret = f(out, 1024, L"%.292d", (va_list)v);
        }
        ok = heaps_ok();
        printf("heapprobe %s %s ret=%d\n", name, ok ? "ok" : "overrun", ret);
        if (!ok) break;
    }
    printf("done\n");
    TerminateProcess(GetCurrentProcess(), 0);
    return 0;
}

static const char *locs[] = { "C", "English_United States.1252", "German_Germany.1252", "Japanese_Japan.932",
                              "Turkish_Turkey.1254", "French_France.1252", "Russian_Russia.1251" };
#define NLOCS (sizeof locs / sizeof *locs)

/* Every unit's fold, ours against Wine's copy: _wcsicmp(u, "") is towlower(u) in the
   thread's locale, _wcsicmp_l(u, "", case_loc) in case_loc's; and against an ASCII letter */
static int fold_table_check(struct crt *c[2], const char *loc)
{
    int bad = 0;
    for (unsigned u = 1; u < 0x10000; u++)
    {
        WCHAR s[2] = { (WCHAR)u, 0 }, e[1] = { 0 }, l[2] = { 'k', 0 };
        int r[2][4];
        for (int i = 0; i < 2; i++)
        {
            r[i][0] = c[i]->wcsicmp_(s, e);
            r[i][1] = c[i]->wcsnicmp_(l, s, 1);
            r[i][2] = c[i]->wcsicmp_l ? c[i]->wcsicmp_l(s, e, case_loc) : 0;
            r[i][3] = c[i]->wcsicmp_l ? c[i]->wcsicmp_l(s, l, NULL) : 0;
        }
        if (memcmp(r[0], r[1], sizeof r[0]) && bad++ < 5)
            printf("MISMATCH %s fold-table %s u=%#x ours=%d,%d,%d,%d wine=%d,%d,%d,%d\n", dllname, loc, u, r[0][0], r[0][1],
                   r[0][2], r[0][3], r[1][0], r[1][1], r[1][2], r[1][3]);
    }
    printf("check %s fold-table %s %s\n", dllname, loc, bad ? "FAIL" : "ok");
    return bad;
}

int main(int argc, char **argv)
{
    const char *dlls[2][2] = { { "ucrtbase.dll", "ucrtbase_wine.dll" }, { "msvcrt.dll", "msvcrt_wine.dll" } };
    unsigned long long seed;
    long long iters;
    static struct crt ours[2], wine[2];
    int nc;
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc >= 2 && !strcmp(argv[1], "heapprobe")) return heapprobe();
    if (argc < 4) { printf("usage: crtfuzz diff|trace SEED ITERS | heapprobe\n"); return 2; }
    {
        const char *e = getenv("CRTFUZZ_WINE_WIDE_INT_HEAP");
        wine_wide_int_heap = !(e && !strcmp(e, "0"));
    }
    trace_mode = !strcmp(argv[1], "trace");
    verbose = argc > 4 && !strcmp(argv[4], "v");
    skip_to = argc > 5 ? strtoll(argv[5], NULL, 0) : 0;
    seed = strtoull(argv[2], NULL, 0);
    iters = strtoll(argv[3], NULL, 0);
    nc = trace_mode ? 1 : 2;
    for (int d = 0; d < 2; d++)
    {
        HMODULE m = LoadLibraryA(dlls[d][0]), w = trace_mode ? NULL : LoadLibraryA(dlls[d][1]);
        if (!m) { printf("%s absent\n", dlls[d][0]); return 1; }
        load(&ours[d], m);
        load(&wine[d], w ? w : m);
        printf("load %s ours=%p wine=%s\n", dlls[d][0], (void *)m, w ? dlls[d][1] : "(itself)");
        if (wine[d].setiph) wine[d].setiph(ipm_count);
        /* msvcrt.dll without a handler: the CRT's own, which may end the process */
    }
    /* ours only (Wine's copy calls a NULL comparator): bsearch's parameter errors are
       Microsoft's _VALIDATE_RETURNs, EINVAL + the handler + NULL (WX-2f; msvcrt.dll has no
       handler to set: Wine's copy logs and returns) */
    for (int d = 0; d < 2 && !trace_mode; d++)
    {
        static int t[4] = { 1, 2, 3, 4 };
        int key = 3, bad = 0, want_ipm = wine[d].setiph ? 1 : 0;
        struct { const void *b; size_t n, sz; cmpfn_t cf; } bc[3] = {
            { t, 4, 4, NULL }, { t, 4, 0, cmp_int }, { NULL, 4, 4, cmp_int } };
        if (ours[d].m == wine[d].m) continue;
        errno_crt = &wine[d];
        for (int k = 0; k < 3; k++)
        {
            void *r;
            ipm_calls = 0;
            *errno_crt->errno_() = 0;
            r = ours[d].bsearch_(&key, bc[k].b, bc[k].n, bc[k].sz, bc[k].cf);
            if (r || *errno_crt->errno_() != 22 || ipm_calls != want_ipm)
            {
                printf("MISMATCH %s check bsearch-invalid %d: ret=%p errno=%d ipm=%d (want NULL, 22, %d)\n", dlls[d][0],
                       k, r, *errno_crt->errno_(), ipm_calls, want_ipm);
                bad++;
            }
        }
        printf("check %s bsearch-invalid %s\n", dlls[d][0], bad ? "FAIL" : "ok");
        if (bad) return 4;
    }
    for (int d = 0; d < 2; d++)
    {
        struct crt *c[2] = { &ours[d], &wine[d] };
        dllname = dlls[d][0];
        is_ucrt = d == 0;
        errno_crt = &wine[d];
        rs = seed * 2654435761ULL + 0x9e3779b97f4a7c15ULL * (unsigned long long)(d + 1);
        memset(execs, 0, sizeof execs);
        memset(mism, 0, sizeof mism);
        memset(printed, 0, sizeof printed);
        memset(known, 0, sizeof known);
        trace_hash = 2166136261u;
        for (long long it = 0; it < iters; it++, dry = 0)
        {
            dry = it < skip_to;
            if (it % 3000 == 0)
            {
                const char *l = locs[(it / 3000) % (sizeof locs / sizeof *locs)];
                char *r = wine[d].setlocale_(LC_ALL, l);
                if (it < 3000 * 7) printf("locale %s %s %s\n", dllname, l, r ? "ok" : "fail");
                if (wine[d].create_locale_ && !trace_mode)
                {
                    if (case_loc) wine[d].free_locale_(case_loc);
                    case_loc = wine[d].create_locale_(LC_ALL, locs[(it / 3000 + 3) % NLOCS]);
                    if (it < 3000 * NLOCS && !dry && fold_table_check(c, l)) return 5;
                }
                if (!is_ucrt && wine[d].set_output_format) wine[d].set_output_format(chance(25) ? 1 : 0);
            }
            if (!wine[d].setiph && !is_ucrt)
            {
                /* no handler to catch parameter errors: keep the calls valid */
            }
            /* trace (i386): the emulator binds the string families natively, printf stays Wine's
               (and Wine's i386 printf under the emulator hung on a fuzz case) */
            if (chance(55) && !trace_mode) printf_case(c, nc);
            else strmem_case(c, nc);
            if (!dry && !heaps_ok())
            {
                printf("HEAPBAD %s case %lld: %s\n", dllname, it, what);
                return 3;
            }
            if (trace_mode && (it + 1) % 1000 == 0) printf("trace %s %lld %08x\n", dllname, it + 1, trace_hash);
        }
        if (!is_ucrt && wine[d].set_output_format) wine[d].set_output_format(0);
        wine[d].setlocale_(LC_ALL, "C");
        if (case_loc) wine[d].free_locale_(case_loc), case_loc = NULL;
        for (int f = 0; f < NFAM; f++)
            printf("fuzz %s %s execs %lld mismatches %lld\n", dllname, famname[f], execs[f], trace_mode ? 0 : mism[f]);
        for (int k = 0; k < NKNOWN; k++)
            if (known[k]) printf("known %s %s %lld\n", dllname, knownname[k], known[k]);
    }
    printf("done\n");
    return 0;
}
