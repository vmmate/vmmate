/* d3d12caps: dump what a D3D12 implementation answers, as JSON on stdout (B3 M0 probe,
 * docs/designs/b3-dx12-ue5.md section 6.1): the DXGI adapter descriptions and
 * QueryVideoMemoryInfo, then on a D3D12 device every CheckFeatureSupport feature 0-70 (raw
 * 32-bit words and the HRESULT, plus decoded fields for the caps engines gate on) and
 * FORMAT_INFO PlaneCount for every DXGI_FORMAT 0-191. The same exe runs on Windows (the
 * oracle), under vmmate (VMMATE_D3D12_CAPS=current|next) and under CrossOver / Wine, so the
 * answers diff per field.
 *
 * Build (llvm-mingw, engine/install-llvm-mingw.sh):
 *   x86_64-w64-mingw32-clang -O2 -o d3d12caps.exe tests/engine/d3d12caps.c -ld3d12 -ldxgi -ldxguid
 *   (aarch64-w64-mingw32-clang for the native ARM64 build)
 * Run: d3d12caps.exe [out.json]  (stdout without an argument; exit 0, 1 = cannot write the
 * file, 2 = no DXGI factory, 3 = no D3D12 device). scripts/d3d12-caps.py runs it in a vmmate
 * environment and collects the file.
 */
#define COBJMACROS
#define INITGUID
#include <windows.h>
#include <stdio.h>
#include <string.h>
#include <dxgi1_6.h>
#include <d3d12.h>

/* Feature structs newer than the mingw header (sizes from the Agility SDK headers). */
static const struct { int id; const char *name; unsigned size; } features[] = {
    {0, "D3D12_OPTIONS", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS)},
    {1, "ARCHITECTURE", sizeof(D3D12_FEATURE_DATA_ARCHITECTURE)},
    {2, "FEATURE_LEVELS", 0},
    {3, "FORMAT_SUPPORT", 0},
    {4, "MULTISAMPLE_QUALITY_LEVELS", 0},
    {5, "FORMAT_INFO", 0},
    {6, "GPU_VIRTUAL_ADDRESS_SUPPORT", sizeof(D3D12_FEATURE_DATA_GPU_VIRTUAL_ADDRESS_SUPPORT)},
    {7, "SHADER_MODEL", 0},
    {8, "D3D12_OPTIONS1", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS1)},
    {10, "PROTECTED_RESOURCE_SESSION_SUPPORT", sizeof(D3D12_FEATURE_DATA_PROTECTED_RESOURCE_SESSION_SUPPORT)},
    {12, "ROOT_SIGNATURE", 0},
    {16, "ARCHITECTURE1", sizeof(D3D12_FEATURE_DATA_ARCHITECTURE1)},
    {18, "D3D12_OPTIONS2", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS2)},
    {19, "SHADER_CACHE", sizeof(D3D12_FEATURE_DATA_SHADER_CACHE)},
    {20, "COMMAND_QUEUE_PRIORITY", 0},
    {21, "D3D12_OPTIONS3", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS3)},
    {22, "EXISTING_HEAPS", sizeof(D3D12_FEATURE_DATA_EXISTING_HEAPS)},
    {23, "D3D12_OPTIONS4", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS4)},
    {24, "SERIALIZATION", sizeof(D3D12_FEATURE_DATA_SERIALIZATION)},
    {25, "CROSS_NODE", sizeof(D3D12_FEATURE_DATA_CROSS_NODE)},
    {27, "D3D12_OPTIONS5", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS5)},
    {28, "DISPLAYABLE", 8},
    {30, "D3D12_OPTIONS6", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS6)},
    {31, "QUERY_META_COMMAND", 0},
    {32, "D3D12_OPTIONS7", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS7)},
    {36, "D3D12_OPTIONS8", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS8)},
    {37, "D3D12_OPTIONS9", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS9)},
    {39, "D3D12_OPTIONS10", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS10)},
    {40, "D3D12_OPTIONS11", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS11)},
    {41, "D3D12_OPTIONS12", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS12)},
    {42, "D3D12_OPTIONS13", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS13)},
    {43, "D3D12_OPTIONS14", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS14)},
    {44, "D3D12_OPTIONS15", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS15)},
    {45, "D3D12_OPTIONS16", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS16)},
    {46, "D3D12_OPTIONS17", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS17)},
    {47, "D3D12_OPTIONS18", sizeof(D3D12_FEATURE_DATA_D3D12_OPTIONS18)},
    /* OPTIONS19: 10 x 4-byte fields (BOOL x6, UINT x3 heap sizes, BOOL) = 40 bytes */
    {48, "D3D12_OPTIONS19", 40},
    /* OPTIONS20: BOOL ComputeOnlyWriteWatchSupported, D3D12_RECREATE_AT_TIER = 8 */
    {49, "D3D12_OPTIONS20", 8},
    /* PREDICATION 50, HARDWARE_COPY 51: one BOOL */
    {50, "PREDICATION", 4},
    {51, "HARDWARE_COPY", 4},
    /* OPTIONS21: WorkGraphsTier, ExecuteIndirectTier, BOOL x2 = 16 */
    {53, "D3D12_OPTIONS21", 16},
    {54, "TIGHT_ALIGNMENT", 4},
    {65, "D3D12_OPTIONS22", 16},
};

