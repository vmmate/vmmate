/* slc-rs: sppc.dll SL* probe (x64 and i386). Uses a synthetic licence pair (no Microsoft content) and a
 * made-up key; checks the honest semantics: install/query/uninstall work, the SKU is UNLICENSED, no
 * right is granted, no policy. Prints SLPROBE PASS / FAIL. */
#include <windows.h>
#include <stdio.h>
#include <string.h>

typedef GUID SLID;
typedef HRESULT (WINAPI *open_t)(void **);
typedef HRESULT (WINAPI *close_t)(void *);
typedef HRESULT (WINAPI *install_t)(void *, UINT, const BYTE *, SLID *);
typedef HRESULT (WINAPI *uninstall_t)(void *, const SLID *);
typedef HRESULT (WINAPI *pop_t)(void *, const WCHAR *, const WCHAR *, UINT, BYTE *, SLID *);
typedef HRESULT (WINAPI *list_t)(void *, int, const SLID *, int, UINT *, SLID **);
typedef HRESULT (WINAPI *info_t)(void *, const SLID *, const WCHAR *, DWORD *, UINT *, BYTE **);
typedef struct { SLID sku; DWORD status, grace, total; HRESULT hr; UINT64 exp; } STATUS;
typedef HRESULT (WINAPI *status_t)(void *, const SLID *, const SLID *, const WCHAR *, UINT *, STATUS **);
typedef HRESULT (WINAPI *consume_t)(void *, const SLID *, const SLID *, const WCHAR *, void *);
typedef HRESULT (WINAPI *pol_t)(void *, const WCHAR *, DWORD *);
typedef HRESULT (WINAPI *load_t)(const SLID *, const SLID *, DWORD, void **);
typedef HRESULT (WINAPI *apol_t)(void *, const WCHAR *, DWORD *, UINT *, BYTE **);
typedef HRESULT (WINAPI *unload_t)(void *, DWORD);
typedef HRESULT (WINAPI *auth_t)(void *, UINT, const BYTE *);
typedef HRESULT (WINAPI *svc_t)(void *, const WCHAR *, DWORD *, UINT *, BYTE **);

static const char lic[] =
    "<?xml version=\"1.0\" encoding=\"utf-8\"?><rg:licenseGroup xmlns:rg=\"urn:mpeg:mpeg21:2003:01-REL-R-NS\">"
    "<r:license xmlns:r=\"urn:mpeg:mpeg21:2003:01-REL-R-NS\" licenseId=\"{11111111-2222-3333-4444-555555555555}\">"
    "<tm:infoStr name=\"licenseType\">msft:sl/EUL/GENERIC/PUBLIC</tm:infoStr>"
    "<tm:infoStr name=\"productSkuId\">{aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee}</tm:infoStr>"
    "<tm:infoStr name=\"applicationId\">{5c105c10-a989-479d-af46-f275c6370663}</tm:infoStr>"
    "</r:license></rg:licenseGroup>";
/* a made-up application id: the probe also runs in a store that holds Office's licences */
static const SLID app = {0x5c105c10, 0xa989, 0x479d, {0xaf, 0x46, 0xf2, 0x75, 0xc6, 0x37, 0x06, 0x63}};
static const SLID sku = {0xaaaaaaaa, 0xbbbb, 0xcccc, {0xdd, 0xdd, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee}};
static const SLID licid = {0x11111111, 0x2222, 0x3333, {0x44, 0x44, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55}};

static int fails;
#define CHECK(c, ...) do { if (!(c)) { fails++; printf("FAIL line %d: ", __LINE__); printf(__VA_ARGS__); printf("\n"); } } while (0)

