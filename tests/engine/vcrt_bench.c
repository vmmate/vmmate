/* SPDX-License-Identifier: LGPL-2.1-or-later
 * vcrt_bench (docs/designs/crt-complete.md section 7.3): the never-slower bench for the
 * msvcr100/110/120 and vcruntime140 faces. An x64 exe (x86_64-w64-mingw32-gcc -O2 -fno-builtin) that
 * loads one module and times its served exports, one line per (export, case):
 *
 *   vcrt_bench.exe <dll> [ms-per-case]     -> "<dll> <export> <case> <ns-per-call> <calls>"
 *
 * <dll> is a module name or path: "msvcr120.dll" (the front under WINEDLLOVERRIDES=msvcr120=n,b with
 * VMMATE_VCRT=1: native Rust, one x64 -> EC crossing per call) or an app-local x64 copy beside the exe
 * (Wine's or Microsoft's msvcr120.dll: every instruction emulated). The Mac runs it both ways and
 * joins the lines on (export, case); an export whose native time is above the emulated one goes on
 * the losers list (STATE-vcrt-faces.md) and is never shipped slower. Names the module lacks print
 * "n/a". Each case runs for about ms-per-case (default 200) after a warm-up; the result is the best
 * of 3 rounds.
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdarg.h>
#include <stdint.h>

static HMODULE dll;
static const char *dllname;
static double ms_per_case = 200;
static volatile uintptr_t sink;

static void *sym(const char *n) { return (void *)GetProcAddress(dll, n); }
static double now_ns(void)
{
    static LARGE_INTEGER f;
    LARGE_INTEGER c;
    if (!f.QuadPart) QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&c);
    return (double)c.QuadPart * 1e9 / (double)f.QuadPart;
}

typedef void (*body_t)(void *ctx, int n);

/* ns per call: n calls per batch, batches until the case's time is spent; best of 3 rounds */
static void run(const char *name, const char *kase, body_t body, void *ctx)
{
    double best = 1e30;
    long long total = 0;
    int n = 16;
    body(ctx, n);
    for (int round = 0; round < 3; round++)
    {
        double t0 = now_ns(), t;
        long long calls = 0;
        do { body(ctx, n); calls += n; t = now_ns(); if (t - t0 < 1e6) n *= 2; } while (t - t0 < ms_per_case * 1e6 / 3);
        if ((t - t0) / calls < best) best = (t - t0) / calls;
        total += calls;
    }
    printf("%s %s %s %.2f %lld\n", dllname, name, kase, best, total);
}

static unsigned char src_buf[1 << 16], dst_buf[1 << 16];
static wchar_t wsrc[4096];
static size_t size_arg;

/* point ptr at the export (or print n/a) and time body */
#define BENCH(ptr, name, kase, body) do { *(void **)&(ptr) = sym(name); if (!(ptr)) printf("%s %s %s n/a\n", dllname, name, kase); else run(name, kase, body, NULL); } while (0)

static void *(__cdecl *f_memcpy)(void *, const void *, size_t);
static void b_memcpy(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += (uintptr_t)f_memcpy(dst_buf, src_buf, size_arg); }
static void *(__cdecl *f_memmove)(void *, const void *, size_t);
static void b_memmove(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += (uintptr_t)f_memmove(dst_buf + 1, dst_buf, size_arg); }
static void *(__cdecl *f_memset)(void *, int, size_t);
static void b_memset(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += (uintptr_t)f_memset(dst_buf, i, size_arg); }
static int (__cdecl *f_memcmp)(const void *, const void *, size_t);
static void b_memcmp(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += f_memcmp(dst_buf, src_buf, size_arg); }
static void *(__cdecl *f_memchr)(const void *, int, size_t);
static void b_memchr(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += (uintptr_t)f_memchr(src_buf, 0x7f, size_arg); }
static size_t (__cdecl *f_strlen)(const char *);
static void b_strlen(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += f_strlen((char *)src_buf); }
static size_t (__cdecl *f_wcslen)(const wchar_t *);
static void b_wcslen(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += f_wcslen(wsrc); }
static int (__cdecl *f_strcmp)(const char *, const char *);
static void b_strcmp(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += f_strcmp((char *)src_buf, (char *)dst_buf); }
static int (__cdecl *f_strncmp)(const char *, const char *, size_t);
static void b_strncmp(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += f_strncmp((char *)src_buf, (char *)dst_buf, size_arg); }
static char *(__cdecl *f_strchr)(const char *, int);
static void b_strchr(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += (uintptr_t)f_strchr((char *)src_buf, 'z'); }
static char *(__cdecl *f_strstr)(const char *, const char *);
static void b_strstr(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += (uintptr_t)f_strstr((char *)src_buf, "zyx"); }

