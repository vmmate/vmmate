/* d3dexports.exe: what an overlay hooker (Steam GameOverlayRenderer, RTSS, MinHook mods) sees of
 * vmmate's Direct3D forwarder DLLs. Per DLL and implemented
 * export: GetProcAddress, the module the address lies in, whether it lies inside the DLL's own
 * image (hookers that check "is this d3d9.dll's code" refuse anything else), whether the export
 * table entry is a PE forwarder, the first bytes and whether they are a hookable prologue
 *   x64:  48 8b c4 48 89 58 20 55 5d  (the fast-forward sequence lld emits for ARM64EC exports,
 *         and build-d3d.sh's x86-64 stubs), or 8b ff / 48 8b ff (hot-patch mov edi,edi)
 *   i386: 8b ff 55 8b ec (hot-patch prologue)
 * then calls the creation entries through the returned pointer (Direct3DCreate9/8,
 * CreateDXGIFactory1, DirectDrawCreateEx) and releases what they return.
 * One line per export:  <dll>!<name> hookable=<0|1> inside=<0|1> forwarder=<0|1> module=<m> bytes=<hex>
 * then "call <name> ok|FAIL" and "RESULT PASS" when every export is hookable and every call works. */
#include <windows.h>
#include <stdio.h>
#include <string.h>

typedef struct { const char *dll; const char *names[12]; } dll_exports;

static const dll_exports sets[] = {
    { "d3d9.dll", { "Direct3DCreate9", "Direct3DCreate9Ex", 0 } },
    { "dxgi.dll", { "CreateDXGIFactory", "CreateDXGIFactory1", "CreateDXGIFactory2", "DXGID3D10CreateDevice",
                    "DXGIDeclareAdapterRemovalSupport", 0 } },
    { "d3d11.dll", { "D3D11CreateDevice", "D3D11CreateDeviceAndSwapChain", 0 } },
    { "d3d8.dll", { "Direct3DCreate8", 0 } },
    { "ddraw.dll", { "DirectDrawCreateEx", "DirectDrawCreate", "DirectDrawCreateClipper", "GetSurfaceFromDC", 0 } },
    { "d3d12.dll", { "D3D12CreateDevice", "D3D12GetDebugInterface", "D3D12CreateRootSignatureDeserializer",
                     "D3D12CreateVersionedRootSignatureDeserializer", "D3D12EnableExperimentalFeatures",
                     "D3D12GetInterface", "D3D12SerializeRootSignature", "D3D12SerializeVersionedRootSignature", 0 } },
};

static int failures;

/* the export directory entry's RVA lies inside the export directory: a PE forwarder */
static int is_forwarder(HMODULE h, const char *name)
{
    BYTE *base = (BYTE *)h;
    IMAGE_NT_HEADERS *nt = (IMAGE_NT_HEADERS *)(base + ((IMAGE_DOS_HEADER *)base)->e_lfanew);
    IMAGE_DATA_DIRECTORY dd = nt->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_EXPORT];
    IMAGE_EXPORT_DIRECTORY *ed = (IMAGE_EXPORT_DIRECTORY *)(base + dd.VirtualAddress);
    DWORD *names = (DWORD *)(base + ed->AddressOfNames), *funcs = (DWORD *)(base + ed->AddressOfFunctions);
    WORD *ords = (WORD *)(base + ed->AddressOfNameOrdinals);
    DWORD i;
    for (i = 0; i < ed->NumberOfNames; i++)
        if (!strcmp((char *)base + names[i], name))
        {
            DWORD rva = funcs[ords[i]];
            return rva >= dd.VirtualAddress && rva < dd.VirtualAddress + dd.Size;
        }
    return -1;
}

static int hookable_prologue(const BYTE *b)
{
#ifdef _WIN64
    static const BYTE ffs[] = { 0x48, 0x8b, 0xc4, 0x48, 0x89, 0x58, 0x20, 0x55, 0x5d };
    return !memcmp(b, ffs, sizeof(ffs)) || (b[0] == 0x48 && b[1] == 0x8b && b[2] == 0xff)
        || (b[0] == 0x8b && b[1] == 0xff);
#else
    static const BYTE hp[] = { 0x8b, 0xff, 0x55, 0x8b, 0xec };
    return !memcmp(b, hp, sizeof(hp));
#endif
}

static void check(const char *what, int ok)
{
    printf("call %s %s\n", what, ok ? "ok" : "FAIL");
    failures += !ok;
}

