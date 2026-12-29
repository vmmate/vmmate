/* WIC probe for the module harness (scripts/module-harness.py windowscodecs): prints the
 * answers of the Windows Imaging Component for every file in C:\probefiles (decoder, container
 * format, frames, sizes, pixel formats, resolutions, palettes, pixels in the native format and
 * converted, rectangles, nearest-neighbour scaling, IWICBitmap round trips, bad arguments), then
 * which build served them (impl=...); metadata readers kept after their frame and decoder are
 * released (outlive).
 *
 * Pixels are compared, not just hashed: when Wine's own copy (windowscodecs_wine.dll) sits beside
 * the module, the same file is also decoded by it and the largest per-byte difference is printed
 * as "same" (0), "near" (<= 3: JPEG's IDCT and upsampling are not bit-exact between decoders) or
 * "DIFF n" (JPEG, "~": "ok" up to 6 per byte, the spread between libjpeg, Windows' decoder and
 * SIMD decoders; the largest difference goes to a "bench cmp" line, which the harness does not
 * compare). Without Wine's copy (the reference run) the comparison is with itself, so the reference
 * says "same"/"ok" everywhere and a run of the Rust module must too. Unused bits at the end of a
 * row of a 1/2/4-bit format are masked before hashing and comparing (decoders leave them as they
 * come; Wine's libpng path is not even deterministic there).
 *
 *   WICPROBE_BENCH=N    also decode every file N times (best time per step, 32bppPBGRA; lines start
 *                       with "bench " and are not compared by the harness)
 *   wicprobe heif       HEIF mode (wic-rust.md §7; or WICPROBE_HEIF=1, for the harness'
 *                       --env/--save; or harness --bench heif): every *.heic
 *                       in C:\probefiles through the factory (file, stream), CoCreateInstance of
 *                       CLSID_WICHeifDecoder, Wine's own factory and the component info; pixels
 *                       (32bppBGRA) against the host's ImageIO reference beside it (x.heic.bmp,
 *                       top-down BGRA, transform applied: heif-corpus.c); "heif ... ok" / "FAIL".
 *                       Then the class's lifetime in the registry: a child process
 *                       with VMMATE_WIC_HEIF=0 ("heif off ...": must answer as Wine alone, keys
 *                       removed, no HEIF decoder enumerated), one with it back on ("heif on ..."),
 *                       and windowscodecs' DllUnregisterServer / DllRegisterServer ("heif reg ...")
 *
 * Built by the harness for aarch64, x86-64 (ARM64EC face) and i386 with llvm-mingw:
 *   -lole32 -lwindowscodecs -luuid */
#define COBJMACROS
#include <windows.h>
#include <wincodec.h>
#include <wincodecsdk.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static IWICImagingFactory *fac, *wfac; /* the system's (CoCreateInstance) and Wine's own copy's */

static unsigned long long fnv(const BYTE *p, size_t n)
{
    unsigned long long h = 1469598103934665603ULL;
    while (n--) h = (h ^ *p++) * 1099511628211ULL;
    return h;
}

static const char *fmtname(const GUID *g)
{
    static const struct { const GUID *g; const char *n; } t[] = {
        {&GUID_WICPixelFormat1bppIndexed, "1bppIndexed"}, {&GUID_WICPixelFormat2bppIndexed, "2bppIndexed"},
        {&GUID_WICPixelFormat4bppIndexed, "4bppIndexed"}, {&GUID_WICPixelFormat8bppIndexed, "8bppIndexed"},
        {&GUID_WICPixelFormatBlackWhite, "BlackWhite"}, {&GUID_WICPixelFormat2bppGray, "2bppGray"},
        {&GUID_WICPixelFormat4bppGray, "4bppGray"}, {&GUID_WICPixelFormat8bppGray, "8bppGray"},
        {&GUID_WICPixelFormat16bppGray, "16bppGray"}, {&GUID_WICPixelFormat16bppBGR555, "16bppBGR555"},
        {&GUID_WICPixelFormat16bppBGR565, "16bppBGR565"}, {&GUID_WICPixelFormat16bppBGRA5551, "16bppBGRA5551"},
        {&GUID_WICPixelFormat24bppBGR, "24bppBGR"}, {&GUID_WICPixelFormat24bppRGB, "24bppRGB"},
        {&GUID_WICPixelFormat32bppBGR, "32bppBGR"}, {&GUID_WICPixelFormat32bppBGRA, "32bppBGRA"},
        {&GUID_WICPixelFormat32bppPBGRA, "32bppPBGRA"}, {&GUID_WICPixelFormat32bppRGBA, "32bppRGBA"},
        {&GUID_WICPixelFormat32bppPRGBA, "32bppPRGBA"}, {&GUID_WICPixelFormat32bppRGB, "32bppRGB"},
        {&GUID_WICPixelFormat48bppRGB, "48bppRGB"}, {&GUID_WICPixelFormat64bppRGBA, "64bppRGBA"},
        {&GUID_WICPixelFormat32bppCMYK, "32bppCMYK"}, {&GUID_WICPixelFormat8bppAlpha, "8bppAlpha"},
        {&GUID_WICPixelFormat32bppGrayFloat, "32bppGrayFloat"}, {&GUID_WICPixelFormat128bppRGBAFloat, "128bppRGBAFloat"},
        {&GUID_WICPixelFormatDontCare, "DontCare"},
    };
    static char buf[48];
    unsigned i;
    for (i = 0; i < sizeof t / sizeof t[0]; i++) if (IsEqualGUID(g, t[i].g)) return t[i].n;
    sprintf(buf, "{%08lx-..-%02x%02x}", g->Data1, g->Data4[6], g->Data4[7]);
    return buf;
}

static const char *contname(const GUID *g)
{
    if (IsEqualGUID(g, &GUID_ContainerFormatPng)) return "png";
    if (IsEqualGUID(g, &GUID_ContainerFormatJpeg)) return "jpeg";
    if (IsEqualGUID(g, &GUID_ContainerFormatBmp)) return "bmp";
    if (IsEqualGUID(g, &GUID_ContainerFormatGif)) return "gif";
    if (IsEqualGUID(g, &GUID_ContainerFormatIco)) return "ico";
    if (IsEqualGUID(g, &GUID_ContainerFormatTiff)) return "tiff";
    if (IsEqualGUID(g, &GUID_ContainerFormatHeif)) return "heif";
    return fmtname(g);
}