static int (__cdecl *f_vsnprintf)(char *, size_t, const char *, va_list);
static const char *pf_fmt;
static int pf_call(const char *fmt, ...) { va_list ap; int r; va_start(ap, fmt); r = f_vsnprintf((char *)dst_buf, 256, fmt, ap); va_end(ap); return r; }
static void b_pf_int(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += pf_call(pf_fmt, i, i * 7, "name"); }
static void b_pf_dbl(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += pf_call(pf_fmt, i * 1.0001, 3.14159e10 / (i + 1)); }

static double (__cdecl *f_strtod)(const char *, char **);
static const char *num_text;
static void b_strtod(void *c, int n) { (void)c; for (int i = 0; i < n; i++) { double v = f_strtod(num_text, NULL); sink += (uintptr_t)(int64_t)v; } }
static int (__cdecl *f_atoi)(const char *);
static void b_atoi(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += f_atoi(num_text); }
static long (__cdecl *f_strtol)(const char *, char **, int);
static void b_strtol(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += f_strtol(num_text, NULL, 0); }

static void (__cdecl *f_qsort)(void *, size_t, size_t, int (__cdecl *)(const void *, const void *));
static void *(__cdecl *f_bsearch)(const void *, const void *, size_t, size_t, int (__cdecl *)(const void *, const void *));
static int __cdecl icmp(const void *a, const void *b) { int x = *(const int *)a, y = *(const int *)b; return (x > y) - (x < y); }
static int q_arr[4096], q_src[4096];
static void b_qsort(void *c, int n) { (void)c; for (int i = 0; i < n; i++) { memcpy(q_arr, q_src, size_arg * sizeof(int)); f_qsort(q_arr, size_arg, sizeof(int), icmp); sink += q_arr[0]; } }
static void b_bsearch(void *c, int n) { (void)c; for (int i = 0; i < n; i++) { int k = q_arr[(i * 7) % size_arg]; sink += (uintptr_t)f_bsearch(&k, q_arr, size_arg, sizeof(int), icmp); } }

struct tm9 { int sec, min, hour, mday, mon, year, wday, yday, isdst; };
static size_t (__cdecl *f_strftime)(char *, size_t, const char *, const struct tm9 *);
static const struct tm9 tm0 = { 5, 4, 3, 2, 0, 126, 5, 1, 0 };
static void b_strftime(void *c, int n) { (void)c; for (int i = 0; i < n; i++) sink += f_strftime((char *)dst_buf, 256, "%Y-%m-%d %H:%M:%S %a %b %j", &tm0); }
static int (__cdecl *f_gmtime64_s)(struct tm9 *, const long long *);
static void b_gmtime(void *c, int n) { (void)c; struct tm9 t; for (int i = 0; i < n; i++) { long long s = 1700000000LL + i * 3601LL; sink += f_gmtime64_s(&t, &s) + t.hour; } }
static double (__cdecl *f_m1)(double);
static void b_m1(void *c, int n) { (void)c; double acc = 0; for (int i = 0; i < n; i++) acc += f_m1(1.0 + i * 1e-3); sink += (uintptr_t)(int64_t)acc; }

