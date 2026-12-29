#define COBJMACROS
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <windows.h>
#include <d3dcompiler.h>
#include <d3d11shader.h>

typedef HRESULT (WINAPI *reflect_fn)(const void *, SIZE_T, REFIID, void **);
typedef HRESULT (WINAPI *pp_fn)(const void *, SIZE_T, const char *, const D3D_SHADER_MACRO *, ID3DInclude *, ID3DBlob **, ID3DBlob **);

static double now(void)
{
    LARGE_INTEGER c, f;
    QueryPerformanceCounter(&c); QueryPerformanceFrequency(&f);
    return (double)c.QuadPart / f.QuadPart;
}

int main(int argc, char **argv)
{
    HMODULE m = LoadLibraryA(argv[1]);
    reflect_fn reflect = (void *)GetProcAddress(m, "D3DReflect");
    pp_fn pp = (void *)GetProcAddress(m, "D3DPreprocess");
    int iters = atoi(argv[2]), f, it, nfiles = argc - 3, ok = 0;
    void **bufs = calloc(nfiles, sizeof(void *)); long *sizes = calloc(nfiles, sizeof(long));
    double t0, t1;
    char *src; size_t len = 0, cap = 1 << 20;
    for (f = 0; f < nfiles; ++f)
    {
        FILE *fp = fopen(argv[f + 3], "rb");
        fseek(fp, 0, SEEK_END); sizes[f] = ftell(fp); fseek(fp, 0, SEEK_SET);
        bufs[f] = malloc(sizes[f]); fread(bufs[f], 1, sizes[f], fp); fclose(fp);
    }
    t0 = now();
    for (it = 0; it < iters; ++it)
        for (f = 0; f < nfiles; ++f)
        {
            ID3D11ShaderReflection *r; D3D11_SHADER_DESC sd; UINT i, j;
            if (FAILED(reflect(bufs[f], sizes[f], &IID_ID3D11ShaderReflection, (void **)&r))) continue;
            ++ok;
            r->lpVtbl->GetDesc(r, &sd);
            for (i = 0; i < sd.ConstantBuffers; ++i)
            {
                ID3D11ShaderReflectionConstantBuffer *cb = r->lpVtbl->GetConstantBufferByIndex(r, i);
                D3D11_SHADER_BUFFER_DESC b;
                if (FAILED(cb->lpVtbl->GetDesc(cb, &b))) continue;
                for (j = 0; j < b.Variables; ++j)
                {
                    D3D11_SHADER_VARIABLE_DESC vd; D3D11_SHADER_TYPE_DESC td;
                    ID3D11ShaderReflectionVariable *v = cb->lpVtbl->GetVariableByIndex(cb, j);
                    v->lpVtbl->GetDesc(v, &vd);
                    v->lpVtbl->GetType(v)->lpVtbl->GetDesc(v->lpVtbl->GetType(v), &td);
                }
            }
            for (i = 0; i < sd.BoundResources; ++i)
            {
                D3D11_SHADER_INPUT_BIND_DESC bd;
                r->lpVtbl->GetResourceBindingDesc(r, i, &bd);
            }
            r->lpVtbl->Release(r);
        }
    t1 = now();
    printf("reflect: %d files x %d iters, %d ok, %.3f us per reflect\n", nfiles, iters, ok, (t1 - t0) * 1e6 / (nfiles * (double)iters));

    src = malloc(cap);
    len += sprintf(src + len, "#define CAT(a,b) a##b\n#define SQ(x) ((x)*(x))\n#define LIGHTS 4\n#define STR(x) #x\n");
    for (f = 0; f < 2000; ++f)
        len += sprintf(src + len, "#if LIGHTS > %d || defined(FOO)\nfloat4 CAT(light,%d) = SQ(%d.0) + SQ(LIGHTS); // comment\n#else\n/* nope */ int x%d;\n#endif\n", f % 8, f, f, f);
    {
        ID3DBlob *out = NULL, *err = NULL; HRESULT hr = 0; int n = iters / 50 + 1;
        t0 = now();
        for (it = 0; it < n; ++it)
        {
            hr = pp(src, len, "bench.hlsl", NULL, NULL, &out, &err);
            if (out) out->lpVtbl->Release(out);
            if (err) err->lpVtbl->Release(err);
        }
        t1 = now();
        printf("preprocess: %zu bytes x %d, hr %#lx, %.3f ms per call\n", len, n, hr, (t1 - t0) * 1e3 / n);
    }
    return 0;
}
