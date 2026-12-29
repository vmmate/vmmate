/* WIC decoder differential fuzz target (scripts/diff-fuzz.py; protocol: dfz.h): vmmate's
 * windowscodecs (crates/vmmate-wic: PNG, JPEG, BMP decoders, the imaging factory, pixel format conversion)
 * against Wine's (VMMATE_WINDOWSCODECS_WINE=*), in separate processes.
 * Cases are mutated seed images (C:\dfzseeds: tests/engine/wic/gen-corpus.py and jpeg-corpus.c, files up to
 * 16 KB): byte flips, edge values, truncation, duplicated or inserted runs. The first 4 bytes of a case are
 * the decode parameters (how the decoder is made, the conversion target, the copy rectangle and stride), the
 * rest is the file. Recorded: every HRESULT, container format, frame count, size, pixel format, resolution,
 * and the hash of CopyPixels on the frame and on a converted copy (full and a sub-rectangle). */
#define DFZ_GEN
#define DFZ_CASE_MAX 32768
#define COBJMACROS
#include "dfz.h"
#include <objbase.h>
#include <wincodec.h>

static IWICImagingFactory *fac;
static struct { uint8_t *p; size_t n; } seeds[256];
static int nseeds;
static HRESULT init_hr;

static const GUID CLSID_Fac = { 0xcacaf262, 0x9370, 0x4615, { 0xa1, 0x3b, 0x9f, 0x55, 0x39, 0xda, 0x4c, 0x0a } };
static const GUID IID_Fac = { 0xec5ec8a9, 0xc395, 0x4314, { 0x9c, 0x77, 0x54, 0xd7, 0xa9, 0x35, 0xff, 0x70 } };
static const GUID FMT_BGRA = { 0x6fddc324, 0x4e03, 0x4bfe, { 0xb1, 0x85, 0x3d, 0x77, 0x76, 0x8d, 0xc9, 0x0f } };
static const GUID FMT_PBGRA = { 0x6fddc324, 0x4e03, 0x4bfe, { 0xb1, 0x85, 0x3d, 0x77, 0x76, 0x8d, 0xc9, 0x10 } };
static const GUID FMT_BGR = { 0x6fddc324, 0x4e03, 0x4bfe, { 0xb1, 0x85, 0x3d, 0x77, 0x76, 0x8d, 0xc9, 0x0c } };
static const GUID FMT_GRAY8 = { 0x6fddc324, 0x4e03, 0x4bfe, { 0xb1, 0x85, 0x3d, 0x77, 0x76, 0x8d, 0xc9, 0x08 } };
static const GUID FMT_RGBA64 = { 0x6fddc324, 0x4e03, 0x4bfe, { 0xb1, 0x85, 0x3d, 0x77, 0x76, 0x8d, 0xc9, 0x16 } };
static const GUID *const TARGETS[] = { &FMT_BGRA, &FMT_PBGRA, &FMT_BGR, &FMT_GRAY8, &FMT_RGBA64 };
static const UINT TBPP[] = { 32, 32, 24, 8, 64 };

static void dfz_init(void)
{
    WIN32_FIND_DATAA fd;
    HANDLE h = FindFirstFileA("C:\\dfzseeds\\*", &fd);
    init_hr = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    init_hr = CoCreateInstance(&CLSID_Fac, NULL, CLSCTX_INPROC_SERVER, &IID_Fac, (void **)&fac);
    if (h == INVALID_HANDLE_VALUE) return;
    do
    {
        char path[MAX_PATH];
        FILE *f;
        if (fd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY || fd.nFileSizeLow > 16384 || nseeds >= 256) continue;
        snprintf(path, sizeof(path), "C:\\dfzseeds\\%s", fd.cFileName);
        if (!(f = fopen(path, "rb"))) continue;
        seeds[nseeds].p = malloc(fd.nFileSizeLow);
        seeds[nseeds].n = fread(seeds[nseeds].p, 1, fd.nFileSizeLow, f);
        fclose(f);
        if (seeds[nseeds].n) nseeds++;
    } while (FindNextFileA(h, &fd));
    FindClose(h);
}

