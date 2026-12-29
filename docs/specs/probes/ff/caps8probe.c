/* caps8probe (WP-29): D3DCAPS8 for section P of d3d9-tables.md. Prints CAPS8 hal <dword offset>: eight DWORDs of
 * IDirect3D8::GetDeviceCaps for the default adapter's HAL, floats as their bits.
 * d3d8.dll is loaded at run time (x86-64 mingw has no d3d8 import library).
 * Build: $arch-w64-mingw32-gcc -O1 -Wall -static -D__USE_MINGW_ANSI_STDIO=1 caps8probe.c */
#include <windows.h>
#include <d3d8.h>
#include <stdio.h>
#include <string.h>

int main(void)
{
    HMODULE m = LoadLibraryA("d3d8.dll");
    IDirect3D8 *(WINAPI *create)(UINT) = m ? (IDirect3D8 *(WINAPI *)(UINT))(void *)GetProcAddress(m, "Direct3DCreate8") : NULL;
    IDirect3D8 *d8 = create ? create(D3D_SDK_VERSION) : NULL;
    D3DCAPS8 c8;
    HRESULT hr;
    printf("# caps8probe; sizeof D3DCAPS8=%u\n", (unsigned)sizeof(c8));
    if (!d8) {
        printf("caps8probe no-d3d8 %s\n", !m ? "load" : !create ? "export" : "create");
        printf("# caps8probe done\n");
        return 0;
    }
    memset(&c8, 0, sizeof(c8));
    hr = IDirect3D8_GetDeviceCaps(d8, 0, D3DDEVTYPE_HAL, &c8);
    printf("CAPS8 hal get=%08lx\n", (unsigned long)hr);
    if (SUCCEEDED(hr)) {
        const DWORD *d = (const DWORD *)&c8;
        for (size_t i = 0; i < sizeof(c8) / 4; i += 8) {
            printf("CAPS8 hal %3u:", (unsigned)i);
            for (size_t k = i; k < i + 8 && k < sizeof(c8) / 4; k++) printf(" %08lx", (unsigned long)d[k]);
            printf("\n");
        }
    }
    IDirect3D8_Release(d8);
    printf("# caps8probe done\n");
    return 0;
}
