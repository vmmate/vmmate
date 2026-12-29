/* Native-DLL candidates benchmark (docs/designs/native-dlls.md): the per-call cost of the system
 * DLL exports that emulated x86 apps call most, measured from the app's side. Each line is
 * "time <name> <ns per operation>" (fastest of 60 short rounds); a check line "check <name> ok|FAIL" follows
 * the functional checks so the same program is the proof-of-concept oracle in both modes
 * (VMMATE_X86_NDLL=0 and on).
 *
 *   ndll_bench.exe [iterations scale, default 1]
 *
 * Build: i686-w64-mingw32-clang -O2 -o ndll_bench32.exe tests/engine/ndll_bench.c
 *        x86_64-w64-mingw32-clang -O2 -o ndll_bench64.exe tests/engine/ndll_bench.c
 * Everything is called through pointers from GetProcAddress, so the compiler never inlines an
 * intrinsic in place of the DLL export (on i386, kernel32's Interlocked* are real exports).
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static LARGE_INTEGER freq;
static int scale = 1;
static int fails;

static double now_ns(void)
{
    LARGE_INTEGER t;
    QueryPerformanceCounter(&t);
    return (double)t.QuadPart * 1e9 / (double)freq.QuadPart;
}

/* many short rounds, the fastest one counts: robust against a loaded host (a round of ~1 ms
 * usually runs unpreempted on one core) */
#define BENCH(name, n, body)                                           \
    do {                                                               \
        double best = 1e30;                                            \
        long iters = (long)(n) * scale / 20;                           \
        for (int r = 0; r < 60; r++) {                                 \
            double t0 = now_ns();                                      \
            for (long i = 0; i < iters; i++) { body; }                 \
            double dt = (now_ns() - t0) / iters;                       \
            if (dt < best) best = dt;                                  \
        }                                                              \
        printf("time %s %.1f\n", name, best);                          \
        fflush(stdout);                                                \
    } while (0)

static void check(const char *name, int ok)
{
    printf("check %s %s\n", name, ok ? "ok" : "FAIL");
    if (!ok) fails++;
}

typedef void (WINAPI *pcs_t)(CRITICAL_SECTION *);
typedef BOOL (WINAPI *ptry_t)(CRITICAL_SECTION *);
typedef void (WINAPI *psrw_t)(SRWLOCK *);
typedef BOOLEAN (WINAPI *ptrysrw_t)(SRWLOCK *);
typedef LONG (WINAPI *pinc_t)(LONG volatile *);
typedef LONG (WINAPI *pcmpx_t)(LONG volatile *, LONG, LONG);
typedef void *(WINAPI *pheapalloc_t)(HANDLE, DWORD, SIZE_T);
typedef BOOL (WINAPI *pheapfree_t)(HANDLE, DWORD, void *);
typedef void *(__cdecl *pmalloc_t)(size_t);
typedef void (__cdecl *pfree_t)(void *);
typedef void *(__cdecl *pmemcpy_t)(void *, const void *, size_t);
typedef void *(__cdecl *pmemset_t)(void *, int, size_t);
typedef size_t (__cdecl *pstrlen_t)(const char *);
typedef int (__cdecl *pstrcmp_t)(const char *, const char *);
typedef char *(__cdecl *pstrchr_t)(const char *, int);
typedef char *(__cdecl *pstrcpy_t)(char *, const char *);
typedef void *(__cdecl *pmemchr_t)(const void *, int, size_t);
typedef int (__cdecl *psprintf_t)(char *, const char *, ...);
typedef DWORD (WINAPI *ptls_t)(DWORD);
typedef DWORD (WINAPI *pvoid_t)(void);
typedef BOOL (WINAPI *pqpc_t)(LARGE_INTEGER *);
typedef int (WINAPI *pmb2wc_t)(UINT, DWORD, const char *, int, WCHAR *, int);
typedef void *(__cdecl *prealloc_t)(void *, size_t);
typedef void *(__cdecl *pcalloc_t)(size_t, size_t);
typedef size_t (__cdecl *pmsize_t)(void *);
typedef BOOLEAN (WINAPI *psetuv_t)(HANDLE, ULONG, void *, void *);
typedef BOOLEAN (WINAPI *pgetui_t)(HANDLE, ULONG, void *, void **, ULONG *);

/* ---- heap checks (N3, the native heap): more than 64 blocks per size class, so a native
 * heap's size classes go native (native-dlls.md); the same checks hold for Wine's heap ---- */

static unsigned rng = 12345;
static unsigned rnd(void) { rng = rng * 1103515245 + 12345; return rng >> 8; }

static void fill(unsigned char *p, size_t n, unsigned seed)
{
    for (size_t i = 0; i < n; i++) p[i] = (unsigned char)(seed + i * 7);
}

static int same(const unsigned char *p, size_t n, unsigned seed)
{
    for (size_t i = 0; i < n; i++) if (p[i] != (unsigned char)(seed + i * 7)) return 0;
    return 1;
}

static int all_zero(const unsigned char *p, size_t n)
{
    for (size_t i = 0; i < n; i++) if (p[i]) return 0;
    return 1;
}

static psetuv_t pSetUserValue;
static pgetui_t pGetUserInfo;

#define NBLK 600
static int heap_checks(HANDLE heap)
{
    static unsigned char *p[NBLK];
    static size_t sz[NBLK];
    int ok = 1;
    for (int i = 0; i < NBLK; i++)
    {
        sz[i] = (i % 3 == 0) ? (rnd() % 64) : (i % 3 == 1) ? (rnd() % 2000) : (rnd() % 20000);
        p[i] = HeapAlloc(heap, (i & 4) ? HEAP_ZERO_MEMORY : 0, sz[i]);
        if (!p[i] || ((UINT_PTR)p[i] & 7)) return 0;
        if ((i & 4) && !all_zero(p[i], sz[i])) ok = 0;
        if (HeapSize(heap, 0, p[i]) != sz[i]) ok = 0;
        fill(p[i], sz[i], i);
    }
    for (int i = 0; i < NBLK; i++)
    {
        if (!same(p[i], sz[i], i) || !HeapValidate(heap, 0, p[i])) ok = 0;
        if (i % 2)
        {
            size_t n = (i % 4 == 1) ? sz[i] / 2 : sz[i] * 3 + 5;
            unsigned char *q = HeapReAlloc(heap, HEAP_ZERO_MEMORY, p[i], n);
            if (!q || !same(q, n < sz[i] ? n : sz[i], i) || HeapSize(heap, 0, q) != n) { ok = 0; continue; }
            if (n > sz[i] && !all_zero(q + sz[i], n - sz[i])) ok = 0;
            p[i] = q;
            sz[i] = n;
            fill(p[i], sz[i], i);
        }
        if (i % 5 == 0)
        {
            /* in place only: either the same block or a failure that keeps the old one */
            unsigned char *q = HeapReAlloc(heap, HEAP_REALLOC_IN_PLACE_ONLY, p[i], sz[i] + 1);
            if (q && q != p[i]) ok = 0;
            if (q) sz[i]++, p[i][sz[i] - 1] = (unsigned char)(i + (sz[i] - 1) * 7);
            if (HeapSize(heap, 0, p[i]) != sz[i]) ok = 0;
        }
    }
    if (pSetUserValue && pGetUserInfo)
    {
        for (int i = 0; i < NBLK; i += 7)
        {
            void *v = NULL;
            ULONG f = 0;
            if (pSetUserValue(heap, 0, p[i], (void *)(UINT_PTR)(0x1000 + i)) &&
                (!pGetUserInfo(heap, 0, p[i], &v, &f) || v != (void *)(UINT_PTR)(0x1000 + i))) ok = 0;
        }
    }
    /* a block grown far past the size classes, and back */
    {
        unsigned char *q = HeapReAlloc(heap, 0, p[3], 300000);
        if (!q || !same(q, sz[3], 3)) ok = 0;
        else
        {
            fill(q, 300000, 99);
            q = HeapReAlloc(heap, 0, q, 1000);
            if (!q || !same(q, 1000, 99) || HeapSize(heap, 0, q) != 1000) ok = 0;
            if (q) p[3] = q, sz[3] = 1000, fill(q, 1000, 3);
        }
    }
    for (int i = 0; i < NBLK; i++)
    {
        if (!same(p[i], sz[i], i)) ok = 0;
        if (!HeapFree(heap, 0, p[i])) ok = 0;
    }
    if (!HeapFree(heap, 0, NULL)) ok = 0;
    return ok;
}

static HANDLE mt_heap;
static volatile LONG mt_bad;

static DWORD WINAPI heap_worker(void *arg)
{
    unsigned char *live[64] = {0};
    size_t lsz[64] = {0};
    unsigned seed = (unsigned)(UINT_PTR)arg, r = seed + 1;
    for (int i = 0; i < 40000; i++)
    {
        int k = i & 63;
        if (live[k])
        {
            if (!same(live[k], lsz[k], k + seed) || HeapSize(mt_heap, 0, live[k]) != lsz[k]) InterlockedIncrement(&mt_bad);
            HeapFree(mt_heap, 0, live[k]);
        }
        r = r * 1103515245 + 12345;
        lsz[k] = (r >> 8) % 600;
        live[k] = HeapAlloc(mt_heap, 0, lsz[k]);
        if (!live[k]) { InterlockedIncrement(&mt_bad); continue; }
        fill(live[k], lsz[k], k + seed);
    }
    for (int k = 0; k < 64; k++) HeapFree(mt_heap, 0, live[k]);
    return 0;
}