static void words(const void *p, unsigned size)
{
    const unsigned char *b = p;
    printf("[");
    for (unsigned i = 0; i + 4 <= size; i += 4) {
        unsigned w;
        memcpy(&w, b + i, 4);
        printf("%s%u", i ? ", " : "", w);
    }
    printf("]");
}

static void wstr(const WCHAR *w)
{
    putchar('"');
    for (; *w; w++) {
        if (*w == '"' || *w == '\\') printf("\\%c", (char)*w);
        else if (*w >= 32 && *w < 127) putchar((char)*w);
        else printf("\\u%04x", *w);
    }
    putchar('"');
}

int main(int argc, char **argv)
{
    IDXGIFactory1 *f = NULL;
    IDXGIAdapter1 *a = NULL;
    ID3D12Device *d = NULL;
    if (argc > 1 && !freopen(argv[1], "w", stdout))
        return 1;
    HRESULT hr = CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&f);
    printf("{\n \"tool\": \"d3d12caps 1\",\n \"caps_mode\": \"%s\",\n",
           getenv("VMMATE_D3D12_CAPS") ? getenv("VMMATE_D3D12_CAPS") : "");
    if (FAILED(hr)) {
        printf(" \"error\": \"CreateDXGIFactory1 0x%08lx\"\n}\n", hr);
        return 2;
    }
    printf(" \"adapters\": [");
    for (UINT i = 0; IDXGIFactory1_EnumAdapters1(f, i, &a) == S_OK; i++) {
        DXGI_ADAPTER_DESC1 ad;
        IDXGIAdapter3 *a3 = NULL;
        IDXGIAdapter1_GetDesc1(a, &ad);
        printf("%s\n  {\"index\": %u, \"description\": ", i ? "," : "", i);
        wstr(ad.Description);
        printf(", \"vendor\": %u, \"device\": %u, \"dedicated_video\": %llu, \"dedicated_system\": %llu, "
               "\"shared_system\": %llu, \"flags\": %u",
               ad.VendorId, ad.DeviceId, (unsigned long long)ad.DedicatedVideoMemory,
               (unsigned long long)ad.DedicatedSystemMemory, (unsigned long long)ad.SharedSystemMemory, ad.Flags);
        if (SUCCEEDED(IDXGIAdapter1_QueryInterface(a, &IID_IDXGIAdapter3, (void **)&a3))) {
            for (int g = 0; g < 2; g++) {
                DXGI_QUERY_VIDEO_MEMORY_INFO m = {0};
                HRESULT q = IDXGIAdapter3_QueryVideoMemoryInfo(a3, 0, g, &m);
                printf(", \"%s\": {\"hr\": %ld, \"budget\": %llu, \"usage\": %llu, \"available\": %llu}",
                       g ? "nonlocal" : "local", q, m.Budget, m.CurrentUsage, m.AvailableForReservation);
            }
            IDXGIAdapter3_Release(a3);
        }
        printf("}");
        if (i == 0 && !d) {
            hr = D3D12CreateDevice((IUnknown *)a, D3D_FEATURE_LEVEL_11_0, &IID_ID3D12Device, (void **)&d);
            if (FAILED(hr)) printf(",\n  {\"d3d12_create_device\": %ld}", hr);
        }
        IDXGIAdapter1_Release(a);
    }
    printf("\n ]");
    if (!d) {
        printf(",\n \"error\": \"no D3D12 device\"\n}\n");
        return 3;
    }
    printf(",\n \"features\": [");
    int first = 1;
    for (unsigned k = 0; k < sizeof(features) / sizeof(features[0]); k++) {
        unsigned char buf[256] = {0};
        unsigned size = features[k].size;
        int id = features[k].id;
        if (id == 2) { /* FEATURE_LEVELS: every level */
            static const D3D_FEATURE_LEVEL lv[] = {D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_12_0, D3D_FEATURE_LEVEL_12_1, (D3D_FEATURE_LEVEL)0xc200};
            D3D12_FEATURE_DATA_FEATURE_LEVELS *l = (void *)buf;
            l->NumFeatureLevels = 5;
            l->pFeatureLevelsRequested = lv;
            size = sizeof(*l);
        } else if (id == 7) { /* SHADER_MODEL: ask for 6.9 */
            ((D3D12_FEATURE_DATA_SHADER_MODEL *)buf)->HighestShaderModel = (D3D_SHADER_MODEL)0x69;
            size = sizeof(D3D12_FEATURE_DATA_SHADER_MODEL);
        } else if (id == 12) {
            ((D3D12_FEATURE_DATA_ROOT_SIGNATURE *)buf)->HighestVersion = (D3D_ROOT_SIGNATURE_VERSION)3;
            size = sizeof(D3D12_FEATURE_DATA_ROOT_SIGNATURE);
        } else if (id == 20) {
            D3D12_FEATURE_DATA_COMMAND_QUEUE_PRIORITY *q = (void *)buf;
            q->CommandListType = D3D12_COMMAND_LIST_TYPE_DIRECT;
            q->Priority = D3D12_COMMAND_QUEUE_PRIORITY_HIGH;
            size = sizeof(*q);
        } else if (size == 0) {
            continue; /* per-format queries below; meta commands skipped */
        }
        HRESULT r = ID3D12Device_CheckFeatureSupport(d, (D3D12_FEATURE)id, buf, size);
        printf("%s\n  {\"id\": %d, \"name\": \"%s\", \"size\": %u, \"hr\": %ld, \"words\": ",
               first ? "" : ",", id, features[k].name, size, r);
        first = 0;
        if (id == 2) /* skip the pointer */
            printf("[%u]", ((D3D12_FEATURE_DATA_FEATURE_LEVELS *)buf)->MaxSupportedFeatureLevel);
        else
            words(buf, size);
        printf("}");
    }
    printf("\n ],\n \"decoded\": {");
    {
        D3D12_FEATURE_DATA_SHADER_MODEL sm = {(D3D_SHADER_MODEL)0x69};
        D3D12_FEATURE_DATA_D3D12_OPTIONS o = {0};
        D3D12_FEATURE_DATA_D3D12_OPTIONS1 o1 = {0};
        D3D12_FEATURE_DATA_D3D12_OPTIONS9 o9 = {0};
        HRESULT h0 = ID3D12Device_CheckFeatureSupport(d, D3D12_FEATURE_SHADER_MODEL, &sm, sizeof(sm));
        ID3D12Device_CheckFeatureSupport(d, D3D12_FEATURE_D3D12_OPTIONS, &o, sizeof(o));
        ID3D12Device_CheckFeatureSupport(d, D3D12_FEATURE_D3D12_OPTIONS1, &o1, sizeof(o1));
        ID3D12Device_CheckFeatureSupport(d, D3D12_FEATURE_D3D12_OPTIONS9, &o9, sizeof(o9));
        printf("\"shader_model\": \"%d.%d\", \"shader_model_hr\": %ld, \"resource_binding_tier\": %d, "
               "\"resource_heap_tier\": %d, \"wave_ops\": %d, \"wave_lanes\": [%u, %u], "
               "\"int64_shader_ops\": %d, \"atomic64_typed\": %d",
               sm.HighestShaderModel >> 4, sm.HighestShaderModel & 15, h0, o.ResourceBindingTier,
               o.ResourceHeapTier, o1.WaveOps, o1.WaveLaneCountMin, o1.WaveLaneCountMax,
               o1.Int64ShaderOps, o9.AtomicInt64OnTypedResourceSupported);
    }
    printf("},\n \"format_planes\": {");
    first = 1;
    for (unsigned fmt = 0; fmt <= 191; fmt++) {
        D3D12_FEATURE_DATA_FORMAT_INFO fi = {(DXGI_FORMAT)fmt, 0};
        HRESULT r = ID3D12Device_CheckFeatureSupport(d, D3D12_FEATURE_FORMAT_INFO, &fi, sizeof(fi));
        if (FAILED(r) && fmt != 0) continue;
        printf("%s\"%u\": %d", first ? "" : ", ", fmt, FAILED(r) ? -1 : fi.PlaneCount);
        first = 0;
    }
    printf("}\n}\n");
    ID3D12Device_Release(d);
    IDXGIFactory1_Release(f);
    return 0;
}
