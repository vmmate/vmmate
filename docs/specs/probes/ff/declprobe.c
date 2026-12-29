/* declprobe (WP-29 step 4): the FVF and declaration rules of d3d9-tables.md section Q that capsprobe does not
 * cover (FV-2a, FV-3, FV-3a, FV-4, FV-5, FV-6). Prints, on a HAL device created with software vertex processing:
 *   FVF <fvf> set=<hr> getfvf=<fvf> decl=<hr> n=<elements>, then each element as
 *   stream,offset,type,method,usage,index;
 *   FVF0 after <fvf>: getfvf=<fvf> n=<elements> (SetFVF(0) after a valid code);
 *   FVF0 recording after <fvf>: ... getfvf=<fvf> (SetFVF(0) recorded in a state block, applied after another code);
 *   DECL <case> create=<hr> setdecl=<hr> getfvf=<fvf> n=<elements> (CreateVertexDeclaration, SetVertexDeclaration,
 *   GetFVF, GetDeclaration's count).
 * Round 4 (WP-29 (5), 13 Nov 2026) adds: NEWDEV (GetFVF and the declaration on the new device), DECLNULL (GetFVF after
 * SetFVF(XYZ) and SetVertexDeclaration(NULL)), seven FVF codes, the declaration's element count after the recorded
 * block's apply, DECL2 lines (prior=<the FVF set before SetVertexDeclaration>, then the elements as above) and, from
 * child processes of the probe so that a crash is reported, CHILD lines for a null array and a null ppDecl.
 * Round 5 (WP-29 (6), 13 Nov 2026) adds DECL2 cases (betas beside a FLOAT4 POSITIONT, CROSSUV with the other
 * input types and usages, two elements of usages outside the FVF table) and RSDEF (the point-size states of the new
 * device and the caps' MaxPointSize, as hex float bits).
 * Round 6 (WP-29 (7), 13 Nov 2026) adds DECL2 cases for FV-4 item 5: an element of a usage outside the FVF table after
 * a texture set, and three and four such elements.
 * Build: $arch-w64-mingw32-gcc -O1 -Wall -static -D__USE_MINGW_ANSI_STDIO=1 declprobe.c -ld3d9 */
#include <windows.h>
#include <d3d9.h>
#include <stdio.h>
#include <string.h>

#include <stdlib.h>

#define E(s, o, t, u, i) {s, o, t, D3DDECLMETHOD_DEFAULT, u, i}
#define P3 E(0, 0, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_POSITION, 0)
#define END D3DDECL_END()

struct dcase { const char *name; D3DVERTEXELEMENT9 el[12]; };