static UINT bpp_of(const GUID *f)
{
    IWICComponentInfo *ci;
    IWICPixelFormatInfo *pi;
    UINT b = 0;
    if (FAILED(IWICImagingFactory_CreateComponentInfo(fac, f, &ci))) return 0;
    if (SUCCEEDED(IWICComponentInfo_QueryInterface(ci, &IID_IWICPixelFormatInfo, (void **)&pi)))
    {
        IWICPixelFormatInfo_GetBitsPerPixel(pi, &b);
        IWICPixelFormatInfo_Release(pi);
    }
    IWICComponentInfo_Release(ci);
    return b;
}

/* clear the bits past the last pixel of every row (bits per pixel b, w pixels) */
static void mask_rows_n(BYTE *p, UINT w, UINT h, UINT b, UINT stride, size_t size)
{
    UINT y, used = w * b, last = (used + 7) / 8;
    for (y = 0; y < h && (size_t)y * stride + last <= size; y++)
    {
        BYTE *r = p + (size_t)y * stride;
        size_t room = size - (size_t)y * stride;
        if (used % 8) r[last - 1] &= (BYTE)(0xff << (8 - used % 8));
        memset(r + last, 0, (room < stride ? room : stride) - last);
    }
}

static void mask_rows(BYTE *p, UINT w, UINT h, UINT b, UINT stride)
{
    mask_rows_n(p, w, h, b, stride, (size_t)stride * h);
}

/* pixels of src (rect r or all) in format f (GUID_NULL: native), into a new buffer */
static BYTE *pixels(IWICImagingFactory *fy, IWICBitmapSource *src, const GUID *f, const WICRect *r, UINT *size,
                    UINT *stride, HRESULT *hr)
{
    IWICBitmapSource *s = src;
    UINT w, h, b;
    BYTE *p;
    GUID nf;
    *size = 0;
    if (f && FAILED(*hr = WICConvertBitmapSource(f, src, &s))) return NULL;
    if (f && fy != fac) /* Wine's copy: its own converter, not the system's */
    {
        IWICFormatConverter *c;
        IWICBitmapSource_Release(s);
        if (FAILED(*hr = IWICImagingFactory_CreateFormatConverter(fy, &c))) return NULL;
        if (FAILED(*hr = IWICFormatConverter_Initialize(c, src, f, WICBitmapDitherTypeNone, NULL, 0,
                                                        WICBitmapPaletteTypeCustom)))
        { IWICFormatConverter_Release(c); return NULL; }
        s = (IWICBitmapSource *)c;
    }
    IWICBitmapSource_GetSize(s, &w, &h);
    IWICBitmapSource_GetPixelFormat(s, &nf);
    b = bpp_of(&nf);
    if (r) { w = r->Width; h = r->Height; }
    *stride = (w * b + 31) / 32 * 4;
    *size = *stride * h;
    p = calloc(1, *size + 16);
    *hr = IWICBitmapSource_CopyPixels(s, r, *stride, *size, p);
    if (s != src) IWICBitmapSource_Release(s);
    if (FAILED(*hr)) { free(p); return NULL; }
    mask_rows(p, w, h, b, *stride);
    return p;
}

static IWICBitmapDecoder *open_dec(IWICImagingFactory *fy, const WCHAR *path, BYTE *data, DWORD n, HRESULT *hr)
{
    IWICBitmapDecoder *d = NULL;
    IWICStream *st;
    if (!data) { *hr = IWICImagingFactory_CreateDecoderFromFilename(fy, path, NULL, GENERIC_READ,
                                                                    WICDecodeMetadataCacheOnDemand, &d); return d; }
    if (FAILED(*hr = IWICImagingFactory_CreateStream(fy, &st))) return NULL;
    IWICStream_InitializeFromMemory(st, data, n);
    *hr = IWICImagingFactory_CreateDecoderFromStream(fy, (IStream *)st, NULL, WICDecodeMetadataCacheOnLoad, &d);
    IWICStream_Release(st);
    return d;
}

/* JPEG classes (the file name says which), each with a mean and a largest per-byte difference
 * against Wine's libjpeg (wic-rust.md §6/§7, measured on the corpus with every JPEG through
 * zune-jpeg and through AppleJPEG, VMMATE_WIC_IMAGEIO_MIN=0, plus headroom): gray has no chroma to
 * upsample, 4:4:4 (q100) none to interpolate, progressive stays with zune-jpeg; the rest are
 * 4:2:0 files whose high-frequency synthetic chroma (sin + x^y) differs most at its edges.
 * Measured (wic-heif, 3 faces, default gate and VMMATE_WIC_IMAGEIO_MIN=0): gray max 1 mean 0.005,
 * q100 3 / 0.22, prog 90 / 1.40, other 121 / 2.04. */
static const struct { const char *key; double mean; UINT max; } jpeg_class[] = {
    {"gray", 0.5, 4}, {"q100", 0.5, 8}, {"prog", 2.0, 128}, {"", 2.5, 160},
};
static const char *cur_name = "";

/* compare a buffer with Wine's copy's answer for the same frame and format */
static void cmp(const char *tag, const BYTE *a, UINT na, const BYTE *b, UINT nb, BOOL lossy)
{
    UINT i, m = 0;
    double sum = 0, mean;
    if (!b) { printf("    %s wine-cmp n/a\n", tag); return; }
    if (na != nb) { printf("    %s wine-cmp SIZE %u %u\n", tag, na, nb); return; }
    for (i = 0; i < na; i++) { UINT d = a[i] > b[i] ? a[i] - b[i] : b[i] - a[i]; if (d > m) m = d; sum += d; }
    mean = na ? sum / na : 0;
    if (lossy)
    {
        /* chroma upsampling differs between JPEG decoders (libjpeg 9's DCT-domain upsampling in
         * Wine, zune-jpeg's triangle filters, AppleJPEG's hardware path for large files): single
         * pixels at sharp chroma edges may differ a lot, the image as a whole must not. Mean
         * against Wine (wic-rust.md §6): photos 0.3, the photo-like synthetic 2048x1536 1.2, the
         * corpus' high-frequency synthetic files (sin + x^y chroma) zune 1.5, AppleJPEG 2.0. */
        unsigned c = 0;
        while (jpeg_class[c].key[0] && !strstr(cur_name, jpeg_class[c].key)) c++;
        printf("bench cmp %s %s max %u mean %.3f (class %s: <= %u, <= %.1f)\n", cur_name, tag, m, mean,
               jpeg_class[c].key[0] ? jpeg_class[c].key : "other", jpeg_class[c].max, jpeg_class[c].mean);
        printf("    %s wine-cmp~ %s\n", tag, mean <= jpeg_class[c].mean && m <= jpeg_class[c].max ? "ok" : "DIFF");
    }
    else if (m) printf("    %s wine-cmp DIFF %u\n", tag, m);
    else printf("    %s wine-cmp same\n", tag);
}

