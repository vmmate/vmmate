/* slc-rs: Windows.Management.Deployment.PackageManager probe (x64). Activates the class through
 * RoGetActivationFactory, QIs every IPackageManagerN a cppwinrt caller requires, checks COM
 * identity, calls IPackageManager6::ProvisionPackageForAllUsersAsync (slot 6) and expects an
 * honest failure (no NULL interface, no crash). Prints PMPROBE PASS / FAIL. */
#include <windows.h>
#include <stdio.h>
#include <roapi.h>
#include <winstring.h>

static const GUID iids[] = {
    {0x9a7d4b65, 0x5e8f, 0x4fc7, {0xa2, 0xe5, 0x7f, 0x69, 0x25, 0xcb, 0x8b, 0x53}},
    {0xf7aad08d, 0x0840, 0x46f2, {0xb5, 0xd8, 0xca, 0xd4, 0x76, 0x93, 0xa0, 0x95}},
    {0xdaad9948, 0x36f1, 0x41a7, {0x91, 0x88, 0xbc, 0x26, 0x3e, 0x0d, 0xcb, 0x72}},
    {0x711f3117, 0x1afd, 0x4313, {0x97, 0x8c, 0x9b, 0xb6, 0xe1, 0xb8, 0x64, 0xa7}},
    {0x0847e909, 0x53cd, 0x4e4f, {0x83, 0x2e, 0x57, 0xd1, 0x80, 0xf6, 0xe4, 0x47}},
    {0xb8575330, 0x1298, 0x4ee2, {0x80, 0xee, 0x7f, 0x65, 0x9c, 0x5d, 0x27, 0x82}},
    {0x1aa79035, 0xcc71, 0x4b2e, {0x80, 0xa6, 0xc7, 0x04, 0x1d, 0x85, 0x79, 0xa7}},
    {0xa7d7d07e, 0x2e66, 0x4093, {0xae, 0xd5, 0xe0, 0x93, 0xed, 0x87, 0xb3, 0xbb}},
};
static const GUID iid_unk = {0, 0, 0, {0xc0, 0, 0, 0, 0, 0, 0, 0x46}};
static const GUID iid_af = {0x35, 0, 0, {0xc0, 0, 0, 0, 0, 0, 0, 0x46}};
typedef HRESULT (WINAPI *qi_t)(void *, const GUID *, void **);
typedef ULONG (WINAPI *rel_t)(void *);
typedef HRESULT (WINAPI *name_t)(void *, HSTRING *);
typedef HRESULT (WINAPI *act_t)(void *, void **);
typedef HRESULT (WINAPI *prov_t)(void *, HSTRING, void **);
#define VT(p, i) ((*(void ***)(p))[i])

int main(void)
{
    static const WCHAR cls[] = L"Windows.Management.Deployment.PackageManager";
    HSTRING h = NULL, n = NULL, fam = NULL;
    void *f = NULL, *pm = NULL, *u1 = NULL, *u2 = NULL, *op = (void *)1;
    int fails = 0, i;
    HRESULT hr;

    RoInitialize(RO_INIT_MULTITHREADED);
    WindowsCreateString(cls, (UINT32)wcslen(cls), &h);
    hr = RoGetActivationFactory(h, &iid_af, &f);
    printf("factory %08lx\n", hr);
    if (FAILED(hr)) { printf("PMPROBE FAIL factory\n"); return 1; }
    hr = ((act_t)VT(f, 6))(f, &pm);
    printf("activate %08lx\n", hr);
    if (FAILED(hr) || !pm) { printf("PMPROBE FAIL activate\n"); return 1; }
    if (SUCCEEDED(((name_t)VT(pm, 4))(pm, &n)))
        printf("class %ls\n", WindowsGetStringRawBuffer(n, NULL));
    ((qi_t)VT(pm, 0))(pm, &iid_unk, &u1);
    for (i = 0; i < 8; i++)
    {
        void *p = NULL;
        hr = ((qi_t)VT(pm, 0))(pm, &iids[i], &p);
        printf("QI %08lx -> %08lx %s\n", iids[i].Data1, hr, p ? "ptr" : "NULL");
        if (FAILED(hr) || !p) { fails++; continue; }
        ((qi_t)VT(p, 0))(p, &iid_unk, &u2);
        if (u2 != u1) { printf("identity differs\n"); fails++; }
        ((rel_t)VT(u2, 2))(u2);
        if (i == 0)
        {
            void *it = (void *)1;
            hr = ((act_t)VT(p, 6 + 5))(p, &it); /* IPackageManager::FindPackages */
            printf("FindPackages -> %08lx it %p\n", hr, it);
            if (SUCCEEDED(hr) || it) fails++;
        }
        if (i == 4)
        {
            WindowsCreateString(L"Probe.Family_0000000000000", 26, &fam);
            op = (void *)1; /* the stub must clear the [out, retval] pointer */
            hr = ((prov_t)VT(p, 6))(p, fam, &op);
            printf("ProvisionPackageForAllUsersAsync -> %08lx op %p\n", hr, op);
            if (SUCCEEDED(hr) || op) fails++;
        }
        ((rel_t)VT(p, 2))(p);
    }
    ((rel_t)VT(u1, 2))(u1);
    printf("final release %lu\n", ((rel_t)VT(pm, 2))(pm));
    printf(fails ? "PMPROBE FAIL %d\n" : "PMPROBE PASS\n", fails);
    return fails != 0;
}