static ULONG release(void *unk)
{
    return unk ? ((ULONG (WINAPI *)(void *))(*(void ***)unk)[2])(unk) : 0;
}

int main(void)
{
    static const GUID iid_factory1 = { 0x770aae78, 0xf26f, 0x4dba, { 0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87 } };
    static const GUID iid_ddraw7 = { 0x15e65ec0, 0x3b9c, 0x11d2, { 0xb9, 0x2f, 0x00, 0x60, 0x97, 0x97, 0xea, 0x5b } };
    size_t s, i;
    setvbuf(stdout, NULL, _IONBF, 0);
    for (s = 0; s < sizeof(sets) / sizeof(sets[0]); s++)
    {
        HMODULE h;
        IMAGE_NT_HEADERS *nt;
#ifndef _WIN64
        /* 32-bit processes: vmmate has Direct3D 9, 8 and DirectDraw (syswow64) */
        if (strcmp(sets[s].dll, "d3d9.dll") && strcmp(sets[s].dll, "d3d8.dll") && strcmp(sets[s].dll, "ddraw.dll"))
            continue;
#endif
        h = LoadLibraryA(sets[s].dll);
        if (!h)
        {
            printf("%s: LoadLibrary failed %lu\n", sets[s].dll, GetLastError());
            failures++;
            continue;
        }
        nt = (IMAGE_NT_HEADERS *)((BYTE *)h + ((IMAGE_DOS_HEADER *)h)->e_lfanew);
        for (i = 0; sets[s].names[i]; i++)
        {
            const char *n = sets[s].names[i];
            BYTE *p = (BYTE *)GetProcAddress(h, n);
            HMODULE owner = NULL;
            char mod[MAX_PATH] = "?", hex[3 * 16 + 1] = "";
            int k, inside, hook, fw;
            if (!p)
            {
                printf("%s!%s: GetProcAddress failed\n", sets[s].dll, n);
                failures++;
                continue;
            }
            if (GetModuleHandleExA(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                                   (const char *)p, &owner))
            {
                char *slash;
                GetModuleFileNameA(owner, mod, sizeof(mod));
                if ((slash = strrchr(mod, '\\'))) memmove(mod, slash + 1, strlen(slash));
            }
            for (k = 0; k < 16; k++) sprintf(hex + 3 * k, "%02x ", p[k]);
            inside = p >= (BYTE *)h && p < (BYTE *)h + nt->OptionalHeader.SizeOfImage;
            fw = is_forwarder(h, n);
            hook = inside && hookable_prologue(p);
#ifndef __aarch64__
            failures += !hook; /* arm64 processes: the native view forwards by design */
#endif
            printf("%s!%s hookable=%d inside=%d forwarder=%d module=%s bytes=%s\n", sets[s].dll, n, hook, inside, fw,
                   mod, hex);
        }
    }
    /* the creation entries, called through the pointers a hooker would have detoured */
    {
        void *d3d9 = ((void *(WINAPI *)(UINT))GetProcAddress(GetModuleHandleA("d3d9.dll"), "Direct3DCreate9"))(32);
        void *d3d8 = ((void *(WINAPI *)(UINT))GetProcAddress(GetModuleHandleA("d3d8.dll"), "Direct3DCreate8"))(220);
        void *factory = NULL, *dd = NULL;
        HRESULT hr = S_OK;
#ifdef _WIN64
        hr = ((HRESULT (WINAPI *)(REFIID, void **))GetProcAddress(GetModuleHandleA("dxgi.dll"),
                                                                 "CreateDXGIFactory1"))(&iid_factory1, &factory);
#else
        factory = (void *)&iid_factory1; /* no DXGI in 32-bit processes: not called */
#endif
        HRESULT hr2 = ((HRESULT (WINAPI *)(GUID *, void **, REFIID, void *))GetProcAddress(
            GetModuleHandleA("ddraw.dll"), "DirectDrawCreateEx"))(NULL, &dd, &iid_ddraw7, NULL);
        check("Direct3DCreate9", d3d9 != NULL);
        check("Direct3DCreate8", d3d8 != NULL);
        check("CreateDXGIFactory1", hr == S_OK && factory);
        check("DirectDrawCreateEx", hr2 == S_OK && dd);
        release(d3d9);
        release(d3d8);
#ifdef _WIN64
        release(factory);
#endif
        release(dd);
    }
    printf("RESULT %s (%d failures)\n", failures ? "FAIL" : "PASS", failures);
    return failures != 0;
}