int main(int argc, char **argv)
{
    if (argc < 2) { printf("usage: vcrt_bench.exe <dll> [ms-per-case]\n"); return 2; }
    dllname = argv[1];
    if (argc > 2) ms_per_case = atof(argv[2]);
    dll = LoadLibraryA(dllname);
    if (!dll) { printf("ERR load %s\n", dllname); return 1; }
    for (size_t i = 0; i < sizeof(src_buf); i++) { src_buf[i] = (unsigned char)('a' + i % 23); dst_buf[i] = src_buf[i]; }
    src_buf[sizeof(src_buf) - 1] = dst_buf[sizeof(dst_buf) - 1] = 0;
    for (size_t i = 0; i < 4095; i++) wsrc[i] = (wchar_t)('a' + i % 23);
    for (int i = 0; i < 4096; i++) q_src[i] = (int)((i * 2654435761u) >> 8);
    static const size_t sizes[] = { 8, 64, 512, 8192 };
    static const char *size_names[] = { "8B", "64B", "512B", "8KB" };
    char kase[32];
    for (int s = 0; s < 4; s++)
    {
        size_arg = sizes[s];
        BENCH(f_memcpy, "memcpy", size_names[s], b_memcpy);
        BENCH(f_memmove, "memmove", size_names[s], b_memmove);
        BENCH(f_memset, "memset", size_names[s], b_memset);
        /* the comparisons scan equal buffers to the end */
        memcpy(dst_buf, src_buf, sizeof(dst_buf));
        BENCH(f_memcmp, "memcmp", size_names[s], b_memcmp);
        BENCH(f_memchr, "memchr", size_names[s], b_memchr);
        BENCH(f_strncmp, "strncmp", size_names[s], b_strncmp);
        /* NUL-terminated strings of this length */
        src_buf[sizes[s]] = dst_buf[sizes[s]] = 0;
        wsrc[sizes[s] < 4095 ? sizes[s] : 4095] = 0;
        BENCH(f_strlen, "strlen", size_names[s], b_strlen);
        BENCH(f_wcslen, "wcslen", size_names[s], b_wcslen);
        BENCH(f_strcmp, "strcmp", size_names[s], b_strcmp);
        BENCH(f_strchr, "strchr", size_names[s], b_strchr);
        BENCH(f_strstr, "strstr", size_names[s], b_strstr);
        src_buf[sizes[s]] = dst_buf[sizes[s]] = (unsigned char)('a' + sizes[s] % 23);
        wsrc[sizes[s] < 4095 ? sizes[s] : 4095] = (wchar_t)('a' + sizes[s] % 23);
    }
    pf_fmt = "%d items, id %08x, %s";
    BENCH(f_vsnprintf, "_vsnprintf", "ints", b_pf_int);
    pf_fmt = "%f %.3e";
    BENCH(f_vsnprintf, "_vsnprintf", "doubles", b_pf_dbl);
    pf_fmt = "%.17g %g";
    BENCH(f_vsnprintf, "_vsnprintf", "g17", b_pf_dbl);
    static const char *nums[][2] = { { "short", "42" }, { "decimal", "-12345.678e-3" }, { "long", "3.14159265358979323846264338327950288" } };
    for (int i = 0; i < 3; i++)
    {
        num_text = nums[i][1];
        BENCH(f_strtod, "strtod", nums[i][0], b_strtod);
        BENCH(f_atoi, "atoi", nums[i][0], b_atoi);
        BENCH(f_strtol, "strtol", nums[i][0], b_strtol);
    }
    static const size_t qn[] = { 16, 256, 4096 };
    for (int i = 0; i < 3; i++)
    {
        size_arg = qn[i];
        snprintf(kase, sizeof(kase), "%u", (unsigned)qn[i]);
        BENCH(f_qsort, "qsort", kase, b_qsort);
        BENCH(f_bsearch, "bsearch", kase, b_bsearch);
    }
    BENCH(f_strftime, "strftime", "date", b_strftime);
    BENCH(f_gmtime64_s, "_gmtime64_s", "2023", b_gmtime);
    static const char *maths[] = { "exp2", "log2", "cbrt", "trunc", "round" };
    for (int i = 0; i < 5; i++)
        BENCH(f_m1, maths[i], "x", b_m1);
    fflush(stdout);
    return 0;
}