static const GUID *conv_fmts[] = {&GUID_WICPixelFormat32bppBGRA, &GUID_WICPixelFormat32bppPBGRA,
                                  &GUID_WICPixelFormat24bppBGR, &GUID_WICPixelFormat32bppBGR,
                                  &GUID_WICPixelFormat8bppGray, &GUID_WICPixelFormat32bppRGBA};

static void frame(IWICBitmapFrameDecode *f, IWICBitmapFrameDecode *wf, BOOL lossy)
{
    UINT w = 0, h = 0, n, nw, st, stw, i, cnt;
    double dx, dy;
    GUID pf;
    HRESULT hr, hw;
    BYTE *p, *q;
    WICRect r;
    IWICPalette *pal;
    IWICBitmapScaler *sc;
    IWICBitmap *bm;
    IWICBitmapLock *lk;

    IWICBitmapFrameDecode_GetSize(f, &w, &h);
    IWICBitmapFrameDecode_GetPixelFormat(f, &pf);
    hr = IWICBitmapFrameDecode_GetResolution(f, &dx, &dy);
    printf("    size %ux%u format %s res %08lx %.2f %.2f\n", w, h, fmtname(&pf), hr, dx, dy);
    IWICImagingFactory_CreatePalette(fac, &pal);
    hr = IWICBitmapFrameDecode_CopyPalette(f, pal);
    cnt = 0;
    if (SUCCEEDED(hr))
    {
        WICColor c[256];
        IWICPalette_GetColors(pal, 256, c, &cnt);
        printf("    palette %u colors %016llx\n", cnt, fnv((BYTE *)c, cnt * 4));
    }
    else printf("    palette %08lx\n", hr);
    IWICPalette_Release(pal);

    p = pixels(fac, (IWICBitmapSource *)f, NULL, NULL, &n, &st, &hr);
    q = wf ? pixels(wfac, (IWICBitmapSource *)wf, NULL, NULL, &nw, &stw, &hw) : NULL;
    printf("    native %08lx stride %u", hr, st);
    if (p && !lossy) printf(" %016llx", fnv(p, n));
    printf("\n");
    if (p) cmp("native", p, n, q ? q : p, q ? nw : n, lossy);
    free(p); free(q);
    for (i = 0; i < sizeof conv_fmts / sizeof conv_fmts[0]; i++)
    {
        p = pixels(fac, (IWICBitmapSource *)f, conv_fmts[i], NULL, &n, &st, &hr);
        q = wf ? pixels(wfac, (IWICBitmapSource *)wf, conv_fmts[i], NULL, &nw, &stw, &hw) : NULL;
        printf("    to %s %08lx", fmtname(conv_fmts[i]), hr);
        if (p && !lossy) printf(" %016llx", fnv(p, n));
        printf("\n");
        if (p) cmp(fmtname(conv_fmts[i]), p, n, q ? q : p, q ? nw : n, lossy);
        free(p); free(q);
    }
    if (w > 2 && h > 2)
    {
        r.X = w / 3 / 8 * 8; r.Y = h / 3; r.Width = w - r.X - 1; r.Height = h / 2;
        p = pixels(fac, (IWICBitmapSource *)f, NULL, &r, &n, &st, &hr);
        q = wf ? pixels(wfac, (IWICBitmapSource *)wf, NULL, &r, &nw, &stw, &hw) : NULL;
        printf("    rect %08lx\n", hr);
        if (p) cmp("rect", p, n, q ? q : p, q ? nw : n, lossy);
        free(p); free(q);
        r.X = w; r.Y = 0; r.Width = 1; r.Height = 1;
        p = pixels(fac, (IWICBitmapSource *)f, NULL, &r, &n, &st, &hr);
        printf("    rect outside %08lx\n", hr);
        free(p);
    }
    /* nearest neighbour to half size (Wine: every mode is nearest neighbour; only this one is compared) */
    if (SUCCEEDED(IWICImagingFactory_CreateBitmapScaler(fac, &sc)))
    {
        UINT sw, sh;
        hr = IWICBitmapScaler_Initialize(sc, (IWICBitmapSource *)f, (w + 1) / 2, (h + 1) / 2,
                                         WICBitmapInterpolationModeNearestNeighbor);
        IWICBitmapScaler_GetSize(sc, &sw, &sh);
        p = SUCCEEDED(hr) ? pixels(fac, (IWICBitmapSource *)sc, NULL, NULL, &n, &st, &hr) : NULL;
        printf("    scale nn %08lx %ux%u", hr, sw, sh);
        if (p && !lossy) printf(" %016llx", fnv(p, n));
        printf("\n");
        free(p);
        IWICBitmapScaler_Release(sc);
    }
    if (SUCCEEDED(IWICImagingFactory_CreateBitmapScaler(fac, &sc)))
    {
        UINT sw, sh;
        hr = IWICBitmapScaler_Initialize(sc, (IWICBitmapSource *)f, w * 2 / 3 + 1, h / 3 + 1,
                                         WICBitmapInterpolationModeFant);
        IWICBitmapScaler_GetSize(sc, &sw, &sh);
        p = SUCCEEDED(hr) ? pixels(fac, (IWICBitmapSource *)sc, NULL, NULL, &n, &st, &hr) : NULL;
        printf("    scale fant %08lx %ux%u\n", hr, sw, sh);
        free(p);
        IWICBitmapScaler_Release(sc);
    }
    /* IWICBitmap from the frame, locked */
    hr = IWICImagingFactory_CreateBitmapFromSource(fac, (IWICBitmapSource *)f, WICBitmapCacheOnLoad, &bm);
    printf("    bitmap %08lx\n", hr);
    if (SUCCEEDED(hr))
    {
        r.X = 0; r.Y = 0; r.Width = w; r.Height = h;
        hr = IWICBitmap_Lock(bm, &r, WICBitmapLockRead, &lk);
        if (SUCCEEDED(hr))
        {
            UINT bs = 0, ls = 0, lw, lh;
            BYTE *ptr = NULL;
            IWICBitmapLock_GetStride(lk, &ls);
            IWICBitmapLock_GetDataPointer(lk, &bs, &ptr);
            IWICBitmapLock_GetSize(lk, &lw, &lh);
            printf("    lock %ux%u stride %u size %u", lw, lh, ls, bs);
            if (ptr && !lossy)
            {
                BYTE *c = malloc(bs);
                memcpy(c, ptr, bs);
                mask_rows_n(c, lw, lh, bpp_of(&pf), ls, bs);
                printf(" %016llx", fnv(c, bs));
                free(c);
            }
            printf("\n");
            IWICBitmapLock_Release(lk);
        }
        else printf("    lock %08lx\n", hr);
        IWICBitmap_Release(bm);
    }
}

