/* hookpeek.exe <process name>: the state of the Direct3D entry points in another (running) x64
 * process, read from outside. For each module of the
 * process: one line "module <name> <base>"; for d3d9/dxgi/d3d11/vmmate_d3d: the first 16 bytes
 * of each named export as the process sees it (its export table, read with ReadProcessMemory:
 * an ARM64X DLL's x64 view in an x64 process), "fwd" for a PE forwarder. An untouched entry of
 * the forwarder DLLs starts with the fast-forward sequence 48 8b c4 48 89 58 20 55 5d e9; a
 * changed one with a jump (e9 / ff 25 / 68 .. c3 / 48 b8 .. ff e0).
 * Then some device methods: this process makes its own IDirect3D9 device (same
 * d3d9.dll, a hidden window), takes the vtable's Reset/Present/EndScene addresses as module +
 * offset and prints the bytes at the same module + offset in both processes ("vt" lines): a
 * difference means the method was changed in that process. */
#include <windows.h>
#include <tlhelp32.h>
#include <stdio.h>
#include <string.h>

static HANDLE proc;

static BOOL rd(ULONG_PTR a, void *buf, SIZE_T n)
{
    SIZE_T got = 0;
    return ReadProcessMemory(proc, (void *)a, buf, n, &got) && got == n;
}

static void exports(const char *mod, ULONG_PTR base)
{
    static const char *want[] = { "Direct3DCreate9", "Direct3DCreate9Ex", "CreateDXGIFactory", "CreateDXGIFactory1",
                                  "CreateDXGIFactory2", "D3D11CreateDevice", "D3D11CreateDeviceAndSwapChain", 0 };
    IMAGE_DOS_HEADER dos;
    IMAGE_NT_HEADERS64 nt;
    IMAGE_EXPORT_DIRECTORY ed;
    DWORD i, k;
    if (!rd(base, &dos, sizeof(dos)) || !rd(base + dos.e_lfanew, &nt, sizeof(nt))) return;
    IMAGE_DATA_DIRECTORY dd = nt.OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_EXPORT];
    if (!dd.VirtualAddress || !rd(base + dd.VirtualAddress, &ed, sizeof(ed))) return;
    for (i = 0; i < ed.NumberOfNames; i++)
    {
        DWORD nrva, frva;
        WORD ord;
        char name[64] = "";
        BYTE b[16];
        char hex[3 * 16 + 1] = "";
        if (!rd(base + ed.AddressOfNames + 4 * i, &nrva, 4) || !rd(base + nrva, name, sizeof(name) - 1)) continue;
        for (k = 0; want[k] && strcmp(want[k], name); k++) ;
        if (!want[k]) continue;
        if (!rd(base + ed.AddressOfNameOrdinals + 2 * i, &ord, 2) || !rd(base + ed.AddressOfFunctions + 4 * ord, &frva, 4))
            continue;
        if (frva >= dd.VirtualAddress && frva < dd.VirtualAddress + dd.Size)
        {
            printf("  %s!%s fwd\n", mod, name);
            continue;
        }
        if (!rd(base + frva, b, sizeof(b))) continue;
        for (k = 0; k < 16; k++) sprintf(hex + 3 * k, "%02x ", b[k]);
        printf("  %s!%s %p %s\n", mod, name, (void *)(base + frva), hex);
    }
}

static ULONG_PTR remote_base(DWORD pid, const char *mod)
{
    MODULEENTRY32 me = { sizeof(me) };
    HANDLE ms = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid);
    ULONG_PTR b = 0;
    if (Module32First(ms, &me))
        do
            if (!_stricmp(me.szModule, mod)) b = (ULONG_PTR)me.modBaseAddr;
        while (!b && Module32Next(ms, &me));
    CloseHandle(ms);
    return b;
}

