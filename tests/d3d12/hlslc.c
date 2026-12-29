/* hlslc: HLSL -> SM5 DXBC through the environment's d3dcompiler_47 (Wine's: vkd3d-shader's HLSL
 * compiler), for the D3D12 smoke samples whose stock build loads precompiled DXIL .cso files.
 * phase 1 of docs/designs/d3d12.md runs DXBC only, so the smoke tier swaps in these.
 * Usage: hlslc <in.hlsl> <entry> <profile> <out.cso>
 * Build: <arch>-w64-mingw32-clang -O2 -o hlslc.exe hlslc.c -ld3dcompiler (llvm-mingw). */
#include <windows.h>
#include <d3dcompiler.h>
#include <stdio.h>
#include <stdlib.h>

int main(int argc, char **argv)
{
    FILE *f;
    long n;
    char *src;
    ID3DBlob *code = NULL, *err = NULL;
    HRESULT hr;
    if (argc != 5) {
        fprintf(stderr, "usage: hlslc in.hlsl entry profile out.cso\n");
        return 2;
    }
    f = fopen(argv[1], "rb");
    if (!f) { fprintf(stderr, "cannot open %s\n", argv[1]); return 1; }
    fseek(f, 0, SEEK_END);
    n = ftell(f);
    fseek(f, 0, SEEK_SET);
    src = malloc(n + 1);
    if (!src || fread(src, 1, n, f) != (size_t)n) { fprintf(stderr, "read failed\n"); return 1; }
    fclose(f);
    hr = D3DCompile(src, n, argv[1], NULL, NULL, argv[2], argv[3], D3DCOMPILE_OPTIMIZATION_LEVEL3, 0,
                    &code, &err);
    if (err) fprintf(stderr, "%.*s\n", (int)err->lpVtbl->GetBufferSize(err), (const char *)err->lpVtbl->GetBufferPointer(err));
    if (FAILED(hr) || !code) { fprintf(stderr, "D3DCompile %s %s: %#lx\n", argv[2], argv[3], (unsigned long)hr); return 1; }
    f = fopen(argv[4], "wb");
    if (!f) { fprintf(stderr, "cannot write %s\n", argv[4]); return 1; }
    fwrite(code->lpVtbl->GetBufferPointer(code), 1, code->lpVtbl->GetBufferSize(code), f);
    fclose(f);
    printf("%s %s %s -> %s (%lu bytes)\n", argv[1], argv[2], argv[3], argv[4], (unsigned long)code->lpVtbl->GetBufferSize(code));
    return 0;
}
