/* rtprobe DLL: records that an activation reached it and refuses the class. */
#include <windows.h>
static HRESULT refuse(void **out)
{
    HANDLE f = CreateFileW(L"C:\\rtprobe.marker", GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    if (f != INVALID_HANDLE_VALUE) CloseHandle(f);
    *out = NULL;
    return 0x80040111; /* CLASS_E_CLASSNOTAVAILABLE */
}
__declspec(dllexport) HRESULT WINAPI DllGetActivationFactory(void *id, void **factory)
{
    (void)id;
    return refuse(factory);
}
__declspec(dllexport) HRESULT WINAPI DllGetClassObject(const GUID *clsid, const GUID *iid, void **out)
{
    (void)clsid; (void)iid;
    return refuse(out);
}
__declspec(dllexport) HRESULT WINAPI DllCanUnloadNow(void) { return S_FALSE; }
BOOL WINAPI DllMain(HINSTANCE h, DWORD r, void *p) { (void)h; (void)r; (void)p; return TRUE; }
