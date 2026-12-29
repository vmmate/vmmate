/* d3d12ords.exe: vmmate's d3d12.dll seen as a title that imports by ordinal sees it
 * (some import D3D12CreateDevice as d3d12.dll #101). For every export of
 * Windows 11's d3d12.dll (10.0.26100): GetProcAddress by ordinal must give the export of that name.
 * Then every export is called through its ordinal pointer and must give Windows' answer without
 * PIX, the SDK layers or a debug layer (failure HRESULTs, an empty PIX thread info, no DRED).
 * Run by scripts/d3d-exports-test.sh beside d3d12.dll and vmmate_d3d.dll, VMMATE_D3D12=vmmate:
 * with VMMATE_D3D11_REQUIRE_EXECUTOR=0 (S_FALSE probe) and with it unset + --no-executor (the
 * release default on plain Wine, where no GPU executor is attached, refusing probe and creation).
 * One line per check, then "RESULT PASS" or "RESULT FAIL (<n> failures)". */
#include <windows.h>
#include <stdio.h>
#include <string.h>

static const struct { WORD ord; const char *name; } table[] = {
    { 100, "SetAppCompatStringPointer" }, { 101, "D3D12CreateDevice" }, { 102, "D3D12GetDebugInterface" },
    { 103, "D3D12CoreCreateLayeredDevice" }, { 104, "D3D12CoreGetLayeredDeviceSize" },
    { 105, "D3D12CoreRegisterLayers" }, { 106, "D3D12CreateRootSignatureDeserializer" },
    { 107, "D3D12CreateVersionedRootSignatureDeserializer" }, { 108, "D3D12DeviceRemovedExtendedData" },
    { 109, "D3D12EnableExperimentalFeatures" }, { 110, "D3D12GetInterface" },
    { 111, "D3D12PIXEventsReplaceBlock" }, { 112, "D3D12PIXGetThreadInfo" },
    { 113, "D3D12PIXNotifyWakeFromFenceSignal" }, { 114, "D3D12PIXReportCounter" },
    { 115, "D3D12SerializeRootSignature" }, { 116, "D3D12SerializeVersionedRootSignature" },
    { 117, "GetBehaviorValue" },
};

static int failures;
static HMODULE d3d12;

static void check(const char *what, int ok, long long got)
{
    printf("%s %s (%#llx)\n", ok ? "ok  " : "FAIL", what, (unsigned long long)got);
    failures += !ok;
}

static FARPROC ord(WORD n)
{
    return GetProcAddress(d3d12, (LPCSTR)(ULONG_PTR)n);
}

struct pix_thread_info { void *block; UINT64 *biased_limit; UINT64 *destination; };
/* D3D12_VERSIONED_DEVICE_REMOVED_EXTENDED_DATA with its Dred_1_0 member (the union is pointer-aligned) */
struct dred { UINT version; union { struct { UINT flags; void *head; } dred_1_0; } u; };