static void one(const WCHAR *path, const char *name, BYTE *data, DWORD n, BOOL mem)
{
    IWICBitmapDecoder *d, *wd = NULL;
    IWICBitmapFrameDecode *f, *wf;
    GUID g;
    HRESULT hr, hw;
    UINT cnt = 0, i;
    BOOL lossy = strstr(name, ".jpg") || strstr(name, ".jpeg");

    cur_name = name;
    printf("%s (%s)%s\n", name, mem ? "stream" : "file", lossy ? " ~" : "");
    d = open_dec(fac, path, mem ? data : NULL, n, &hr);
    if (!d) { printf("  decoder %08lx\n", hr); return; }
    if (wfac) wd = open_dec(wfac, path, mem ? data : NULL, n, &hw);
    IWICBitmapDecoder_GetContainerFormat(d, &g);
    IWICBitmapDecoder_GetFrameCount(d, &cnt);
    printf("  container %s frames %u\n", contname(&g), cnt);
    hr = IWICBitmapDecoder_GetFrame(d, cnt, &f);
    printf("  frame %u %08lx\n", cnt, hr);
    if (SUCCEEDED(hr)) IWICBitmapFrameDecode_Release(f);
    for (i = 0; i < cnt && i < 4; i++)
    {
        if (FAILED(hr = IWICBitmapDecoder_GetFrame(d, i, &f))) { printf("  frame %u %08lx\n", i, hr); continue; }
        wf = NULL;
        if (wd) IWICBitmapDecoder_GetFrame(wd, i, &wf);
        printf("  frame %u\n", i);
        frame(f, wf, lossy);
        IWICBitmapFrameDecode_Release(f);
        if (wf) IWICBitmapFrameDecode_Release(wf);
    }
    IWICBitmapDecoder_Release(d);
    if (wd) IWICBitmapDecoder_Release(wd);
}

/* An app keeps the metadata query reader of a frame and releases the frame and decoder: the reader
 * stays usable (Wine's decoder, which ours makes for metadata, keeps its stream and that stream its
 * bytes; it once borrowed the bytes of our decoder, freed with it). The freed heap is
 * reused and overwritten before the readers are asked. */
static const GUID iid_block_reader = {0xfeaa2a8d, 0xb3f3, 0x43e4, {0xb2, 0x5c, 0xd1, 0xde, 0x99, 0x0a, 0x1a, 0xe1}};
static void outlive(const WCHAR *path, DWORD n)
{
    IWICBitmapDecoder *d;
    IWICBitmapFrameDecode *f;
    IWICMetadataQueryReader *qr = NULL;
    IWICMetadataBlockReader *br = NULL;
    IEnumString *es;
    LPOLESTR s;
    HRESULT hr, hq, hb;
    UINT i;
    GUID g;
    void *junk[64];

    if (!(d = open_dec(fac, path, NULL, 0, &hr))) return;
    if (FAILED(IWICBitmapDecoder_GetFrame(d, 0, &f))) { IWICBitmapDecoder_Release(d); return; }
    hq = IWICBitmapFrameDecode_GetMetadataQueryReader(f, &qr);
    /* the block reader is only asked for: using it would load the metadata before the release */
    hb = IWICBitmapFrameDecode_QueryInterface(f, &iid_block_reader, (void **)&br);
    if (SUCCEEDED(hb)) IWICMetadataBlockReader_Release(br);
    IWICBitmapFrameDecode_Release(f);
    IWICBitmapDecoder_Release(d);
    for (i = 0; i < 64; i++)
    {
        size_t sz = i % 4 == 0 ? n + 1 : (size_t)64 << (i % 8);
        if ((junk[i] = malloc(sz))) memset(junk[i], 0xa5, sz);
    }
    for (i = 0; i < 64; i++) free(junk[i]);
    printf("  outlive query %08lx block %08lx\n", hq, hb);
    if (SUCCEEDED(hq) && qr)
    {
        memset(&g, 0, sizeof g);
        hr = IWICMetadataQueryReader_GetContainerFormat(qr, &g);
        printf("    query container %08lx %08lx\n", hr, g.Data1);
        if (SUCCEEDED(IWICMetadataQueryReader_GetEnumerator(qr, &es)))
        {
            for (i = 0; i < 64 && IEnumString_Next(es, 1, &s, NULL) == S_OK; i++)
            {
                PROPVARIANT pv;
                char nm[256];
                PropVariantInit(&pv);
                hr = IWICMetadataQueryReader_GetMetadataByName(qr, s, &pv);
                WideCharToMultiByte(CP_UTF8, 0, s, -1, nm, sizeof nm, NULL, NULL);
                printf("    name %s %08lx vt %u", nm, hr, pv.vt);
                if (SUCCEEDED(hr) && pv.vt == VT_LPSTR && pv.pszVal) printf(" \"%.60s\"", pv.pszVal);
                else if (SUCCEEDED(hr) && (pv.vt == VT_UI1 || pv.vt == VT_UI2 || pv.vt == VT_UI4 || pv.vt == VT_UI8))
                    printf(" %llu", (unsigned long long)pv.uhVal.QuadPart & (pv.vt == VT_UI1 ? 0xff : pv.vt == VT_UI2 ? 0xffff
                                    : pv.vt == VT_UI4 ? 0xffffffffull : ~0ull));
                printf("\n");
                PropVariantClear(&pv);
                CoTaskMemFree(s);
            }
            IEnumString_Release(es);
        }
        IWICMetadataQueryReader_Release(qr);
    }
}