static const struct dcase cases[] = {
    {"xyz_normal", {P3, E(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 0), END}},
    {"xyz_psize_diffuse_specular", {P3, E(0, 12, D3DDECLTYPE_FLOAT1, D3DDECLUSAGE_PSIZE, 0),
        E(0, 16, D3DDECLTYPE_D3DCOLOR, D3DDECLUSAGE_COLOR, 0), E(0, 20, D3DDECLTYPE_D3DCOLOR, D3DDECLUSAGE_COLOR, 1),
        END}},
    {"xyz_tex2", {P3, E(0, 12, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 0),
        E(0, 20, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 1), END}},
    {"xyz_tex_sizes", {P3, E(0, 12, D3DDECLTYPE_FLOAT1, D3DDECLUSAGE_TEXCOORD, 0),
        E(0, 16, D3DDECLTYPE_FLOAT4, D3DDECLUSAGE_TEXCOORD, 1), END}},
    {"rhw_normal", {E(0, 0, D3DDECLTYPE_FLOAT4, D3DDECLUSAGE_POSITIONT, 0),
        E(0, 16, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 0), END}},
    {"xyzw", {E(0, 0, D3DDECLTYPE_FLOAT4, D3DDECLUSAGE_POSITION, 0), END}},
    {"blend_weight2", {P3, E(0, 12, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_BLENDWEIGHT, 0), END}},
    {"blend_weight1_ubyte4", {P3, E(0, 12, D3DDECLTYPE_FLOAT1, D3DDECLUSAGE_BLENDWEIGHT, 0),
        E(0, 16, D3DDECLTYPE_UBYTE4, D3DDECLUSAGE_BLENDINDICES, 0), END}},
    {"blend_weight1_d3dcolor", {P3, E(0, 12, D3DDECLTYPE_FLOAT1, D3DDECLUSAGE_BLENDWEIGHT, 0),
        E(0, 16, D3DDECLTYPE_D3DCOLOR, D3DDECLUSAGE_BLENDINDICES, 0), END}},
    {"blend_ubyte4_only", {P3, E(0, 12, D3DDECLTYPE_UBYTE4, D3DDECLUSAGE_BLENDINDICES, 0), END}},
    {"normal_only", {E(0, 0, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 0), END}},
    {"diffuse_only", {E(0, 0, D3DDECLTYPE_D3DCOLOR, D3DDECLUSAGE_COLOR, 0), END}},
    {"diffuse_before_normal", {P3, E(0, 12, D3DDECLTYPE_D3DCOLOR, D3DDECLUSAGE_COLOR, 0),
        E(0, 16, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 0), END}},
    {"offsets_not_sorted", {P3, E(0, 16, D3DDECLTYPE_D3DCOLOR, D3DDECLUSAGE_COLOR, 0),
        E(0, 12, D3DDECLTYPE_FLOAT1, D3DDECLUSAGE_PSIZE, 0), END}},
    {"offset_gap", {P3, E(0, 16, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 0), END}},
    {"tex_gap", {P3, E(0, 12, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 1), END}},
    {"stream1", {E(1, 0, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_POSITION, 0), END}},
    {"position1", {P3, E(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_POSITION, 1), END}},
    {"normal1", {P3, E(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 1), END}},
    {"pair_twice", {P3, E(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_POSITION, 0), END}},
    {"usage_index16", {P3, E(0, 12, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 16), END}},
    {"type18", {E(0, 0, 18, D3DDECLUSAGE_POSITION, 0), END}},
    {"type_unused", {E(0, 0, D3DDECLTYPE_UNUSED, D3DDECLUSAGE_POSITION, 0), END}},
    {"stream15", {E(15, 0, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_POSITION, 0), END}},
    {"stream16", {E(16, 0, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_POSITION, 0), END}},
    {"offset2", {E(0, 2, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_POSITION, 0), END}},
    {"method7", {{0, 0, D3DDECLTYPE_FLOAT3, 7, D3DDECLUSAGE_POSITION, 0}, END}},
    {"usage14", {E(0, 0, D3DDECLTYPE_FLOAT3, 14, 0), END}},
    /* round 3: FV-4 texture sets 0 to 8 (FV-3's count 9 declaration) and a method other than DEFAULT; FV-5 an
     * element of stream 0xFF that is not D3DDECL_END(), and the order of the refusals */
    {"tex_sets9", {P3, E(0, 12, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 0),
        E(0, 20, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 1), E(0, 28, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 2),
        E(0, 36, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 3), E(0, 44, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 4),
        E(0, 52, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 5), E(0, 60, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 6),
        E(0, 68, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 7), E(0, 76, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 8),
        END}},
    {"normal_method_crossuv", {P3, {0, 12, D3DDECLTYPE_FLOAT3, D3DDECLMETHOD_CROSSUV, D3DDECLUSAGE_NORMAL, 0}, END}},
    {"stream_ff_float3", {P3, {0xFF, 0, D3DDECLTYPE_FLOAT3, 0, 0, 0},
        E(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 0), END}},
    {"stream_ff_offset4", {P3, {0xFF, 4, D3DDECLTYPE_UNUSED, 0, 0, 0},
        E(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 0), END}},
    {"stream16_offset2", {E(16, 2, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_POSITION, 0), END}},
    {"stream16_unused", {E(16, 0, D3DDECLTYPE_UNUSED, D3DDECLUSAGE_POSITION, 0), END}},
    {"type18_then_offset2", {E(0, 0, 18, D3DDECLUSAGE_POSITION, 0), E(0, 6, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 0),
        END}},
    {"offset2_then_type18", {E(0, 2, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_POSITION, 0),
        E(0, 16, 18, D3DDECLUSAGE_NORMAL, 0), END}},
};