static int heap_threads(HANDLE heap)
{
    HANDLE h[4];
    mt_heap = heap;
    mt_bad = 0;
    for (int i = 0; i < 4; i++) h[i] = CreateThread(NULL, 0, heap_worker, (void *)(UINT_PTR)(i * 1000), 0, NULL);
    WaitForMultipleObjects(4, h, TRUE, INFINITE);
    for (int i = 0; i < 4; i++) CloseHandle(h[i]);
    return mt_bad == 0;
}

/* ---- heap introspection over a heap whose blocks are partly the native heap's (a size
 * class goes native after its first allocations): HeapWalk sees every live block once, as a
 * busy entry with its size or inside one busy entry (Wine's own LFH reports its groups so),
 * and no freed block as busy, also after walks abandoned at any point and inside
 * HeapLock/HeapUnlock;
 * HeapSummary's allocated bytes are the live sizes; HeapValidate passes; HeapLock holds ---- */
#define WALK_MAX 600
static void *walk_blk[WALK_MAX];
static SIZE_T walk_sz[WALK_MAX];
static int walk_live[WALK_MAX];
static int walk_order[WALK_MAX]; /* indices sorted by address */

static int walk_cmp(const void *a, const void *b)
{
    char *x = walk_blk[*(const int *)a], *y = walk_blk[*(const int *)b];
    return x < y ? -1 : x > y;
}

/* the first position in walk_order whose block is at or above p */
static int walk_lower(const void *p)
{
    int lo = 0, hi = WALK_MAX;
    while (lo < hi)
    {
        int mid = (lo + hi) / 2;
        if ((char *)walk_blk[walk_order[mid]] < (const char *)p) lo = mid + 1;
        else hi = mid;
    }
    return lo;
}

/* one walk, at most `stop` entries (-1: to the end); returns the entries seen, -1 on an error */
static int walk_once(HANDLE h, int stop, int *seen)
{
    PROCESS_HEAP_ENTRY e;
    int n = 0;
    memset(seen, 0, sizeof(int) * WALK_MAX);
    e.lpData = NULL;
    while (stop < 0 || n < stop)
    {
        if (!HeapWalk(h, &e))
        {
            if (GetLastError() == ERROR_NO_MORE_ITEMS) return n;
            printf("note walk: error %lu after %d entries\n", GetLastError(), n);
            return -1;
        }
        n++;
        if (n > 1000000) return -1;
        if (!(e.wFlags & PROCESS_HEAP_ENTRY_BUSY)) continue;
        {
            int k = walk_lower(e.lpData), i;
            if (k == WALK_MAX) continue;
            i = walk_order[k];
            if (walk_blk[i] != e.lpData)
            {
                /* a busy entry holding blocks (Wine's own LFH groups): its live blocks count as seen */
                for (; k < WALK_MAX && (char *)walk_blk[walk_order[k]] < (char *)e.lpData + e.cbData; k++)
                    seen[walk_order[k]] += walk_live[walk_order[k]];
                continue;
            }
            if (!walk_live[i] || e.cbData != walk_sz[i])
            {
                printf("note walk: block %d %p live %d size %lu reported %lu flags %x\n", i, e.lpData, walk_live[i],
                       (unsigned long)walk_sz[i], (unsigned long)e.cbData, e.wFlags);
                return -1;
            }
            seen[i]++;
        }
    }
    return n;
}

static int walk_complete(HANDLE h, int *seen)
{
    if (walk_once(h, -1, seen) < 0) return 0;
    for (int i = 0; i < WALK_MAX; i++)
        if (walk_blk[i] && seen[i] != walk_live[i])
        {
            printf("note walk: block %d %p (size %lu) seen %d times, live %d\n", i, walk_blk[i],
                   (unsigned long)walk_sz[i], seen[i], walk_live[i]);
            return 0;
        }
    return 1;
}

typedef struct { DWORD cb; SIZE_T cbAllocated, cbCommitted, cbReserved, cbMaxReserve; } heap_summary_t;
typedef BOOL (WINAPI *psummary_t)(HANDLE, DWORD, heap_summary_t *);

static int heap_walk_checks(HANDLE h, psummary_t sum)
{
    static int seen[WALK_MAX];
    SIZE_T total = 0;
    int n, ok = 1;
    for (int i = 0; i < WALK_MAX; i++)
    {
        walk_sz[i] = i % 5 == 4 ? 300 + i : 24 + (i % 4) * 8;
        walk_blk[i] = HeapAlloc(h, 0, walk_sz[i]);
        walk_live[i] = walk_blk[i] != NULL;
        walk_order[i] = i;
    }
    qsort(walk_order, WALK_MAX, sizeof(int), walk_cmp);
    for (int i = 0; i < WALK_MAX; i += 3)
    {
        HeapFree(h, 0, walk_blk[i]);
        walk_live[i] = 0;
    }
    for (int i = 0; i < WALK_MAX; i++) if (walk_live[i]) total += walk_sz[i];
    ok &= walk_complete(h, seen);
    /* abandoned walks: restart from every point of a walk */
    n = walk_once(h, -1, seen);
    for (int k = 0; ok && k <= n + 1; k += (k < 12 || k > n - 12) ? 1 : 61)
    {
        walk_once(h, k, seen);
        ok &= walk_complete(h, seen);
    }
    if (!ok) printf("note walk: abandoned walks\n");
    if (!HeapValidate(h, 0, NULL)) ok = 0, printf("note walk: HeapValidate\n");
    if (sum)
    {
        heap_summary_t s;
        memset(&s, 0, sizeof(s));
        s.cb = sizeof(s);
        if (!sum(h, 0, &s) || s.cbAllocated < total)
            ok = 0, printf("note walk: HeapSummary allocated %lu, live %lu\n", (unsigned long)s.cbAllocated,
                           (unsigned long)total);
    }
    if (!(HeapLock(h) && walk_complete(h, seen) && HeapUnlock(h))) ok = 0, printf("note walk: locked walk\n");
    for (int i = 0; i < WALK_MAX; i++) if (walk_live[i]) HeapFree(h, 0, walk_blk[i]);
    memset(walk_blk, 0, sizeof(walk_blk));
    return ok;
}

static int crt_checks(pmalloc_t m, pfree_t f, prealloc_t r, pcalloc_t c, pmsize_t ms)
{
    static unsigned char *p[NBLK];
    static size_t sz[NBLK];
    int ok = 1;
    for (int i = 0; i < NBLK; i++)
    {
        sz[i] = rnd() % ((i & 1) ? 100 : 5000);
        p[i] = (i % 3) ? m(sz[i]) : c(1, sz[i]);
        if (!p[i]) return 0;
        if (i % 3 == 0 && !all_zero(p[i], sz[i])) ok = 0;
        if (ms && ms(p[i]) != sz[i]) ok = 0;
        fill(p[i], sz[i], i);
    }
    for (int i = 0; i < NBLK; i++)
    {
        size_t n = sz[i] * 2 + 1;
        unsigned char *q = r(p[i], n);
        if (!q || !same(q, sz[i], i)) { ok = 0; continue; }
        p[i] = q;
        sz[i] = n;
        fill(q, n, i);
    }
    for (int i = 0; i < NBLK; i++)
    {
        if (!same(p[i], sz[i], i)) ok = 0;
        f(p[i]);
    }
    f(NULL);
    return ok;
}

static CRITICAL_SECTION shared_cs;
static SRWLOCK shared_srw = SRWLOCK_INIT;
static volatile LONG shared_counter;
static pcs_t pEnter, pLeave;
static psrw_t pAcqEx, pRelEx;

static DWORD WINAPI cs_worker(void *arg)
{
    long n = (long)(INT_PTR)arg;
    for (long i = 0; i < n; i++)
    {
        pEnter(&shared_cs);
        shared_counter++;
        pLeave(&shared_cs);
    }
    return 0;
}

/* recursion under contention, and the kernel32 forwarders mixed with ntdll's exports */
static pcs_t pK32EnterG, pK32LeaveG;
static DWORD WINAPI cs_rec_worker(void *arg)
{
    long n = (long)(INT_PTR)arg;
    for (long i = 0; i < n; i++)
    {
        pEnter(&shared_cs);
        if (pK32EnterG) pK32EnterG(&shared_cs); else pEnter(&shared_cs);
        shared_counter++;
        pLeave(&shared_cs);
        if (pK32LeaveG) pK32LeaveG(&shared_cs); else pLeave(&shared_cs);
    }
    return 0;
}

/* a guest hook on an export (Detours-style jmp at the entry) must run instead of a native
 * binding; an access violation inside an export reaches the app's handler */
static LONG WINAPI hook_inc(LONG volatile *p)
{
    (void)p;
    return 12345;
}

static volatile LONG av_seen;
static void *av_target;
static LONG WINAPI av_handler(EXCEPTION_POINTERS *e)
{
    if (e->ExceptionRecord->ExceptionCode != EXCEPTION_ACCESS_VIOLATION ||
        (void *)e->ExceptionRecord->ExceptionInformation[1] != av_target)
        return EXCEPTION_CONTINUE_SEARCH;
    av_seen++;
#ifndef _WIN64
    /* InterlockedIncrement(p): stdcall, no frame; return to the caller with -1 */
    e->ContextRecord->Eip = *(DWORD *)e->ContextRecord->Esp;
    e->ContextRecord->Esp += 8;
    e->ContextRecord->Eax = (DWORD)-1;
    return EXCEPTION_CONTINUE_EXECUTION;
#else
    return EXCEPTION_CONTINUE_SEARCH;
#endif
}

