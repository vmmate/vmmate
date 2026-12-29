/* D3DDisassemble differential dump (block DC1): for each file argument, prints
 * "== <file> hr=<hr> size=<n> hex=<the disassembly blob's bytes>". Run once against Wine's d3dcompiler_47 and once
 * against vmmate's (VMMATE_D3DCOMPILER=1 VMMATE_D3DCOMPILER_CACHE=1) and diff the outputs.
 *   x86_64-w64-mingw32-gcc -O1 -o disasm-dump.exe disasm-dump.c -ld3dcompiler
 */
#include <stdio.h>
#include <stdlib.h>
#include <windows.h>
#include <d3dcompiler.h>

int main(int argc, char **argv)
{
    for (int i = 1; i < argc; i++) {
        FILE *f = fopen(argv[i], "rb");
        if (!f) { printf("== %s unreadable\n", argv[i]); continue; }
        fseek(f, 0, SEEK_END);
        long n = ftell(f);
        fseek(f, 0, SEEK_SET);
        char *buf = malloc(n ? n : 1);
        fread(buf, 1, n, f);
        fclose(f);
        ID3DBlob *out = NULL;
        HRESULT hr = D3DDisassemble(buf, n, 0, NULL, &out);
        printf("== %s hr=%08lx", argv[i], (unsigned long)hr);
        if (SUCCEEDED(hr) && out) {
            const unsigned char *p = ID3D10Blob_GetBufferPointer(out);
            size_t sz = ID3D10Blob_GetBufferSize(out);
            printf(" size=%zu hex=", sz);
            for (size_t k = 0; k < sz; k++) printf("%02x", p[k]);
            printf("\n");
        } else {
            printf("\n");
        }
        if (out)
            ID3D10Blob_Release(out);
        free(buf);
    }
    return 0;
}