static size_t dfz_gen(uint64_t seed, uint64_t idx, uint8_t *buf, size_t cap)
{
    uint64_t s = seed * 0x9e3779b97f4a7c15ull ^ (idx + 1) * 0xd1b54a32d192ed03ull;
    size_t n, k, muts, i;
    int si;
    for (i = 0; i < 4; i++) buf[i] = (uint8_t)dfz_mix(&s);
    if (!nseeds) return 4;
    si = (int)(dfz_mix(&s) % nseeds);
    n = seeds[si].n < cap - 4 ? seeds[si].n : cap - 4;
    memcpy(buf + 4, seeds[si].p, n);
    muts = dfz_mix(&s) % 5; /* 0: the seed as it is */
    for (k = 0; k < muts && n > 1; k++)
    {
        uint64_t r = dfz_mix(&s);
        size_t at = (size_t)((r >> 8) % n);
        switch (r & 7)
        {
        case 0: case 1: buf[4 + at] ^= (uint8_t)(1u << ((r >> 40) & 7)); break;
        case 2: { static const uint8_t E[] = { 0, 0xff, 0x7f, 0x80, 1 }; buf[4 + at] = E[(r >> 40) % 5]; break; }
        case 3: n = at + 1; break; /* truncate */
        case 4: { /* overwrite a 4-byte run with an edge value (lengths, sizes) */
            static const uint32_t V[] = { 0, 0xffffffff, 0x7fffffff, 0x10000, 1 };
            uint32_t v = V[(r >> 40) % 5];
            if (at + 4 <= n) memcpy(buf + 4 + at, &v, 4);
            break; }
        case 5: { /* duplicate a run */
            size_t len = 1 + (r >> 48) % 64, from = (r >> 20) % n;
            if (from + len <= n && n + len <= cap - 4)
            {
                memmove(buf + 4 + at + len, buf + 4 + at, n - at);
                /* the source may overlap the gap (from < at < from + len): memmove */
                memmove(buf + 4 + at, buf + 4 + from + (from >= at ? len : 0), len);
                n += len;
            }
            break; }
        default: { /* random bytes */
            size_t len = 1 + (r >> 48) % 16, j;
            for (j = 0; j < len && at + j < n; j++) buf[4 + at + j] = (uint8_t)dfz_mix(&s);
            break; }
        }
    }
    return 4 + n;
}

static uint64_t guid_hash(const GUID *g) { return dfz_fnv(DFZ_FNV0, g, sizeof(*g)) & 0xffffffff; }

static void copy(const char *tag, IWICBitmapSource *src, UINT w, UINT h, UINT bpp, uint8_t p2, uint8_t p3)
{
    UINT stride = (w * bpp + 7) / 8, size;
    WICRect rc = { 0, 0, (INT)w, (INT)h };
    WICRect *prc = NULL;
    uint8_t *buf;
    HRESULT hr;
    if ((uint64_t)w * h * 8 > 64u << 20) { dfz_rec("%s big", tag); return; }
    if (p2 & 1) /* a sub-rectangle */
    {
        rc.X = w ? (p2 >> 1) % w : 0; rc.Y = h ? (p3 & 31) % h : 0;
        rc.Width = (INT)(w - rc.X) > 1 ? 1 + (p3 >> 5) % (w - rc.X) : 1;
        rc.Height = (INT)(h - rc.Y) > 1 ? 1 + (p2 >> 4) % (h - rc.Y) : 1;
        prc = &rc;
        stride = (rc.Width * bpp + 7) / 8;
    }
    if (p3 & 0x10) stride += 4 + (p3 & 3); /* a padded stride */
    size = stride * (prc ? rc.Height : h);
    if ((p2 & 0x6) == 0x6 && size) size--; /* one byte short: WINCODEC_ERR_INSUFFICIENTBUFFER */
    buf = malloc(size + 16);
    if (!buf) { dfz_rec("%s nomem", tag); return; }
    memset(buf, 0xcd, size + 16);
    hr = IWICBitmapSource_CopyPixels(src, prc, stride, size, buf);
    dfz_rec("%s copy %d,%d %dx%d b%u s%u n%u = %lx", tag, rc.X, rc.Y, rc.Width, rc.Height, bpp, stride, size, hr);
    if (FAILED(hr)) dfz_rec("%s px -", tag);
    else
    {
        /* the hash, and the means of 16 equal runs of the buffer: lossy decoders (JPEG's IDCT and upsampling)
         * differ by a few levels between implementations, which the driver's rule tells from a real error;
         * a buffer under 16 bytes gives each byte as its own run */
        char g[16 * 4 + 1];
        size_t k, at = 0, runs = size < 16 ? size : 16, run = size < 16 ? 1 : size / 16;
        g[0] = 0;
        for (k = 0; k < runs; k++)
        {
            size_t j;
            uint64_t sum = 0;
            for (j = 0; j < run; j++) sum += buf[k * run + j];
            at += snprintf(g + at, sizeof(g) - at, "%s%u", k ? "," : "", (unsigned)(sum / run));
        }
        dfz_rec("%s px #%016llx g=%s", tag, (unsigned long long)dfz_fnv(DFZ_FNV0, buf, size), g);
    }
    dfz_rec("%s tail %d", tag, buf[size] != 0xcd);
    free(buf);
}

