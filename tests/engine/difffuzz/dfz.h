/* Differential fuzz probes (scripts/diff-fuzz.py): the shared part of every target.
 *
 * One probe binary runs in two processes, one per arm (the oracle, e.g. VMMATE_BCRYPT_WINE=*, which sends
 * every export of the module set to Wine's <m>_wine.dll; and ours, the Rust module), on the same cases.
 * The driver compares the arms' per-case hashes; a difference is replayed verbosely on both arms
 * (the full records), classified, minimised (ddmin over the case bytes) and saved as a regression case.
 *
 * A case is a byte string. gen mode makes it from (seed, index) with the target's dfz_gen (random bytes
 * by default); the target's dfz_case interprets it (an op stream: dfz_u8/dfz_u32/dfz_pick read it, 0 past
 * the end, so every prefix and every deletion is again a valid case: the minimiser relies on that).
 * A case cleans up what it created, so cases are independent (replay, minimisation).
 *
 *   probe gen SEED START COUNT [v]   run cases START..START+COUNT-1
 *   probe replay FILE [v]            run the cases in FILE (lines "INDEX HEX")
 *   probe dump SEED START COUNT      print "X INDEX HEX" for each case (its bytes)
 *
 * Output: "B i" before case i (flushed: a crash leaves it as the last line), "C i HASH" after it (FNV-1a 64
 * of its record), with v also "R i RECORD"; "H i" when the watchdog ends a case that hangs; "done" at the end. A record never holds pointer or handle
 * values: handles are numbered per case in first-seen order (dfz_h), buffers are reported as length,
 * hash and the ranges of changed bytes (dfz_buf), each call with its return value and last error. With v,
 * every record item is also printed as "T ITEM" when it is made (flushed), so a crash shows the last call that
 * returned before it. */
#ifndef DFZ_H
#define DFZ_H
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdarg.h>
#include <stdint.h>
#pragma clang diagnostic ignored "-Wunused-function" /* each target uses some of the helpers */

#ifndef DFZ_CASE_MAX
#define DFZ_CASE_MAX 4096
#endif
#ifndef DFZ_REC_MAX
#define DFZ_REC_MAX 65536
#endif

typedef struct { const uint8_t *p; size_t n, i; } dfz_in;

static char dfz_rec_buf[DFZ_REC_MAX];
static size_t dfz_rec_len;
static int dfz_rec_full;
static int dfz_verbose;

static void dfz_rec(const char *fmt, ...)
{
    va_list ap;
    int n;
    size_t at = dfz_rec_len;
    if (dfz_rec_len >= DFZ_REC_MAX - 2) { dfz_rec_full = 1; return; }
    va_start(ap, fmt);
    n = vsnprintf(dfz_rec_buf + dfz_rec_len, DFZ_REC_MAX - 1 - dfz_rec_len, fmt, ap);
    va_end(ap);
    if (n < 0) return;
    if ((size_t)n >= DFZ_REC_MAX - 1 - dfz_rec_len) { dfz_rec_len = DFZ_REC_MAX - 2; dfz_rec_full = 1; }
    else dfz_rec_len += n;
    if (dfz_verbose) /* "T item" as it happens: a crash's last call is the line before it */
    {
        printf("T %s\n", dfz_rec_buf + at);
        fflush(stdout);
    }
    dfz_rec_buf[dfz_rec_len++] = ';';
    dfz_rec_buf[dfz_rec_len] = 0;
}

static uint64_t dfz_fnv(uint64_t h, const void *p, size_t n)
{
    const uint8_t *b = p;
    size_t i;
    for (i = 0; i < n; i++) { h ^= b[i]; h *= 0x100000001b3ull; }
    return h;
}
#define DFZ_FNV0 0xcbf29ce484222325ull

static uint64_t dfz_mix(uint64_t *s)
{
    uint64_t z = (*s += 0x9e3779b97f4a7c15ull);
    z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ull;
    z = (z ^ (z >> 27)) * 0x94d049bb133111ebull;
    return z ^ (z >> 31);
}

static uint8_t dfz_u8(dfz_in *in) { return in->i < in->n ? in->p[in->i++] : 0; }
static uint32_t dfz_u16(dfz_in *in) { uint32_t a = dfz_u8(in); return a | (uint32_t)dfz_u8(in) << 8; }
static uint32_t dfz_u32(dfz_in *in) { uint32_t a = dfz_u16(in); return a | dfz_u16(in) << 16; }
static uint32_t dfz_pick(dfz_in *in, uint32_t n) { return n ? dfz_u8(in) % n : 0; }
static int dfz_more(const dfz_in *in) { return in->i < in->n; }
/* A length that favours edges: 0, 1, the given sizes (+-1), then small random ones. */
static uint32_t dfz_len(dfz_in *in, uint32_t want, uint32_t max)
{
    uint32_t r = dfz_u8(in), v;
    switch (r & 7)
    {
    case 0: v = 0; break;
    case 1: v = want; break;
    case 2: v = want ? want - 1 : 0; break;
    case 3: v = want + 1; break;
    case 4: v = 1; break;
    default: v = dfz_u8(in) | (r & 0x80 ? (uint32_t)dfz_u8(in) << 8 : 0); break;
    }
    return v > max ? max : v;
}
static void dfz_bytes(dfz_in *in, void *dst, size_t n)
{
    uint8_t *d = dst;
    size_t i;
    for (i = 0; i < n; i++) d[i] = dfz_u8(in);
}

