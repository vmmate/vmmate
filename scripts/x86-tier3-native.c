/* TIER3 WP-G: the tier-3 bench kernels as native arm64 code, the ceiling arm of
 * scripts/x86-tier3-bench.py (the panel's "vma" arm: what an arm64 build of the same loop costs).
 * Built by the script with aarch64-linux-gnu-gcc -O2 -march=armv8.4-a (no SVE) under qemu-aarch64 on
 * Linux, and with clang -O2 -mcpu=apple-m1 on macOS: two codegens, not one ceiling. Each kernel is
 * its x86 twin's algorithm in C (crates/vmmate-x86/tests/tier3_bench.rs: same data layout and
 * loop structure), as a compiler would build it, not the twin's instructions: the checksum is
 * this program's own and is not compared with the x86 digest.
 * Usage: x86-tier3-native <kernel> <iterations>; prints "native <kernel> iters <n>: <checksum>". */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static uint8_t data[0x9000];

static void fill(void)
{
    uint64_t s = 0x71330003;
    for (int i = 0x1000; i < 0x4000; i++) {
        s = s * 6364136223846793005ull + 1442695040888963407ull;
        data[i] = (uint8_t)(s >> 33);
    }
}

/* x264 common/pixel.c pixel_satd_8x4, twice (the 8x8 the AVX2 block computes) */
typedef uint16_t sum_t;
typedef uint32_t sum2_t;
#define BITS_PER_SUM (8 * sizeof(sum_t))
#define HADAMARD4(d0, d1, d2, d3, s0, s1, s2, s3) {\
    sum2_t t0 = s0 + s1; sum2_t t1 = s0 - s1; sum2_t t2 = s2 + s3; sum2_t t3 = s2 - s3;\
    d0 = t0 + t2; d2 = t0 - t2; d1 = t1 + t3; d3 = t1 - t3; }
static inline sum2_t abs2(sum2_t a)
{
    sum2_t s = ((a >> (BITS_PER_SUM - 1)) & (((sum2_t)1 << BITS_PER_SUM) + 1)) * ((sum_t)-1);
    return (a + s) ^ s;
}
__attribute__((noinline)) static int satd_8x4(const uint8_t *p1, intptr_t i1, const uint8_t *p2, intptr_t i2)
{
    sum2_t tmp[4][4], a0, a1, a2, a3, sum = 0;
    for (int i = 0; i < 4; i++, p1 += i1, p2 += i2) {
        a0 = (p1[0] - p2[0]) + ((sum2_t)(p1[4] - p2[4]) << BITS_PER_SUM);
        a1 = (p1[1] - p2[1]) + ((sum2_t)(p1[5] - p2[5]) << BITS_PER_SUM);
        a2 = (p1[2] - p2[2]) + ((sum2_t)(p1[6] - p2[6]) << BITS_PER_SUM);
        a3 = (p1[3] - p2[3]) + ((sum2_t)(p1[7] - p2[7]) << BITS_PER_SUM);
        HADAMARD4(tmp[i][0], tmp[i][1], tmp[i][2], tmp[i][3], a0, a1, a2, a3);
    }
    for (int i = 0; i < 4; i++) {
        HADAMARD4(a0, a1, a2, a3, tmp[0][i], tmp[1][i], tmp[2][i], tmp[3][i]);
        sum += abs2(a0) + abs2(a1) + abs2(a2) + abs2(a3);
    }
    return (((sum_t)sum) + (sum >> BITS_PER_SUM)) >> 1;
}
static uint64_t satd(uint64_t n)
{
    uint64_t acc = 0;
    for (uint64_t k = 0; k < n; k++) {
        const uint8_t *a = data + 0x1000 + (k & 15) * 8, *b = data + 0x2000 + (k & 15) * 8;
        acc += satd_8x4(a, 64, b, 64) + satd_8x4(a + 4 * 64, 64, b + 4 * 64, 64);
    }
    return acc;
}

