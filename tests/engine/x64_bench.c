/* x64_bench.exe: CPU-bound x86-64 benchmark for VMMate's emulator vs Rosetta.
 * The same binary runs on the Rosetta engine (vmm5, x86_64 Wine) and on native arm64 Wine with
 * VMMate's emulator. Kernels: integer ALU loop, sieve, recursive fib (call/ret), CRC-32 table
 * walk, double-precision n-body-ish loop (SSE2 scalar), memcpy-like 8-byte copy, and a
 * "chatty" loop calling a native function (strlen in ucrtbase) to measure x64 <-> native
 * transitions. Prints best-of-N milliseconds per kernel and a checksum.
 *
 * Build: x86_64-w64-mingw32-clang -O2 x64_bench.c
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static double now_ms(void)
{
    LARGE_INTEGER c, f;
    QueryPerformanceCounter(&c);
    QueryPerformanceFrequency(&f);
    return (double)c.QuadPart * 1000.0 / (double)f.QuadPart;
}

static unsigned __attribute__((noinline)) k_intloop(unsigned n)
{
    unsigned a = 1, b = 2, c = 3, i;
    for (i = 0; i < n; i++)
    {
        a += b ^ i; b = (b << 3) | (b >> 29); c -= a & 0xff; a ^= c + i; b += a >> 2;
    }
    return a ^ b ^ c;
}

static unsigned __attribute__((noinline)) k_sieve(unsigned char *s, unsigned n)
{
    unsigned i, j, count = 0;
    memset(s, 1, n);
    for (i = 2; i < n; i++)
    {
        if (!s[i]) continue;
        count++;
        for (j = i + i; j < n; j += i) s[j] = 0;
    }
    return count;
}

static unsigned __attribute__((noinline)) k_fib(unsigned n)
{
    return n < 2 ? n : k_fib(n - 1) + k_fib(n - 2);
}

static unsigned crc_table[256];

static unsigned __attribute__((noinline)) k_crc(const unsigned char *p, unsigned n)
{
    unsigned c = 0xffffffff, i;
    for (i = 0; i < n; i++) c = crc_table[(c ^ p[i]) & 0xff] ^ (c >> 8);
    return ~c;
}

static double __attribute__((noinline)) k_float(unsigned n)
{
    double x = 0.5, y = 1.5, vx = 0.01, vy = -0.02, e = 0;
    unsigned i;
    for (i = 0; i < n; i++)
    {
        double r2 = x * x + y * y + 0.01;
        double inv = 1.0 / (r2 * 1.0001);
        vx -= x * inv * 0.001; vy -= y * inv * 0.001;
        x += vx; y += vy; e += vx * vx + vy * vy;
    }
    return e;
}

static unsigned long long __attribute__((noinline)) k_copy(unsigned long long *d, const unsigned long long *s, unsigned n)
{
    unsigned i;
    unsigned long long sum = 0;
    for (i = 0; i < n; i++) { d[i] = s[i]; sum += d[i]; }
    return sum;
}

static size_t __attribute__((noinline)) k_native_calls(const char *const *strs, unsigned n)
{
    size_t t = 0;
    unsigned i;
    for (i = 0; i < n; i++) t += strlen(strs[i & 3]);
    return t;
}

#define BEST(name, expr, reps)                                          \
    do {                                                                \
        double best = 1e30; int r_;                                     \
        for (r_ = 0; r_ < (reps); r_++)                                 \
        {                                                               \
            double t0 = now_ms();                                       \
            check += (unsigned long long)(expr);                        \
            double t1 = now_ms() - t0;                                  \
            if (t1 < best) best = t1;                                   \
        }                                                               \
        printf("%-14s %10.3f ms\n", name, best);                        \
        total += best;                                                  \
    } while (0)

int main(int argc, char **argv)
{
    unsigned long long check = 0;
    double total = 0;
    int reps = argc > 1 ? atoi(argv[1]) : 5;
    unsigned char *sieve = malloc(1 << 22);
    unsigned long long *src = malloc(8 << 17), *dst = malloc(8 << 17);
    const char *strs[4] = { "alpha", "beta-gamma", "delta epsilon zeta", "x" };
    unsigned i, k;

    for (i = 0; i < 256; i++)
    {
        unsigned c = i;
        for (k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >> 1) : c >> 1;
        crc_table[i] = c;
    }
    for (i = 0; i < (1 << 17); i++) src[i] = i * 0x9e3779b97f4a7c15ull;

    BEST("intloop", k_intloop(50000000), reps);
    BEST("sieve", k_sieve(sieve, 1 << 22), reps);
    BEST("fib", k_fib(30), reps);
    BEST("crc32", k_crc(sieve, 1 << 22), reps);
    BEST("float", (unsigned long long)(k_float(10000000) * 1000), reps);
    BEST("copy", k_copy(dst, src, 1 << 17), reps * 4);
    BEST("native-calls", k_native_calls(strs, 1000000), reps);
    printf("total %.3f ms, checksum %llx\n", total, check);
    return 0;
}
