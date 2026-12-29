/*
 * vmmate windowscodecs (crates/vmmate-wic): the metadata readers Wine 9.0 lacks (Exif, GPS,
 * App1, XMP) are reached only inside a VMMATE_WIC2=1 process and never registered. Built and run by
 * scripts/wic-linux-wt.sh as the unit "metaswitch", in every mode.
 *
 * - Keys an earlier build wrote (Author "vmmate", as db3f96e2 did) are planted; a child process with
 *   VMMATE_WIC=1 and VMMATE_WIC2=1 uses the readers; afterwards this process, whatever its mode, sees exactly Wine's
 *   registry: no key of ours for the four classes, CoCreateInstance answers REGDB_E_CLASSNOTREG, and
 *   the component enumerator lists Wine's metadata readers only.
 * - Under VMMATE_WIC=1 with VMMATE_WIC2=1 the factory's CreateMetadataReaderFromContainer gives our App1 reader for an
 *   Exif APP1 block and our XMP reader for an XMP one; otherwise Wine's answer (its Unknown reader).
 */

#include <stdarg.h>
#include <stdio.h>
#include <windows.h>
#include <wincodec.h>
#include <wincodecsdk.h>
#include "wine/test.h"

/* Microsoft's SDK value; Wine's and mingw-w64's wincodecsdk.h have 72b624bf */
static const CLSID xmp_reader = {0x72b624df, 0xae11, 0x4948, {0xa6, 0x5c, 0x35, 0x1e, 0xb0, 0x82, 0x94, 0x19}};

static const CLSID *readers[] = {
    &CLSID_WICExifMetadataReader, &CLSID_WICGpsMetadataReader, &CLSID_WICApp1MetadataReader,
    &xmp_reader,
};

static const WCHAR catid_readers[] = L"{05AF94D8-7174-4CD2-BE4A-4124B80EE4B8}";

static const BYTE exif_block[] = {
    'E', 'x', 'i', 'f', 0, 0,
    'I', 'I', 42, 0, 8, 0, 0, 0,
    1, 0,
    0x0f, 0x01, 2, 0, 4, 0, 0, 0, 'C', 'a', 'm', 0,
    0, 0, 0, 0,
};

static const char xmp_block[] =
    "http://ns.adobe.com/xap/1.0/\0"
    "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF "
    "xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description "
    "xmlns:dc=\"http://purl.org/dc/elements/1.1/\" dc:format=\"image/jpeg\"/></rdf:RDF></x:xmpmeta>";

/* whether this process runs our readers: the whole module (VMMATE_WIC=1; the module serves a process only
 * when its switch reaches it) with VMMATE_WIC2=1 and no kill switch */
static BOOL wic2(void)
{
    char v[8];
    return GetEnvironmentVariableA("VMMATE_WIC", v, sizeof(v)) && !strcmp(v, "1")
        && GetEnvironmentVariableA("VMMATE_WIC2", v, sizeof(v)) && !strcmp(v, "1")
        && !GetEnvironmentVariableA("VMMATE_WINDOWSCODECS_WINE", v, sizeof(v));
}

/* the variable's value now (*had FALSE when unset), to put back with restore() */
static void save(const char *name, char *v, DWORD n, BOOL *had)
{
    *had = GetEnvironmentVariableA(name, v, n) != 0;
}

static void restore(const char *name, const char *v, BOOL had)
{
    SetEnvironmentVariableA(name, had ? v : NULL);
}

static BOOL is_ours(const CLSID *c)
{
    int i;
    for (i = 0; i < ARRAY_SIZE(readers); i++)
        if (IsEqualGUID(c, readers[i])) return TRUE;
    return FALSE;
}

static BOOL our_key(const CLSID *c)
{
    WCHAR id[39], path[64], author[32];
    DWORD n = sizeof(author);
    StringFromGUID2(c, id, 39);
    wsprintfW(path, L"CLSID\\%s", id);
    return !RegGetValueW(HKEY_CLASSES_ROOT, path, L"Author", RRF_RT_REG_SZ, NULL, author, &n)
        && !lstrcmpW(author, L"vmmate");
}