/* LzmaDec.c's literal decoder */
static uint32_t range, code, inpos;
__attribute__((noinline)) static unsigned lzma_byte(uint16_t *probs)
{
    unsigned i = 1;
    do {
        unsigned ttt = probs[i];
        if (range < 0x1000000) {
            range <<= 8;
            code = (code << 8) | data[0x3000 + (inpos++ & 0xfff)];
        }
        uint32_t bound = (range >> 11) * ttt;
        if (code < bound) {
            range = bound;
            probs[i] = (uint16_t)(ttt + ((0x800 - ttt) >> 5));
            i += i;
        } else {
            range -= bound;
            code -= bound;
            probs[i] = (uint16_t)(ttt - (ttt >> 5));
            i = i + i + 1;
        }
    } while (i < 0x100);
    return i;
}
static uint64_t lzma(uint64_t n)
{
    uint16_t *probs = (uint16_t *)(data + 0x1000);
    for (int k = 0; k < 0x100; k++)
        probs[k] = 0x400;
    range = 0xffffffff;
    memcpy(&code, data + 0x3ff0, 4);
    code &= 0x7fffffff;
    inpos = 0;
    uint64_t out = 0;
    for (uint64_t k = 0; k < n; k++)
        out = out * 31 + (uint8_t)lzma_byte(probs);
    return out ^ range ^ code;
}

/* V8-style SMI loop */
static int32_t smi_sum;
static uint64_t smi_slow, smi_idx;
__attribute__((noinline)) static void octane_sum(void)
{
    const int64_t *el = (const int64_t *)(data + 0x1000), *lim = (const int64_t *)(data + 0x1800);
    for (int k = 0; k < 16; k++, smi_idx++) {
        unsigned j = smi_idx & 0xff;
        int64_t v = el[j];
        if (v & 1) {
            smi_sum += (int32_t)(((uint64_t)v >> 1) & 0xff);
            smi_slow++;
            continue;
        }
        int32_t r;
        if (__builtin_add_overflow(smi_sum, (int32_t)(v >> 1), &r)) {
            smi_sum = 0;
            smi_slow++;
            continue;
        }
        smi_sum = r > (int32_t)lim[j] ? (int32_t)lim[j] : r;
    }
}
static uint64_t octane(uint64_t n)
{
    for (uint64_t k = 0; k < n; k++)
        octane_sum();
    return (uint32_t)smi_sum ^ (smi_slow << 32);
}

/* a rotated loop with an if/else */
__attribute__((noinline)) static int32_t headbelow_f(unsigned start, int n)
{
    const uint32_t *v = (const uint32_t *)(data + 0x1000);
    int32_t a = 0;
    for (int i = 0; i < n; i++) {
        uint32_t x = v[(start + i) & 0x3ff];
        if (x & 1)
            a += 2 * (int32_t)x;
        else
            a -= (int32_t)x;
    }
    return a;
}
static uint64_t headbelow(uint64_t n)
{
    uint64_t acc = 0;
    for (uint64_t k = 0; k < n; k++)
        acc += (uint32_t)headbelow_f((unsigned)(5 * k), 24);
    return acc;
}

/* the ec kernel's native twin: the callee is an ordinary call */
static volatile uint64_t ec_count;
__attribute__((noinline)) static void ec_add(void) { ec_count++; }
__attribute__((noinline)) static uint64_t ec_work(uint64_t k, uint64_t acc)
{
    acc += ((const uint64_t *)(data + 0x1000))[k & 0xff];
    ec_add();
    return acc + ec_count;
}
static uint64_t ec(uint64_t n)
{
    uint64_t acc = 0;
    for (uint64_t k = 0; k < n; k++)
        acc = ec_work(k, acc);
    return acc;
}

int main(int argc, char **argv)
{
    if (argc != 3)
        return 2;
    uint64_t n = strtoull(argv[2], 0, 10), r;
    fill();
    const char *k = argv[1];
    if (!strcmp(k, "satd"))
        r = satd(n);
    else if (!strcmp(k, "lzma"))
        r = lzma(n);
    else if (!strcmp(k, "octane"))
        r = octane(n);
    else if (!strcmp(k, "headbelow"))
        r = headbelow(n);
    else if (!strcmp(k, "ec"))
        r = ec(n);
    else
        return 2;
    printf("native %s iters %llu: %016llx\n", k, (unsigned long long)n, (unsigned long long)r);
    return 0;
}