static DWORD WINAPI srw_worker(void *arg)
{
    long n = (long)(INT_PTR)arg;
    for (long i = 0; i < n; i++)
    {
        pAcqEx(&shared_srw);
        shared_counter++;
        pRelEx(&shared_srw);
    }
    return 0;
}

/* ---- N5, the TEB helpers: TLS (TEB slots and the expansion array), FLS and the last error
 * (Win32 API reference: TlsGetValue clears the last error when it succeeds; an index past
 * TLS_MINIMUM_AVAILABLE + 1024 fails with ERROR_INVALID_PARAMETER) ---- */
typedef LPVOID (WINAPI *ptlsget_t)(DWORD);
typedef BOOL (WINAPI *ptlsset_t)(DWORD, LPVOID);
typedef void (WINAPI *pseterr_t)(DWORD);
typedef DWORD (WINAPI *pgeterr_t)(void);
static ptlsget_t pTlsGetA[2], pFlsGetA[2];
static ptlsset_t pTlsSetA[2], pFlsSetA[2];
static pseterr_t pSetErrA[4];
static pgeterr_t pGetErrA[3];
static DWORD teb_slots[2], teb_fls;
static volatile LONG teb_bad;

#ifndef _WIN64
static DWORD teb_last_error(void) { return *(DWORD *)((char *)NtCurrentTeb() + 0x34); }
static DWORD teb_last_status(void) { return *(DWORD *)((char *)NtCurrentTeb() + 0xbf4); }
#else
static DWORD teb_last_error(void) { return *(DWORD *)((char *)NtCurrentTeb() + 0x68); }
static DWORD teb_last_status(void) { return *(DWORD *)((char *)NtCurrentTeb() + 0x1250); }
#endif

/* the same checks through kernel32 and kernelbase, in every thread (a new thread has no
 * expansion array until it stores into an expansion slot) */
static int teb_checks(int fresh_thread)
{
    int ok = 1;
    for (int m = 0; m < 2; m++)
    {
        ptlsget_t get = pTlsGetA[m];
        ptlsset_t set = pTlsSetA[m];
        if (!get || !set) continue;
        for (int k = 0; k < 2; k++)
        {
            DWORD idx = teb_slots[k];
            void *want = (void *)(DWORD_PTR)(0x5150 + 16 * k + m);
            SetLastError(77);
            /* a fresh thread reads 0 (an expansion slot: no array yet), with the error cleared */
            if (fresh_thread && m == 0 && (get(idx) != NULL || GetLastError() != 0)) ok = 0;
            SetLastError(78);
            if (!set(idx, want) || GetLastError() != 78) ok = 0;
            SetLastError(79);
            if (get(idx) != want || GetLastError() != 0 || teb_last_error() != 0) ok = 0;
        }
        /* invalid indices: NULL / FALSE and ERROR_INVALID_PARAMETER */
        for (int k = 0; k < 3; k++)
        {
            static const DWORD bad[3] = { 64 + 1024, 0x7fffffff, TLS_OUT_OF_INDEXES };
            SetLastError(0);
            if (get(bad[k]) != NULL || GetLastError() != ERROR_INVALID_PARAMETER) ok = 0;
            SetLastError(0);
            if (set(bad[k], (void *)1) || GetLastError() != ERROR_INVALID_PARAMETER) ok = 0;
        }
    }
    /* SetLastError and its aliases write only LastErrorValue */
    for (int m = 0; m < 4; m++)
    {
        DWORD st = teb_last_status();
        if (!pSetErrA[m]) continue;
        pSetErrA[m](0x1000 + m);
        for (int g = 0; g < 3; g++)
            if (pGetErrA[g] && pGetErrA[g]() != 0x1000 + (DWORD)m) ok = 0;
        if (teb_last_error() != 0x1000 + (DWORD)m || teb_last_status() != st) ok = 0;
        pSetErrA[m](0xffffffff);
        if (GetLastError() != 0xffffffff) ok = 0;
    }
    /* FLS: a set value reads back (both DLLs); a fresh thread reads NULL */
    for (int m = 0; m < 2; m++)
    {
        void *want = (void *)(DWORD_PTR)(0x6160 + m);
        if (!pFlsGetA[m] || !pFlsSetA[m]) continue;
        SetLastError(77);
        if (fresh_thread && m == 0 && pFlsGetA[m](teb_fls) != NULL) ok = 0;
        if (!pFlsSetA[m](teb_fls, want)) ok = 0;
        SetLastError(77);
        if (pFlsGetA[m](teb_fls) != want || GetLastError() != 0) ok = 0;
    }
    return ok;
}

/* ---- N5, SLists: the header (winnt.h) after each operation, as the x86 code leaves it:
 * push/pop/flush of a non-empty list add 1 to Sequence, Depth and Sequence wrap separately,
 * an empty pop or flush writes nothing ---- */
typedef PSLIST_ENTRY (WINAPI *ppush_t)(PSLIST_HEADER, PSLIST_ENTRY);
typedef PSLIST_ENTRY (WINAPI *ppop_t)(PSLIST_HEADER);
typedef USHORT (WINAPI *pdepth_t)(PSLIST_HEADER);
static ppush_t pSlPush;
static ppop_t pSlPop, pSlFlush, pSlFirst;
static pdepth_t pSlDepth;
static SLIST_HEADER sl_shared;

static int sl_is(SLIST_HEADER *h, void *next, unsigned depth, unsigned seq)
{
#ifndef _WIN64
    ULONGLONG v = h->Alignment;
    return (DWORD)v == (DWORD)(DWORD_PTR)next && ((v >> 32) & 0xffff) == depth && (v >> 48) == seq;
#else
    (void)seq;
    return pSlFirst(h) == next && pSlDepth(h) == depth;
#endif
}

static int slist_checks(void)
{
    static SLIST_HEADER h;
    static SLIST_ENTRY e[8];
    int ok = 1;
    InitializeSListHead(&h);
    ok &= pSlPop(&h) == NULL && sl_is(&h, NULL, 0, 0);
    ok &= pSlPush(&h, &e[0]) == NULL && sl_is(&h, &e[0], 1, 1);
    ok &= pSlPush(&h, &e[1]) == &e[0] && sl_is(&h, &e[1], 2, 2) && e[1].Next == &e[0];
    ok &= pSlDepth(&h) == 2;
    ok &= pSlPop(&h) == &e[1] && sl_is(&h, &e[0], 1, 3);
    ok &= pSlPop(&h) == &e[0] && sl_is(&h, NULL, 0, 4);
    ok &= pSlPop(&h) == NULL && sl_is(&h, NULL, 0, 4);
    pSlPush(&h, &e[2]);
    pSlPush(&h, &e[3]);
    ok &= pSlFlush(&h) == &e[3] && sl_is(&h, NULL, 0, 7) && e[3].Next == &e[2];
    ok &= pSlFlush(&h) == NULL && sl_is(&h, NULL, 0, 7);
#ifndef _WIN64
    h.Alignment = 0xfffeffffull << 32;
    ok &= pSlPush(&h, &e[4]) == NULL && sl_is(&h, &e[4], 0, 0xffff);
    ok &= pSlPop(&h) == &e[4] && sl_is(&h, NULL, 0xffff, 0);
#endif
    return ok;
}

/* each thread pushes 64 entries of its own, then pops and pushes back: nothing is lost */
static DWORD WINAPI slist_worker(void *arg)
{
    static SLIST_ENTRY ents[4][64];
    long t = (long)(INT_PTR)arg;
    for (int r = 0; r < 64; r++) pSlPush(&sl_shared, &ents[t][r]);
    for (int r = 0; r < 20000; r++)
    {
        PSLIST_ENTRY p = pSlPop(&sl_shared);
        if (p) pSlPush(&sl_shared, p);
    }
    return 0;
}

static LPVOID WINAPI hook_tls(DWORD index)
{
    (void)index;
    return (void *)0x7777;
}

#ifndef _WIN64
/* the first call of kernel32's TlsGetValue from this site happens after its import slot was
 * redirected (a fresh translation of the call) */
static __attribute__((noinline)) LPVOID call_tls_fresh(DWORD index)
{
    return pTlsGetA[0](index);
}

/* Write n bytes of code at `at` (saved to `save`). */
static int patch_code(BYTE *at, const BYTE *bytes, int n, BYTE *save)
{
    DWORD old;
    if (!VirtualProtect(at, n, PAGE_EXECUTE_READWRITE, &old)) return 0;
    if (save) memcpy(save, at, n);
    memcpy(at, bytes, n);
    VirtualProtect(at, n, old, &old);
    FlushInstructionCache(GetCurrentProcess(), at, n);
    return 1;
}

/* A Detours-style hook on `entry` (E9 rel32 over its first 5 bytes) whose detour forwards to
 * a trampoline (the 5 prologue bytes replayed, then a jump to entry + 5), both built at `tr`
 * (32 bytes). Returns the trampoline. */
static BYTE *hook_detours(BYTE *entry, BYTE *tr, BYTE *save)
{
    BYTE j[5];
    memcpy(tr, entry, 5);
    tr[5] = 0xe9;
    *(LONG *)(tr + 6) = (LONG)((entry + 5) - (tr + 10));
    tr[16] = 0xe9;
    *(LONG *)(tr + 17) = (LONG)(tr - (tr + 21));
    FlushInstructionCache(GetCurrentProcess(), tr, 32);
    j[0] = 0xe9;
    *(LONG *)(j + 1) = (LONG)((tr + 16) - (entry + 5));
    return patch_code(entry, j, 5, save) ? tr : NULL;
}