/* what an earlier build (db3f96e2) left: the class key and its instance under the readers category */
static void plant(const CLSID *c)
{
    WCHAR id[39], path[128];
    HKEY k;
    StringFromGUID2(c, id, 39);
    wsprintfW(path, L"CLSID\\%s", id);
    ok(!RegCreateKeyExW(HKEY_CLASSES_ROOT, path, 0, NULL, 0, KEY_WRITE, NULL, &k, NULL), "plant %s\n", wine_dbgstr_w(path));
    RegSetValueExW(k, L"Author", 0, REG_SZ, (const BYTE *)L"vmmate", 14);
    RegSetValueExW(k, L"FriendlyName", 0, REG_SZ, (const BYTE *)L"old", 8);
    RegCloseKey(k);
    wsprintfW(path, L"CLSID\\%s\\InprocServer32", id);
    if (!RegCreateKeyExW(HKEY_CLASSES_ROOT, path, 0, NULL, 0, KEY_WRITE, NULL, &k, NULL))
    {
        RegSetValueExW(k, NULL, 0, REG_SZ, (const BYTE *)L"windowscodecs.dll", 36);
        RegCloseKey(k);
    }
    wsprintfW(path, L"CLSID\\%s\\Instance\\%s", catid_readers, id);
    if (!RegCreateKeyExW(HKEY_CLASSES_ROOT, path, 0, NULL, 0, KEY_WRITE, NULL, &k, NULL))
    {
        RegSetValueExW(k, L"CLSID", 0, REG_SZ, (const BYTE *)id, 78);
        RegCloseKey(k);
    }
}

/* metadata readers the enumerator lists; *ours counts those with one of the four CLSIDs */
static int count_readers(IWICImagingFactory *f, int *ours)
{
    IWICComponentFactory *cf;
    IEnumUnknown *e;
    IUnknown *u;
    IWICComponentInfo *info;
    CLSID c;
    ULONG got;
    int n = 0;
    *ours = 0;
    if (FAILED(IWICImagingFactory_QueryInterface(f, &IID_IWICComponentFactory, (void **)&cf))) return -1;
    if (SUCCEEDED(IWICComponentFactory_CreateComponentEnumerator(cf, WICMetadataReader, WICComponentEnumerateDefault, &e)))
    {
        while (IEnumUnknown_Next(e, 1, &u, &got) == S_OK)
        {
            n++;
            if (SUCCEEDED(IUnknown_QueryInterface(u, &IID_IWICComponentInfo, (void **)&info)))
            {
                if (SUCCEEDED(IWICComponentInfo_GetCLSID(info, &c)) && is_ours(&c)) (*ours)++;
                IWICComponentInfo_Release(info);
            }
            IUnknown_Release(u);
        }
        IEnumUnknown_Release(e);
    }
    IWICComponentFactory_Release(cf);
    return n;
}

static IStream *stream_of(const void *data, ULONG n)
{
    IStream *s = NULL;
    LARGE_INTEGER zero = {{0}};
    CreateStreamOnHGlobal(NULL, TRUE, &s);
    IStream_Write(s, data, n, NULL);
    IStream_Seek(s, zero, STREAM_SEEK_SET, NULL);
    return s;
}

/* the format of the reader the factory gives for data in a JPEG container (GUID_NULL: none) */
static GUID reader_for(IWICImagingFactory *f, const void *data, ULONG n, UINT *items)
{
    IWICComponentFactory *cf;
    IWICMetadataReader *r = NULL;
    IStream *s = stream_of(data, n);
    GUID g = GUID_NULL;
    HRESULT hr;
    *items = 0;
    IWICImagingFactory_QueryInterface(f, &IID_IWICComponentFactory, (void **)&cf);
    hr = IWICComponentFactory_CreateMetadataReaderFromContainer(cf, &GUID_ContainerFormatJpeg, NULL, 0, s, &r);
    if (hr == S_OK && r)
    {
        IWICMetadataReader_GetMetadataFormat(r, &g);
        IWICMetadataReader_GetCount(r, items);
        IWICMetadataReader_Release(r);
    }
    IWICComponentFactory_Release(cf);
    IStream_Release(s);
    return g;
}

static void child(void)
{
    IWICImagingFactory *f;
    UINT items;
    GUID g;
    CoInitializeEx(NULL, COINIT_MULTITHREADED);
    if (FAILED(CoCreateInstance(&CLSID_WICImagingFactory, NULL, CLSCTX_INPROC_SERVER, &IID_IWICImagingFactory, (void **)&f)))
        ExitProcess(2);
    g = reader_for(f, exif_block, sizeof(exif_block), &items);
    if (!IsEqualGUID(&g, &GUID_MetadataFormatApp1)) ExitProcess(3);
    IWICImagingFactory_Release(f);
    CoUninitialize();
    ExitProcess(0);
}