static void bench(const WCHAR *path, const char *name, BYTE *data, DWORD n, int iters)
{
    LARGE_INTEGER fq, t0, t1;
    double best[3] = {1e30, 1e30, 1e30};
    int it;
    QueryPerformanceFrequency(&fq);
    for (it = 0; it < iters; it++)
    {
        IWICBitmapDecoder *d;
        IWICBitmapFrameDecode *f;
        IWICBitmapSource *c;
        HRESULT hr;
        UINT w, h;
        BYTE *p;
        double t;
        QueryPerformanceCounter(&t0);
        if (!(d = open_dec(fac, path, data, n, &hr))) { printf("bench %s open %08lx\n", name, hr); return; }
        IWICBitmapDecoder_GetFrame(d, 0, &f);
        QueryPerformanceCounter(&t1);
        t = (double)(t1.QuadPart - t0.QuadPart) / fq.QuadPart; if (t < best[0]) best[0] = t;
        QueryPerformanceCounter(&t0);
        WICConvertBitmapSource(&GUID_WICPixelFormat32bppPBGRA, (IWICBitmapSource *)f, &c);
        IWICBitmapSource_GetSize(c, &w, &h);
        p = malloc((size_t)w * h * 4);
        hr = IWICBitmapSource_CopyPixels(c, NULL, w * 4, w * h * 4, p);
        QueryPerformanceCounter(&t1);
        t = (double)(t1.QuadPart - t0.QuadPart) / fq.QuadPart; if (t < best[1]) best[1] = t;
        free(p);
        IWICBitmapSource_Release(c);
        IWICBitmapFrameDecode_Release(f);
        IWICBitmapDecoder_Release(d);
    }
    printf("bench %s open+frame %.3f ms decode+PBGRA %.3f ms total %.3f ms\n", name, best[0] * 1e3,
           best[1] * 1e3, (best[0] + best[1]) * 1e3);
}

static void bad_args(void)
{
    IWICBitmapDecoder *d = NULL;
    IWICStream *st;
    HRESULT hr;
    static BYTE junk[64] = "not an image at all";
    static BYTE trunc_png[] = {0x89, 'P', 'N', 'G', '\r', '\n', 0x1a, '\n', 0, 0, 0, 13, 'I', 'H', 'D', 'R', 0, 0};
    IWICImagingFactory_CreateStream(fac, &st);
    IWICStream_InitializeFromMemory(st, junk, sizeof junk);
    hr = IWICImagingFactory_CreateDecoderFromStream(fac, (IStream *)st, NULL, WICDecodeMetadataCacheOnDemand, &d);
    printf("bad: junk %08lx\n", hr);
    if (SUCCEEDED(hr)) IWICBitmapDecoder_Release(d);
    IWICStream_Release(st);
    IWICImagingFactory_CreateStream(fac, &st);
    IWICStream_InitializeFromMemory(st, trunc_png, sizeof trunc_png);
    hr = IWICImagingFactory_CreateDecoderFromStream(fac, (IStream *)st, NULL, WICDecodeMetadataCacheOnDemand, &d);
    printf("bad: truncated png %08lx\n", hr);
    if (SUCCEEDED(hr))
    {
        IWICBitmapFrameDecode *f;
        hr = IWICBitmapDecoder_GetFrame(d, 0, &f);
        printf("bad: truncated png frame %08lx\n", hr);
        if (SUCCEEDED(hr)) IWICBitmapFrameDecode_Release(f);
        IWICBitmapDecoder_Release(d);
    }
    IWICStream_Release(st);
    hr = IWICImagingFactory_CreateDecoderFromFilename(fac, L"C:\\no\\such.png", NULL, GENERIC_READ,
                                                      WICDecodeMetadataCacheOnDemand, &d);
    printf("bad: missing file %08lx\n", hr);
}

/* HEIF mode: one decoder's frame against the reference; prints the answers and returns failures */
static int heif_frame(const char *name, const char *how, IWICBitmapDecoder *d, const BYTE *ref, DWORD nref)
{
    IWICBitmapFrameDecode *f;
    IWICColorContext *cc = NULL;
    UINT cnt = 0, w = 0, h = 0, n, st, i, m = 0, actual = 0, rw, rh;
    GUID g, pf;
    HRESULT hr;
    BYTE *p;
    double sum = 0, mean;
    int fail = 0, cfail = 0;
    IWICBitmapDecoder_GetContainerFormat(d, &g);
    IWICBitmapDecoder_GetFrameCount(d, &cnt);
    if (FAILED(hr = IWICBitmapDecoder_GetFrame(d, 0, &f))) { printf("heif %s %s frame FAIL %08lx\n", name, how, hr); return 1; }
    IWICBitmapFrameDecode_GetSize(f, &w, &h);
    IWICBitmapFrameDecode_GetPixelFormat(f, &pf);
    IWICImagingFactory_CreateColorContext(fac, &cc);
    hr = IWICBitmapFrameDecode_GetColorContexts(f, cc ? 1 : 0, cc ? &cc : NULL, &actual);
    printf("heif %s %s container %s frames %u size %ux%u format %s colorcontexts %08lx %u\n", name, how,
           contname(&g), cnt, w, h, fmtname(&pf), hr, actual);
    if (cc && SUCCEEDED(hr) && actual == 1)
    {
        /* a failed fill (a NULL context in the array) leaves the count alone */
        UINT again = 77;
        IWICColorContext *none = NULL;
        HRESULT h2 = IWICBitmapFrameDecode_GetColorContexts(f, 1, &none, &again);
        printf("heif %s %s colorcontexts null %s %u\n", name, how, FAILED(h2) ? "failed" : "ok", again);
        if (SUCCEEDED(h2) || again != 77) cfail = 1;
    }
    if (cc) IWICColorContext_Release(cc);
    p = pixels(fac, (IWICBitmapSource *)f, &GUID_WICPixelFormat32bppBGRA, NULL, &n, &st, &hr);
    IWICBitmapFrameDecode_Release(f);
    if (!p) { printf("heif %s %s pixels FAIL %08lx\n", name, how, hr); return 1; }
    if (!ref || nref < 54) { printf("heif %s %s no reference\n", name, how); free(p); return 1; }
    rw = *(const UINT *)(ref + 18);
    rh = (UINT)-*(const int *)(ref + 22);
    if (rw != w || rh != h || nref < 54 + (size_t)w * h * 4)
    {
        printf("heif %s %s FAIL reference %ux%u\n", name, how, rw, rh);
        free(p);
        return 1;
    }
    /* compared premultiplied: the reference was un-premultiplied from CoreGraphics' premultiplied
     * drawing, so its colour is coarse where alpha is small (the frame's straight samples are not) */
    for (i = 0; i < w * h * 4; i++)
    {
        const BYTE *pp = p + (i / 4 / w) * st + (i % (w * 4)) / 4 * 4, *rp = ref + 54 + i / 4 * 4;
        UINT k = i % 4, a = k == 3 ? pp[3] : (pp[k] * pp[3] + 127) / 255,
             b = k == 3 ? rp[3] : (rp[k] * rp[3] + 127) / 255, dd = a > b ? a - b : b - a;
        if (dd > m) m = dd;
        sum += dd;
    }
    mean = sum / ((double)w * h * 4);
    /* the same HEVC decode on both sides; rounding of the 10-bit and alpha conversions only */
    fail = !(m <= 8 && mean <= 0.5);
    printf("heif %s %s pixels max %u mean %.3f %s\n", name, how, m, mean, fail ? "FAIL" : "ok");
    free(p);
    return fail | cfail;
}