/* A hot-patch hook on `entry` (a long jump in the padding at entry - 5, EB F9 over the 2-byte
 * nop at the entry) whose detour calls the original at entry + 2 (built at `tr`). */
static int hook_hotpatch(BYTE *entry, BYTE *tr, BYTE *save)
{
    BYTE j[7];
    tr[0] = 0xe9;
    *(LONG *)(tr + 1) = (LONG)((entry + 2) - (tr + 5));
    FlushInstructionCache(GetCurrentProcess(), tr, 16);
    j[0] = 0xe9;
    *(LONG *)(j + 1) = (LONG)(tr - entry);
    j[5] = 0xeb;
    j[6] = 0xf9;
    return patch_code(entry - 5, j, 7, save);
}

static int hookable(const BYTE *e)
{
    static const BYTE a[5] = {0x8b, 0xff, 0x55, 0x8b, 0xec}, b[5] = {0x66, 0x90, 0x55, 0x89, 0xe5};
    return !memcmp(e, a, 5) || !memcmp(e, b, 5);
}

/* stdcall f(a[0..4]) with ESP and EBP compared around the call (put back if the callee broke
 * them, so the caller survives to report it) */
static DWORD call5_checked(void *f, const DWORD *a, int *balanced)
{
    DWORD r, ds, db;
    __asm__ volatile(
        "movl %%esp, %%esi\n\t"
        "movl %%ebp, %%edi\n\t"
        "pushl 16(%%ebx)\n\t"
        "pushl 12(%%ebx)\n\t"
        "pushl 8(%%ebx)\n\t"
        "pushl 4(%%ebx)\n\t"
        "pushl (%%ebx)\n\t"
        "call *%%eax\n\t"
        "subl %%esp, %%esi\n\t"
        "subl %%ebp, %%edi\n\t"
        "addl %%esi, %%esp\n\t"
        "addl %%edi, %%ebp\n\t"
        : "=a"(r), "=&S"(ds), "=&D"(db)
        : "0"(f), "b"(a)
        : "ecx", "edx", "memory", "cc");
    *balanced = ds == 0 && db == 0;
    return r;
}

static BYTE *veh_page;
static volatile LONG veh_hits;
static void *volatile veh_pc;

/* An access to veh_page makes it read-write and retries (the guest's view of a page the app
 * commits on demand). */
