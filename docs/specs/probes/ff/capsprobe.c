/* capsprobe (WP-29): the device caps that sections P and Q of d3d9-tables.md re-derive, and the vertex declaration
 * Direct3D 9 builds from an FVF. Prints, for the default adapter:
 *   CAPS9 <device> <dword offset>: eight DWORDs of D3DCAPS9 (IDirect3D9::GetDeviceCaps, HAL and REF, and the
 *   caps of a HAL device created with software vertex processing), floats as their bits;
 *   FVF <fvf> set=<hr> decl=<hr> n=<elements> then each element as stream,offset,type,method,usage,index.
 * Build: $arch-w64-mingw32-gcc -O1 -Wall -static -D__USE_MINGW_ANSI_STDIO=1 capsprobe.c -ld3d9
 * (D3DCAPS8 is caps8probe.c: d3d8.h and d3d9.h do not build together) */
#include <windows.h>
#include <d3d9.h>
#include <stdio.h>
#include <string.h>

static void dump(const char *what, const char *devname, const void *caps, size_t size)
{
    const DWORD *d = caps;
    for (size_t i = 0; i < size / 4; i += 8) {
        printf("%s %s %3u:", what, devname, (unsigned)i);
        for (size_t k = i; k < i + 8 && k < size / 4; k++) printf(" %08lx", (unsigned long)d[k]);
        printf("\n");
    }
}

int main(void)
{
    static const DWORD fvfs[] = {
        D3DFVF_XYZ, D3DFVF_XYZ | D3DFVF_NORMAL, D3DFVF_XYZRHW | D3DFVF_DIFFUSE | D3DFVF_SPECULAR,
        D3DFVF_XYZ | D3DFVF_DIFFUSE | D3DFVF_TEX1, D3DFVF_XYZW, D3DFVF_XYZW | D3DFVF_NORMAL,
        D3DFVF_XYZ | D3DFVF_PSIZE | D3DFVF_DIFFUSE, D3DFVF_XYZB1, D3DFVF_XYZB2 | D3DFVF_NORMAL, D3DFVF_XYZB3,
        D3DFVF_XYZB4, D3DFVF_XYZB5, D3DFVF_XYZB1 | D3DFVF_LASTBETA_UBYTE4, D3DFVF_XYZB4 | D3DFVF_LASTBETA_UBYTE4,
        D3DFVF_XYZB5 | D3DFVF_LASTBETA_UBYTE4, D3DFVF_XYZB4 | D3DFVF_LASTBETA_D3DCOLOR,
        D3DFVF_XYZB5 | D3DFVF_LASTBETA_D3DCOLOR | D3DFVF_NORMAL, D3DFVF_XYZ | D3DFVF_LASTBETA_UBYTE4,
        D3DFVF_XYZ | D3DFVF_TEX2 | D3DFVF_TEXCOORDSIZE1(0) | D3DFVF_TEXCOORDSIZE3(1),
        D3DFVF_XYZ | D3DFVF_TEX3 | D3DFVF_TEXCOORDSIZE4(2), D3DFVF_XYZ | D3DFVF_NORMAL | D3DFVF_TEX8,
        D3DFVF_NORMAL, D3DFVF_DIFFUSE | D3DFVF_TEX1, D3DFVF_XYZ | D3DFVF_XYZRHW, D3DFVF_XYZRHW | D3DFVF_NORMAL,
        D3DFVF_XYZ | 0x00000F00u, D3DFVF_XYZ | 0x80000000u, 0};
    HWND w = CreateWindowA("static", "capsprobe", WS_OVERLAPPEDWINDOW, 0, 0, 64, 64, 0, 0, 0, 0);
    IDirect3D9 *d3d = Direct3DCreate9(D3D_SDK_VERSION);
    IDirect3DDevice9 *dev = NULL;
    D3DPRESENT_PARAMETERS pp = {0};
    D3DCAPS9 c9;
    HRESULT hr;
    printf("# capsprobe; sizeof D3DCAPS9=%u\n", (unsigned)sizeof(c9));
    if (!d3d) {
        printf("capsprobe no-d3d9\n");
    } else {
        static const D3DDEVTYPE types[2] = {D3DDEVTYPE_HAL, D3DDEVTYPE_REF};
        static const char *const tn[2] = {"hal", "ref"};
        for (int t = 0; t < 2; t++) {
            memset(&c9, 0, sizeof(c9));
            hr = IDirect3D9_GetDeviceCaps(d3d, 0, types[t], &c9);
            printf("CAPS9 %s get=%08lx\n", tn[t], (unsigned long)hr);
            if (SUCCEEDED(hr)) dump("CAPS9", tn[t], &c9, sizeof(c9));
        }
        pp.Windowed = TRUE; pp.SwapEffect = D3DSWAPEFFECT_DISCARD; pp.BackBufferWidth = 64;
        pp.BackBufferHeight = 64; pp.BackBufferFormat = D3DFMT_A8R8G8B8; pp.hDeviceWindow = w;
        hr = IDirect3D9_CreateDevice(d3d, 0, D3DDEVTYPE_HAL, w, D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, &dev);
        printf("CAPS9 swvp create=%08lx\n", (unsigned long)hr);
        if (dev) {
            memset(&c9, 0, sizeof(c9));
            hr = IDirect3DDevice9_GetDeviceCaps(dev, &c9);
            printf("CAPS9 swvp get=%08lx\n", (unsigned long)hr);
            if (SUCCEEDED(hr)) dump("CAPS9", "swvp", &c9, sizeof(c9));
            for (int i = 0; fvfs[i]; i++) {
                IDirect3DVertexDeclaration9 *decl = NULL;
                D3DVERTEXELEMENT9 el[MAXD3DDECLLENGTH + 1];
                UINT n = 0;
                HRESULT hs, hd = 0;
                DWORD back = 0;
                IDirect3DDevice9_SetVertexDeclaration(dev, NULL);
                hs = IDirect3DDevice9_SetFVF(dev, fvfs[i]);
                IDirect3DDevice9_GetFVF(dev, &back);
                hr = IDirect3DDevice9_GetVertexDeclaration(dev, &decl);
                if (decl) {
                    n = MAXD3DDECLLENGTH + 1;
                    hd = IDirect3DVertexDeclaration9_GetDeclaration(decl, el, &n);
                }
                printf("FVF %08lx set=%08lx getfvf=%08lx decl=%08lx,%p get=%08lx n=%u", (unsigned long)fvfs[i],
                       (unsigned long)hs, (unsigned long)back, (unsigned long)hr, (void *)decl, (unsigned long)hd, n);
                for (UINT k = 0; decl && SUCCEEDED(hd) && k < n && k <= MAXD3DDECLLENGTH; k++)
                    printf(" %u,%u,%u,%u,%u,%u", el[k].Stream, el[k].Offset, el[k].Type, el[k].Method, el[k].Usage,
                           el[k].UsageIndex);
                printf("\n");
                if (decl) IDirect3DVertexDeclaration9_Release(decl);
            }
            IDirect3DDevice9_Release(dev);
        }
        IDirect3D9_Release(d3d);
    }
    printf("# capsprobe done\n");
    return 0;
}