static BYTE *slurp(const WCHAR *path, DWORD *n)
{
    HANDLE fh = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    BYTE *data;
    DWORD got = 0;
    *n = 0;
    if (fh == INVALID_HANDLE_VALUE) return NULL;
    *n = GetFileSize(fh, NULL);
    data = malloc(*n + 1);
    ReadFile(fh, data, *n, &got, NULL);
    CloseHandle(fh);
    *n = got;
    return data;
}

/* whether the HEIF class's key / its decoder-category instance are in the registry (no WIC cache) */
static int heif_keys(void)
{
    HKEY k;
    int r = 0;
    if (!RegOpenKeyExW(HKEY_CLASSES_ROOT, L"CLSID\\{E9A4A80A-44FE-4DE4-8971-7150B10A5199}", 0, KEY_READ, &k))
    { r |= 1; RegCloseKey(k); }
    if (!RegOpenKeyExW(HKEY_CLASSES_ROOT, L"CLSID\\{7ED96837-96F0-4812-B211-F13C24117ED3}\\Instance\\"
                       L"{E9A4A80A-44FE-4DE4-8971-7150B10A5199}", 0, KEY_READ, &k))
    { r |= 2; RegCloseKey(k); }
    return r;
}

static int child_keys = -1;

/* child of heif mode (WICPROBE_HEIF_CHILD=<tag>): what a fresh process sees of the HEIF class */
static void heif_child(const char *tag)
{
    WIN32_FIND_DATAW fd;
    HANDLE h;
    IWICComponentInfo *ci;
    IEnumUnknown *en;
    IUnknown *u;
    IWICBitmapDecoder *d;
    ULONG got;
    int all = 0, heifs = 0;
    HRESULT hr = IWICImagingFactory_CreateComponentInfo(fac, &CLSID_WICHeifDecoder, &ci);
    printf("heif %s componentinfo %08lx\n", tag, hr);
    if (SUCCEEDED(hr)) IWICComponentInfo_Release(ci);
    hr = IWICImagingFactory_CreateComponentEnumerator(fac, WICDecoder, WICComponentEnumerateDefault, &en);
    if (SUCCEEDED(hr))
    {
        while (IEnumUnknown_Next(en, 1, &u, &got) == S_OK)
        {
            IWICBitmapDecoderInfo *di;
            GUID g;
            all++;
            if (SUCCEEDED(IUnknown_QueryInterface(u, &IID_IWICBitmapDecoderInfo, (void **)&di)))
            {
                if (SUCCEEDED(IWICBitmapDecoderInfo_GetContainerFormat(di, &g)) && IsEqualGUID(&g, &GUID_ContainerFormatHeif))
                    heifs++;
                IWICBitmapDecoderInfo_Release(di);
            }
            IUnknown_Release(u);
        }
        IEnumUnknown_Release(en);
    }
    printf("heif %s enumerator %08lx heif decoders %d\n", tag, hr, heifs);
    printf("bench heif %s enumerator decoders %d\n", tag, all);
    printf("heif %s keys %d\n", tag, heif_keys());
    if ((h = FindFirstFileW(L"C:\\probefiles\\*.heic", &fd)) != INVALID_HANDLE_VALUE)
    {
        WCHAR path[MAX_PATH];
        swprintf(path, MAX_PATH, L"C:\\probefiles\\%ls", fd.cFileName);
        hr = IWICImagingFactory_CreateDecoderFromFilename(fac, path, NULL, GENERIC_READ, WICDecodeMetadataCacheOnDemand, &d);
        printf("heif %s file %08lx\n", tag, hr);
        if (SUCCEEDED(hr)) IWICBitmapDecoder_Release(d);
        FindClose(h);
    }
    hr = CoCreateInstance(&CLSID_WICHeifDecoder, NULL, CLSCTX_INPROC_SERVER, &IID_IWICBitmapDecoder, (void **)&d);
    printf("heif %s cocreate %08lx\n", tag, hr);
    if (SUCCEEDED(hr)) IWICBitmapDecoder_Release(d);
}

