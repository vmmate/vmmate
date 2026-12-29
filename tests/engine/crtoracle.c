/* SPDX-License-Identifier: LGPL-2.1-or-later
 * crtoracle (docs/designs/crt-complete.md): Wine's own ucrtbase.dll and msvcrt.dll as an
 * oracle for vmmate-crt's host tests. A line protocol on stdin/stdout, one answer line per request;
 * strings travel as hex (narrow: 2 digits per byte, wide: 4 per unit, little end first), doubles as
 * their bits. Built by crates/vmmate-crt/tests/wine_oracle.rs with x86_64-w64-mingw32-gcc and run
 * under Linux Wine (wine 9.0 x86_64 on the cloud machines).
 *
 *   strtod D HEX | wcstod D HEX16 | strtof D HEX | wcstof D HEX16 (ucrtbase)   -> bits end errno
 *   int D FN BASE HEX(16)        (FN: strtol strtoul _strtoi64 _strtoui64 wcstol wcstoul
 *                                 _wcstoi64 _wcstoui64 atoi atol _atoi64 _wtoi)   -> u64hex end errno
 *   m1 D FN XBITS | m2 D FN XBITS YBITS | f1 D FN XBITS | f2 D FN XBITS YBITS     -> bits errno
 *   qsort D SIZE MODE HEX        -> sortedhex calls hash
 *   scanf D OPT FMTHEX INHEX | wscanf D OPT FMTHEX16 INHEX16   -> ret buf0..buf7 (64 bytes each)
 *   strftime D FMTHEX y mon mday hour min sec wday yday isdst   -> ret outhex
 *   strftimen D MAX FMTHEX tm(9) | wcsftimen D MAX FMTHEX16 tm(9)   -> ret errno bufhex(16)
 *                                (MAX <= 1000 units; the buffer is prefilled with 0xaa / 0xaaaa
 *                                 and its MAX + 1 units are printed, so every byte Wine leaves
 *                                 shows, and a write past MAX too)
 *   gmtime D T                  -> ret year mon mday hour min sec wday yday isdst
 *   mkgmtime D y mon mday hour min sec   -> t errno
 *   mkgmtimep D y mon mday hour min sec  -> as mkgmtime, through msvcrt's _mkgmtime (pointer-sized:
 *                                 _mkgmtime32 on i386, _mkgmtime64 on x86_64)
 *   setlocale D NAME           -> result-or-NULL
 *   lconv D NAME LCONVOFF LCHANDLEOFF  -> decimal-point-hex lc_handle[LC_CTYPE]
 *   sprintf_l D LOCALE|- FMTHEX ARGSHEX   -> ret outhex
 *   snprintf_s D WIDE SIZE COUNT|- FMTHEX ARGSHEX   -> ret errno bufhex
 *   qsortjmp D                 -> jumped N | returned (a comparator that longjmps out)
 *   seh D FN                   -> i386 only: FN (qsort, qsort_s, bsearch_s) with a comparator that
 *                                 raises the MSVC C++ exception code on its 5th call (3rd for the _s
 *                                 forms), caught by a frame handler on the fs:[0] chain that calls
 *                                 RtlUnwind and resumes in the caller, as an MSVC catch does ->
 *                                 "caught N" | "returned" | "n/a" (not i386)
 *   strtod_l D LOCALE HEX | strtol_l D LOCALE BASE HEX   -> bits end errno
 *   bench D FN N HEX            -> ns per call (strtod, wcstod, strtol, qsort of 4-byte ints)
 *   quit
 * D is u (ucrtbase.dll) or m (msvcrt.dll); U and M are vmmate's builds of them (vmmate_ucrtbase.dll,
 * vmmate_msvcrt.dll beside the exe, with Wine's copies beside them as ucrtbase_wine.dll and
 * msvcrt_wine.dll, whose errno they set), loaded when present.
 */
#include <windows.h>
#include <setjmp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdarg.h>
#include <stdint.h>
#include <time.h>

static HMODULE dll[4];
static int *(__cdecl *errno_fn[4])(void);

