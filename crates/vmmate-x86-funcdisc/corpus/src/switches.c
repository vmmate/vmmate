/* switches.c: jump tables (dense, sparse, with holes), tail calls, noreturn helpers,
 * cold functions, recursion, varargs, function-pointer tables of static functions,
 * alloca and large stack frames, stdcall/fastcall on i386. */
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <malloc.h>
#include "common.h"

static volatile uint32_t g_seed = 12345;

NORETURN COLD static void die(const char *why, int code)
{
    fprintf(stderr, "fatal: %s (%d)\n", why, code);
    exit(code);
}

NORETURN NOINLINE void corpus_abort_helper(int code)
{
    if (code > 1000)
        abort();
    die("abort helper", code);
}

NOINLINE int dense_switch(int x)
{
    switch (x) {
    case 0: return 11;
    case 1: return g_seed ^ 22;
    case 2: return 33 + x * 3;
    case 3: return (int)(g_seed >> 3);
    case 4: return 55 - x;
    case 5: return 66 * x;
    case 6: return 77 ^ x;
    case 7: return 88 | x;
    case 8: return 99 & (x + 1);
    case 9: return 110 + (int)g_seed;
    case 10: return 121 - (int)g_seed;
    case 11: return 132 << 1;
    case 12: return 143 >> 1;
    case 13: return x * x;
    case 14: return x * 7 + 1;
    case 15: return 165;
    default: return -1;
    }
}

NOINLINE int holey_switch(int x)
{
    int r = 0;
    switch (x) {
    case 100: r = 1; break;
    case 102: r = (int)g_seed; break;
    case 103: r = 3; /* fallthrough */
    case 105: r += 5; break;
    case 108: r = x * 2; break;
    case 109: r = x - 9; break;
    case 111: r = 11; break;
    case 114: r = 14 + (int)g_seed; break;
    case 115: r = x / 3; break;
    case 117: r = 17; break;
    case 120: r = x ^ 0x55; break;
    default: r = -x; break;
    }
    return r + 1;
}

NOINLINE int sparse_switch(uint32_t x)
{
    switch (x) {
    case 1: return 1;
    case 100: return 2;
    case 1000: return 3;
    case 7777: return (int)g_seed;
    case 65536: return 5;
    case 99999: return 6;
    case 1000000: return 7;
    case 0x7fffffff: return 8;
    default: return 0;
    }
}

/* A switch whose cases call out, so each arm is a tail call at -O2. */
NOINLINE static int arm_a(int v) { return v * 3 + (int)g_seed; }
NOINLINE static int arm_b(int v) { return v ^ 0x1234; }
NOINLINE static int arm_c(int v) { return dense_switch(v & 15) + v; }
NOINLINE static int arm_d(int v) { return holey_switch(100 + (v % 21)); }
NOINLINE static int arm_e(int v) { return (int)sparse_switch((uint32_t)v * 100u); }

NOINLINE int tail_dispatch(int sel, int v)
{
    switch (sel & 7) {
    case 0: return arm_a(v);
    case 1: return arm_b(v);
    case 2: return arm_c(v);
    case 3: return arm_d(v);
    case 4: return arm_e(v);
    case 5: return arm_a(v + 1);
    case 6: return arm_b(v - 1);
    default: return arm_c(v * 2);
    }
}

/* Character classifier: dense table over a byte range. */
NOINLINE int classify(int c)
{
    switch (c) {
    case 'a': case 'e': case 'i': case 'o': case 'u': return 1;
    case 'b': case 'c': case 'd': case 'f': case 'g': return 2;
    case 'h': case 'j': case 'k': case 'l': case 'm': return 3;
    case 'n': case 'p': case 'q': case 'r': case 's': return 4;
    case 't': case 'v': case 'w': case 'x': case 'y': case 'z': return 5;
    case '0': case '1': case '2': case '3': case '4':
    case '5': case '6': case '7': case '8': case '9': return 6;
    case ' ': case '\t': case '\n': return 7;
    default: return 0;
    }
}

/* Static functions reachable only through a function-pointer table. */
static int op_add(int a, int b) { return a + b; }
static int op_sub(int a, int b) { return a - b; }
static int op_mul(int a, int b) { return a * b; }
static int op_div(int a, int b) { return b ? a / b : 0; }
static int op_mod(int a, int b) { return b ? a % b : 0; }
static int op_xor(int a, int b) { return a ^ b; }
static int op_shl(int a, int b) { return a << (b & 15); }
static int op_rot(int a, int b)
{
    unsigned u = (unsigned)a;
    b &= 31;
    return (int)((u << b) | (u >> ((32 - b) & 31)));
}

/* Writable and external, so the compiler cannot fold the table into a switch and inline the targets. */
typedef int (*binop_fn)(int, int);
binop_fn g_ops[] = { op_add, op_sub, op_mul, op_div, op_mod, op_xor, op_shl, op_rot };

NOINLINE int apply_op(unsigned idx, int a, int b)
{
    return g_ops[idx % (sizeof g_ops / sizeof g_ops[0])](a, b);
}

/* Recursion: direct, mutual and deep. */
NOINLINE unsigned ackermann(unsigned m, unsigned n)
{
    if (m == 0)
        return n + 1;
    if (n == 0)
        return ackermann(m - 1, 1);
    return ackermann(m - 1, ackermann(m, n - 1));
}