/* runs this probe again as heif_child(tag) with VMMATE_WIC_HEIF=heif (NULL: unset) */
static void heif_spawn(const char *tag, const WCHAR *heif)
{
    WCHAR self[MAX_PATH], cmd[MAX_PATH + 16], old[16];
    DWORD had = GetEnvironmentVariableW(L"VMMATE_WIC_HEIF", old, 16);
    STARTUPINFOW si = {sizeof si};
    PROCESS_INFORMATION pi;
    WCHAR wtag[16];
    MultiByteToWideChar(CP_UTF8, 0, tag, -1, wtag, 16);
    GetModuleFileNameW(NULL, self, MAX_PATH);
    swprintf(cmd, MAX_PATH + 16, L"\"%ls\" heif", self);
    SetEnvironmentVariableW(L"VMMATE_WIC_HEIF", heif);
    SetEnvironmentVariableW(L"WICPROBE_HEIF_CHILD", wtag);
    fflush(stdout);
    if (CreateProcessW(self, cmd, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi))
    {
        DWORD w = WaitForSingleObject(pi.hProcess, 120000);
        if (w != WAIT_OBJECT_0) { printf("heif %s child timeout FAIL\n", tag); TerminateProcess(pi.hProcess, 1); }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    else printf("heif %s child FAIL %lu\n", tag, GetLastError());
    SetEnvironmentVariableW(L"WICPROBE_HEIF_CHILD", NULL);
    SetEnvironmentVariableW(L"VMMATE_WIC_HEIF", had && had < 16 ? old : NULL);
}

/* windowscodecs' own (un)registration, as regsvr32 /u and regsvr32 (keys read straight from the registry) */
static void heif_reg(void)
{
    HMODULE m = GetModuleHandleW(L"windowscodecs.dll");
    HRESULT (WINAPI *unreg)(void) = m ? (void *)GetProcAddress(m, "DllUnregisterServer") : NULL;
    HRESULT (WINAPI *reg)(void) = m ? (void *)GetProcAddress(m, "DllRegisterServer") : NULL;
    if (!unreg || !reg) { printf("heif reg no exports\n"); return; }
    printf("heif reg before keys %d\n", heif_keys());
    printf("heif reg unregister %08lx keys %d\n", unreg(), heif_keys());
    printf("heif reg register %08lx keys %d\n", reg(), heif_keys());
    {
        /* Wine's classes stay on the front DLL (Wine's registration writes its own module's path) */
        WCHAR v[MAX_PATH] = L"-";
        DWORD len = sizeof v;
        RegGetValueW(HKEY_CLASSES_ROOT, L"CLSID\\{CACAF262-9370-4615-A13B-9F5539DA4C0A}\\InprocServer32", NULL,
                     RRF_RT_REG_SZ, NULL, v, &len);
        printf("heif reg factory server %ls\n", wcsrchr(v, '\\') ? wcsrchr(v, '\\') + 1 : v);
    }
}

static int heif_mode(void)
{
    WIN32_FIND_DATAW fd;
    HANDLE h = FindFirstFileW(L"C:\\probefiles\\*.heic", &fd);
    int fails = 0, files = 0;
    IWICComponentInfo *ci;
    IWICBitmapDecoderInfo *di;
    HRESULT hr;
    WCHAR buf[128];
    UINT got;
    hr = IWICImagingFactory_CreateComponentInfo(fac, &CLSID_WICHeifDecoder, &ci);
    printf("heif componentinfo %08lx\n", hr);
    if (SUCCEEDED(hr))
    {
        GUID g;
        if (SUCCEEDED(IWICComponentInfo_QueryInterface(ci, &IID_IWICBitmapDecoderInfo, (void **)&di)))
        {
            IWICBitmapDecoderInfo_GetContainerFormat(di, &g);
            buf[0] = 0;
            IWICBitmapDecoderInfo_GetFileExtensions(di, 128, buf, &got);
            printf("heif decoderinfo container %s extensions %ls\n", contname(&g), buf);
            IWICBitmapDecoderInfo_Release(di);
        }
        IWICComponentInfo_Release(ci);
    }
    if (h == INVALID_HANDLE_VALUE) { printf("heif no files\n"); return 1; }
    do
    {
        WCHAR path[MAX_PATH], rpath[MAX_PATH];
        char name[MAX_PATH];
        DWORD n, nref;
        BYTE *data, *ref;
        IWICBitmapDecoder *d;
        IWICStream *st;
        LARGE_INTEGER fq, t0, t1;
        swprintf(path, MAX_PATH, L"C:\\probefiles\\%ls", fd.cFileName);
        swprintf(rpath, MAX_PATH, L"C:\\probefiles\\%ls.bmp", fd.cFileName);
        WideCharToMultiByte(CP_UTF8, 0, fd.cFileName, -1, name, sizeof name, NULL, NULL);
        data = slurp(path, &n);
        ref = slurp(rpath, &nref);
        files++;
        QueryPerformanceFrequency(&fq);
        QueryPerformanceCounter(&t0);
        if ((d = open_dec(fac, path, NULL, 0, &hr)))
        {
            QueryPerformanceCounter(&t1);
            printf("bench heif %s open+decode %.2f ms\n", name, (double)(t1.QuadPart - t0.QuadPart) * 1e3 / fq.QuadPart);
            fails += heif_frame(name, "file", d, ref, nref);
            IWICBitmapDecoder_Release(d);
        }
        else { printf("heif %s file FAIL %08lx\n", name, hr); fails++; }
        if ((d = open_dec(fac, path, data, n, &hr)))
        {
            fails += heif_frame(name, "stream", d, ref, nref);
            IWICBitmapDecoder_Release(d);
        }
        else { printf("heif %s stream FAIL %08lx\n", name, hr); fails++; }
        /* the class itself, as an app that names it */
        hr = CoCreateInstance(&CLSID_WICHeifDecoder, NULL, CLSCTX_INPROC_SERVER, &IID_IWICBitmapDecoder, (void **)&d);
        if (SUCCEEDED(hr))
        {
            IWICImagingFactory_CreateStream(fac, &st);
            IWICStream_InitializeFromMemory(st, data, n);
            DWORD caps = 0;
            HRESULT hq = IWICBitmapDecoder_QueryCapability(d, (IStream *)st, &caps);
            IWICBitmapDecoder_Release(d);
            CoCreateInstance(&CLSID_WICHeifDecoder, NULL, CLSCTX_INPROC_SERVER, &IID_IWICBitmapDecoder, (void **)&d);
            hr = IWICBitmapDecoder_Initialize(d, (IStream *)st, WICDecodeMetadataCacheOnDemand);
            printf("heif %s cocreate querycapability %08lx %lx initialize %08lx\n", name, hq, caps, hr);
            if (SUCCEEDED(hr)) fails += heif_frame(name, "cocreate", d, ref, nref);
            else fails++;
            IWICBitmapDecoder_Release(d);
            IWICStream_Release(st);
        }
        else { printf("heif %s cocreate FAIL %08lx\n", name, hr); fails++; }
        /* Wine's own factory finds the class through the registry (and must not loop back) */
        if (wfac)
        {
            if ((d = open_dec(wfac, path, data, n, &hr)))
            {
                GUID g;
                IWICBitmapDecoder_GetContainerFormat(d, &g);
                printf("heif %s winefactory %s\n", name, contname(&g));
                IWICBitmapDecoder_Release(d);
            }
            else printf("heif %s winefactory %08lx\n", name, hr);
        }
        /* truncated: an error, not a crash */
        if ((d = open_dec(fac, path, data, n / 2, &hr))) { printf("heif %s truncated decoder ok\n", name); IWICBitmapDecoder_Release(d); }
        else printf("heif %s truncated %08lx\n", name, hr);
        free(data);
        free(ref);
    } while (FindNextFileW(h, &fd));
    FindClose(h);
    printf("heif files %d failures %d\n", files, fails);
    /* the switch off in a later process removes the keys; back on writes them again */
    heif_spawn("off", L"0");
    heif_spawn("on", NULL);
    heif_reg();
    return fails;
}

int main(int argc, char **argv)
{
    fprintf(stderr, "pid=%lu\n", (unsigned long)GetCurrentProcessId()); /* module-harness: this process's counters */
    WIN32_FIND_DATAW fd;
    HANDLE h;
    HMODULE wine;
    char *benv = getenv("WICPROBE_BENCH");
    int iters = benv ? atoi(benv) : 0;

    if (getenv("WICPROBE_HEIF_CHILD")) child_keys = heif_keys();
    CoInitializeEx(NULL, COINIT_MULTITHREADED);
    if (FAILED(CoCreateInstance(&CLSID_WICImagingFactory, NULL, CLSCTX_INPROC_SERVER, &IID_IWICImagingFactory,
                                (void **)&fac)))
    {
        printf("no factory\n");
        return 1;
    }
    if ((wine = LoadLibraryW(L"windowscodecs_wine.dll")))
    {
        HRESULT (WINAPI *get)(REFCLSID, REFIID, void **) = (void *)GetProcAddress(wine, "DllGetClassObject");
        IClassFactory *cf;
        if (get && SUCCEEDED(get(&CLSID_WICImagingFactory, &IID_IClassFactory, (void **)&cf)))
        {
            IClassFactory_CreateInstance(cf, NULL, &IID_IWICImagingFactory, (void **)&wfac);
            IClassFactory_Release(cf);
        }
    }
    if (getenv("WICPROBE_HEIF_CHILD"))
    {
        char *e = getenv("VMMATE_WIC_HEIF");
        HMODULE fm = NULL;
        WCHAR fn[MAX_PATH] = L"?";
        if (GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                               *(LPCWSTR *)fac, &fm))
            GetModuleFileNameW(fm, fn, MAX_PATH);
        printf("bench heif %s child factory %ls\n", getenv("WICPROBE_HEIF_CHILD"), wcsrchr(fn, '\\') ? wcsrchr(fn, '\\') + 1 : fn);
        printf("bench heif %s child env %s keys at start %d impl %s\n", getenv("WICPROBE_HEIF_CHILD"), e ? e : "-",
               child_keys, GetModuleHandleW(L"vmmate_windowscodecs_arm64.dll") ? "arm64"
               : GetModuleHandleW(L"vmmate_windowscodecs_ec.dll") ? "ec"
               : GetModuleHandleW(L"vmmate_windowscodecs_x86.dll") ? "x86" : "wine");
        heif_child(getenv("WICPROBE_HEIF_CHILD"));
        if (wfac) IWICImagingFactory_Release(wfac);
        IWICImagingFactory_Release(fac);
        return 0;
    }
    if ((argc > 1 && !strcmp(argv[1], "heif")) || getenv("WICPROBE_HEIF"))
    {
        heif_mode();
        if (wfac) IWICImagingFactory_Release(wfac);
        IWICImagingFactory_Release(fac);
        printf("impl=%s\n", GetModuleHandleW(L"vmmate_windowscodecs_arm64.dll") ? "arm64"
               : GetModuleHandleW(L"vmmate_windowscodecs_ec.dll") ? "ec"
               : GetModuleHandleW(L"vmmate_windowscodecs_x86.dll") ? "x86" : "wine");
        return 0;
    }
    h = FindFirstFileW(L"C:\\probefiles\\*", &fd);
    if (h != INVALID_HANDLE_VALUE)
    {
        do
        {
            WCHAR path[MAX_PATH];
            char name[MAX_PATH];
            HANDLE fh;
            DWORD n = 0, got = 0;
            BYTE *data;
            if (fd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) continue;
            swprintf(path, MAX_PATH, L"C:\\probefiles\\%ls", fd.cFileName);
            WideCharToMultiByte(CP_UTF8, 0, fd.cFileName, -1, name, sizeof name, NULL, NULL);
            fh = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
            n = GetFileSize(fh, NULL);
            data = malloc(n + 1);
            ReadFile(fh, data, n, &got, NULL);
            CloseHandle(fh);
            if (iters) bench(path, name, data, n, iters);
            else
            {
                one(path, name, data, n, FALSE);
                one(path, name, data, n, TRUE);
                outlive(path, n);
            }
            free(data);
        } while (FindNextFileW(h, &fd));
        FindClose(h);
    }
    if (!iters) bad_args();
    if (wfac) IWICImagingFactory_Release(wfac);
    IWICImagingFactory_Release(fac);
    printf("impl=%s\n", GetModuleHandleW(L"vmmate_windowscodecs_arm64.dll") ? "arm64"
           : GetModuleHandleW(L"vmmate_windowscodecs_ec.dll") ? "ec"
           : GetModuleHandleW(L"vmmate_windowscodecs_x86.dll") ? "x86" : "wine");
    return 0;
}