/* round 4: FV-4's open cases, the methods Microsoft's D3DDECLMETHOD page allows, and stream 0xFF elements that differ
 * from D3DDECL_END() in the method, usage or usage index only */
#define M(s, o, t, m, u, i) {s, o, t, m, u, i}
#define PT E(0, 0, D3DDECLTYPE_FLOAT4, D3DDECLUSAGE_POSITIONT, 0)
#define CUV(t, u, i) M(0, 12, t, D3DDECLMETHOD_CROSSUV, u, i)
#define RHW D3DFVF_XYZRHW
struct dcase2 { const char *name; DWORD prior; D3DVERTEXELEMENT9 el[8]; };

static const struct dcase2 cases2[] = {
    {"position1", RHW, {P3, E(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_POSITION, 1), END}},
    {"normal1", RHW, {P3, E(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 1), END}},
    {"tex_gap", RHW, {P3, E(0, 12, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 1), END}},
    {"blend_weight1", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_FLOAT1, D3DDECLUSAGE_BLENDWEIGHT, 0), END}},
    {"blend_weight3", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_BLENDWEIGHT, 0), END}},
    {"blend_weight4", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_FLOAT4, D3DDECLUSAGE_BLENDWEIGHT, 0), END}},
    {"blend_weight4_ubyte4", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_FLOAT4, D3DDECLUSAGE_BLENDWEIGHT, 0),
        E(0, 28, D3DDECLTYPE_UBYTE4, D3DDECLUSAGE_BLENDINDICES, 0), END}},
    {"blend_d3dcolor_weight_ubyte4", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_D3DCOLOR, D3DDECLUSAGE_BLENDWEIGHT, 0),
        E(0, 16, D3DDECLTYPE_UBYTE4, D3DDECLUSAGE_BLENDINDICES, 0), END}},
    {"position_second", D3DFVF_XYZ, {E(0, 0, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 0),
        E(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_POSITION, 0), END}},
    {"tex_reversed", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 1),
        E(0, 20, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 0), END}},
    {"normal_stream1", D3DFVF_XYZ, {P3, E(1, 0, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 0), END}},
    {"color2", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_D3DCOLOR, D3DDECLUSAGE_COLOR, 2), END}},
    {"tangent0", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_TANGENT, 0), END}},
    {"fog0", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_FLOAT1, D3DDECLUSAGE_FOG, 0), END}},
    {"sample_default", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_FLOAT1, D3DDECLUSAGE_SAMPLE, 0), END}},
    {"method_uv", D3DFVF_XYZ, {P3, M(0, 0, D3DDECLTYPE_UNUSED, D3DDECLMETHOD_UV, D3DDECLUSAGE_TEXCOORD, 0), END}},
    {"method_partialu", D3DFVF_XYZ, {P3, M(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLMETHOD_PARTIALU, D3DDECLUSAGE_TANGENT, 0),
        END}},
    {"method_lookup", D3DFVF_XYZ, {P3, M(0, 12, D3DDECLTYPE_FLOAT2, D3DDECLMETHOD_LOOKUP, D3DDECLUSAGE_SAMPLE, 0), END}},
    {"method_lookuppresampled", D3DFVF_XYZ, {P3, M(0, 0, D3DDECLTYPE_UNUSED, D3DDECLMETHOD_LOOKUPPRESAMPLED,
        D3DDECLUSAGE_SAMPLE, 0), END}},
    {"method_crossuv_unused", D3DFVF_XYZ, {P3, M(0, 0, D3DDECLTYPE_UNUSED, D3DDECLMETHOD_CROSSUV, D3DDECLUSAGE_NORMAL, 0),
        END}},
    {"stream_ff_method1", D3DFVF_XYZ, {P3, M(0xFF, 0, D3DDECLTYPE_UNUSED, 1, 0, 0),
        E(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 0), END}},
    {"stream_ff_usage1", D3DFVF_XYZ, {P3, M(0xFF, 0, D3DDECLTYPE_UNUSED, 0, 1, 0),
        E(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 0), END}},
    {"stream_ff_index1", D3DFVF_XYZ, {P3, M(0xFF, 0, D3DDECLTYPE_UNUSED, 0, 0, 1),
        E(0, 12, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 0), END}},
    {"rhw_weight1", D3DFVF_XYZ, {PT, E(0, 16, D3DDECLTYPE_FLOAT1, D3DDECLUSAGE_BLENDWEIGHT, 0), END}},
    {"rhw_indices", D3DFVF_XYZ, {PT, E(0, 16, D3DDECLTYPE_UBYTE4, D3DDECLUSAGE_BLENDINDICES, 0), END}},
    {"rhw_weight1_indices", D3DFVF_XYZ, {PT, E(0, 16, D3DDECLTYPE_FLOAT1, D3DDECLUSAGE_BLENDWEIGHT, 0),
        E(0, 20, D3DDECLTYPE_UBYTE4, D3DDECLUSAGE_BLENDINDICES, 0), END}},
    {"crossuv_d3dcolor_normal0", D3DFVF_XYZ, {P3, CUV(D3DDECLTYPE_D3DCOLOR, D3DDECLUSAGE_NORMAL, 0), END}},
    {"crossuv_float4_normal0", D3DFVF_XYZ, {P3, CUV(D3DDECLTYPE_FLOAT4, D3DDECLUSAGE_NORMAL, 0), END}},
    {"crossuv_short4_normal0", D3DFVF_XYZ, {P3, CUV(D3DDECLTYPE_SHORT4, D3DDECLUSAGE_NORMAL, 0), END}},
    {"crossuv_ubyte4_normal0", D3DFVF_XYZ, {P3, CUV(D3DDECLTYPE_UBYTE4, D3DDECLUSAGE_NORMAL, 0), END}},
    {"crossuv_float3_normal1", D3DFVF_XYZ, {P3, CUV(D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_NORMAL, 1), END}},
    {"crossuv_float3_tangent0", D3DFVF_XYZ, {P3, CUV(D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_TANGENT, 0), END}},
    {"color2_tex0", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_D3DCOLOR, D3DDECLUSAGE_COLOR, 2),
        E(0, 16, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 0), END}},
    {"fog0_tangent0", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_FLOAT1, D3DDECLUSAGE_FOG, 0),
        E(0, 16, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_TANGENT, 0), END}},
    {"tex0_color2", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 0),
        E(0, 20, D3DDECLTYPE_D3DCOLOR, D3DDECLUSAGE_COLOR, 2), END}},
    {"tex0_fog0", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_FLOAT2, D3DDECLUSAGE_TEXCOORD, 0),
        E(0, 20, D3DDECLTYPE_FLOAT1, D3DDECLUSAGE_FOG, 0), END}},
    {"three_outside", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_FLOAT1, D3DDECLUSAGE_FOG, 0),
        E(0, 16, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_TANGENT, 0), E(0, 28, D3DDECLTYPE_D3DCOLOR, D3DDECLUSAGE_COLOR, 2),
        END}},
    {"four_outside", D3DFVF_XYZ, {P3, E(0, 12, D3DDECLTYPE_FLOAT1, D3DDECLUSAGE_FOG, 0),
        E(0, 16, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_TANGENT, 0), E(0, 28, D3DDECLTYPE_D3DCOLOR, D3DDECLUSAGE_COLOR, 2),
        E(0, 32, D3DDECLTYPE_FLOAT3, D3DDECLUSAGE_BINORMAL, 0), END}},
};