int main(int argc, char **argv)
{
    static const GUID iid_device = { 0x189819f1, 0x1db6, 0x4b57, { 0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7 } };
    static const GUID iid_debug = { 0x344488b7, 0x6846, 0x474b, { 0xb9, 0x89, 0xf0, 0x27, 0x44, 0x82, 0x45, 0xe0 } };
    static const GUID clsid_sdk_cfg = { 0x7cda6aca, 0xa03e, 0x49c8, { 0x94, 0x58, 0x03, 0x34, 0xd2, 0x0e, 0x07, 0xce } };
    static const GUID iid_rs_deser = { 0x34ab647b, 0x3cc8, 0x46ac, { 0x84, 0x1b, 0xc0, 0x96, 0x56, 0x45, 0xc0, 0x46 } };
    void *p = (void *)0xdeadbeef;
    HRESULT hr;
    size_t i;
    int no_executor = argc > 1 && strcmp(argv[1], "--no-executor") == 0;
    setvbuf(stdout, NULL, _IONBF, 0);
    d3d12 = LoadLibraryA("d3d12.dll");
    if (!d3d12)
    {
        printf("FAIL LoadLibrary(d3d12.dll) %lu\nRESULT FAIL (1 failures)\n", GetLastError());
        return 1;
    }
    for (i = 0; i < sizeof(table) / sizeof(table[0]); i++)
    {
        FARPROC by_ord = ord(table[i].ord), by_name = GetProcAddress(d3d12, table[i].name);
        char what[96];
        sprintf(what, "#%u is %s", table[i].ord, table[i].name);
        check(what, by_ord && by_ord == by_name, (long long)(ULONG_PTR)by_ord);
    }
    if (failures)
        goto done;

    if (no_executor)
    {
        /* 101: with VMMATE_D3D11_REQUIRE_EXECUTOR unset (release default) on plain Wine (no executor),
         * both probe and create refuse */
        hr = ((HRESULT (WINAPI *)(void *, int, REFIID, void **))ord(101))(NULL, 0xb000, &iid_device, NULL);
        check("#101 D3D12CreateDevice(NULL, 11_0, NULL out, no executor) = DXGI_ERROR_UNSUPPORTED",
              hr == (HRESULT)0x887a0004, hr);
        p = (void *)0xdeadbeef;
        hr = ((HRESULT (WINAPI *)(void *, int, REFIID, void **))ord(101))(NULL, 0xb000, &iid_device, &p);
        check("#101 D3D12CreateDevice(NULL, 11_0, out, no executor) = DXGI_ERROR_UNSUPPORTED, NULL",
              hr == (HRESULT)0x887a0004 && !p, hr);
    }
    else
    {
        /* 101: a null device pointer asks only whether creation would succeed (S_FALSE, no device) */
        hr = ((HRESULT (WINAPI *)(void *, int, REFIID, void **))ord(101))(NULL, 0xb000, &iid_device, NULL);
        check("#101 D3D12CreateDevice(NULL, 11_0, NULL out) = S_FALSE", hr == S_FALSE, hr);
    }
    hr = ((HRESULT (WINAPI *)(void *, int, REFIID, void **))ord(101))(NULL, 0x9100, &iid_device, &p);
    check("#101 D3D12CreateDevice(9_1) = E_INVALIDARG", hr == E_INVALIDARG, hr);
    p = (void *)0xdeadbeef;
    hr = ((HRESULT (WINAPI *)(REFIID, void **))ord(102))(&iid_debug, &p);
    check("#102 D3D12GetDebugInterface = DXGI_ERROR_SDK_COMPONENT_MISSING, NULL", hr == (HRESULT)0x887a002d && !p, hr);
    hr = ((HRESULT (WINAPI *)(const void *, UINT, const void *, REFIID, void **))ord(103))(NULL, 0, NULL, &iid_device, &p);
    check("#103 D3D12CoreCreateLayeredDevice = E_NOTIMPL", hr == E_NOTIMPL, hr);
    {
        SIZE_T n = ((SIZE_T (WINAPI *)(const void *, UINT))ord(104))(NULL, 0);
        check("#104 D3D12CoreGetLayeredDeviceSize = 0", n == 0, (long long)n);
    }
    hr = ((HRESULT (WINAPI *)(const void *, UINT))ord(105))(NULL, 0);
    check("#105 D3D12CoreRegisterLayers = E_NOTIMPL", hr == E_NOTIMPL, hr);
    hr = ((HRESULT (WINAPI *)(const void *, SIZE_T, REFIID, void **))ord(106))(NULL, 0, &iid_rs_deser, &p);
    check("#106 D3D12CreateRootSignatureDeserializer(NULL) fails", FAILED(hr), hr);
    hr = ((HRESULT (WINAPI *)(const void *, SIZE_T, REFIID, void **))ord(107))(NULL, 0, &iid_rs_deser, &p);
    check("#107 D3D12CreateVersionedRootSignatureDeserializer(NULL) fails", FAILED(hr), hr);
    {
        const struct dred *dred = (const void *)ord(108);
        check("#108 D3D12DeviceRemovedExtendedData = version 1.0, no flags, no breadcrumbs",
              dred->version == 1 && !dred->u.dred_1_0.flags && !dred->u.dred_1_0.head, dred->version);
    }
    hr = ((HRESULT (WINAPI *)(UINT, const GUID *, void *, UINT *))ord(109))(0, NULL, NULL, NULL);
    check("#109 D3D12EnableExperimentalFeatures = E_NOINTERFACE", hr == E_NOINTERFACE, hr);
    p = (void *)0xdeadbeef;
    hr = ((HRESULT (WINAPI *)(REFCLSID, REFIID, void **))ord(110))(&clsid_sdk_cfg, &iid_device, &p);
    check("#110 D3D12GetInterface(SDKConfiguration) = E_NOINTERFACE, NULL", hr == E_NOINTERFACE && !p, hr);
    {
        struct pix_thread_info *ti = ((struct pix_thread_info *(WINAPI *)(void))ord(112))();
        UINT64 t;
        check("#112 D3D12PIXGetThreadInfo = an empty thread info", ti && !ti->block && !ti->biased_limit && !ti->destination,
              (long long)(ULONG_PTR)ti);
        t = ((UINT64 (WINAPI *)(struct pix_thread_info *, BOOLEAN))ord(111))(ti, FALSE);
        check("#111 D3D12PIXEventsReplaceBlock = 0", t == 0, (long long)t);
        check("#112 the same thread info on a second call",
              ((struct pix_thread_info *(WINAPI *)(void))ord(112))() == ti, 0);
    }
    ((void (WINAPI *)(HANDLE))ord(113))(NULL);
    check("#113 D3D12PIXNotifyWakeFromFenceSignal returns", 1, 0);
    ((void (WINAPI *)(PCWSTR, float))ord(114))(L"vmmate", 1.0f);
    check("#114 D3D12PIXReportCounter returns", 1, 0);
    hr = ((HRESULT (WINAPI *)(const void *, int, void **, void **))ord(115))(NULL, 1, &p, NULL);
    check("#115 D3D12SerializeRootSignature(NULL) = E_INVALIDARG", hr == E_INVALIDARG, hr);
    hr = ((HRESULT (WINAPI *)(const void *, void **, void **))ord(116))(NULL, &p, NULL);
    check("#116 D3D12SerializeVersionedRootSignature(NULL) = E_INVALIDARG", hr == E_INVALIDARG, hr);
#ifdef _WIN64
    /* undocumented signatures: stubs, called with none (the x64 caller cleans the stack) */
    hr = ((HRESULT (WINAPI *)(void))ord(100))();
    check("#100 SetAppCompatStringPointer = E_NOTIMPL", hr == E_NOTIMPL, hr);
    hr = ((HRESULT (WINAPI *)(void))ord(117))();
    check("#117 GetBehaviorValue = E_NOTIMPL", hr == E_NOTIMPL, hr);
#endif
done:
    printf("RESULT %s (%d failures)\n", failures ? "FAIL" : "PASS", failures);
    return failures != 0;
}