/* Handles in first-seen order (per case): "h0" is NULL, "hN" the N-th distinct value. Past DFZ_NH distinct
 * values a new one is DFZ_HOVER on both arms (one token for "table full", never another handle's id). */
#define DFZ_NH 256
#define DFZ_HOVER 999999
static uintptr_t dfz_hs[DFZ_NH];
static int dfz_nh;
static int dfz_hid(uintptr_t v)
{
    int i;
    if (!v) return 0;
    for (i = 0; i < dfz_nh; i++) if (dfz_hs[i] == v) return i + 1;
    if (dfz_nh >= DFZ_NH) return DFZ_HOVER;
    dfz_hs[dfz_nh++] = v;
    return dfz_nh;
}
#define dfz_h(v) dfz_hid((uintptr_t)(v))
/* A handle that was closed: a later object at the same address is a new handle (allocators reuse
 * addresses differently, which is not an answer). */
static void dfz_hforget(uintptr_t v)
{
    int i;
    for (i = 0; v && i < dfz_nh; i++) if (dfz_hs[i] == v) dfz_hs[i] = (uintptr_t)-1;
}
#define dfz_hclose(v) dfz_hforget((uintptr_t)(v))

/* Output buffers: fill with 0xCD before the call, report after it. */
static void dfz_fill(void *p, size_t n) { if (p) memset(p, 0xcd, n); }
static void dfz_buf(const char *name, const void *p, size_t n)
{
    const uint8_t *b = p;
    char rng[160];
    size_t i, r = 0, k = 0, changed = 0;
    if (!p) { dfz_rec("%s=null", name); return; }
    rng[0] = 0;
    for (i = 0; i < n; i++)
    {
        size_t j;
        if (b[i] == 0xcd) continue;
        for (j = i; j < n && b[j] != 0xcd; j++) changed++;
        if (r < 6 && k < sizeof(rng))
        {
            int w = snprintf(rng + k, sizeof(rng) - k, "%s%zu-%zu", r ? "," : "", i, j - 1);
            if (w > 0) k = k + (size_t)w < sizeof(rng) ? k + (size_t)w : sizeof(rng) - 1;
        }
        r++;
        i = j;
    }
    if (r > 6 && k < sizeof(rng) - 1) snprintf(rng + k, sizeof(rng) - k, ",+%zu", r - 6);
    dfz_rec("%s[%zu] chg=%zu{%s} #%016llx", name, n, changed, rng, (unsigned long long)dfz_fnv(DFZ_FNV0, p, n));
}
/* A value that is only compared as "same in both arms" when the arms are deterministic. */
#define DFZ_CALL(name, T, fmt, expr) \
    do { T dfz_r_; SetLastError(0xdeadbeef); dfz_r_ = (expr); \
         dfz_rec("%s=" fmt " le=%lx", name, dfz_r_, GetLastError()); } while (0)

/* The target provides these (DFZ_GEN defined: its own generator). */
static void dfz_init(void);
static void dfz_case(dfz_in *in);
#ifdef DFZ_GEN
static size_t dfz_gen(uint64_t seed, uint64_t idx, uint8_t *buf, size_t cap);
#else
#ifndef DFZ_CASE_LEN
#define DFZ_CASE_LEN 160
#endif
static size_t dfz_gen(uint64_t seed, uint64_t idx, uint8_t *buf, size_t cap)
{
    uint64_t s = seed * 0x9e3779b97f4a7c15ull ^ (idx + 1) * 0xd1b54a32d192ed03ull;
    size_t n = DFZ_CASE_LEN / 2 + (size_t)(dfz_mix(&s) % (DFZ_CASE_LEN / 2 + 1)), i;
    if (n > cap) n = cap;
    for (i = 0; i < n; i++) buf[i] = (uint8_t)dfz_mix(&s);
    return n;
}
#endif

static uint8_t dfz_case_buf[DFZ_CASE_MAX];

/* The watchdog: a case that runs longer than DFZ_CASE_SECS (default 10, env DFZ_CASE_SECS) ends the process
 * with "H i" (a hang: e.g. Wine's bcrypt waiting forever on an uninitialised critical section). */