static void dfz_case(dfz_in *in)
{
    uint8_t p0 = dfz_u8(in), p1 = dfz_u8(in), p2 = dfz_u8(in), p3 = dfz_u8(in);
    IWICStream *st = NULL;
    IWICBitmapDecoder *dec = NULL;
    IWICBitmapFrameDecode *fr = NULL;
    IWICFormatConverter *cv = NULL;
    HRESULT hr;
    UINT w = 0, h = 0, count = 0;
    GUID g;
    double dx = 0, dy = 0;
    if (!fac) { dfz_rec("nofactory %lx", init_hr); return; }
    hr = IWICImagingFactory_CreateStream(fac, &st);
    if (FAILED(hr)) { dfz_rec("stream %lx", hr); return; }
    hr = IWICStream_InitializeFromMemory(st, (BYTE *)in->p + in->i, (DWORD)(in->n - in->i));
    dfz_rec("init %lx", hr);
    hr = IWICImagingFactory_CreateDecoderFromStream(fac, (IStream *)st, NULL,
                                                    (p0 & 1) ? WICDecodeMetadataCacheOnLoad : WICDecodeMetadataCacheOnDemand,
                                                    &dec);
    dfz_rec("decoder %lx", hr);
    if (FAILED(hr)) goto out;
    hr = IWICBitmapDecoder_GetContainerFormat(dec, &g);
    dfz_rec("container %lx %08llx", hr, SUCCEEDED(hr) ? (unsigned long long)guid_hash(&g) : 0ull);
    if (in->n - in->i >= 26 && !memcmp(in->p + in->i, "BM", 2))
    {
        /* from the case's bytes, so both arms record the same items: the BMP header's compression
         * (biCompression, BITMAPINFOHEADER and later only) for the driver's RLE rule, and whether an
         * uncompressed or bitfields frame's pixels run past the end of the file (bfOffBits + rows), which
         * ours does not take and Wine's decoder serves, for wic-conv-source-error */
        const uint8_t *b = in->p + in->i;
        uint64_t n = in->n - in->i, w = 0, rows = 0, bpp = 0, row;
        uint32_t hs, off, c = 0;
        int ok = 0;
        memcpy(&off, b + 10, 4);
        memcpy(&hs, b + 14, 4);
        if (hs >= 40 && n >= 34)
        {
            int32_t w32, h32;
            uint16_t bp;
            memcpy(&w32, b + 18, 4);
            memcpy(&h32, b + 22, 4);
            memcpy(&bp, b + 28, 2);
            memcpy(&c, b + 30, 4);
            dfz_rec("bmpc %u", c);
            ok = w32 >= 0;
            w = (uint64_t)(w32 < 0 ? 0 : w32);
            rows = h32 < 0 ? (uint64_t)(-(int64_t)h32) : (uint64_t)h32;
            bpp = bp;
        }
        else if (hs == 12)
        {
            uint16_t w16, h16, bp;
            memcpy(&w16, b + 18, 2);
            memcpy(&h16, b + 20, 2);
            memcpy(&bp, b + 24, 2);
            ok = 1;
            w = w16;
            rows = h16;
            bpp = bp;
        }
        if (ok && (c == 0 || c == 3))
        {
            row = (w * bpp + 31) / 32 * 4; /* w < 2^31, bpp < 2^16: no wrap */
            dfz_rec("bmpeof %d", off > n || (rows && row > (n - off) / rows));
        }
    }
    hr = IWICBitmapDecoder_GetFrameCount(dec, &count);
    dfz_rec("frames %lx %u", hr, count);
    hr = IWICBitmapDecoder_GetFrame(dec, (p0 & 2) && count > 1 ? count - 1 : 0, &fr);
    dfz_rec("frame %lx", hr);
    if (FAILED(hr)) goto out;
    hr = IWICBitmapFrameDecode_GetSize(fr, &w, &h);
    dfz_rec("size %lx %ux%u", hr, w, h);
    hr = IWICBitmapFrameDecode_GetPixelFormat(fr, &g);
    dfz_rec("format %lx %08llx", hr, SUCCEEDED(hr) ? (unsigned long long)guid_hash(&g) : 0ull);
    hr = IWICBitmapFrameDecode_GetResolution(fr, &dx, &dy);
    dfz_rec("res %lx %.2f %.2f", hr, dx, dy);
    if (p0 & 4)
    {
        /* the frame's own format: bits per pixel from the component info would need more COM; copy as 32 bpp
         * when the format is a 32-bit one, else skip (the converted copy below covers the pixels) */
        if (!memcmp(&g, &FMT_BGRA, sizeof(g)) || !memcmp(&g, &FMT_PBGRA, sizeof(g))) copy("native", (IWICBitmapSource *)fr, w, h, 32, p2, p3);
        else if (!memcmp(&g, &FMT_BGR, sizeof(g))) copy("native", (IWICBitmapSource *)fr, w, h, 24, p2, p3);
        else if (!memcmp(&g, &FMT_GRAY8, sizeof(g))) copy("native", (IWICBitmapSource *)fr, w, h, 8, p2, p3);
    }
    hr = IWICImagingFactory_CreateFormatConverter(fac, &cv);
    if (FAILED(hr)) { dfz_rec("conv %lx", hr); goto out; }
    {
        int t = (p1 & 0x7f) % 5;
        hr = IWICFormatConverter_Initialize(cv, (IWICBitmapSource *)fr, TARGETS[t], WICBitmapDitherTypeNone, NULL, 0.0,
                                            WICBitmapPaletteTypeCustom);
        dfz_rec("convinit %d %lx", t, hr);
        if (SUCCEEDED(hr)) copy("conv", (IWICBitmapSource *)cv, w, h, TBPP[t], p2, p3);
    }
out:
    if (cv) IWICFormatConverter_Release(cv);
    if (fr) IWICBitmapFrameDecode_Release(fr);
    if (dec) IWICBitmapDecoder_Release(dec);
    if (st) IWICStream_Release(st);
}
