/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* Our ARM64EC modules in a program that brings its own x64 C runtime (scripts/private-crt-probe.py).
 *
 * Such a program's manifest redirects ucrtbase.dll to a copy beside it, and ntdll then resolves the
 * C runtime imports of every module in the process to that copy, ours included. A module whose
 * memset has no exit thunk jumps to its own image base there.
 *
 * Built twice for x86-64:
 *   -DPRIVATE_RUNTIME   runtime\ucrtbase.dll: memset, memmove and memcpy in x64 code, everything else
 *                       forwarded to the environment's ucrtbase_wine.dll (the script's .def exports both)
 *   (nothing)           the program: privatecrt load DLL... | privatecrt text | hash | image
 * The last line is "privatecrt OK MODE calls=N": N calls into the private memory functions came from
 * the module under test. */
#define _WIN32_WINNT 0x0A00
#include <windows.h>

#ifdef PRIVATE_RUNTIME

static char *watch_lo, *watch_hi;
static volatile LONG watched;

#define COUNT() do { char *ra = __builtin_return_address(0); \
    if (ra >= watch_lo && ra < watch_hi) __atomic_fetch_add(&watched, 1, __ATOMIC_RELAXED); } while (0)

static void forward(void *d, const void *s, size_t n)
{
    __asm__ volatile("rep movsb" : "+D"(d), "+S"(s), "+c"(n) : : "memory");
}

void *memset(void *d, int c, size_t n)
{
    void *p = d;
    COUNT();
    __asm__ volatile("rep stosb" : "+D"(p), "+c"(n) : "a"(c) : "memory");
    return d;
}

void *memcpy(void *d, const void *s, size_t n)
{
    COUNT();
    forward(d, s, n);
    return d;
}

void *memmove(void *d, const void *s, size_t n)
{
    COUNT();
    if ((size_t)((char *)d - (const char *)s) >= n) forward(d, s, n);
    else
    {
        char *e = (char *)d + n - 1;
        const char *f = (const char *)s + n - 1;
        __asm__ volatile("std; rep movsb; cld" : "+D"(e), "+S"(f), "+c"(n) : : "memory");
    }
    return d;
}

/* count the calls that return into [lo, hi); returns the count so far and starts again at 0 */
LONG privatecrt_watch(char *lo, char *hi)
{
    watch_lo = lo;
    watch_hi = hi;
    return __atomic_exchange_n(&watched, 0, __ATOMIC_RELAXED);
}

BOOL WINAPI DllMain(HINSTANCE inst, DWORD reason, void *reserved)
{
    return TRUE;
}

#else

#define COBJMACROS
#include <initguid.h>
#include <bcrypt.h>
#include <usp10.h>
#include <wincodec.h>
#include <stdio.h>
#include <string.h>

static LONG (*watch)(char *, char *);

static LONG WINAPI crashed(EXCEPTION_POINTERS *e)
{
    HMODULE mod = NULL;
    char name[MAX_PATH] = "?";
    void *at = e->ExceptionRecord->ExceptionAddress;
    if (GetModuleHandleExA(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, at, &mod))
        GetModuleFileNameA(mod, name, sizeof(name));
    printf("privatecrt CRASH %08lx at %s+%#llx\n", e->ExceptionRecord->ExceptionCode, name,
           (unsigned long long)((char *)at - (char *)mod));
    fflush(stdout);
    TerminateProcess(GetCurrentProcess(), 3);
    return EXCEPTION_EXECUTE_HANDLER;
}

static int fail(const char *what, unsigned long code)
{
    printf("privatecrt FAIL %s (%lx)\n", what, code);
    return 1;
}

static int start_watch(const char *module)
{
    char *base = (char *)LoadLibraryA(module);
    IMAGE_NT_HEADERS *nt;
    if (!base) return fail(module, GetLastError());
    nt = (IMAGE_NT_HEADERS *)(base + ((IMAGE_DOS_HEADER *)base)->e_lfanew);
    watch(base, base + nt->OptionalHeader.SizeOfImage);
    return 0;
}