NOINLINE int is_odd(unsigned n);
NOINLINE int is_even(unsigned n) { return n == 0 ? 1 : is_odd(n - 1); }
NOINLINE int is_odd(unsigned n) { return n == 0 ? 0 : is_even(n - 1); }

NOINLINE uint64_t fib(unsigned n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }

/* Varargs. */
NOINLINE int sum_ints(int count, ...)
{
    va_list ap;
    int s = 0;
    va_start(ap, count);
    for (int i = 0; i < count; i++)
        s += va_arg(ap, int);
    va_end(ap);
    return s;
}

NOINLINE static int vformat_hash(const char *fmt, va_list ap)
{
    char buf[256];
    int n = vsnprintf(buf, sizeof buf, fmt, ap);
    uint32_t h = 0;
    for (int i = 0; i < n && i < (int)sizeof buf; i++)
        h = mix32(h, (unsigned char)buf[i]);
    return (int)h;
}

NOINLINE int format_hash(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    int r = vformat_hash(fmt, ap);
    va_end(ap);
    return r;
}

/* Large frame (> 4 KiB: __chkstk / ___chkstk_ms, UWOP_ALLOC_LARGE) and alloca (frame pointer). */
NOINLINE uint32_t big_frame(int n)
{
    volatile unsigned char buf[16384];
    for (int i = 0; i < (int)sizeof buf; i++)
        buf[i] = (unsigned char)(i * 7 + n);
    uint32_t h = 0;
    for (int i = 0; i < (int)sizeof buf; i += 97)
        h = mix32(h, buf[i]);
    return h;
}

NOINLINE uint32_t alloca_user(int n)
{
    if (n <= 0 || n > 4096)
        return 0;
    unsigned char *p = alloca((size_t)n);
    memset(p, n & 0xff, (size_t)n);
    uint32_t h = 0;
    for (int i = 0; i < n; i++)
        h = mix32(h, p[i] + (unsigned)i);
    return h;
}

NOINLINE uint32_t vla_user(int n)
{
    if (n <= 0 || n > 512)
        return 0;
    uint32_t v[n];
    for (int i = 0; i < n; i++)
        v[i] = (uint32_t)(i * n);
    return v[n - 1] ^ v[n / 2];
}

/* Cold function and a hot function with an unlikely error path. */
COLD int cold_report(int code)
{
    fprintf(stderr, "cold path %d\n", code);
    return -code;
}

NOINLINE int hot_with_cold_path(const int *v, int n)
{
    int s = 0;
    for (int i = 0; i < n; i++) {
        if (UNLIKELY(v[i] < 0)) {
            s += cold_report(v[i]);
            if (UNLIKELY(v[i] < -1000000))
                die("value out of range", v[i]);
            continue;
        }
        s += v[i] * 3;
    }
    return s;
}

/* Calling-convention variety (i386 only differs). */
NOINLINE int CC_STDCALL std_add3(int a, int b, int c) { return a + b * 2 + c * 3; }
NOINLINE int CC_FASTCALL fast_mix(int a, int b) { return (a << 3) ^ b; }

/* A function that never returns normally and has code after the call site. */
NOINLINE int checked_div(int a, int b)
{
    if (b == 0)
        corpus_abort_helper(7);
    return a / b;
}

int main(int argc, char **argv)
{
    (void)argv;
    uint32_t h = (uint32_t)argc;
    for (int i = -2; i < 20; i++)
        h = mix32(h, (uint32_t)dense_switch(i));
    for (int i = 98; i < 124; i++)
        h = mix32(h, (uint32_t)holey_switch(i));
    static const uint32_t sp[] = { 0, 1, 100, 1000, 7777, 65536, 99999, 1000000, 0x7fffffff, 5 };
    for (unsigned i = 0; i < sizeof sp / sizeof sp[0]; i++)
        h = mix32(h, (uint32_t)sparse_switch(sp[i]));
    for (int i = 0; i < 16; i++)
        h = mix32(h, (uint32_t)tail_dispatch(i, i * 13));
    const char *text = "the quick brown fox 0123456789\tjumps";
    for (const char *p = text; *p; p++)
        h = mix32(h, (uint32_t)classify(*p));
    for (unsigned i = 0; i < 16; i++)
        h = mix32(h, (uint32_t)apply_op(i, 1000 + (int)i, 3 + (int)i));
    h = mix32(h, ackermann(2, 3));
    h = mix32(h, (uint32_t)is_even(17) + 2u * (uint32_t)is_odd(10));
    h = mix32(h, (uint32_t)fib(20));
    h = mix32(h, (uint32_t)sum_ints(5, 1, 2, 3, 4, 5));
    h = mix32(h, (uint32_t)format_hash("%d-%s-%x", argc, "corpus", 0xbeef));
    h = mix32(h, big_frame(argc));
    h = mix32(h, alloca_user(100 + argc));
    h = mix32(h, vla_user(37));
    int vals[] = { 1, 2, 3, argc - 5, 4 };
    h = mix32(h, (uint32_t)hot_with_cold_path(vals, 5));
    h = mix32(h, (uint32_t)std_add3(1, 2, 3) + (uint32_t)fast_mix(4, 5));
    h = mix32(h, (uint32_t)checked_div(100, argc));
    printf("switches %08x\n", h);
    return 0;
}