static void test_switch_off_after_on(void)
{
    IWICImagingFactory *f;
    IUnknown *u = NULL;
    char **argv, cmd[MAX_PATH * 2], kill[64], wic[8], w2[8];
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    DWORD code = 99;
    BOOL had_kill, had_wic, had_w2;
    int before, ours_before, after, ours_after, i;
    HRESULT hr;

    hr = CoCreateInstance(&CLSID_WICImagingFactory, NULL, CLSCTX_INPROC_SERVER, &IID_IWICImagingFactory, (void **)&f);
    ok(hr == S_OK, "factory %#lx\n", hr);
    if (FAILED(hr)) return;
    before = count_readers(f, &ours_before);
    for (i = 0; i < ARRAY_SIZE(readers); i++) plant(readers[i]);

    winetest_get_mainargs(&argv);
    snprintf(cmd, sizeof(cmd), "\"%s\" metaswitch child", argv[0]);
    /* the child runs the whole module with VMMATE_WIC2=1; this process keeps its own switches */
    save("VMMATE_WINDOWSCODECS_WINE", kill, sizeof(kill), &had_kill);
    save("VMMATE_WIC", wic, sizeof(wic), &had_wic);
    save("VMMATE_WIC2", w2, sizeof(w2), &had_w2);
    SetEnvironmentVariableA("VMMATE_WINDOWSCODECS_WINE", NULL);
    SetEnvironmentVariableA("VMMATE_WIC", "1");
    SetEnvironmentVariableA("VMMATE_WIC2", "1");
    ok(CreateProcessA(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi), "CreateProcess %lu\n", GetLastError());
    restore("VMMATE_WINDOWSCODECS_WINE", kill, had_kill);
    restore("VMMATE_WIC", wic, had_wic);
    restore("VMMATE_WIC2", w2, had_w2);
    WaitForSingleObject(pi.hProcess, 60000);
    GetExitCodeProcess(pi.hProcess, &code);
    CloseHandle(pi.hProcess);
    CloseHandle(pi.hThread);
    ok(code == 0, "child (VMMATE_WIC2=1) exited %lu\n", code);

    for (i = 0; i < ARRAY_SIZE(readers); i++)
    {
        ok(!our_key(readers[i]), "reader %d: a key of ours is in the registry\n", i);
        hr = CoCreateInstance(readers[i], NULL, CLSCTX_INPROC_SERVER, &IID_IUnknown, (void **)&u);
        ok(hr == REGDB_E_CLASSNOTREG, "reader %d: CoCreateInstance %#lx\n", i, hr);
        if (SUCCEEDED(hr)) IUnknown_Release(u);
    }
    after = count_readers(f, &ours_after);
    ok(ours_after == 0, "%d of the four readers listed\n", ours_after);
    ok(after == before - ours_before, "metadata readers listed %d, Wine's %d\n", after, before - ours_before);
    IWICImagingFactory_Release(f);
}

static void test_from_container(void)
{
    IWICImagingFactory *f;
    UINT items;
    GUID g;
    HRESULT hr = CoCreateInstance(&CLSID_WICImagingFactory, NULL, CLSCTX_INPROC_SERVER, &IID_IWICImagingFactory, (void **)&f);
    ok(hr == S_OK, "factory %#lx\n", hr);
    if (FAILED(hr)) return;
    g = reader_for(f, exif_block, sizeof(exif_block), &items);
    if (wic2())
    {
        ok(IsEqualGUID(&g, &GUID_MetadataFormatApp1), "Exif block: %s\n", wine_dbgstr_guid(&g));
        ok(items == 1, "App1 items %u\n", items);
    }
    else
        ok(IsEqualGUID(&g, &GUID_MetadataFormatUnknown), "Exif block: %s\n", wine_dbgstr_guid(&g));
    g = reader_for(f, xmp_block, sizeof(xmp_block) - 1, &items);
    if (wic2())
        ok(IsEqualGUID(&g, &GUID_MetadataFormatXMP), "XMP block: %s\n", wine_dbgstr_guid(&g));
    else
        ok(IsEqualGUID(&g, &GUID_MetadataFormatUnknown), "XMP block: %s\n", wine_dbgstr_guid(&g));
    IWICImagingFactory_Release(f);
}

START_TEST(metaswitch)
{
    char **argv;
    if (winetest_get_mainargs(&argv) >= 3 && !strcmp(argv[2], "child"))
        child();
    CoInitializeEx(NULL, COINIT_MULTITHREADED);
    test_switch_off_after_on();
    test_from_container();
    CoUninitialize();
}