static void vtables(DWORD pid)
{
    static const struct { int slot; const char *name; } m[] = { { 16, "Reset" }, { 17, "Present" }, { 42, "EndScene" } };
    void *(WINAPI *create)(UINT) = (void *)GetProcAddress(LoadLibraryA("d3d9.dll"), "Direct3DCreate9");
    HWND w = CreateWindowA("STATIC", "hookpeek", WS_POPUP, 0, 0, 64, 64, NULL, NULL, NULL, NULL);
    struct { UINT bw, bh, fmt, count, ms, msq, swap; HWND wnd; BOOL windowed, autods; UINT dsfmt, flags, rate, interval; } pp
        = { 64, 64, 0, 1, 0, 0, 1 /* DISCARD */, 0, TRUE, FALSE, 0, 0, 0, 0 };
    void *d3d = create ? create(32) : NULL, *dev = NULL;
    int i, k;
    pp.wnd = w;
    if (!d3d || ((HRESULT (WINAPI *)(void *, UINT, UINT, HWND, DWORD, void *, void **))(*(void ***)d3d)[16])(
                    d3d, 0, 1 /* HAL */, w, 0x20 /* SOFTWARE_VERTEXPROCESSING */, &pp, &dev) < 0 || !dev)
    {
        printf("vt: no device (d3d %p)\n", d3d);
        return;
    }
    for (i = 0; i < 3; i++)
    {
        BYTE *f = (*(BYTE ***)dev)[m[i].slot], rb[16];
        HMODULE h = NULL;
        char mod[MAX_PATH] = "?", *slash, lhex[49] = "", rhex[49] = "";
        ULONG_PTR rbase;
        GetModuleHandleExA(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, (char *)f, &h);
        GetModuleFileNameA(h, mod, sizeof(mod));
        if ((slash = strrchr(mod, '\\'))) memmove(mod, slash + 1, strlen(slash));
        rbase = remote_base(pid, mod);
        for (k = 0; k < 16; k++) sprintf(lhex + 3 * k, "%02x ", f[k]);
        if (rbase && rd(rbase + (f - (BYTE *)h), rb, sizeof(rb)))
            for (k = 0; k < 16; k++) sprintf(rhex + 3 * k, "%02x ", rb[k]);
        printf("vt IDirect3DDevice9::%s %s+%#lx here %s game %s%s\n", m[i].name, mod, (unsigned long)(f - (BYTE *)h), lhex,
               rhex, memcmp(lhex, rhex, sizeof(lhex)) ? " HOOKED" : "");
    }
}

int main(int argc, char **argv)
{
    const char *target = argc > 1 ? argv[1] : "cstrike_win64.exe";
    PROCESSENTRY32 pe = { sizeof(pe) };
    MODULEENTRY32 me = { sizeof(me) };
    HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0), ms;
    DWORD pid = 0;
    setvbuf(stdout, NULL, _IONBF, 0);
    if (Process32First(snap, &pe))
        do
            if (!_stricmp(pe.szExeFile, target)) pid = pe.th32ProcessID;
        while (Process32Next(snap, &pe));
    CloseHandle(snap);
    if (!pid || !(proc = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, FALSE, pid)))
    {
        printf("HOOKPEEK no process %s (%lu)\n", target, GetLastError());
        return 1;
    }
    printf("process %s pid %lu\n", target, pid);
    ms = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid);
    if (Module32First(ms, &me))
        do
        {
            printf("module %s %p\n", me.szModule, me.modBaseAddr);
            if (!_stricmp(me.szModule, "d3d9.dll") || !_stricmp(me.szModule, "dxgi.dll")
                || !_stricmp(me.szModule, "d3d11.dll") || !_stricmp(me.szModule, "vmmate_d3d.dll"))
                exports(me.szModule, (ULONG_PTR)me.modBaseAddr);
        } while (Module32Next(ms, &me));
    CloseHandle(ms);
    vtables(pid);
    printf("HOOKPEEK DONE\n");
    return 0;
}