int main(void)
{
    HMODULE m = LoadLibraryA("sppc.dll");
    void *h = NULL;
    SLID fid, kid, *ids;
    UINT n = 0, cb = 0;
    DWORD ty = 0, dw = 0;
    BYTE *buf = NULL;
    STATUS *st = NULL;
    HRESULT hr;
    char path[MAX_PATH];

    if (!m) { printf("SLPROBE FAIL load %lu\n", GetLastError()); return 2; }
    GetModuleFileNameA(GetModuleHandleA("vmmate_sppc_ec.dll") ? GetModuleHandleA("vmmate_sppc_ec.dll")
                       : GetModuleHandleA("vmmate_sppc_x86.dll"), path, sizeof(path));
    printf("rust impl: %s\n", path);
#define P(t, n) t n = (t)GetProcAddress(m, #n)
    P(open_t, SLOpen); P(close_t, SLClose); P(install_t, SLInstallLicense); P(uninstall_t, SLUninstallLicense);
    P(pop_t, SLInstallProofOfPurchase); P(uninstall_t, SLUninstallProofOfPurchase); P(list_t, SLGetSLIDList);
    P(info_t, SLGetLicenseInformation); P(info_t, SLGetPKeyInformation); P(status_t, SLGetLicensingStatusInformation);
    P(consume_t, SLConsumeRight); P(pol_t, SLGetPolicyInformationDWORD); P(apol_t, SLGetPolicyInformation);
    P(load_t, SLLoadApplicationPolicies); P(apol_t, SLGetApplicationPolicy); P(unload_t, SLUnloadApplicationPolicies);
    P(auth_t, SLSetAuthenticationData);
    P(svc_t, SLGetServiceInformation);

    CHECK(SLOpen(&h) == S_OK && h, "SLOpen");
    CHECK(SLSetAuthenticationData && SLSetAuthenticationData(h, 4, (const BYTE *)"abcd") == S_OK, "auth data");
    CHECK(SLSetAuthenticationData && SLSetAuthenticationData((void *)1, 4, (const BYTE *)"abcd") == E_INVALIDARG, "auth bad handle");
    if (SLGetServiceInformation)
    {
        hr = SLGetServiceInformation(h, L"Version", &ty, &cb, &buf);
        CHECK(hr == S_OK && ty == 1 && cb >= 8 && !wcsncmp((WCHAR *)buf, L"10.", 3), "service version %08lx", hr);
        if (hr == S_OK) LocalFree(buf);
        CHECK((hr = SLGetServiceInformation(h, L"KeyManagementServiceCurrentCount", &ty, &cb, &buf)) == (HRESULT)0xC004F012, "service kms %08lx", hr);
    }
    else CHECK(0, "no SLGetServiceInformation");
    CHECK(SLInstallLicense(h, sizeof(lic) - 1, (const BYTE *)lic, &fid) == S_OK, "install");
    CHECK((hr = SLInstallLicense(h, 5, (const BYTE *)"hello", &fid)) == (HRESULT)0xC004F01F, "bad licence %08lx", hr);
    CHECK(SLInstallLicense(h, sizeof(lic) - 1, (const BYTE *)lic, &fid) == S_OK, "reinstall");
    hr = SLGetSLIDList(h, 0, &app, 1, &n, &ids);
    CHECK(hr == S_OK && n == 1 && IsEqualGUID(&ids[0], &sku), "app->sku %08lx %u", hr, n);
    if (hr == S_OK) LocalFree(ids);
    hr = SLGetSLIDList(h, 1, &sku, 2, &n, &ids);
    CHECK(hr == S_OK && n == 1 && IsEqualGUID(&ids[0], &fid), "sku->file %08lx", hr);
    if (hr == S_OK) LocalFree(ids);
    hr = SLGetLicenseInformation(h, &licid, L"licenseType", &ty, &cb, &buf);
    CHECK(hr == S_OK && ty == REG_SZ && buf && !wcscmp((WCHAR *)buf, L"msft:sl/EUL/GENERIC/PUBLIC") && cb == 2 * 27,
          "info %08lx %lu %u", hr, ty, cb);
    if (hr == S_OK) LocalFree(buf);
    hr = SLGetLicensingStatusInformation(h, &app, NULL, NULL, &n, &st);
    CHECK(hr == S_OK && n == 1 && IsEqualGUID(&st[0].sku, &sku) && st[0].status == 0 && st[0].grace == 0,
          "status %08lx %u %lu", hr, n, n ? st[0].status : 99);
    if (hr == S_OK) LocalFree(st);
    CHECK((hr = SLConsumeRight(h, &app, NULL, NULL, NULL)) == (HRESULT)0xC004F013, "consume %08lx", hr);
    CHECK((hr = SLConsumeRight(h, &sku, NULL, NULL, NULL)) == (HRESULT)0xC004F015, "consume other %08lx", hr);
    CHECK((hr = SLGetPolicyInformationDWORD(h, L"Office-Foo", &dw)) == (HRESULT)0xC004F002, "policy %08lx", hr);
    buf = (BYTE *)1;
    CHECK((hr = SLGetPolicyInformation(h, L"Office-Foo", &ty, &cb, &buf)) == (HRESULT)0xC004F002 && !buf,
          "policy info %08lx", hr);
    {
        void *pc = (void *)1;
        CHECK((hr = SLLoadApplicationPolicies(&app, NULL, 0, &pc)) == (HRESULT)0xC004F002 && !pc, "load %08lx", hr);
        buf = (BYTE *)1;
        CHECK(SLGetApplicationPolicy(pc, L"Office-Foo", &ty, &cb, &buf) == E_INVALIDARG && !buf, "app policy");
        CHECK(SLUnloadApplicationPolicies(pc, 0) == E_INVALIDARG, "unload");
    }
    hr = SLInstallProofOfPurchase(h, L"msft:rm/algorithm/pkey/2009", L"AAAAA-BBBBB-CCCCC-DDDDD-EFGHJ", 0, NULL, &kid);
    CHECK(hr == S_OK, "pop %08lx", hr);
    hr = SLGetPKeyInformation(h, &kid, L"PartialProductKey", &ty, &cb, &buf);
    CHECK(hr == S_OK && !wcscmp((WCHAR *)buf, L"EFGHJ"), "partial %08lx", hr);
    if (hr == S_OK) LocalFree(buf);
    CHECK((hr = SLGetPKeyInformation(h, &kid, L"DigitalPID", &ty, &cb, &buf)) == (HRESULT)0xC004F012, "pid %08lx", hr);
    CHECK(SLUninstallProofOfPurchase(h, &kid) == S_OK, "uninstall pkey");
    CHECK(SLUninstallLicense(h, &fid) == S_OK, "uninstall licence");
    /* the app's SKUs (the store may hold other apps' licences, e.g. Office's) */
    CHECK((hr = SLGetSLIDList(h, 0, &app, 1, &n, &ids)) == (HRESULT)0xC004F012, "empty %08lx", hr);
    CHECK(SLClose(h) == S_OK, "close");
    CHECK(SLClose(h) == E_INVALIDARG, "close twice");
    CHECK(SLGetSLIDList((void *)0xdeadbeef, 1, NULL, 1, &n, &ids) == E_INVALIDARG, "bad handle");
    printf(fails ? "SLPROBE FAIL %d\n" : "SLPROBE PASS\n", fails);
    return fails ? 1 : 0;
}