static int which(const char *d) { return d[0] == 'm' ? 1 : d[0] == 'U' ? 2 : d[0] == 'M' ? 3 : 0; }
static void *sym(int w, const char *n) { return (void *)GetProcAddress(dll[w], n); }

static jmp_buf jmp_env;
static volatile int jmp_calls;
static int __cdecl jmp_cmp(const void *a, const void *b)
{
    if (++jmp_calls == 5) longjmp(jmp_env, 1);
    return *(const int *)a - *(const int *)b;
}

#ifdef __i386__
/* An MSVC-style SEH frame (EXCEPTION_REGISTRATION on the fs:[0] chain) around a CRT call: the
 * handler takes the C++ exception code, unwinds every frame above it (RtlUnwind) and resumes after
 * the call. Frames without handlers (Rust's under panic=abort) are simply skipped, as Windows does. */
struct seh_reg { struct seh_reg *prev; void *handler; };
static void *seh_buf[5];
static volatile int seh_calls, seh_at;
static EXCEPTION_DISPOSITION __cdecl seh_handler(EXCEPTION_RECORD *rec, void *frame, CONTEXT *ctx, void *disp)
{
    (void)ctx; (void)disp;
    if (rec->ExceptionFlags & (EXCEPTION_UNWINDING | EXCEPTION_EXIT_UNWIND)) return ExceptionContinueSearch;
    if (rec->ExceptionCode != 0xe06d7363) return ExceptionContinueSearch;
    RtlUnwind(frame, NULL, rec, NULL);
    __builtin_longjmp(seh_buf, 1);
}
static int __cdecl seh_cmp(const void *a, const void *b)
{
    if (++seh_calls == seh_at) RaiseException(0xe06d7363, EXCEPTION_NONCONTINUABLE, 0, NULL);
    return *(const int *)a - *(const int *)b;
}
static int __cdecl seh_cmps(void *c, const void *a, const void *b) { (void)c; return seh_cmp(a, b); }
static __attribute__((noinline)) int seh_run(void *f, int kind)
{
    static int v[16];
    static int key = 9;
    volatile struct seh_reg reg;
    int i;
    for (i = 0; i < 16; i++) v[i] = kind == 2 ? i : (i * 7) % 16;
    seh_calls = 0;
    seh_at = kind ? 3 : 5;
    reg.handler = (void *)seh_handler;
    __asm__ volatile("movl %%fs:0, %0" : "=r"(reg.prev));
    if (__builtin_setjmp(seh_buf))
    {
        __asm__ volatile("movl %0, %%fs:0" :: "r"(reg.prev) : "memory");
        return 1;
    }
    __asm__ volatile("movl %0, %%fs:0" :: "r"(&reg) : "memory");
    if (kind == 0) ((void (__cdecl *)(void *, size_t, size_t, int (__cdecl *)(const void *, const void *)))f)(v, 16, sizeof(int), seh_cmp);
    else if (kind == 1) ((void (__cdecl *)(void *, size_t, size_t, int (__cdecl *)(void *, const void *, const void *), void *))f)(v, 16, sizeof(int), seh_cmps, NULL);
    else ((void *(__cdecl *)(const void *, const void *, size_t, size_t, int (__cdecl *)(void *, const void *, const void *), void *))f)(&key, v, 16, sizeof(int), seh_cmps, NULL);
    __asm__ volatile("movl %0, %%fs:0" :: "r"(reg.prev) : "memory");
    return 0;
}
#endif

static int hexval(char c)
{
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return 0;
}

static size_t unhex(const char *h, unsigned char *out)
{
    size_t n = 0;
    if (h[0] == '-' && !h[1]) return 0;
    while (h[0] && h[1]) { out[n++] = hexval(h[0]) * 16 + hexval(h[1]); h += 2; }
    return n;
}

static void puthex(const unsigned char *p, size_t n)
{
    size_t i;
    if (!n) { fputs("-", stdout); return; }
    for (i = 0; i < n; i++) printf("%02x", p[i]);
}