static LONG CALLBACK veh_commit(EXCEPTION_POINTERS *ep)
{
    EXCEPTION_RECORD *er = ep->ExceptionRecord;
    DWORD old;
    if (er->ExceptionCode == EXCEPTION_ACCESS_VIOLATION && er->NumberParameters >= 2
        && (BYTE *)er->ExceptionInformation[1] >= veh_page && (BYTE *)er->ExceptionInformation[1] < veh_page + 4096
        && VirtualProtect(veh_page, 4096, PAGE_READWRITE, &old))
    {
        InterlockedIncrement(&veh_hits);
        veh_pc = er->ExceptionAddress;
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    return EXCEPTION_CONTINUE_SEARCH;
}
#endif

static DWORD WINAPI teb_worker(void *arg)
{
    (void)arg;
    if (!teb_checks(1)) InterlockedIncrement(&teb_bad);
    return 0;
}

static double contended(LPTHREAD_START_ROUTINE fn, int threads, long n)
{
    HANDLE h[8];
    double t0 = now_ns();
    shared_counter = 0;
    for (int i = 0; i < threads; i++) h[i] = CreateThread(NULL, 0, fn, (void *)(INT_PTR)n, 0, NULL);
    WaitForMultipleObjects(threads, h, TRUE, INFINITE);
    for (int i = 0; i < threads; i++) CloseHandle(h[i]);
    return (now_ns() - t0) / ((double)n * threads);
}

int main(int argc, char **argv)
{
    HMODULE k32 = GetModuleHandleA("kernel32.dll"), nt = GetModuleHandleA("ntdll.dll");
    HMODULE crt = LoadLibraryA("msvcrt.dll");
    CRITICAL_SECTION cs;
    SRWLOCK srw = SRWLOCK_INIT;
    volatile LONG v = 0;
    char buf[8192], src[8192];
    WCHAR wbuf[64];
    HANDLE heap = GetProcessHeap();

    if (argc > 1) scale = atoi(argv[1]) > 0 ? atoi(argv[1]) : 1;
    QueryPerformanceFrequency(&freq);
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("arch %d-bit\n", (int)sizeof(void *) * 8);

    pEnter = (pcs_t)GetProcAddress(nt, "RtlEnterCriticalSection");
    pLeave = (pcs_t)GetProcAddress(nt, "RtlLeaveCriticalSection");
    ptry_t pTry = (ptry_t)GetProcAddress(nt, "RtlTryEnterCriticalSection");
    pcs_t pK32Enter = (pcs_t)GetProcAddress(k32, "EnterCriticalSection");
    pcs_t pK32Leave = (pcs_t)GetProcAddress(k32, "LeaveCriticalSection");
    pAcqEx = (psrw_t)GetProcAddress(nt, "RtlAcquireSRWLockExclusive");
    pRelEx = (psrw_t)GetProcAddress(nt, "RtlReleaseSRWLockExclusive");
    psrw_t pAcqSh = (psrw_t)GetProcAddress(nt, "RtlAcquireSRWLockShared");
    psrw_t pRelSh = (psrw_t)GetProcAddress(nt, "RtlReleaseSRWLockShared");
    ptrysrw_t pTryEx = (ptrysrw_t)GetProcAddress(nt, "RtlTryAcquireSRWLockExclusive");
    pinc_t pInc = (pinc_t)GetProcAddress(k32, "InterlockedIncrement");
    pcmpx_t pCmpx = (pcmpx_t)GetProcAddress(k32, "InterlockedCompareExchange");
    pheapalloc_t pHeapAlloc = (pheapalloc_t)GetProcAddress(nt, "RtlAllocateHeap");
    pheapfree_t pHeapFree = (pheapfree_t)GetProcAddress(nt, "RtlFreeHeap");
    pmalloc_t pMalloc = (pmalloc_t)GetProcAddress(crt, "malloc");
    pfree_t pFree = (pfree_t)GetProcAddress(crt, "free");
    pmemcpy_t pMemcpy = (pmemcpy_t)GetProcAddress(crt, "memcpy");
    pmemset_t pMemset = (pmemset_t)GetProcAddress(crt, "memset");
    pstrlen_t pStrlen = (pstrlen_t)GetProcAddress(crt, "strlen");
    pstrcmp_t pStrcmp = (pstrcmp_t)GetProcAddress(crt, "strcmp");
    pstrchr_t pStrchr = (pstrchr_t)GetProcAddress(crt, "strchr");
    pstrchr_t pStrrchr = (pstrchr_t)GetProcAddress(crt, "strrchr");
    pstrcpy_t pStrcpy = (pstrcpy_t)GetProcAddress(crt, "strcpy");
    pstrcpy_t pStrcat = (pstrcpy_t)GetProcAddress(crt, "strcat");
    pmemchr_t pMemchr = (pmemchr_t)GetProcAddress(crt, "memchr");
    psprintf_t pSprintf = (psprintf_t)GetProcAddress(crt, "sprintf");
    ptls_t pTlsGet = (ptls_t)GetProcAddress(k32, "TlsGetValue");
    pvoid_t pGetLastError = (pvoid_t)GetProcAddress(k32, "GetLastError");
    pvoid_t pTid = (pvoid_t)GetProcAddress(k32, "GetCurrentThreadId");
    pvoid_t pTick = (pvoid_t)GetProcAddress(k32, "GetTickCount");
    pqpc_t pQpc = (pqpc_t)GetProcAddress(k32, "QueryPerformanceCounter");
    pmb2wc_t pMb2Wc = (pmb2wc_t)GetProcAddress(k32, "MultiByteToWideChar");
    DWORD tls = TlsAlloc();
    LARGE_INTEGER li;

    InitializeCriticalSection(&cs);
    InitializeCriticalSection(&shared_cs);
    memset(src, 'a', sizeof(src));
    src[31] = 0;

    /* functional checks: the oracle for both modes */
    pEnter(&cs);
    check("cs_owner", (DWORD)(DWORD_PTR)cs.OwningThread == GetCurrentThreadId() && cs.RecursionCount == 1 && cs.LockCount == 0);
    pEnter(&cs);
    check("cs_recursion", cs.RecursionCount == 2 && cs.LockCount == 1);
    pLeave(&cs);
    pLeave(&cs);
    check("cs_released", cs.OwningThread == 0 && cs.RecursionCount == 0 && cs.LockCount == -1);
    check("cs_try", pTry(&cs) && cs.RecursionCount == 1);
    pLeave(&cs);
    pAcqEx(&srw);
    check("srw_excl_blocks_try", !pTryEx(&srw));
    pRelEx(&srw);
    check("srw_released", srw.Ptr == NULL);
    pAcqSh(&srw);
    pAcqSh(&srw);
    check("srw_shared_twice", !pTryEx(&srw));
    pRelSh(&srw);
    pRelSh(&srw);
    check("srw_shared_released", srw.Ptr == NULL && pTryEx(&srw));
    pRelEx(&srw);
    check("contended_cs", (contended(cs_worker, 4, 20000), shared_counter == 80000));
    check("contended_srw", (contended(srw_worker, 4, 20000), shared_counter == 80000));
    pK32EnterG = pK32Enter;
    pK32LeaveG = pK32Leave;
    check("contended_cs_recursive_mixed", (contended(cs_rec_worker, 4, 20000), shared_counter == 80000)
          && shared_cs.LockCount == -1 && shared_cs.RecursionCount == 0 && shared_cs.OwningThread == 0);
    if (pInc && pCmpx)
    {
        static LONG al[4];
        char *mis = (char *)al + 1;
        DWORD old;
        unsigned char save[5];
        BYTE *entry = (BYTE *)pInc;
        v = 5;
        check("interlocked_inc", pInc(&v) == 6 && v == 6);
        check("interlocked_cmpx_hit", pCmpx(&v, 9, 6) == 6 && v == 9);
        check("interlocked_cmpx_miss", pCmpx(&v, 1, 0) == 9 && v == 9);
        *(LONG *)mis = 41;
        check("interlocked_inc_misaligned", pInc((LONG volatile *)mis) == 42 && *(LONG *)mis == 42);
#ifndef _WIN64
        {
            void *veh = AddVectoredExceptionHandler(1, av_handler);
            av_target = (void *)0x10;
            check("interlocked_inc_fault", pInc((LONG volatile *)av_target) == -1 && av_seen == 1);
            RemoveVectoredExceptionHandler(veh);
        }
        if (VirtualProtect(entry, 5, PAGE_EXECUTE_READWRITE, &old))
        {
            LONG r;
            memcpy(save, entry, 5);
            entry[0] = 0xe9;
            *(LONG *)(entry + 1) = (LONG)((BYTE *)hook_inc - (entry + 5));
            FlushInstructionCache(GetCurrentProcess(), entry, 5);
            r = pInc(&v);
            memcpy(entry, save, 5);
            FlushInstructionCache(GetCurrentProcess(), entry, 5);
            VirtualProtect(entry, 5, old, &old);
            check("interlocked_hooked_entry", r == 12345 && v == 9);
            check("interlocked_unhooked", pInc(&v) == 10);
        }
#endif
    }

    {
        HMODULE kb = GetModuleHandleA("kernelbase.dll");
        DWORD filler[80];
        int n = 0, ok;
        HANDLE th;
        pTlsGetA[0] = (ptlsget_t)GetProcAddress(k32, "TlsGetValue");
        pTlsSetA[0] = (ptlsset_t)GetProcAddress(k32, "TlsSetValue");
        pFlsGetA[0] = (ptlsget_t)GetProcAddress(k32, "FlsGetValue");
        pFlsSetA[0] = (ptlsset_t)GetProcAddress(k32, "FlsSetValue");
        pSetErrA[0] = (pseterr_t)GetProcAddress(k32, "SetLastError");
        pSetErrA[1] = (pseterr_t)GetProcAddress(k32, "RestoreLastError");
        pSetErrA[2] = (pseterr_t)GetProcAddress(nt, "RtlSetLastWin32Error");
        pSetErrA[3] = (pseterr_t)GetProcAddress(nt, "RtlRestoreLastWin32Error");
        pGetErrA[0] = (pgeterr_t)GetProcAddress(k32, "GetLastError");
        pGetErrA[1] = (pgeterr_t)GetProcAddress(nt, "RtlGetLastWin32Error");
        if (kb)
        {
            pTlsGetA[1] = (ptlsget_t)GetProcAddress(kb, "TlsGetValue");
            pTlsSetA[1] = (ptlsset_t)GetProcAddress(kb, "TlsSetValue");
            pFlsGetA[1] = (ptlsget_t)GetProcAddress(kb, "FlsGetValue");
            pFlsSetA[1] = (ptlsset_t)GetProcAddress(kb, "FlsSetValue");
            pGetErrA[2] = (pgeterr_t)GetProcAddress(kb, "GetLastError");
        }
        /* a TEB slot and, past 64 indices, an expansion slot */
        teb_slots[0] = TlsAlloc();
        while (n < 80 && (filler[n] = TlsAlloc()) < 64) n++;
        teb_slots[1] = n < 80 ? filler[n] : TLS_OUT_OF_INDEXES;
        teb_fls = FlsAlloc(NULL);
        ok = teb_slots[0] < 64 && teb_slots[1] >= 64 && teb_slots[1] < 64 + 1024 && teb_checks(0);
        check("teb_tls_lasterror_fls", ok);
        th = CreateThread(NULL, 0, teb_worker, NULL, 0, NULL);
        WaitForSingleObject(th, INFINITE);
        CloseHandle(th);
        check("teb_new_thread", teb_bad == 0);
        /* a freed slot reads 0 again in this thread once reallocated (TlsAlloc clears it) */
        TlsSetValue(teb_slots[0], (void *)1);
        TlsFree(teb_slots[0]);
        teb_slots[0] = TlsAlloc();
        check("teb_tls_realloc_zero", TlsGetValue(teb_slots[0]) == NULL);
#ifndef _WIN64
        /* kernel32's TlsGetValue is an import thunk into kernelbase's: a hook on kernelbase's
         * entry, or on the thunk's import slot, must run when kernel32's is called */
        if (pTlsGetA[1])
        {
            BYTE *k32 = (BYTE *)pTlsGetA[0], *kb = (BYTE *)pTlsGetA[1];
            void *kb_seterr = (void *)GetProcAddress(GetModuleHandleA("kernelbase.dll"), "SetLastError");
            DWORD old, *slot = NULL;
            unsigned char save[5];
            void *prev;
            if (k32[0] == 0xff && k32[1] == 0x25) slot = *(DWORD **)(k32 + 2);
            else if (k32[6] == 0xff && k32[7] == 0x25) slot = *(DWORD **)(k32 + 8);
            /* warm both paths first (translations exist when the hook arrives) */
            for (int i = 0; i < 1000; i++) pTlsGetA[0](teb_slots[0]);
            if (VirtualProtect(kb, 5, PAGE_EXECUTE_READWRITE, &old))
            {
                void *r;
                memcpy(save, kb, 5);
                kb[0] = 0xe9;
                *(LONG *)(kb + 1) = (LONG)((BYTE *)hook_tls - (kb + 5));
                FlushInstructionCache(GetCurrentProcess(), kb, 5);
                r = pTlsGetA[0](teb_slots[0]);
                memcpy(kb, save, 5);
                FlushInstructionCache(GetCurrentProcess(), kb, 5);
                VirtualProtect(kb, 5, old, &old);
                check("teb_thunk_target_hooked", r == (void *)0x7777);
            }
            if (slot && VirtualProtect(slot, 4, PAGE_READWRITE, &old))
            {
                void *r;
                prev = (void *)(DWORD_PTR)*slot;
                *slot = (DWORD)(DWORD_PTR)hook_tls;
                r = pTlsGetA[0](teb_slots[0]);
                *slot = (DWORD)(DWORD_PTR)prev;
                VirtualProtect(slot, 4, old, &old);
                check("teb_thunk_slot_hooked", r == (void *)0x7777 && pTlsGetA[0](teb_slots[0]) == NULL);
            }
            /* the slot names another bound, unhooked export (kernelbase's SetLastError, same
             * stack shape): kernel32's TlsGetValue must run that export, not its own native
             * code (the thunk translated afresh: its code flushed, a call site never run) */
            if (slot && kb_seterr && VirtualProtect(slot, 4, PAGE_READWRITE, &old))
            {
                prev = (void *)(DWORD_PTR)*slot;
                *slot = (DWORD)(DWORD_PTR)kb_seterr;
                FlushInstructionCache(GetCurrentProcess(), k32, 16);
                SetLastError(0xdead);
                call_tls_fresh(0x4321);
                {
                    DWORD e = GetLastError();
                    *slot = (DWORD)(DWORD_PTR)prev;
                    VirtualProtect(slot, 4, old, &old);
                    FlushInstructionCache(GetCurrentProcess(), k32, 16);
                    check("teb_thunk_slot_other_export", e == 0x4321 && pTlsGetA[0](teb_slots[0]) == NULL);
                }
            }
        }
#endif
    }
    {
        /* SLists through kernel32 (forwarders to ntdll) */
        HANDLE th[4];
        int n = 0;
        pSlPush = (ppush_t)GetProcAddress(k32, "InterlockedPushEntrySList");
        pSlPop = (ppop_t)GetProcAddress(k32, "InterlockedPopEntrySList");
        pSlFlush = (ppop_t)GetProcAddress(k32, "InterlockedFlushSList");
        pSlDepth = (pdepth_t)GetProcAddress(k32, "QueryDepthSList");
        pSlFirst = (ppop_t)GetProcAddress(nt, "RtlFirstEntrySList");
        check("slist_header", slist_checks());
        InitializeSListHead(&sl_shared);
        for (int t = 0; t < 4; t++) th[t] = CreateThread(NULL, 0, slist_worker, (void *)(INT_PTR)t, 0, NULL);
        WaitForMultipleObjects(4, th, TRUE, INFINITE);
        for (int t = 0; t < 4; t++) CloseHandle(th[t]);
        while (pSlPop(&sl_shared)) n++;
        check("slist_threads", n == 256 && pSlDepth(&sl_shared) == 0);
    }
    {
        /* QueryPerformanceCounter: TRUE, the system call's clock (NtQueryPerformanceCounter
         * stays the system call) at QueryPerformanceFrequency's rate, never going back */
        typedef NTSTATUS (WINAPI *pntqpc_t)(LARGE_INTEGER *, LARGE_INTEGER *);
        pntqpc_t pNtQpc = (pntqpc_t)GetProcAddress(nt, "NtQueryPerformanceCounter");
        pqpc_t pRtlQpc = (pqpc_t)GetProcAddress(nt, "RtlQueryPerformanceCounter");
        pqpc_t pK32Qpc = (pqpc_t)GetProcAddress(k32, "QueryPerformanceCounter");
        LARGE_INTEGER a, b, f, nf;
        LONGLONG last = 0;
        int ok = 1;
        for (int k = 0; k < 3000; k++)
        {
            LARGE_INTEGER x;
            BOOL r = TRUE;
            NTSTATUS st = 0;
            switch (k % 4)
            {
            case 0: r = pK32Qpc(&x); break;
            case 1: r = pRtlQpc(&x); break;
            case 2: r = QueryPerformanceCounter(&x); break;
            default: st = pNtQpc(&x, NULL); break;
            }
            if (r != TRUE || st != 0 || x.QuadPart < last) ok = 0;
            last = x.QuadPart;
        }
        check("qpc_monotonic_with_syscall", ok);
        pNtQpc(&a, &nf);
        QueryPerformanceFrequency(&f);
        Sleep(50);
        QueryPerformanceCounter(&b);
        /* 50 ms at the reported frequency, the system call's frequency */
        check("qpc_frequency", f.QuadPart == nf.QuadPart && b.QuadPart - a.QuadPart >= f.QuadPart / 20
              && b.QuadPart - a.QuadPart < f.QuadPart);
    }

    pSetUserValue = (psetuv_t)GetProcAddress(nt, "RtlSetUserValueHeap");
    pGetUserInfo = (pgetui_t)GetProcAddress(nt, "RtlGetUserInfoHeap");
    check("heap_process", heap_checks(heap) && heap_checks(heap));
    {
        int ok = 1;
        for (int k = 0; k < 12; k++)
        {
            /* private heaps, destroyed with blocks still allocated */
            HANDLE ph = HeapCreate(0, 0, 0);
            void *keep[100];
            if (!ph || !heap_checks(ph)) ok = 0;
            for (int i = 0; ph && i < 100; i++) keep[i] = HeapAlloc(ph, 0, 24 + (i % 3) * 8);
            if (ph && !HeapDestroy(ph)) ok = 0;
            (void)keep;
        }
        check("heap_private_destroy", ok);
    }
    {
        HANDLE ph = HeapCreate(HEAP_NO_SERIALIZE, 0, 0);
        check("heap_noserialize", ph && heap_checks(ph) && HeapDestroy(ph));
    }
#ifndef _WIN64
    {
        /* hooks on ntdll's heap exports whose trampolines continue in the export's body, the
         * entries really patched: Detours-style on RtlSizeHeap and RtlGetUserInfoHeap (E9 rel32
         * over the entry; the trampoline replays the 5 prologue bytes and jumps to entry + 5),
         * hot-patch style on RtlFreeHeap and RtlValidateHeap (a long jump at entry - 5, EB F9
         * over the entry; the detour calls entry + 2). A native block (its class warm) must
         * still be served by the native heap through the hooks */
        typedef BOOL (WINAPI *pvalidate_t)(HANDLE, DWORD, const void *);
        typedef SIZE_T (WINAPI *psize_t)(HANDLE, DWORD, const void *);
        HANDLE ph = HeapCreate(0, 0, 0);
        BYTE *tr = VirtualAlloc(NULL, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
        BYTE *esz = (BYTE *)GetProcAddress(nt, "RtlSizeHeap"), *efr = (BYTE *)GetProcAddress(nt, "RtlFreeHeap");
        BYTE *eui = (BYTE *)GetProcAddress(nt, "RtlGetUserInfoHeap"), *eva = (BYTE *)GetProcAddress(nt, "RtlValidateHeap");
        BYTE ssz[5], sui[5], sfr[7], sva[7];
        void *keep[200], *p, *v = NULL;
        ULONG fl = 0;
        int ok = ph && tr && esz && efr && eui && eva && pGetUserInfo && pSetUserValue, hooked = 0, bal = 0, setv = 0, native_on;
        char on[4] = "";
        int ok_size = 0, ok_info = 0, ok_free = 0, ok_val = 0, ok_whole = 0, ok_fault = 0;
        ok = ok && hookable(esz) && hookable(efr) && hookable(eui) && hookable(eva);
        /* bindings are on unless VMMATE_X86_NDLL=0 */
        native_on = !(GetEnvironmentVariableA("VMMATE_X86_NDLL", on, sizeof(on)) == 1 && on[0] == '0');
        for (int i = 0; ok && i < 200; i++) keep[i] = HeapAlloc(ph, 0, 40);
        p = ok ? keep[150] : NULL;
        if (ok) setv = pSetUserValue(ph, 0, p, (void *)0x1234);
        veh_page = VirtualAlloc(NULL, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_NOACCESS);
        if (ok && veh_page && hook_detours(esz, tr, ssz) && hook_detours(eui, tr + 32, sui)
            && hook_hotpatch(efr, tr + 64, sfr) && hook_hotpatch(eva, tr + 80, sva))
        {
            psize_t dsize = (psize_t)tr;
            pgetui_t dinfo = (pgetui_t)(tr + 32);
            pvalidate_t hval = (pvalidate_t)(eva + 2);
            PVOID veh = AddVectoredExceptionHandler(1, veh_commit);
            DWORD a[5];
            hooked = 1;
            /* through the hooked entries and through the trampolines / entry + 2 directly */
            ok_size = HeapSize(ph, 0, p) == 40 && dsize(ph, 0, p) == 40 && HeapSize(ph, 0, keep[3]) == 40;
            /* (Wine's heap keeps a user value only in blocks allocated with user info: then
             * the set fails and the get leaves the value alone) */
            ok_info = dinfo(ph, 0, p, &v, &fl) && v == (setv ? (void *)0x1234 : NULL);
            v = NULL;
            ok_info = ok_info && pGetUserInfo(ph, 0, keep[154], &v, &fl) && v == NULL;
            ok_val = HeapValidate(ph, 0, p) && hval(ph, 0, keep[155]);
            /* the whole heap through the hook: the native part is validated too (a native
             * block's header, 8 bytes before it, given an impossible size fails it) */
            {
                DWORD *hdr = (DWORD *)((BYTE *)keep[157] - 8), w = *hdr;
                ok_whole = HeapValidate(ph, 0, NULL) && hval(ph, 0, NULL);
                /* only a native block (bindings on, the header holding the size): Wine's
                 * own headers are not this test's to break */
                if (native_on)
                {
                    if ((w & 0x00ffffffu) != 40)
                        ok_whole = 0;
                    else
                    {
                        *hdr = (w & ~0x00ffffffu) | 0x00fffff0u;
                        ok_whole = ok_whole && !HeapValidate(ph, 0, NULL) && !hval(ph, 0, NULL);
                        *hdr = w;
                        ok_whole = ok_whole && HeapValidate(ph, 0, NULL);
                    }
                }
            }
            /* a host fault inside the native call of the framed (+5) binding: the user-value
             * pointer is on a page the app commits on access (the native write faults, the
             * call declines into the export's body, which must run on the frame the
             * trampoline built) */
            a[0] = (DWORD)(DWORD_PTR)ph; a[1] = 0; a[2] = (DWORD)(DWORD_PTR)keep[156];
            a[3] = (DWORD)(DWORD_PTR)veh_page; a[4] = (DWORD)(DWORD_PTR)&fl;
            {
                /* Proof that the fall-through came from the native write's host fault: the
                 * same call with a readable pointer was served natively (ok_info: the value
                 * Wine's heap cannot know), so a native call that did not fault would return
                 * TRUE. Here Wine's body answers (FALSE: not its block), and the guest sees one
                 * fault only, Wine's own write of the value inside RtlGetUserInfoHeap (the
                 * native write's fault is the host's, never the guest's). With bindings off
                 * nothing writes the value: no fault to take */
                DWORD r = call5_checked(dinfo, a, &bal) & 0xff;
                BYTE *pc = (BYTE *)veh_pc;
                ok_fault = bal && (!native_on || (setv && ok_info && r == 0 && veh_hits == 1
                                                  && pc >= eui && pc < eui + 0x1000));
                if (!ok_fault)
                    printf("note fault_framed: r %lu balanced %d faults %ld pc %p (entry %p)\n",
                           r, bal, veh_hits, pc, eui);
            }
            ok_free = HeapFree(ph, 0, p) && !HeapValidate(ph, 0, p) && HeapAlloc(ph, 0, 40) != NULL;
            if (veh) RemoveVectoredExceptionHandler(veh);
        }
        /* unhook before reporting */
        if (hooked)
        {
            patch_code(esz, ssz, 5, NULL);
            patch_code(eui, sui, 5, NULL);
            patch_code(efr - 5, sfr, 7, NULL);
            patch_code(eva - 5, sva, 7, NULL);
        }
        if (!(ok && hooked && ok_size && ok_info && ok_free && ok_val && ok_whole && ok_fault))
            printf("note trampolines: ok %d hooked %d size %d info %d free %d validate %d whole %d fault %d (balanced %d, faults %ld)\n",
                   ok, hooked, ok_size, ok_info, ok_free, ok_val, ok_whole, ok_fault, bal, veh_hits);
        check("heap_trampolines", ok && hooked && ok_size && ok_info && ok_free);
        check("heap_trampoline_validate", ok && hooked && ok_val && ok_whole);
        check("heap_trampoline_fault_framed", ok && hooked && ok_fault);
        if (ph) HeapDestroy(ph);
        if (tr) VirtualFree(tr, 0, MEM_RELEASE);
        if (veh_page) VirtualFree(veh_page, 0, MEM_RELEASE);
    }
#endif
    check("heap_threads_process", heap_threads(heap));
    {
        HANDLE ph = HeapCreate(0, 0, 0);
        check("heap_threads_private", heap_threads(ph) && HeapDestroy(ph));
    }
    {
        prealloc_t pRealloc = (prealloc_t)GetProcAddress(crt, "realloc");
        pcalloc_t pCalloc = (pcalloc_t)GetProcAddress(crt, "calloc");
        pmsize_t pMsize = (pmsize_t)GetProcAddress(crt, "_msize");
        HMODULE ucrt = LoadLibraryA("ucrtbase.dll");
        check("heap_msvcrt", crt_checks((pmalloc_t)GetProcAddress(crt, "malloc"), (pfree_t)GetProcAddress(crt, "free"),
                                        pRealloc, pCalloc, pMsize));
        {
            psummary_t pSum = (psummary_t)GetProcAddress(k32, "HeapSummary");
            HANDLE ph = HeapCreate(0, 0, 0);
            check("heap_walk_private_mixed", heap_walk_checks(ph, pSum));
            HeapDestroy(ph);
            check("heap_walk_process_mixed", heap_walk_checks(GetProcessHeap(), pSum));
        }
        if (ucrt)
            check("heap_ucrtbase", crt_checks((pmalloc_t)GetProcAddress(ucrt, "malloc"), (pfree_t)GetProcAddress(ucrt, "free"),
                                              (prealloc_t)GetProcAddress(ucrt, "realloc"),
                                              (pcalloc_t)GetProcAddress(ucrt, "calloc"),
                                              (pmsize_t)GetProcAddress(ucrt, "_msize")));
    }
    /* the C runtime's short memory and string functions (inline T0 paths up to 64 bytes):
     * every size 0..80 at every offset 0..3, overlapping moves both ways, strings ending
     * right before an inaccessible page */
    {
        static unsigned char a[256], b[256], ref[256];
        unsigned char *pages = VirtualAlloc(NULL, 0x2000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
        DWORD old;
        int ok_set = 1, ok_cpy = 1, ok_mov = 1, ok_len = 1, n, o, d;
        pmemcpy_t pMemmove = (pmemcpy_t)GetProcAddress(crt, "memmove");
        for (n = 0; n <= 80; n++)
            for (o = 0; o < 4; o++)
            {
                memset(a, 0xaa, sizeof(a));
                memset(ref, 0xaa, sizeof(ref));
                for (d = 0; d < n; d++) ref[16 + o + d] = (unsigned char)(n + 1);
                if (pMemset(a + 16 + o, 0x100 + n + 1, n) != a + 16 + o || memcmp(a, ref, sizeof(a))) ok_set = 0;
                for (d = 0; d < 256; d++) b[d] = (unsigned char)(d * 7 + n);
                memset(a, 0xaa, sizeof(a));
                memset(ref, 0xaa, sizeof(ref));
                for (d = 0; d < n; d++) ref[16 + o + d] = b[40 + d];
                if (pMemcpy(a + 16 + o, b + 40, n) != a + 16 + o || memcmp(a, ref, sizeof(a))) ok_cpy = 0;
                if (pMemmove)
                    for (d = -9; d <= 9; d++)
                    {
                        for (int k = 0; k < 256; k++) a[k] = ref[k] = (unsigned char)(k * 13 + o);
                        for (int k = 0; k < n; k++) ref[100 + d + k] = (unsigned char)((100 + o + k) * 13 + o);
                        if (pMemmove(a + 100 + d, a + 100 + o, n) != a + 100 + d || memcmp(a, ref, sizeof(a))) ok_mov = 0;
                    }
            }
        check("crt_memset_sizes", ok_set);
        check("crt_memcpy_sizes", ok_cpy);
        check("crt_memmove_overlap", ok_mov);
        if (pages && VirtualProtect(pages + 0x1000, 0x1000, PAGE_NOACCESS, &old))
        {
            for (n = 0; n < 100; n++)
            {
                char *s = (char *)pages + 0x1000 - 1 - n;
                memset(s, 'x', n);
                s[n] = 0;
                if (pStrlen(s) != (size_t)n) ok_len = 0;
            }
            check("crt_strlen_page_end", ok_len);
        }
        /* short-string inline paths (strcmp/strchr/strrchr/strcpy/strcat within 8 bytes,
         * memchr n = 0) against plain C at lengths 0-12, every char position, c = 0 */
        {
            int ok_cmp = 1, ok_chr = 1, ok_cpy2 = 1, ok_mch = 1;
            static const char pool[] = "abcabcXYZabcdxyz";
            char a[32], b[32], d[64], e[64];
            int la, lb, k;
            for (la = 0; la <= 12; la++)
                for (lb = 0; lb <= 12; lb++)
                {
                    memcpy(a, pool, la); a[la] = 0;
                    memcpy(b, pool, lb); b[lb] = 0;
                    if (lb > 2) b[lb / 2] = (char)0xe9; /* a high byte: unsigned order */
                    {
                        int r = pStrcmp(a, b), w = 0, i = 0;
                        while (a[i] && a[i] == b[i]) i++;
                        w = (unsigned char)a[i] > (unsigned char)b[i] ? 1 : (unsigned char)a[i] < (unsigned char)b[i] ? -1 : 0;
                        if (r != w) ok_cmp = 0;
                    }
                    memset(d, 'q', sizeof d); memset(e, 'q', sizeof e);
                    memcpy(d, b, lb + 1); memcpy(e, b, lb + 1);
                    if (pStrcat(d, a) != d) ok_cpy2 = 0;
                    memcpy(e + lb, a, la + 1);
                    if (memcmp(d, e, sizeof d)) ok_cpy2 = 0;
                }
            for (la = 0; la <= 12; la++)
            {
                memcpy(a, pool, la); a[la] = 0;
                memset(d, 'q', sizeof d); memset(e, 'q', sizeof e);
                if (pStrcpy(d, a) != d) ok_cpy2 = 0;
                memcpy(e, a, la + 1);
                if (memcmp(d, e, sizeof d)) ok_cpy2 = 0;
                for (k = 0; k < 6; k++)
                {
                    int c = k == 5 ? 0 : "abcXq"[k];
                    char *f = 0, *l = 0;
                    int i;
                    for (i = 0; i <= la; i++)
                        if (a[i] == (char)c) { if (!f) f = a + i; l = a + i; }
                    if (pStrchr(a, c) != f || pStrrchr(a, c) != l) ok_chr = 0;
                    if (pStrchr(a, c | 0x100) != f) ok_chr = 0; /* c converted to char */
                }
                if (pMemchr(a, 'a', 0) != 0) ok_mch = 0;
                if (la && pMemchr(a, 'b', la) != memchr(a, 'b', la)) ok_mch = 0;
            }
            check("crt_strcmp_short", ok_cmp);
            check("crt_strchr_strrchr_short", ok_chr);
            check("crt_strcpy_strcat_short", ok_cpy2);
            check("crt_memchr_short", ok_mch);
        }
        /* overlapping strcpy/strcat copy forward byte by byte as the CRTs do (Wine's
         * msvcrt:string string.c:810: strcpy(d, d + 1) of "Xsmall" leaves "small\0\0X") */
        {
            char o[16], o2[16];
            int ok = 1;
            memcpy(o, "Xsmall\0X", 9);
            if (pStrcpy(o, o + 1) != o || memcmp(o, "small\0\0X", 8)) ok = 0;
            memcpy(o2, "ab\0cd\0Z", 9);
            if (pStrcat(o2, o2 + 3) != o2 || memcmp(o2, "abcd\0\0Z", 8)) ok = 0;
            check("crt_strcpy_strcat_overlap", ok);
        }
        /* lengths around the inline bound (64) and long ones, against plain C */
        {
            static char la[4200], lb[4200], ld[8400], le[8400];
            static const int lens[] = { 62, 63, 64, 65, 100, 1024, 4096 };
            int ok_cmp = 1, ok_chr = 1, ok_cpy = 1, k;
            for (k = 0; k < (int)(sizeof lens / sizeof lens[0]); k++)
            {
                int n = lens[k];
                memset(la, 'a', n); la[n] = 0;
                memcpy(lb, la, n + 1);
                if (pStrcmp(la, lb) != 0) ok_cmp = 0;
                lb[n - 1] = 'b';
                if (pStrcmp(la, lb) != -1 || pStrcmp(lb, la) != 1) ok_cmp = 0;
                la[n - 1] = 'z';
                if (pStrchr(la, 'z') != la + n - 1 || pStrchr(la, 0) != la + n || pStrchr(la, 'q') != 0) ok_chr = 0;
                if (pStrrchr(la, 'a') != la + n - 2 || pStrrchr(la, 'q') != 0) ok_chr = 0;
                memset(ld, 'q', sizeof ld); memset(le, 'q', sizeof le);
                if (pStrcpy(ld, la) != ld) ok_cpy = 0;
                memcpy(le, la, n + 1);
                if (memcmp(ld, le, n + 8)) ok_cpy = 0;
                if (pStrcat(ld, la) != ld) ok_cpy = 0;
                memcpy(le + n, la, n + 1);
                if (memcmp(ld, le, 2 * n + 8)) ok_cpy = 0;
            }
            check("crt_strcmp_long", ok_cmp);
            check("crt_strchr_strrchr_long", ok_chr);
            check("crt_strcpy_strcat_long", ok_cpy);
        }
    }

    BENCH("call_empty_GetLastError", 2000000, pGetLastError());
    /* the same through the import table (call [IAT], as compiled apps call): the emulator's
     * direct calls at such sites (native-dlls.md 6.3) */
    BENCH("iat_GetLastError", 2000000, GetLastError());
    BENCH("iat_Enter+LeaveCriticalSection", 2000000, (EnterCriticalSection(&cs), LeaveCriticalSection(&cs)));
    BENCH("RtlEnter+LeaveCriticalSection", 2000000, (pEnter(&cs), pLeave(&cs)));
    BENCH("Enter+LeaveCriticalSection_k32", 2000000, (pK32Enter(&cs), pK32Leave(&cs)));
    BENCH("CriticalSection_recursive2", 1000000, (pEnter(&cs), pEnter(&cs), pLeave(&cs), pLeave(&cs)));
    BENCH("TryEnter+Leave", 2000000, (pTry(&cs), pLeave(&cs)));
    BENCH("SRWLockExclusive", 2000000, (pAcqEx(&srw), pRelEx(&srw)));
    BENCH("SRWLockShared", 2000000, (pAcqSh(&srw), pRelSh(&srw)));
    if (pInc) BENCH("InterlockedIncrement_k32", 4000000, pInc(&v)); /* i386 exports only */
    if (pCmpx) BENCH("InterlockedCompareExchange_k32", 4000000, pCmpx(&v, 1, 0));
    BENCH("RtlAllocateHeap+Free_32", 1000000, pHeapFree(heap, 0, pHeapAlloc(heap, 0, 32)));
    /* above the T0 classes (128 B): the inline path must reject these with one compare */
    BENCH("RtlAllocateHeap+Free_256", 1000000, pHeapFree(heap, 0, pHeapAlloc(heap, 0, 256)));
    BENCH("RtlAllocateHeap+Free_4096", 500000, pHeapFree(heap, 0, pHeapAlloc(heap, 0, 4096)));
    /* free of NULL: TRUE (low byte) whatever the heap, the last error untouched (answered inline) */
    {
        BOOL r1, r2;
        DWORD e1, e2;
        SetLastError(77); r1 = pHeapFree(heap, 0, NULL); e1 = GetLastError();
        SetLastError(78); r2 = pHeapFree((HANDLE)0x12340000, 0, NULL); e2 = GetLastError();
        check("heap_free_null", (r1 & 0xff) == 1 && e1 == 77 && (r2 & 0xff) == 1 && e2 == 78);
    }
    BENCH("RtlFreeHeap_NULL", 2000000, pHeapFree(heap, 0, NULL));
    /* the cases the native heap declines (each pays the call into native code first) */
    BENCH("RtlAllocateHeap+Free_65536", 200000, pHeapFree(heap, 0, pHeapAlloc(heap, 0, 65536)));
    {
        HANDLE ns = HeapCreate(HEAP_NO_SERIALIZE, 0, 0), pv = HeapCreate(0, 0, 0);
        void *wine_block = HeapAlloc(pv, 0, 40); /* the first blocks of a class stay Wine's */
        BENCH("HeapAlloc+Free_noserialize_32", 1000000, pHeapFree(ns, 0, pHeapAlloc(ns, 0, 32)));
        BENCH("HeapAlloc+Free_private_32", 1000000, pHeapFree(pv, 0, pHeapAlloc(pv, 0, 32)));
        BENCH("HeapSize_wine_block", 1000000, HeapSize(pv, 0, wine_block));
        HeapFree(pv, 0, wine_block);
        HeapDestroy(ns);
        HeapDestroy(pv);
    }
    BENCH("msvcrt_malloc+free_64", 1000000, pFree(pMalloc(64)));
    BENCH("msvcrt_malloc+free_256", 1000000, pFree(pMalloc(256)));
    BENCH("msvcrt_memcpy_64", 2000000, pMemcpy(buf, src, 64));
    BENCH("msvcrt_memcpy_4096", 200000, pMemcpy(buf, src, 4096));
    BENCH("msvcrt_memset_256", 2000000, pMemset(buf, 1, 256));
    BENCH("msvcrt_memset_16", 2000000, pMemset(buf, 1, 16));
    BENCH("msvcrt_memset_64", 2000000, pMemset(buf + 1, 1, 64));
    BENCH("msvcrt_memcpy_16", 2000000, pMemcpy(buf, src, 16));
    BENCH("msvcrt_memcpy_7", 2000000, pMemcpy(buf + 3, src, 7));
    BENCH("msvcrt_strlen_7", 2000000, pStrlen(src + 24));
    BENCH("msvcrt_strlen_31", 2000000, pStrlen(src));
    src[31] = 'a';
    src[300] = 0;
    BENCH("msvcrt_strlen_300", 1000000, pStrlen(src));
    src[300] = 'a';
    src[31] = 0;
    BENCH("msvcrt_strcmp_31", 2000000, pStrcmp(src, src + 0));
    BENCH("msvcrt_strcmp_0", 2000000, pStrcmp("", ""));
    BENCH("msvcrt_strcmp_5", 2000000, pStrcmp("abcde", "abcdf"));
    BENCH("msvcrt_strchr_5", 2000000, pStrchr("abcde", 'e'));
    BENCH("msvcrt_strrchr_5", 2000000, pStrrchr("abcda", 'a'));
    BENCH("msvcrt_strcpy_5", 2000000, pStrcpy(buf, "abcde"));
    BENCH("msvcrt_strcat_2+3", 2000000, (buf[2] = 0, pStrcat(buf, "cde")));
    BENCH("msvcrt_memchr_0", 2000000, pMemchr(src, 'a', 0));
    BENCH("msvcrt_strcpy_31", 2000000, pStrcpy(buf, src));
    BENCH("msvcrt_strchr_31", 2000000, pStrchr(src, 0));
    BENCH("msvcrt_strrchr_31", 2000000, pStrrchr(src, 'a'));
    /* long inputs: past the inline bound, the bound export's T1 or the x86 body */
    src[31] = 'a';
    src[100] = 0;
    memcpy(buf + 4096, src, 101);
    BENCH("msvcrt_strcmp_100", 1000000, pStrcmp(src, buf + 4096));
    BENCH("msvcrt_strchr_100", 1000000, pStrchr(src, 0));
    BENCH("msvcrt_strcpy_100", 1000000, pStrcpy(buf, src));
    src[100] = 'a';
    src[1024] = 0;
    memcpy(buf + 4096, src, 1025);
    BENCH("msvcrt_strcmp_1024", 200000, pStrcmp(src, buf + 4096));
    BENCH("msvcrt_strchr_1024", 200000, pStrchr(src, 0));
    BENCH("msvcrt_strrchr_1024", 200000, pStrrchr(src, 'a'));
    BENCH("msvcrt_strcpy_1024", 200000, pStrcpy(buf, src));
    BENCH("msvcrt_strcat_1024", 200000, (buf[0] = 0, pStrcat(buf, src)));
    src[1024] = 'a';
    src[31] = 0;
    BENCH("msvcrt_sprintf_int_str", 200000, pSprintf(buf, "%d %s %x", (int)i, "abc", 0x1234));
    BENCH("TlsGetValue", 2000000, pTlsGet(tls));
    BENCH("iat_TlsGetValue", 2000000, TlsGetValue(tls));
    if (pTlsGetA[1]) BENCH("TlsGetValue_kernelbase", 2000000, pTlsGetA[1](tls));
    if (teb_slots[1] != TLS_OUT_OF_INDEXES)
        BENCH("TlsGetValue_expansion", 2000000, pTlsGet(teb_slots[1]));
    BENCH("TlsSetValue", 2000000, pTlsSetA[0](tls, (void *)(DWORD_PTR)i));
    BENCH("iat_TlsSetValue", 2000000, TlsSetValue(tls, (void *)(DWORD_PTR)i));
    BENCH("SetLastError", 2000000, pSetErrA[0]((DWORD)i));
    BENCH("iat_SetLastError", 2000000, SetLastError((DWORD)i));
    BENCH("RtlRestoreLastWin32Error", 2000000, pSetErrA[3]((DWORD)i));
    if (pGetErrA[2]) BENCH("GetLastError_kernelbase", 2000000, pGetErrA[2]());
    BENCH("FlsGetValue", 2000000, pFlsGetA[0](teb_fls));
    BENCH("iat_FlsGetValue", 2000000, FlsGetValue(teb_fls));
    BENCH("GetCurrentThreadId", 2000000, pTid());
    BENCH("GetTickCount", 2000000, pTick());
    BENCH("QueryPerformanceCounter", 1000000, pQpc(&li));
    BENCH("iat_QueryPerformanceCounter", 1000000, QueryPerformanceCounter(&li));
    {
        static SLIST_HEADER h;
        static SLIST_ENTRY e;
        InitializeSListHead(&h);
        BENCH("InterlockedPush+PopEntrySList", 2000000, (pSlPush(&h, &e), pSlPop(&h)));
        BENCH("QueryDepthSList", 2000000, pSlDepth(&h));
        BENCH("InterlockedFlushSList_empty", 2000000, pSlFlush(&h));
    }
    BENCH("MultiByteToWideChar_31", 500000, pMb2Wc(CP_ACP, 0, src, 31, wbuf, 64));
    printf("time contended_cs_4threads %.1f\n", contended(cs_worker, 4, 200000 * scale));
    printf("time contended_srw_4threads %.1f\n", contended(srw_worker, 4, 200000 * scale));
    check("contended_final", shared_counter == 800000 * scale);
    printf("fails %d\n", fails);
    return fails != 0;
}