static int text(void)
{
    static const WCHAR str[] = L"A song title, \x0645\x0631\x062d\x0628\x0627 and 123";
    BITMAPINFO bi = {{sizeof(bi.bmiHeader), 320, -40, 1, 32, BI_RGB}};
    SCRIPT_STRING_ANALYSIS ssa = NULL;
    void *bits;
    HWND edit;
    HRESULT hr;
    int i;
    HDC dc = CreateCompatibleDC(NULL);
    HBITMAP bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &bits, NULL, 0);
    if (!bmp) return fail("CreateDIBSection", GetLastError());
    SelectObject(dc, bmp);
    if (start_watch("vmmate_gdi32_ec.dll")) return 1;
    hr = ScriptStringAnalyse(dc, str, lstrlenW(str), 128, -1, SSA_GLYPHS | SSA_FALLBACK | SSA_LINK, 0, NULL, NULL,
                             NULL, NULL, NULL, &ssa);
    if (hr) return fail("ScriptStringAnalyse", hr);
    hr = ScriptStringOut(ssa, 2, 2, 0, NULL, 0, 0, FALSE);
    if (hr) return fail("ScriptStringOut", hr);
    ScriptStringFree(&ssa);
    /* typing into an edit control */
    edit = CreateWindowW(L"EDIT", L"", WS_POPUP | ES_AUTOHSCROLL, 0, 0, 300, 30, NULL, NULL, NULL, NULL);
    if (!edit) return fail("CreateWindow EDIT", GetLastError());
    for (i = 0; i < 40; i++) SendMessageW(edit, WM_CHAR, L'a' + i % 26, 1);
    SendMessageW(edit, WM_PRINTCLIENT, (WPARAM)dc, PRF_CLIENT);
    if (GetWindowTextLengthW(edit) != 40) return fail("typed text", GetWindowTextLengthW(edit));
    DestroyWindow(edit);
    return 0;
}

static int hash(void)
{
    static const BYTE want[4] = {0xba, 0x78, 0x16, 0xbf};
    BCRYPT_ALG_HANDLE alg;
    BYTE out[32];
    NTSTATUS st;
    if (start_watch("vmmate_bcrypt_ec.dll")) return 1;
    st = BCryptOpenAlgorithmProvider(&alg, BCRYPT_SHA256_ALGORITHM, NULL, 0);
    if (st) return fail("BCryptOpenAlgorithmProvider", st);
    st = BCryptHash(alg, NULL, 0, (BYTE *)"abc", 3, out, sizeof(out));
    if (st) return fail("BCryptHash", st);
    if (memcmp(out, want, sizeof(want))) return fail("SHA-256 of abc", out[0]);
    BCryptCloseAlgorithmProvider(alg, 0);
    return 0;
}

static int image(void)
{
    IWICImagingFactory *factory;
    IWICBitmap *bitmap;
    BYTE px[16 * 4];
    WICRect one = {0, 0, 16, 1};
    HRESULT hr;
    CoInitialize(NULL);
    if (start_watch("vmmate_windowscodecs_ec.dll")) return 1;
    hr = CoCreateInstance(&CLSID_WICImagingFactory, NULL, CLSCTX_INPROC_SERVER, &IID_IWICImagingFactory, (void **)&factory);
    if (hr) return fail("CoCreateInstance", hr);
    hr = IWICImagingFactory_CreateBitmap(factory, 16, 16, &GUID_WICPixelFormat32bppBGRA, WICBitmapCacheOnLoad, &bitmap);
    if (hr) return fail("CreateBitmap", hr);
    hr = IWICBitmap_CopyPixels(bitmap, &one, sizeof(px), sizeof(px), px);
    if (hr) return fail("CopyPixels", hr);
    IWICBitmap_Release(bitmap);
    IWICImagingFactory_Release(factory);
    return 0;
}

int main(int argc, char **argv)
{
    HMODULE crt = GetModuleHandleA("ucrtbase.dll");
    const char *mode = argc > 1 ? argv[1] : "";
    int i, bad;

    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    SetUnhandledExceptionFilter(crashed);
    watch = crt ? (void *)GetProcAddress(crt, "privatecrt_watch") : NULL;
    if (!watch)
    {
        printf("privatecrt VOID the program does not run on its private C runtime\n");
        return 4;
    }
    if (!strcmp(mode, "load"))
    {
        for (i = 2; i < argc; i++)
        {
            printf("load %s\n", argv[i]);
            fflush(stdout);
            if (!LoadLibraryA(argv[i])) return fail(argv[i], GetLastError());
        }
        bad = 0;
    }
    else if (!strcmp(mode, "text")) bad = text();
    else if (!strcmp(mode, "hash")) bad = hash();
    else if (!strcmp(mode, "image")) bad = image();
    else bad = fail("mode", 0);
    if (bad) return bad;
    printf("privatecrt OK %s calls=%ld\n", mode, watch(NULL, NULL));
    return 0;
}

#endif
