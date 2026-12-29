/* Tiny x86-64 Windows DLL for vmmate-x86's end-to-end test: no CRT, no imports.
 * Build: crates/vmmate-x86/fixtures/build.sh (x86_64-w64-mingw32-gcc). The checked-in
 * compute.dll / leaf.bin are what the tests run; the expected values are computed in Rust. */

typedef unsigned long long u64;
typedef long long i64;
typedef unsigned int u32;
typedef unsigned char u8;

#define EXPORT __declspec(dllexport)

/* FNV-1a over a buffer (byte loads, multiply). */
EXPORT u64 fnv1a(const u8 *p, u64 n)
{
    u64 h = 0xcbf29ce484222325ull;
    for (u64 i = 0; i < n; i++) {
        h ^= p[i];
        h *= 0x100000001b3ull;
    }
    return h;
}

/* Integer dot product (32-bit loads, 64-bit accumulate; vectorized by -O2 with SSE2). */
EXPORT i64 dot(const int *a, const int *b, int n)
{
    i64 s = 0;
    for (int i = 0; i < n; i++)
        s += (i64)a[i] * b[i];
    return s;
}

/* Horner evaluation of sum_{k<n} x^k / (k+1) in double precision (SSE2 scalar). */
EXPORT double series(double x, int n)
{
    double r = 0.0;
    for (int k = n - 1; k >= 0; k--)
        r = r * x + 1.0 / (double)(k + 1);
    return r;
}

/* Longest Collatz chain below `limit` (branches, shifts, 64-bit arithmetic). */
EXPORT u32 collatz_best(u32 limit)
{
    u32 best = 1, best_len = 0;
    for (u32 s = 1; s < limit; s++) {
        u64 v = s;
        u32 len = 0;
        while (v != 1) {
            v = (v & 1) ? 3 * v + 1 : v >> 1;
            len++;
        }
        if (len > best_len) {
            best_len = len;
            best = s;
        }
    }
    return best;
}

/* Calls through a table of function pointers: the table holds absolute addresses, so the
 * image needs base relocations when it is not loaded at its preferred base. */
static u64 op_add(u64 a, u64 b) { return a + b; }
static u64 op_mul(u64 a, u64 b) { return a * b; }
static u64 op_xor(u64 a, u64 b) { return a ^ b; }
static u64 op_rot(u64 a, u64 b) { return (a << (b & 63)) | (a >> ((64 - (b & 63)) & 63)); }
static u64 (*const volatile ops[4])(u64, u64) = { op_add, op_mul, op_xor, op_rot };

EXPORT u64 dispatch(u64 seed, u32 rounds)
{
    u64 v = seed;
    for (u32 i = 0; i < rounds; i++)
        v = ops[(v >> 7) & 3](v, i + 1);
    return v;
}

/* Insertion sort of 32-bit ints in place; returns a checksum of the sorted array. */
EXPORT u64 sort_sum(int *a, int n)
{
    for (int i = 1; i < n; i++) {
        int x = a[i], j = i - 1;
        while (j >= 0 && a[j] > x) {
            a[j + 1] = a[j];
            j--;
        }
        a[j + 1] = x;
    }
    u64 h = 0;
    for (int i = 0; i < n; i++)
        h = h * 31 + (u32)a[i];
    return h;
}

int DllMainCRTStartup(void *inst, u32 reason, void *reserved)
{
    (void)inst; (void)reason; (void)reserved;
    return 1;
}