static void decl_case2(IDirect3DDevice9 *dev, const struct dcase2 *c)
{
    IDirect3DVertexDeclaration9 *d = NULL;
    D3DVERTEXELEMENT9 el[MAXD3DDECLLENGTH + 1];
    HRESULT hs = 0, hd = 0;
    DWORD fvf = 0;
    UINT n = 0;
    HRESULT hc = IDirect3DDevice9_CreateVertexDeclaration(dev, c->el, &d);
    if (d) {
        IDirect3DDevice9_SetFVF(dev, c->prior);
        hs = IDirect3DDevice9_SetVertexDeclaration(dev, d);
        IDirect3DDevice9_GetFVF(dev, &fvf);
        n = MAXD3DDECLLENGTH + 1;
        hd = IDirect3DVertexDeclaration9_GetDeclaration(d, el, &n);
    }
    printf("DECL2 %s prior=%08lx create=%08lx setdecl=%08lx getfvf=%08lx get=%08lx n=%u", c->name,
           (unsigned long)c->prior, (unsigned long)hc, (unsigned long)hs, (unsigned long)fvf, (unsigned long)hd, n);
    for (UINT k = 0; d && SUCCEEDED(hd) && k < n && k <= MAXD3DDECLLENGTH; k++)
        printf(" %u,%u,%u,%u,%u,%u", el[k].Stream, el[k].Offset, el[k].Type, el[k].Method, el[k].Usage,
               el[k].UsageIndex);
    printf("\n");
    if (d) IDirect3DVertexDeclaration9_Release(d);
}

