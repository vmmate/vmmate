/* Compile-cache oracle (block DC1): compiles HLSL files through D3DCompile and prints one
 * line per compile with FNV-1a hashes of the code and messages blobs, so runs with the cache off,
 * cold and warm can be diffed byte for byte.
 *
 *   cachecheck.exe corpus <dir> <file.hlsl>...   each file's first line is "// <target> <entry>";
 *                                                 compiled with the app include and with
 *                                                 D3D_COMPILE_STANDARD_FILE_INCLUDE, with and
 *                                                 without a define, with two flag sets
 *   cachecheck.exe inval <scratch dir>            include, define and flag changes give the
 *                                                 compiles they should (prints PASS/FAIL)
 *   cachecheck.exe threads <dir> <file.hlsl>      8 threads on one key, then 8 on mixed keys,
 *                                                 each result equal to a single-thread compile
 *   x86_64-w64-mingw32-gcc -O1 -DCOBJMACROS -o cachecheck.exe cachecheck.c -ld3dcompiler
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <windows.h>
#include <d3dcompiler.h>

static unsigned long long fnv(const void *p, size_t n)
{
    const unsigned char *b = p;
    unsigned long long h = 0xcbf29ce484222325ull;
    for (size_t i = 0; i < n; i++) { h ^= b[i]; h *= 0x100000001b3ull; }
    return h;
}

static char *slurp(const char *path, DWORD *len)
{
    FILE *f = fopen(path, "rb");
    if (!f) return NULL;
    fseek(f, 0, SEEK_END);
    long n = ftell(f);
    fseek(f, 0, SEEK_SET);
    char *b = malloc(n + 1);
    if (fread(b, 1, n, f) != (size_t)n) { fclose(f); free(b); return NULL; }
    fclose(f);
    b[n] = 0;
    *len = n;
    return b;
}

struct inc { ID3DInclude iface; const char *dir; LONG opens; };

static HRESULT STDMETHODCALLTYPE inc_open(ID3DInclude *iface, D3D_INCLUDE_TYPE type, const char *name,
                                          const void *parent, const void **data, UINT *bytes)
{
    struct inc *i = (struct inc *)iface;
    char path[MAX_PATH];
    DWORD len;
    (void)type; (void)parent;
    snprintf(path, sizeof(path), "%s\\%s", i->dir, name);
    char *b = slurp(path, &len);
    if (!b) return E_FAIL;
    InterlockedIncrement(&i->opens);
    *data = b;
    *bytes = len;
    return S_OK;
}

static HRESULT STDMETHODCALLTYPE inc_close(ID3DInclude *iface, const void *data)
{
    (void)iface;
    free((void *)data);
    return S_OK;
}

static ID3DIncludeVtbl inc_vtbl = { inc_open, inc_close };

struct result { HRESULT hr; unsigned long long code, err; size_t len; };

static struct result compile(const char *dir, const char *file, const char *src, DWORD len, const char *target,
                             const char *entry, int std_include, int define, UINT flags)
{
    struct inc inc = { { &inc_vtbl }, dir, 0 };
    D3D_SHADER_MACRO defs[] = { { "BRIGHT", "1" }, { NULL, NULL } };
    char name[MAX_PATH];
    snprintf(name, sizeof(name), "%s\\%s", dir, file);
    ID3DBlob *code = NULL, *err = NULL;
    struct result r = { 0 };
    r.hr = D3DCompile(src, len, name, define ? defs : NULL,
                      std_include ? D3D_COMPILE_STANDARD_FILE_INCLUDE : &inc.iface, entry, target, flags, 0,
                      &code, &err);
    if (code) {
        r.len = ID3D10Blob_GetBufferSize(code);
        r.code = fnv(ID3D10Blob_GetBufferPointer(code), r.len);
        ID3D10Blob_Release(code);
    }
    if (err) {
        r.err = fnv(ID3D10Blob_GetBufferPointer(err), ID3D10Blob_GetBufferSize(err));
        ID3D10Blob_Release(err);
    }
    return r;
}

static int header(const char *src, char *target, char *entry)
{
    return sscanf(src, "// %31s %63s", target, entry) == 2;
}

static int corpus(const char *dir, int n, char **files)
{
    for (int k = 0; k < n; k++) {
        char path[MAX_PATH], target[32], entry[64];
        DWORD len;
        snprintf(path, sizeof(path), "%s\\%s", dir, files[k]);
        char *src = slurp(path, &len);
        if (!src || !header(src, target, entry)) { printf("%s unreadable\n", files[k]); continue; }
        for (int v = 0; v < 8; v++) {
            int std_include = v & 1, define = (v >> 1) & 1;
            UINT flags = (v >> 2) & 1 ? D3DCOMPILE_SKIP_OPTIMIZATION : D3DCOMPILE_OPTIMIZATION_LEVEL3;
            struct result r = compile(dir, files[k], src, len, target, entry, std_include, define, flags);
            printf("%s inc=%s def=%d flags=%x hr=%08lx len=%zu code=%016llx err=%016llx\n", files[k],
                   std_include ? "std" : "app", define, flags, (unsigned long)r.hr, r.len, r.code, r.err);
        }
        free(src);
    }
    return 0;
}

static int same(struct result a, struct result b)
{
    return a.hr == b.hr && a.code == b.code && a.err == b.err && a.len == b.len;
}

static void put(const char *dir, const char *name, const char *text)
{
    char path[MAX_PATH];
    snprintf(path, sizeof(path), "%s\\%s", dir, name);
    FILE *f = fopen(path, "wb");
    fputs(text, f);
    fclose(f);
}

static int inval(const char *dir)
{
    const char *src = "#include \"inc.hlsli\"\nfloat4 main() : SV_Target { return K; }\n";
    DWORD len = strlen(src);
    int fails = 0;
    CreateDirectoryA(dir, NULL);
    put(dir, "inc.hlsli", "#define K float4(1, 2, 3, 4)\n");
    struct result a = compile(dir, "main.hlsl", src, len, "ps_4_0", "main", 0, 0, 0);
    struct result a2 = compile(dir, "main.hlsl", src, len, "ps_4_0", "main", 0, 0, 0);
    put(dir, "inc.hlsli", "#define K float4(4, 3, 2, 1)\n");
    struct result b = compile(dir, "main.hlsl", src, len, "ps_4_0", "main", 0, 0, 0);
    struct result bs = compile(dir, "main.hlsl", src, len, "ps_4_0", "main", 1, 0, 0);
    put(dir, "inc.hlsli", "#define K float4(1, 2, 3, 4)\n");
    struct result c = compile(dir, "main.hlsl", src, len, "ps_4_0", "main", 0, 0, 0);
    const char *msrc = "float4x4 m;\nfloat4 main(float4 p : POSITION) : SV_Position { return mul(p, m); }\n";
    struct result f0 = compile(dir, "m.hlsl", msrc, strlen(msrc), "vs_4_0", "main", 0, 0, D3DCOMPILE_PACK_MATRIX_ROW_MAJOR);
    struct result f = compile(dir, "m.hlsl", msrc, strlen(msrc), "vs_4_0", "main", 0, 0, D3DCOMPILE_PACK_MATRIX_COLUMN_MAJOR);
    const char *src2 = "#include \"inc.hlsli\"\nfloat4 main() : SV_Target { return K * 2; }\n";
    struct result s = compile(dir, "main.hlsl", src2, strlen(src2), "ps_4_0", "main", 0, 0, 0);
    put(dir, "inc.hlsli", "#ifdef BRIGHT\n#define K float4(9, 9, 9, 9)\n#else\n#define K float4(1, 2, 3, 4)\n#endif\n");
    struct result d0 = compile(dir, "main.hlsl", src, len, "ps_4_0", "main", 0, 0, 0);
    struct result d1 = compile(dir, "main.hlsl", src, len, "ps_4_0", "main", 0, 1, 0);
#define CHECK(c, what) do { int ok_ = (c); printf("%s %s\n", ok_ ? "PASS" : "FAIL", what); fails += !ok_; } while (0)
    CHECK(a.hr == S_OK && same(a, a2), "repeat compile identical");
    CHECK(b.hr == S_OK && b.code != a.code, "include edit recompiles");
    CHECK(same(b, bs), "app and standard include agree");
    CHECK(same(a, c), "include restored gives the first result");
    CHECK(f0.hr == S_OK && f.hr == S_OK && f.code != f0.code, "flag change recompiles");
    CHECK(s.hr == S_OK && s.code != a.code, "source change recompiles");
    CHECK(d0.hr == S_OK && d1.hr == S_OK && d0.code != d1.code, "define change recompiles");
    put(dir, "inc.hlsli", "this is not hlsl\n");
    struct result e = compile(dir, "main.hlsl", src, len, "ps_4_0", "main", 0, 0, 0);
    CHECK(FAILED(e.hr) && e.err != 0, "broken include fails with messages");
    DeleteFileA("inc.hlsli");
    char p[MAX_PATH];
    snprintf(p, sizeof(p), "%s\\inc.hlsli", dir);
    DeleteFileA(p);
    struct result g = compile(dir, "main.hlsl", src, len, "ps_4_0", "main", 0, 0, 0);
    CHECK(FAILED(g.hr), "missing include fails, never a stale hit");
    return fails;
}

struct job { const char *dir, *file, *src; DWORD len; char target[32], entry[64]; int define; struct result r; };

static DWORD WINAPI run_job(void *p)
{
    struct job *j = p;
    j->r = compile(j->dir, j->file, j->src, j->len, j->target, j->entry, 0, j->define, j->define ? D3DCOMPILE_SKIP_OPTIMIZATION : 0);
    return 0;
}

static int threads(const char *dir, const char *file)
{
    char path[MAX_PATH];
    DWORD len;
    snprintf(path, sizeof(path), "%s\\%s", dir, file);
    char *src = slurp(path, &len);
    struct job jobs[8];
    HANDLE h[8];
    int fails = 0;
    for (int round = 0; round < 2; round++) {
        for (int k = 0; k < 8; k++) {
            jobs[k] = (struct job){ dir, file, src, len };
            header(src, jobs[k].target, jobs[k].entry);
            jobs[k].define = round ? k & 1 : 0;
            h[k] = CreateThread(NULL, 0, run_job, &jobs[k], 0, NULL);
        }
        WaitForMultipleObjects(8, h, TRUE, INFINITE);
        for (int k = 0; k < 8; k++) {
            CloseHandle(h[k]);
            struct job one = jobs[k];
            run_job(&one);
            if (!same(one.r, jobs[k].r) || jobs[k].r.hr != S_OK) fails++;
        }
        printf("%s threads %s\n", fails ? "FAIL" : "PASS", round ? "mixed keys" : "same key");
    }
    free(src);
    return fails;
}

int main(int argc, char **argv)
{
    if (argc >= 3 && !strcmp(argv[1], "corpus")) return corpus(argv[2], argc - 3, argv + 3);
    if (argc == 3 && !strcmp(argv[1], "inval")) return inval(argv[2]);
    if (argc == 4 && !strcmp(argv[1], "threads")) return threads(argv[2], argv[3]);
    fprintf(stderr, "usage: cachecheck corpus|inval|threads ...\n");
    return 2;
}
