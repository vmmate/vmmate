/* crtthrow: a C++ exception thrown by an app comparator must pass through the CRT's qsort, qsort_s
 * and bsearch_s as it does through Wine's C. Run under Wine:
 *   crtthrow.exe DLL -> one line per export: "NAME caught 42 after N" or "NAME returned"
 * Built by crates/vmmate-crt/tests/wine_oracle.rs (comparator_unwind) with x86_64-w64-mingw32-g++. */
#include <windows.h>
#include <cstdio>

typedef int (__cdecl *cmp_t)(const void *, const void *);
typedef int (__cdecl *cmps_t)(void *, const void *, const void *);
static int calls;

static int __cdecl cmp(const void *a, const void *b)
{
    if (++calls == 5) throw 42;
    return *(const int *)a - *(const int *)b;
}

static int __cdecl cmps(void *, const void *a, const void *b)
{
    if (++calls == 3) throw 42;
    return *(const int *)a - *(const int *)b;
}

int main(int argc, char **argv)
{
    HMODULE h = argc > 1 ? LoadLibraryA(argv[1]) : NULL;
    if (!h) { printf("ERR load\n"); return 1; }
    int v[16], key = 9;
    void (__cdecl *qs)(void *, size_t, size_t, cmp_t) = (void (__cdecl *)(void *, size_t, size_t, cmp_t))GetProcAddress(h, "qsort");
    void (__cdecl *qss)(void *, size_t, size_t, cmps_t, void *) = (void (__cdecl *)(void *, size_t, size_t, cmps_t, void *))GetProcAddress(h, "qsort_s");
    void *(__cdecl *bss)(const void *, const void *, size_t, size_t, cmps_t, void *) = (void *(__cdecl *)(const void *, const void *, size_t, size_t, cmps_t, void *))GetProcAddress(h, "bsearch_s");
    for (int i = 0; i < 16; i++) v[i] = (i * 7) % 16;
    calls = 0;
    try { qs(v, 16, sizeof(int), cmp); printf("qsort returned\n"); }
    catch (int e) { printf("qsort caught %d after %d\n", e, calls); }
    for (int i = 0; i < 16; i++) v[i] = (i * 7) % 16;
    calls = 0;
    try { qss(v, 16, sizeof(int), cmps, NULL); printf("qsort_s returned\n"); }
    catch (int e) { printf("qsort_s caught %d after %d\n", e, calls); }
    for (int i = 0; i < 16; i++) v[i] = i;
    calls = 0;
    try { bss(&key, v, 16, sizeof(int), cmps, NULL); printf("bsearch_s returned\n"); }
    catch (int e) { printf("bsearch_s caught %d after %d\n", e, calls); }
    fflush(stdout);
    return 0;
}