static char *tok(char **s)
{
    char *b = *s, *e;
    while (*b == ' ') b++;
    e = b;
    while (*e && *e != ' ' && *e != '\n' && *e != '\r') e++;
    if (*e) *e++ = 0;
    *s = e;
    return b;
}

static unsigned char sbuf[65536], fbuf[65536];
static int *perr(int w) { return errno_fn[w](); }

/* qsort comparator state */
static unsigned char *q_base;
static size_t q_size;
static int q_mode;
static unsigned long long q_calls, q_hash;
static int __cdecl q_cmp(const void *a, const void *b)
{
    size_t ia = ((const unsigned char *)a - q_base) / q_size, ib = ((const unsigned char *)b - q_base) / q_size;
    q_calls++;
    q_hash = (q_hash ^ (ia * 1000003ull + ib)) * 0x100000001b3ull;
    if (q_mode == 0) return (int)((const unsigned char *)a)[0] - (int)((const unsigned char *)b)[0];
    return memcmp(a, b, q_size);
}

int main(void)
{
    static char line[300000];
    setvbuf(stdout, NULL, _IOFBF, 1 << 16);
    dll[0] = LoadLibraryA("ucrtbase.dll");
    dll[1] = LoadLibraryA("msvcrt.dll");
    if (!dll[0] || !dll[1]) { printf("ERR load\n"); return 1; }
    errno_fn[0] = sym(0, "_errno");
    errno_fn[1] = sym(1, "_errno");
    dll[2] = LoadLibraryA("vmmate_ucrtbase.dll");
    dll[3] = LoadLibraryA("vmmate_msvcrt.dll");
    errno_fn[2] = dll[2] ? (void *)GetProcAddress(LoadLibraryA("ucrtbase_wine.dll"), "_errno") : errno_fn[0];
    errno_fn[3] = dll[3] ? (void *)GetProcAddress(LoadLibraryA("msvcrt_wine.dll"), "_errno") : errno_fn[1];
    if (!dll[2]) dll[2] = dll[0];
    if (!dll[3]) dll[3] = dll[1];
    while (fgets(line, sizeof(line), stdin))
    {
        char *s = line, *cmd = tok(&s);
        if (!strcmp(cmd, "quit")) break;
        if (!strcmp(cmd, "strtod") || !strcmp(cmd, "wcstod") || !strcmp(cmd, "strtof") || !strcmp(cmd, "wcstof"))
        {
            int wide = cmd[0] == 'w', fl = cmd[5] == 'f';
            int w = which(tok(&s));
            size_t n = unhex(tok(&s), sbuf);
            void *end = NULL;
            sbuf[n] = sbuf[n + 1] = 0;
            *perr(w) = 12345;
            if (fl)
            {
                float (__cdecl *f)(const void *, void **) = sym(w, wide ? "wcstof" : "strtof");
                float v = f(sbuf, &end);
                uint32_t b; memcpy(&b, &v, 4);
                printf("%08x %d %d\n", b, (int)(((char *)end - (char *)sbuf) >> wide), *perr(w));
            }
            else
            {
                double (__cdecl *f)(const void *, void **) = sym(w, wide ? "wcstod" : "strtod");
                double v = f(sbuf, &end);
                uint64_t b; memcpy(&b, &v, 8);
                printf("%016llx %d %d\n", (unsigned long long)b, (int)(((char *)end - (char *)sbuf) >> wide), *perr(w));
            }
        }
        else if (!strcmp(cmd, "int"))
        {
            int w = which(tok(&s));
            char *fn = tok(&s);
            int base = atoi(tok(&s));
            int wide = fn[0] == 'w' || (fn[0] == '_' && fn[1] == 'w');
            size_t n = unhex(tok(&s), sbuf);
            void *end = sbuf;
            unsigned long long v;
            void *f = sym(w, fn);
            sbuf[n] = sbuf[n + 1] = 0;
            *perr(w) = 12345;
            if (!f) { printf("ERR nofn\n"); fflush(stdout); continue; }
            if (!strcmp(fn, "_strtoi64") || !strcmp(fn, "_strtoui64") || !strcmp(fn, "_wcstoi64") ||
                !strcmp(fn, "_wcstoui64") || !strcmp(fn, "strtoll") || !strcmp(fn, "strtoull") ||
                !strcmp(fn, "wcstoll") || !strcmp(fn, "wcstoull"))
                v = ((unsigned long long (__cdecl *)(const void *, void **, int))f)(sbuf, &end, base);
            else if (!strcmp(fn, "_atoi64") || !strcmp(fn, "_wtoi64") || !strcmp(fn, "atoll"))
                v = ((unsigned long long (__cdecl *)(const void *))f)(sbuf);
            else if (!strcmp(fn, "atoi") || !strcmp(fn, "atol") || !strcmp(fn, "_wtoi") || !strcmp(fn, "_wtol"))
                v = (unsigned)((int (__cdecl *)(const void *))f)(sbuf);
            else
                v = (unsigned)((unsigned long (__cdecl *)(const void *, void **, int))f)(sbuf, &end, base);
            printf("%016llx %d %d\n", v, (int)(((char *)end - (char *)sbuf) >> wide), *perr(w));
        }
        else if ((cmd[0] == 'm' || cmd[0] == 'f') && (cmd[1] == '1' || cmd[1] == '2') && !cmd[2])
        {
            int w = which(tok(&s));
            char *fn = tok(&s);
            unsigned long long x = strtoull(tok(&s), NULL, 16), y = 0;
            void *f = sym(w, fn);
            if (cmd[1] == '2') y = strtoull(tok(&s), NULL, 16);
            if (!f) { printf("ERR nofn\n"); fflush(stdout); continue; }
            *perr(w) = 0;
            if (cmd[0] == 'm')
            {
                double a, b, r; uint64_t rb;
                memcpy(&a, &x, 8); memcpy(&b, &y, 8);
                r = cmd[1] == '1' ? ((double (__cdecl *)(double))f)(a) : ((double (__cdecl *)(double, double))f)(a, b);
                memcpy(&rb, &r, 8);
                printf("%016llx %d\n", (unsigned long long)rb, *perr(w));
            }
            else
            {
                float a, b, r; uint32_t xa = (uint32_t)x, yb = (uint32_t)y, rb;
                memcpy(&a, &xa, 4); memcpy(&b, &yb, 4);
                r = cmd[1] == '1' ? ((float (__cdecl *)(float))f)(a) : ((float (__cdecl *)(float, float))f)(a, b);
                memcpy(&rb, &r, 4);
                printf("%08x %d\n", rb, *perr(w));
            }
        }
        else if (!strcmp(cmd, "qsort"))
        {
            int w = which(tok(&s));
            void (__cdecl *f)(void *, size_t, size_t, int (__cdecl *)(const void *, const void *)) = sym(w, "qsort");
            size_t n;
            q_size = atoi(tok(&s));
            q_mode = atoi(tok(&s));
            n = unhex(tok(&s), sbuf);
            q_base = sbuf; q_calls = 0; q_hash = 0xcbf29ce484222325ull;
            f(sbuf, n / q_size, q_size, q_cmp);
            puthex(sbuf, n);
            printf(" %llu %016llx\n", q_calls, q_hash);
        }
        else if (!strcmp(cmd, "scanf") || !strcmp(cmd, "wscanf"))
        {
            int w = which(tok(&s)), wide = cmd[0] == 'w', i, ret;
            unsigned long long opt = strtoull(tok(&s), NULL, 16);
            static unsigned char bufs[8][64];
            void *args[8];
            size_t nf = unhex(tok(&s), fbuf), ni = unhex(tok(&s), sbuf);
            fbuf[nf] = fbuf[nf + 1] = 0; sbuf[ni] = sbuf[ni + 1] = 0;
            memset(bufs, 0xaa, sizeof(bufs));
            for (i = 0; i < 8; i++) args[i] = bufs[i];
            *perr(w) = 12345;
            if (w == 0 || w == 2)
            {
                int (__cdecl *f)(unsigned __int64, const void *, size_t, const void *, void *, va_list) =
                    sym(w, wide ? "__stdio_common_vswscanf" : "__stdio_common_vsscanf");
                ret = f(opt, sbuf, (size_t)-1, fbuf, NULL, (va_list)args);
            }
            else
            {
                int (__cdecl *f)(const void *, const void *, ...) = sym(1, wide ? "swscanf" : "sscanf");
                ret = f(sbuf, fbuf, args[0], args[1], args[2], args[3], args[4], args[5], args[6], args[7]);
            }
            printf("%d %d", ret, *perr(w));
            for (i = 0; i < 8; i++) { putchar(' '); puthex(bufs[i], 64); }
            putchar('\n');
        }
        else if (!strcmp(cmd, "strftime"))
        {
            int w = which(tok(&s));
            size_t (__cdecl *f)(char *, size_t, const char *, const struct tm *) = sym(w, "strftime");
            struct tm tm;
            size_t nf = unhex(tok(&s), fbuf), r;
            static char out[1024];
            fbuf[nf] = 0;
            tm.tm_year = atoi(tok(&s)); tm.tm_mon = atoi(tok(&s)); tm.tm_mday = atoi(tok(&s));
            tm.tm_hour = atoi(tok(&s)); tm.tm_min = atoi(tok(&s)); tm.tm_sec = atoi(tok(&s));
            tm.tm_wday = atoi(tok(&s)); tm.tm_yday = atoi(tok(&s)); tm.tm_isdst = atoi(tok(&s));
            memset(out, 0, sizeof(out));
            *perr(w) = 12345;
            r = f(out, 256, (char *)fbuf, &tm);
            printf("%d %d ", (int)r, *perr(w));
            puthex((unsigned char *)out, strlen(out));
            putchar('\n');
        }
        else if (!strcmp(cmd, "strftimen") || !strcmp(cmd, "wcsftimen"))
        {
            int wide = cmd[0] == 'w';
            int w = which(tok(&s));
            size_t max = strtoul(tok(&s), NULL, 10), nf = unhex(tok(&s), fbuf), r, i;
            static unsigned char ob[2 * 1001];
            struct tm tm;
            fbuf[nf] = fbuf[nf + 1] = 0;
            tm.tm_year = atoi(tok(&s)); tm.tm_mon = atoi(tok(&s)); tm.tm_mday = atoi(tok(&s));
            tm.tm_hour = atoi(tok(&s)); tm.tm_min = atoi(tok(&s)); tm.tm_sec = atoi(tok(&s));
            tm.tm_wday = atoi(tok(&s)); tm.tm_yday = atoi(tok(&s)); tm.tm_isdst = atoi(tok(&s));
            if (max > 1000) max = 1000;
            memset(ob, 0xaa, sizeof(ob));
            *perr(w) = 12345;
            if (wide)
                r = ((size_t (__cdecl *)(wchar_t *, size_t, const wchar_t *, const struct tm *))sym(w, "wcsftime"))(
                        (wchar_t *)ob, max, (wchar_t *)fbuf, &tm);
            else
                r = ((size_t (__cdecl *)(char *, size_t, const char *, const struct tm *))sym(w, "strftime"))(
                        (char *)ob, max, (char *)fbuf, &tm);
            printf("%d %d ", (int)r, *perr(w));
            for (i = 0; i < (max + 1) << wide; i++) printf("%02x", ob[i]);
            putchar('\n');
        }
        else if (!strcmp(cmd, "gmtime"))
        {
            int w = which(tok(&s));
            int (__cdecl *f)(struct tm *, const __int64 *) = sym(w, "_gmtime64_s");
            __int64 t = _strtoi64(tok(&s), NULL, 10);
            struct tm tm;
            int r;
            memset(&tm, 0x55, sizeof(tm));
            *perr(w) = 12345;
            r = f(&tm, &t);
            printf("%d %d %d %d %d %d %d %d %d %d %d\n", r, *perr(w), tm.tm_year, tm.tm_mon, tm.tm_mday, tm.tm_hour,
                   tm.tm_min, tm.tm_sec, tm.tm_wday, tm.tm_yday, tm.tm_isdst);
        }
        else if (!strcmp(cmd, "mkgmtime") || !strcmp(cmd, "mkgmtimep"))
        {
            int p = cmd[8] == 'p';
            int w = which(tok(&s));
            __int64 (__cdecl *f)(struct tm *) = p ? NULL : sym(w, "_mkgmtime64");
            intptr_t (__cdecl *fp)(struct tm *) = p ? sym(w, "_mkgmtime") : NULL;
            struct tm tm;
            __int64 r;
            memset(&tm, 0, sizeof(tm));
            tm.tm_year = atoi(tok(&s)); tm.tm_mon = atoi(tok(&s)); tm.tm_mday = atoi(tok(&s));
            tm.tm_hour = atoi(tok(&s)); tm.tm_min = atoi(tok(&s)); tm.tm_sec = atoi(tok(&s));
            *perr(w) = 12345;
            r = p ? fp(&tm) : f(&tm);
            printf("%lld %d %d %d %d %d %d %d %d %d\n", (long long)r, *perr(w), tm.tm_year, tm.tm_mon, tm.tm_mday,
                   tm.tm_hour, tm.tm_min, tm.tm_sec, tm.tm_wday, tm.tm_yday);
        }
        else if (!strcmp(cmd, "lconv"))
        {
            /* the decimal point and LC_CTYPE handle of a _create_locale object, read at the
             * threadlocinfo offsets vmmate-crt uses (lconv, lc_handle) */
            int w = which(tok(&s));
            void *(__cdecl *cl)(int, const char *) = sym(w, "_create_locale");
            void (__cdecl *fl)(void *) = sym(w, "_free_locale");
            char *name = tok(&s);
            size_t off = atoi(tok(&s)), hoff = atoi(tok(&s));
            void **loc = cl(0, name);
            if (!loc) { printf("NULL\n"); fflush(stdout); continue; }
            {
                char *info = loc[0];
                char **lconv = *(char ***)(info + off);
                printf("%02x %u\n", (unsigned char)lconv[0][0], *(unsigned *)(info + hoff + 4 * 2));
            }
            fl(loc);
        }
        else if (!strcmp(cmd, "strtod_l") || !strcmp(cmd, "strtol_l"))
        {
            /* strtod_l D LOCALE HEX | strtol_l D LOCALE BASE HEX: _strtod_l / _strtol_l with a
             * _create_locale object of the Wine copy (U/M: of *_wine.dll) */
            int w = which(tok(&s)), isd = cmd[5] == 'd';
            const char *name = tok(&s);
            HMODULE lm = w == 2 ? GetModuleHandleA("ucrtbase_wine.dll") : w == 3 ? GetModuleHandleA("msvcrt_wine.dll") : dll[w];
            void *(__cdecl *cl)(int, const char *) = (void *)GetProcAddress(lm ? lm : dll[w & 1], "_create_locale");
            void (__cdecl *fl)(void *) = (void *)GetProcAddress(lm ? lm : dll[w & 1], "_free_locale");
            int base = isd ? 0 : atoi(tok(&s));
            size_t n = unhex(tok(&s), sbuf);
            void *loc = cl(0, name), *end = NULL;
            sbuf[n] = 0;
            *perr(w) = 12345;
            if (isd)
            {
                double (__cdecl *f)(const void *, void **, void *) = sym(w, "_strtod_l");
                double v = f(sbuf, &end, loc);
                uint64_t b; memcpy(&b, &v, 8);
                printf("%016llx %d %d\n", (unsigned long long)b, (int)((char *)end - (char *)sbuf), *perr(w));
            }
            else
            {
                long (__cdecl *f)(const void *, void **, int, void *) = sym(w, "_strtol_l");
                long v = f(sbuf, &end, base, loc);
                printf("%08lx %d %d\n", (unsigned long)v, (int)((char *)end - (char *)sbuf), *perr(w));
            }
            if (loc) fl(loc);
        }
        else if (!strcmp(cmd, "sprintf_l"))
        {
            /* sprintf_l D LOCALE FMTHEX ARGSHEX (8-byte slots): ucrtbase __stdio_common_vsprintf
             * (options 0) or msvcrt _vsnprintf_l into a 512-byte buffer, with a _create_locale
             * object of the Wine copy (for U/M: ucrtbase_wine.dll / msvcrt_wine.dll) */
            int w = which(tok(&s)), i, r;
            const char *name = tok(&s);
            HMODULE lm = w == 2 ? GetModuleHandleA("ucrtbase_wine.dll") : w == 3 ? GetModuleHandleA("msvcrt_wine.dll") : dll[w];
            void *(__cdecl *cl)(int, const char *) = (void *)GetProcAddress(lm ? lm : dll[w & 1], "_create_locale");
            void (__cdecl *fl)(void *) = (void *)GetProcAddress(lm ? lm : dll[w & 1], "_free_locale");
            static char out[512];
            static unsigned long long args[16];
            size_t nf = unhex(tok(&s), fbuf), na = unhex(tok(&s), (unsigned char *)args);
            void *loc = strcmp(name, "-") ? cl(0, name) : NULL;
            (void)na;
            fbuf[nf] = 0;
            memset(out, 0x55, sizeof(out));
            if (w == 0 || w == 2)
            {
                int (__cdecl *f)(unsigned __int64, char *, size_t, const char *, void *, va_list) = sym(w, "__stdio_common_vsprintf");
                r = f(0, out, 512, (char *)fbuf, loc, (va_list)args);
            }
            else
            {
                int (__cdecl *f)(char *, size_t, const char *, void *, va_list) = sym(w, "_vsnprintf_l");
                r = f(out, 512, (char *)fbuf, loc, (va_list)args);
            }
            printf("%d ", r);
            for (i = 0; i < 512 && out[i]; i++) printf("%02x", (unsigned char)out[i]);
            putchar('\n');
            if (loc) fl(loc);
        }
        else if (!strcmp(cmd, "snprintf_s"))
        {
            /* snprintf_s D WIDE SIZE COUNT|- FMTHEX ARGSHEX (8-byte slots): ucrtbase
             * __stdio_common_vsn[w]printf_s (options 0, no locale) or msvcrt _vsn[w]printf_s into a
             * buffer prefilled with 0x55 -> ret errno first SIZE+2 units in hex */
            int w = which(tok(&s)), wide = atoi(tok(&s)), i, r;
            size_t size = strtoul(tok(&s), NULL, 10);
            const char *cs = tok(&s);
            size_t count = strcmp(cs, "-") ? strtoul(cs, NULL, 10) : (size_t)-1;
            static unsigned char out[2048];
            static unsigned short wf[600];
            static unsigned long long args[16];
            size_t nf = unhex(tok(&s), fbuf);
            unhex(tok(&s), (unsigned char *)args);
            fbuf[nf] = 0;
            for (i = 0; i <= (int)nf; i++) wf[i] = fbuf[i];
            memset(out, 0x55, sizeof(out));
            *perr(w) = 12345;
            if (w == 0 || w == 2)
            {
                int (__cdecl *f)(unsigned __int64, void *, size_t, size_t, const void *, void *, va_list) =
                    sym(w, wide ? "__stdio_common_vsnwprintf_s" : "__stdio_common_vsnprintf_s");
                r = f(0, out, size, count, wide ? (void *)wf : (void *)fbuf, NULL, (va_list)args);
            }
            else
            {
                int (__cdecl *f)(void *, size_t, size_t, const void *, va_list) =
                    sym(w, wide ? "_vsnwprintf_s" : "_vsnprintf_s");
                r = f(out, size, count, wide ? (void *)wf : (void *)fbuf, (va_list)args);
            }
            printf("%d %d ", r, *perr(w));
            for (i = 0; i < (int)((size + 2) * (wide ? 2 : 1)) && i < (int)sizeof(out); i++) printf("%02x", out[i]);
            putchar('\n');
        }
        else if (!strcmp(cmd, "seh"))
        {
            int w = which(tok(&s));
            const char *fn = tok(&s);
#ifdef __i386__
            int kind = !strcmp(fn, "qsort") ? 0 : !strcmp(fn, "qsort_s") ? 1 : 2;
            if (seh_run(sym(w, fn), kind)) printf("caught %d\n", seh_calls);
            else printf("returned\n");
#else
            (void)w; (void)fn;
            printf("n/a\n");
#endif
        }
        else if (!strcmp(cmd, "qsortjmp"))
        {
            /* qsortjmp D: qsort (D's export) of 16 ints with a comparator that longjmps out on its
             * 5th call (on x64 an SEH unwind through the CRT's frames, as on Windows) -> "jumped N"
             * with the comparator call count, or "returned" */
            int w = which(tok(&s)), i;
            static int v[16];
            void (__cdecl *f)(void *, size_t, size_t, int (__cdecl *)(const void *, const void *)) = sym(w, "qsort");
            for (i = 0; i < 16; i++) v[i] = (i * 7) % 16;
            jmp_calls = 0;
            if (setjmp(jmp_env))
                printf("jumped %d\n", jmp_calls);
            else
            {
                f(v, 16, sizeof(int), jmp_cmp);
                printf("returned\n");
            }
        }
        else if (!strcmp(cmd, "bench"))
        {
            /* bench D FN N HEX: N calls of strtod/wcstod/strtol (base 10) or qsort (HEX: 4-byte
             * little-endian ints, sorted N times from the same input) -> ns per call */
            int w = which(tok(&s));
            char *fn = tok(&s);
            long n = atol(tok(&s)), i;
            size_t len = unhex(tok(&s), sbuf);
            LARGE_INTEGER f0, t0, t1;
            volatile double acc = 0;
            sbuf[len] = sbuf[len + 1] = 0;
            QueryPerformanceFrequency(&f0);
            QueryPerformanceCounter(&t0);
            if (!strcmp(fn, "strtod") || !strcmp(fn, "wcstod"))
            {
                double (__cdecl *f)(const void *, void **) = sym(w, fn);
                for (i = 0; i < n; i++) acc += f(sbuf, NULL);
            }
            else if (!strcmp(fn, "strtol"))
            {
                long (__cdecl *f)(const void *, void **, int) = sym(w, fn);
                for (i = 0; i < n; i++) acc += f(sbuf, NULL, 10);
            }
            else if (!strcmp(fn, "qsort"))
            {
                void (__cdecl *f)(void *, size_t, size_t, int (__cdecl *)(const void *, const void *)) = sym(w, "qsort");
                static unsigned char work[65536];
                q_mode = 1; q_size = 4; q_base = work;
                for (i = 0; i < n; i++) { memcpy(work, sbuf, len); f(work, len / 4, 4, q_cmp); }
            }
            QueryPerformanceCounter(&t1);
            printf("%.1f\n", (double)(t1.QuadPart - t0.QuadPart) * 1e9 / f0.QuadPart / (n ? n : 1));
        }
        else if (!strcmp(cmd, "setlocale"))
        {
            int w = which(tok(&s));
            char *(__cdecl *f)(int, const char *) = sym(w, "setlocale");
            /* a face built as a bare cdylib exports only what it serves: its Wine copy's locale */
            if (!f && w >= 2)
                f = (void *)GetProcAddress(LoadLibraryA(w == 2 ? "ucrtbase_wine.dll" : "msvcrt_wine.dll"), "setlocale");
            char *r = f ? f(0, tok(&s)) : NULL;
            printf("%s\n", r ? r : "NULL");
        }
        else
            printf("ERR cmd %s\n", cmd);
        fflush(stdout);
    }
    return 0;
}