/* FV-5: a null array and a null ppDecl, each in a child process (argv: child <case>), so that a crash is reported */
static void child_case(const char *what)
{
    char path[MAX_PATH], cmd[MAX_PATH + 64];
    STARTUPINFOA si;
    PROCESS_INFORMATION pi;
    DWORD w, code = 0;
    GetModuleFileNameA(NULL, path, MAX_PATH);
    snprintf(cmd, sizeof(cmd), "\"%s\" child %s", path, what);
    memset(&si, 0, sizeof(si));
    si.cb = sizeof(si);
    si.dwFlags = STARTF_USESTDHANDLES;
    si.hStdInput = GetStdHandle(STD_INPUT_HANDLE);
    si.hStdOutput = GetStdHandle(STD_OUTPUT_HANDLE);
    si.hStdError = GetStdHandle(STD_ERROR_HANDLE);
    SetHandleInformation(si.hStdOutput, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
    SetHandleInformation(si.hStdError, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
    fflush(stdout);
    if (!CreateProcessA(NULL, cmd, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi)) {
        printf("CHILD %s spawn-error=%lu\n", what, (unsigned long)GetLastError());
        return;
    }
    w = WaitForSingleObject(pi.hProcess, 30000);
    if (w == WAIT_TIMEOUT) {
        TerminateProcess(pi.hProcess, 1);
        printf("CHILD %s hung (killed after 30 s)\n", what);
    } else {
        GetExitCodeProcess(pi.hProcess, &code);
        printf("CHILD %s exit=%08lx\n", what, (unsigned long)code);
    }
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
}

static IDirect3DDevice9 *make_device(IDirect3D9 **d3d, HRESULT *hr)
{
    HWND w = CreateWindowA("static", "declprobe", WS_OVERLAPPEDWINDOW, 0, 0, 64, 64, 0, 0, 0, 0);
    IDirect3DDevice9 *dev = NULL;
    D3DPRESENT_PARAMETERS pp = {0};
    *d3d = Direct3DCreate9(D3D_SDK_VERSION);
    *hr = E_FAIL;
    if (!*d3d) return NULL;
    pp.Windowed = TRUE; pp.SwapEffect = D3DSWAPEFFECT_DISCARD; pp.BackBufferWidth = 64;
    pp.BackBufferHeight = 64; pp.BackBufferFormat = D3DFMT_A8R8G8B8; pp.hDeviceWindow = w;
    *hr = IDirect3D9_CreateDevice(*d3d, 0, D3DDEVTYPE_HAL, w, D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, &dev);
    return dev;
}

static int child_main(const char *what)
{
    IDirect3D9 *d3d = NULL;
    HRESULT hr;
    IDirect3DDevice9 *dev = make_device(&d3d, &hr);
    if (!dev) {
        printf("CHILD %s device=%08lx\n", what, (unsigned long)hr);
        return 2;
    }
    if (!strcmp(what, "null_array")) {
        IDirect3DVertexDeclaration9 *d = (IDirect3DVertexDeclaration9 *)(INT_PTR)1;
        hr = IDirect3DDevice9_CreateVertexDeclaration(dev, NULL, &d);
        printf("CHILD null_array create=%08lx out=%s\n", (unsigned long)hr,
               d == (IDirect3DVertexDeclaration9 *)(INT_PTR)1 ? "unchanged" : d ? "declaration" : "null");
    } else if (!strcmp(what, "null_out")) {
        static const D3DVERTEXELEMENT9 el[] = {P3, END};
        hr = IDirect3DDevice9_CreateVertexDeclaration(dev, el, NULL);
        printf("CHILD null_out create=%08lx\n", (unsigned long)hr);
    }
    fflush(stdout);
    IDirect3DDevice9_Release(dev);
    IDirect3D9_Release(d3d);
    return 0;
}

static void decl_case(IDirect3DDevice9 *dev, const char *name, const D3DVERTEXELEMENT9 *el)
{
    IDirect3DVertexDeclaration9 *d = NULL;
    HRESULT hs = 0;
    DWORD fvf = 0;
    UINT n = 0;
    HRESULT hc = IDirect3DDevice9_CreateVertexDeclaration(dev, el, &d);
    if (d) {
        IDirect3DDevice9_SetFVF(dev, D3DFVF_XYZ);
        hs = IDirect3DDevice9_SetVertexDeclaration(dev, d);
        IDirect3DDevice9_GetFVF(dev, &fvf);
        IDirect3DVertexDeclaration9_GetDeclaration(d, NULL, &n);
        IDirect3DVertexDeclaration9_Release(d);
    }
    printf("DECL %s create=%08lx setdecl=%08lx getfvf=%08lx n=%u\n", name, (unsigned long)hc, (unsigned long)hs,
           (unsigned long)fvf, n);
}

static void fvf_case(IDirect3DDevice9 *dev, DWORD f)
{
    IDirect3DVertexDeclaration9 *decl = NULL;
    D3DVERTEXELEMENT9 el[MAXD3DDECLLENGTH + 1];
    UINT n = 0;
    HRESULT hs, hr, hd = 0;
    DWORD back = 0;
    IDirect3DDevice9_SetVertexDeclaration(dev, NULL);
    hs = IDirect3DDevice9_SetFVF(dev, f);
    IDirect3DDevice9_GetFVF(dev, &back);
    hr = IDirect3DDevice9_GetVertexDeclaration(dev, &decl);
    if (decl) {
        n = MAXD3DDECLLENGTH + 1;
        hd = IDirect3DVertexDeclaration9_GetDeclaration(decl, el, &n);
    }
    printf("FVF %08lx set=%08lx getfvf=%08lx decl=%08lx,%p get=%08lx n=%u", (unsigned long)f,
           (unsigned long)hs, (unsigned long)back, (unsigned long)hr, (void *)decl, (unsigned long)hd, n);
    for (UINT k = 0; decl && SUCCEEDED(hd) && k < n && k <= MAXD3DDECLLENGTH; k++)
        printf(" %u,%u,%u,%u,%u,%u", el[k].Stream, el[k].Offset, el[k].Type, el[k].Method, el[k].Usage,
               el[k].UsageIndex);
    printf("\n");
    if (decl) IDirect3DVertexDeclaration9_Release(decl);
}

int main(int argc, char **argv)
{
    static const DWORD fvfs[] = {0x4000, 0x4000 | D3DFVF_DIFFUSE, D3DFVF_DIFFUSE, D3DFVF_NORMAL | D3DFVF_TEX1,
                                 0x4004, 0x400e, D3DFVF_XYZ | 0x0001, D3DFVF_XYZ | 0x2000, D3DFVF_XYZ | 0x0900,
                                 D3DFVF_XYZ | D3DFVF_TEX1 | D3DFVF_TEXCOORDSIZE3(1),
                                 0x4002 | D3DFVF_LASTBETA_UBYTE4, D3DFVF_XYZB2 | D3DFVF_LASTBETA_D3DCOLOR,
                                 D3DFVF_XYZB1 | D3DFVF_LASTBETA_UBYTE4 | D3DFVF_LASTBETA_D3DCOLOR,
                                 D3DFVF_XYZB2 | D3DFVF_LASTBETA_UBYTE4 | D3DFVF_LASTBETA_D3DCOLOR,
                                 D3DFVF_XYZB4 | D3DFVF_LASTBETA_UBYTE4 | D3DFVF_LASTBETA_D3DCOLOR,
                                 D3DFVF_XYZB5 | D3DFVF_LASTBETA_UBYTE4 | D3DFVF_LASTBETA_D3DCOLOR,
                                 /* round 4 */
                                 D3DFVF_XYZ | D3DFVF_NORMAL | D3DFVF_PSIZE,
                                 D3DFVF_XYZB3 | D3DFVF_LASTBETA_UBYTE4 | D3DFVF_LASTBETA_D3DCOLOR, 0x4004 | D3DFVF_NORMAL,
                                 0x400e | D3DFVF_TEX1, D3DFVF_XYZB2 | 0x2000,
                                 D3DFVF_XYZ | 0x2000 | D3DFVF_NORMAL | D3DFVF_PSIZE | D3DFVF_DIFFUSE | D3DFVF_SPECULAR |
                                     D3DFVF_TEX1, 0x4002 | 0x2000};
    static D3DVERTEXELEMENT9 many[67];
    IDirect3D9 *d3d = NULL;
    IDirect3DDevice9 *dev;
    HRESULT hr;
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc == 3 && !strcmp(argv[1], "child")) return child_main(argv[2]);
    printf("# declprobe\n");
    dev = make_device(&d3d, &hr);
    if (!d3d) {
        printf("declprobe no-d3d9\n");
        return 0;
    }
    printf("DEVICE create=%08lx\n", (unsigned long)hr);
    if (dev) {
        {
            IDirect3DVertexDeclaration9 *decl = NULL;
            DWORD back = 0xdeadbeef;
            UINT n = 0;
            HRESULT hg = IDirect3DDevice9_GetFVF(dev, &back), hv = IDirect3DDevice9_GetVertexDeclaration(dev, &decl);
            if (decl) IDirect3DVertexDeclaration9_GetDeclaration(decl, NULL, &n);
            printf("NEWDEV getfvf=%08lx,%08lx decl=%08lx,%s n=%u\n", (unsigned long)hg, (unsigned long)back,
                   (unsigned long)hv, decl ? "declaration" : "null", n);
            if (decl) IDirect3DVertexDeclaration9_Release(decl);
        }
        {
            DWORD ps = 0xdeadbeef, pmin = 0xdeadbeef, pmax = 0xdeadbeef;
            D3DCAPS9 dc;
            float mps = 0;
            memset(&dc, 0, sizeof(dc));
            HRESULT h1 = IDirect3DDevice9_GetRenderState(dev, D3DRS_POINTSIZE, &ps);
            HRESULT h2 = IDirect3DDevice9_GetRenderState(dev, D3DRS_POINTSIZE_MIN, &pmin);
            HRESULT h3 = IDirect3DDevice9_GetRenderState(dev, D3DRS_POINTSIZE_MAX, &pmax);
            HRESULT h4 = IDirect3DDevice9_GetDeviceCaps(dev, &dc);
            mps = dc.MaxPointSize;
            DWORD mb;
            memcpy(&mb, &mps, sizeof(mb));
            printf("RSDEF pointsize=%08lx,%08lx min=%08lx,%08lx max=%08lx,%08lx caps=%08lx MaxPointSize=%08lx\n",
                   (unsigned long)h1, (unsigned long)ps, (unsigned long)h2, (unsigned long)pmin, (unsigned long)h3,
                   (unsigned long)pmax, (unsigned long)h4, (unsigned long)mb);
        }
        for (unsigned i = 0; i < sizeof(fvfs) / sizeof(fvfs[0]); i++) fvf_case(dev, fvfs[i]);
        {
            IDirect3DVertexDeclaration9 *decl = NULL;
            DWORD back = 0;
            UINT n = 0;
            IDirect3DDevice9_SetFVF(dev, D3DFVF_XYZ | D3DFVF_DIFFUSE);
            hr = IDirect3DDevice9_SetFVF(dev, 0);
            IDirect3DDevice9_GetFVF(dev, &back);
            IDirect3DDevice9_GetVertexDeclaration(dev, &decl);
            if (decl) IDirect3DVertexDeclaration9_GetDeclaration(decl, NULL, &n);
            printf("FVF0 after %08lx: set=%08lx getfvf=%08lx decl=%p n=%u\n",
                   (unsigned long)(D3DFVF_XYZ | D3DFVF_DIFFUSE), (unsigned long)hr, (unsigned long)back,
                   (void *)decl, n);
            if (decl) IDirect3DVertexDeclaration9_Release(decl);
        }
        {
            IDirect3DVertexDeclaration9 *decl = NULL;
            DWORD back = 0xdeadbeef;
            HRESULT hn;
            UINT n = 0;
            IDirect3DDevice9_SetFVF(dev, D3DFVF_XYZ);
            hn = IDirect3DDevice9_SetVertexDeclaration(dev, NULL);
            IDirect3DDevice9_GetFVF(dev, &back);
            IDirect3DDevice9_GetVertexDeclaration(dev, &decl);
            if (decl) IDirect3DVertexDeclaration9_GetDeclaration(decl, NULL, &n);
            printf("DECLNULL after 00000002: setdecl=%08lx getfvf=%08lx decl=%s n=%u\n", (unsigned long)hn,
                   (unsigned long)back, decl ? "declaration" : "null", n);
            if (decl) IDirect3DVertexDeclaration9_Release(decl);
        }
        for (unsigned i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) decl_case(dev, cases[i].name, cases[i].el);
        for (unsigned i = 0; i < sizeof(cases2) / sizeof(cases2[0]); i++) decl_case2(dev, &cases2[i]);
        for (int k = 0; k < 66; k++) {
            D3DVERTEXELEMENT9 e = E(0, (WORD)(4 * k), D3DDECLTYPE_FLOAT1, (BYTE)(k / 16), (BYTE)(k % 16));
            many[k] = e;
        }
        {
            D3DVERTEXELEMENT9 end = END;
            many[64] = end;
            decl_case(dev, "elements64", many);
            many[64].Stream = 0; many[64].Offset = 256; many[64].Type = D3DDECLTYPE_FLOAT1;
            many[64].Method = 0; many[64].Usage = D3DDECLUSAGE_PSIZE; many[64].UsageIndex = 0;
            many[65] = end;
            decl_case(dev, "elements65", many);
            many[65].Stream = 0; many[65].Offset = 260; many[65].Type = D3DDECLTYPE_FLOAT1;
            many[65].Method = 0; many[65].Usage = D3DDECLUSAGE_PSIZE; many[65].UsageIndex = 1;
            many[66] = end;
            many[0].Offset = 2;
            decl_case(dev, "offset2_then_no_end_within_65", many);
            many[0].Offset = 0;
        }
        {
            /* FV-3a: SetFVF(0) while a state block records, then Apply after another FVF */
            IDirect3DStateBlock9 *sb = NULL;
            DWORD back = 0;
            HRESULT hb, he, ha = 0;
            IDirect3DDevice9_SetFVF(dev, D3DFVF_XYZ | D3DFVF_DIFFUSE);
            hb = IDirect3DDevice9_BeginStateBlock(dev);
            hr = IDirect3DDevice9_SetFVF(dev, 0);
            he = IDirect3DDevice9_EndStateBlock(dev, &sb);
            IDirect3DDevice9_SetFVF(dev, D3DFVF_XYZ);
            if (sb) ha = IDirect3DStateBlock9_Apply(sb);
            IDirect3DDevice9_GetFVF(dev, &back);
            printf("FVF0 recording after %08lx: begin=%08lx set=%08lx end=%08lx apply=%08lx getfvf=%08lx (set %08lx "
                   "before apply)\n", (unsigned long)(D3DFVF_XYZ | D3DFVF_DIFFUSE), (unsigned long)hb,
                   (unsigned long)hr, (unsigned long)he, (unsigned long)ha, (unsigned long)back,
                   (unsigned long)D3DFVF_XYZ);
            {
                IDirect3DVertexDeclaration9 *decl = NULL;
                UINT n = 0;
                IDirect3DDevice9_GetVertexDeclaration(dev, &decl);
                if (decl) IDirect3DVertexDeclaration9_GetDeclaration(decl, NULL, &n);
                printf("FVF0 recording decl=%s n=%u\n", decl ? "declaration" : "null", n);
                if (decl) IDirect3DVertexDeclaration9_Release(decl);
            }
            if (sb) IDirect3DStateBlock9_Release(sb);
        }
        IDirect3DDevice9_Release(dev);
    }
    IDirect3D9_Release(d3d);
    child_case("null_array");
    child_case("null_out");
    printf("# declprobe done\n");
    return 0;
}