static volatile LONG dfz_case_tick, dfz_case_live;
static volatile uint64_t dfz_case_idx;
static DWORD dfz_case_secs = 10;
static DWORD WINAPI dfz_watchdog(void *arg)
{
    (void)arg;
    for (;;)
    {
        Sleep(500);
        if (dfz_case_live && GetTickCount() - (DWORD)dfz_case_tick > dfz_case_secs * 1000)
        {
            printf("\nH %llu\n", (unsigned long long)dfz_case_idx);
            fflush(stdout);
            TerminateProcess(GetCurrentProcess(), 3);
        }
    }
    return 0;
}

static void dfz_run1(uint64_t idx, const uint8_t *p, size_t n)
{
    dfz_in in = { p, n, 0 };
    printf("B %llu\n", (unsigned long long)idx);
    fflush(stdout);
    dfz_case_idx = idx;
    dfz_case_tick = (LONG)GetTickCount();
    dfz_case_live = 1;
    dfz_rec_len = 0; dfz_rec_full = 0; dfz_rec_buf[0] = 0; dfz_nh = 0;
    dfz_case(&in);
    dfz_case_live = 0;
    if (dfz_rec_full) dfz_rec("record-truncated");
    printf("C %llu %016llx\n", (unsigned long long)idx,
           (unsigned long long)dfz_fnv(DFZ_FNV0, dfz_rec_buf, dfz_rec_len));
    if (dfz_verbose) printf("R %llu %s\n", (unsigned long long)idx, dfz_rec_buf);
}

static int dfz_unhex(const char *s, uint8_t *out, size_t cap)
{
    size_t n = 0;
    while (s[0] && s[1] && n < cap)
    {
        unsigned v;
        if (sscanf(s, "%2x", &v) != 1) break;
        out[n++] = (uint8_t)v;
        s += 2;
    }
    return (int)n;
}

int main(int argc, char **argv)
{
    static char line[2 * DFZ_CASE_MAX + 64];
    setvbuf(stdout, NULL, _IOFBF, 1 << 16);
    /* no error boxes; a crash ends the process (the driver reads the last "B" line) */
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    if (argc >= 2 && !strcmp(argv[1], "selftest"))
    {
        /* the framework's own invariants (the driver runs this once per environment) */
        int i, bad = 0;
        dfz_nh = 0;
        for (i = 1; i <= DFZ_NH + 40; i++)
        {
            int id = dfz_hid((uintptr_t)i * 16);
            if (id != (i <= DFZ_NH ? i : DFZ_HOVER)) { printf("selftest FAIL handle %d id %d\n", i, id); bad = 1; break; }
        }
        if (!bad && dfz_hid(16) != 1) { printf("selftest FAIL known handle\n"); bad = 1; }
        dfz_hforget(32);
        if (!bad && dfz_hid(32) != DFZ_HOVER) { printf("selftest FAIL forgotten handle reused an id\n"); bad = 1; }
        dfz_nh = 0;
        printf(bad ? "selftest failed\n" : "selftest ok\n");
        fflush(stdout);
        return bad;
    }
    if (argc < 3) { printf("usage: gen SEED START COUNT [v] | replay FILE [v] | dump SEED START COUNT\n"); return 2; }
    {
        char v[16];
        if (GetEnvironmentVariableA("DFZ_CASE_SECS", v, sizeof(v)) && atoi(v) > 0) dfz_case_secs = atoi(v);
        CloseHandle(CreateThread(NULL, 0, dfz_watchdog, NULL, 0, NULL));
    }
    dfz_init();
    if (!strcmp(argv[1], "gen") || !strcmp(argv[1], "dump"))
    {
        uint64_t seed, start, count, i;
        if (argc < 5) return 2;
        seed = strtoull(argv[2], NULL, 0); start = strtoull(argv[3], NULL, 0); count = strtoull(argv[4], NULL, 0);
        dfz_verbose = argc > 5 && argv[5][0] == 'v';
        for (i = start; i < start + count; i++)
        {
            size_t n = dfz_gen(seed, i, dfz_case_buf, sizeof(dfz_case_buf)), k;
            if (argv[1][0] == 'd')
            {
                printf("X %llu ", (unsigned long long)i);
                for (k = 0; k < n; k++) printf("%02x", dfz_case_buf[k]);
                printf("\n");
            }
            else dfz_run1(i, dfz_case_buf, n);
        }
    }
    else if (!strcmp(argv[1], "replay"))
    {
        FILE *f = fopen(argv[2], "r");
        dfz_verbose = argc > 3 && argv[3][0] == 'v';
        if (!f) { printf("cannot open %s\n", argv[2]); return 2; }
        while (fgets(line, sizeof(line), f))
        {
            unsigned long long idx;
            char *sp = strchr(line, ' ');
            int n;
            if (line[0] == '#' || !sp || sscanf(line, "%llu", &idx) != 1) continue;
            n = dfz_unhex(sp + 1, dfz_case_buf, sizeof(dfz_case_buf));
            dfz_run1(idx, dfz_case_buf, (size_t)n);
        }
        fclose(f);
    }
    printf("done\n");
    fflush(stdout);
    return 0;
}
#endif
