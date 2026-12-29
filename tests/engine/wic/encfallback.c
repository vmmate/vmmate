/*
 * vmmate windowscodecs (crates/vmmate-wic): encoder checks Wine's own tests do not make.
 * Built and run by scripts/wic-linux-wt.sh as the unit "encfallback", in every mode; checks that only
 * hold for our encoders (VMMATE_WIC2=1) are made only there.
 *
 * - Encoder frames answer QueryInterface for IWICMetadataBlockWriter (not BMP) and refuse
 *   IWICMetadataBlockReader, as Wine's encoder.c does.
 * - The handoff to Wine's encoder: a TIFF frame with TiffCompressionMethod CCITT3 and a JPEG frame
 *   in 32bppCMYK are written by Wine's encoder (replayed); the files decode.
 * - TIFF frames are written at their own Commit; a later frame our encoder cannot write fails
 *   (Wine's encoder cannot take over a begun file).
 * - BMP WritePixels checks the caller's stride and buffer size.
 */

#include <stdarg.h>
#include <windows.h>
#include <wincodec.h>
#include <wincodecsdk.h>
#include "wine/test.h"

static BOOL ours;

static IStream *new_stream(void)
{
    IStream *s = NULL;
    HRESULT hr = CreateStreamOnHGlobal(NULL, TRUE, &s);
    ok(hr == S_OK, "CreateStreamOnHGlobal %#lx\n", hr);
    return s;
}

static IWICBitmapEncoder *new_encoder(const CLSID *cls, IStream *s)
{
    IWICBitmapEncoder *e = NULL;
    HRESULT hr = CoCreateInstance(cls, NULL, CLSCTX_INPROC_SERVER, &IID_IWICBitmapEncoder, (void **)&e);
    ok(hr == S_OK, "CoCreateInstance %#lx\n", hr);
    if (e)
    {
        hr = IWICBitmapEncoder_Initialize(e, s, WICBitmapEncoderNoCache);
        ok(hr == S_OK, "Initialize %#lx\n", hr);
    }
    return e;
}

static void set_option(IPropertyBag2 *bag, const WCHAR *name, BYTE v)
{
    PROPBAG2 p = {0};
    VARIANT var;
    HRESULT hr;
    VariantInit(&var);
    p.pstrName = (LPOLESTR)name;
    V_VT(&var) = VT_UI1;
    V_UI1(&var) = v;
    hr = IPropertyBag2_Write(bag, 1, &p, &var);
    ok(hr == S_OK, "Write %s %#lx\n", wine_dbgstr_w(name), hr);
}

static void test_block_reader_refused(void)
{
    static const struct { const CLSID *cls; BOOL writer; const char *name; } t[] = {
        { &CLSID_WICPngEncoder, TRUE, "PNG" },
        { &CLSID_WICJpegEncoder, TRUE, "JPEG" },
        { &CLSID_WICTiffEncoder, TRUE, "TIFF" },
        { &CLSID_WICBmpEncoder, FALSE, "BMP" },
    };
    unsigned int i;

    for (i = 0; i < ARRAY_SIZE(t); i++)
    {
        IStream *s = new_stream();
        IWICBitmapEncoder *e = new_encoder(t[i].cls, s);
        IWICBitmapFrameEncode *f = NULL, *f2;
        IWICMetadataBlockWriter *bw = NULL;
        IWICMetadataBlockReader *br = (void *)0xdeadbeef;
        HRESULT hr;

        hr = IWICBitmapEncoder_CreateNewFrame(e, &f, NULL);
        ok(hr == S_OK, "%s: CreateNewFrame %#lx\n", t[i].name, hr);
        hr = IWICBitmapFrameEncode_QueryInterface(f, &IID_IWICMetadataBlockWriter, (void **)&bw);
        ok(hr == (t[i].writer ? S_OK : E_NOINTERFACE), "%s: block writer %#lx\n", t[i].name, hr);
        hr = IWICBitmapFrameEncode_QueryInterface(f, &IID_IWICMetadataBlockReader, (void **)&br);
        ok(hr == E_NOINTERFACE && !br, "%s: block reader %#lx %p\n", t[i].name, hr, br);
        if (bw)
        {
            br = (void *)0xdeadbeef;
            hr = IWICMetadataBlockWriter_QueryInterface(bw, &IID_IWICMetadataBlockReader, (void **)&br);
            ok(hr == E_NOINTERFACE && !br, "%s: block reader from writer %#lx %p\n", t[i].name, hr, br);
            hr = IWICMetadataBlockWriter_QueryInterface(bw, &IID_IWICBitmapFrameEncode, (void **)&f2);
            ok(hr == S_OK && f2 == f, "%s: frame from writer %#lx\n", t[i].name, hr);
            if (hr == S_OK) IWICBitmapFrameEncode_Release(f2);
            IWICMetadataBlockWriter_Release(bw);
        }
        hr = IWICBitmapFrameEncode_QueryInterface(f, &IID_IWICMetadataBlockReader, NULL);
        ok(hr == E_INVALIDARG || hr == E_POINTER, "%s: NULL out %#lx\n", t[i].name, hr);
        IWICBitmapFrameEncode_Release(f);
        IWICBitmapEncoder_Release(e);
        IStream_Release(s);
    }
}

/* One BlackWhite (or 24bppBGR) frame w x h; returns the frame's Commit result. */
static HRESULT write_frame(IWICBitmapEncoder *e, BYTE compression, const GUID *fmt, UINT w, UINT h, const BYTE *px, UINT stride)
{
    IWICBitmapFrameEncode *f = NULL;
    IPropertyBag2 *bag = NULL;
    GUID g = *fmt;
    HRESULT hr;

    hr = IWICBitmapEncoder_CreateNewFrame(e, &f, &bag);
    ok(hr == S_OK, "CreateNewFrame %#lx\n", hr);
    if (hr != S_OK) return hr;
    set_option(bag, L"TiffCompressionMethod", compression);
    hr = IWICBitmapFrameEncode_Initialize(f, bag);
    ok(hr == S_OK, "Initialize %#lx\n", hr);
    hr = IWICBitmapFrameEncode_SetSize(f, w, h);
    ok(hr == S_OK, "SetSize %#lx\n", hr);
    hr = IWICBitmapFrameEncode_SetPixelFormat(f, &g);
    ok(hr == S_OK && IsEqualGUID(&g, fmt), "SetPixelFormat %#lx %s\n", hr, wine_dbgstr_guid(&g));
    hr = IWICBitmapFrameEncode_WritePixels(f, h, stride, stride * h, (BYTE *)px);
    ok(hr == S_OK, "WritePixels %#lx\n", hr);
    hr = IWICBitmapFrameEncode_Commit(f);
    IPropertyBag2_Release(bag);
    IWICBitmapFrameEncode_Release(f);
    return hr;
}

static void check_frames(IStream *s, const GUID *fmt, UINT n, UINT w, UINT h, const BYTE *px, UINT stride, const char *name)
{
    IWICBitmapDecoder *d = NULL;
    IWICBitmapFrameDecode *f;
    LARGE_INTEGER zero = {{0}};
    BYTE buf[4096];
    UINT i, count = 0, fw, fh;
    GUID g;
    HRESULT hr;

    hr = CoCreateInstance(&CLSID_WICTiffDecoder, NULL, CLSCTX_INPROC_SERVER, &IID_IWICBitmapDecoder, (void **)&d);
    ok(hr == S_OK, "%s: decoder %#lx\n", name, hr);
    if (!d) return;
    IStream_Seek(s, zero, STREAM_SEEK_SET, NULL);
    hr = IWICBitmapDecoder_Initialize(d, s, WICDecodeMetadataCacheOnDemand);
    ok(hr == S_OK, "%s: decoder Initialize %#lx\n", name, hr);
    hr = IWICBitmapDecoder_GetFrameCount(d, &count);
    ok(hr == S_OK && count == n, "%s: %u frames, %#lx\n", name, count, hr);
    for (i = 0; i < count && i < n; i++)
    {
        hr = IWICBitmapDecoder_GetFrame(d, i, &f);
        ok(hr == S_OK, "%s: GetFrame %u %#lx\n", name, i, hr);
        if (hr != S_OK) continue;
        IWICBitmapFrameDecode_GetSize(f, &fw, &fh);
        ok(fw == w && fh == h, "%s: frame %u is %ux%u\n", name, i, fw, fh);
        IWICBitmapFrameDecode_GetPixelFormat(f, &g);
        ok(IsEqualGUID(&g, fmt), "%s: frame %u format %s\n", name, i, wine_dbgstr_guid(&g));
        hr = IWICBitmapFrameDecode_CopyPixels(f, NULL, stride, stride * h, buf);
        ok(hr == S_OK && !memcmp(buf, px, stride * h), "%s: frame %u pixels differ (%#lx)\n", name, i, hr);
        IWICBitmapFrameDecode_Release(f);
    }
    IWICBitmapDecoder_Release(d);
}

static void test_tiff_ccitt_handoff(void)
{
    BYTE px[8 * 8];
    IStream *s = new_stream();
    IWICBitmapEncoder *e = new_encoder(&CLSID_WICTiffEncoder, s);
    HRESULT hr;
    UINT i;

    for (i = 0; i < sizeof(px); i++) px[i] = (BYTE)(i * 37 + 11);
    hr = write_frame(e, WICTiffCompressionCCITT3, &GUID_WICPixelFormatBlackWhite, 64, 8, px, 8);
    ok(hr == S_OK, "CCITT3 frame Commit %#lx\n", hr);
    hr = IWICBitmapEncoder_Commit(e);
    ok(hr == S_OK, "encoder Commit %#lx\n", hr);
    check_frames(s, &GUID_WICPixelFormatBlackWhite, 1, 64, 8, px, 8, "CCITT3");
    IWICBitmapEncoder_Release(e);
    IStream_Release(s);
}

/* VMMATE_WIC2 only: a Wine-only format (64bppPRGBA) after a written frame negotiates our nearest
 * one, 64bppRGBA (Wine's encoder cannot take over a begun file); the file decodes with both frames */
static void test_tiff_prgba_after_written_frame(void)
{
    BYTE px[24 * 3 * 10], wide[4 * 8 * 4];
    IStream *s = new_stream();
    IWICBitmapEncoder *e = new_encoder(&CLSID_WICTiffEncoder, s);
    IWICBitmapFrameEncode *f = NULL;
    IWICBitmapDecoder *d = NULL;
    LARGE_INTEGER zero = {{0}};
    GUID g = GUID_WICPixelFormat64bppPRGBA;
    UINT i, n = 0;
    HRESULT hr;

    for (i = 0; i < sizeof(px); i++) px[i] = (BYTE)(i * 3);
    for (i = 0; i < sizeof(wide); i++) wide[i] = (BYTE)i;
    hr = write_frame(e, WICTiffCompressionLZW, &GUID_WICPixelFormat24bppBGR, 24, 10, px, 72);
    ok(hr == S_OK, "first frame Commit %#lx\n", hr);
    hr = IWICBitmapEncoder_CreateNewFrame(e, &f, NULL);
    ok(hr == S_OK, "CreateNewFrame %#lx\n", hr);
    if (f)
    {
        hr = IWICBitmapFrameEncode_Initialize(f, NULL);
        ok(hr == S_OK, "Initialize %#lx\n", hr);
        hr = IWICBitmapFrameEncode_SetSize(f, 4, 4);
        ok(hr == S_OK, "SetSize %#lx\n", hr);
        hr = IWICBitmapFrameEncode_SetPixelFormat(f, &g);
        ok(hr == S_OK, "64bppPRGBA after a written frame %#lx\n", hr);
        ok(IsEqualGUID(&g, &GUID_WICPixelFormat64bppRGBA), "negotiated %s\n", wine_dbgstr_guid(&g));
        hr = IWICBitmapFrameEncode_WritePixels(f, 4, 32, sizeof(wide), wide);
        ok(hr == S_OK, "WritePixels %#lx\n", hr);
        hr = IWICBitmapFrameEncode_Commit(f);
        ok(hr == S_OK, "second frame Commit %#lx\n", hr);
        IWICBitmapFrameEncode_Release(f);
    }
    hr = IWICBitmapEncoder_Commit(e);
    ok(hr == S_OK, "encoder Commit %#lx\n", hr);
    IWICBitmapEncoder_Release(e);
    hr = CoCreateInstance(&CLSID_WICTiffDecoder, NULL, CLSCTX_INPROC_SERVER, &IID_IWICBitmapDecoder, (void **)&d);
    if (d)
    {
        IStream_Seek(s, zero, STREAM_SEEK_SET, NULL);
        hr = IWICBitmapDecoder_Initialize(d, s, WICDecodeMetadataCacheOnDemand);
        ok(hr == S_OK, "decoder Initialize %#lx\n", hr);
        IWICBitmapDecoder_GetFrameCount(d, &n);
        ok(n == 2, "frames %u\n", n);
        IWICBitmapDecoder_Release(d);
    }
    IStream_Release(s);
}

static void test_tiff_streamed_frames(void)
{
    static const BYTE methods[] = { WICTiffCompressionNone, WICTiffCompressionLZW, WICTiffCompressionZIP,
                                    WICTiffCompressionDontCare };
    BYTE px[24 * 3 * 10];
    IStream *s = new_stream();
    IWICBitmapEncoder *e = new_encoder(&CLSID_WICTiffEncoder, s);
    HRESULT hr;
    UINT i;

    for (i = 0; i < sizeof(px); i++) px[i] = (BYTE)(i * 7 + i / 50);
    for (i = 0; i < ARRAY_SIZE(methods); i++)
    {
        hr = write_frame(e, methods[i], &GUID_WICPixelFormat24bppBGR, 24, 10, px, 72);
        ok(hr == S_OK, "frame %u Commit %#lx\n", i, hr);
    }
    if (ours)
    {
        hr = write_frame(e, WICTiffCompressionCCITT4, &GUID_WICPixelFormat24bppBGR, 24, 10, px, 72);
        ok(hr == WINCODEC_ERR_UNSUPPORTEDOPERATION, "CCITT4 after a written frame %#lx\n", hr);
    }
    hr = IWICBitmapEncoder_Commit(e);
    ok(hr == (ours ? WINCODEC_ERR_WRONGSTATE : S_OK), "encoder Commit %#lx\n", hr);
    check_frames(s, &GUID_WICPixelFormat24bppBGR, ARRAY_SIZE(methods), 24, 10, px, 72, "streamed");
    IWICBitmapEncoder_Release(e);
    IStream_Release(s);
}

static void test_tiff_streamed_commit(void)
{
    BYTE px[24 * 3 * 10];
    IStream *s = new_stream();
    IWICBitmapEncoder *e = new_encoder(&CLSID_WICTiffEncoder, s);
    HRESULT hr;
    UINT i;

    for (i = 0; i < sizeof(px); i++) px[i] = (BYTE)(i * 13);
    for (i = 0; i < 3; i++)
    {
        hr = write_frame(e, i == 1 ? WICTiffCompressionLZW : WICTiffCompressionNone, &GUID_WICPixelFormat24bppBGR, 24, 10, px, 72);
        ok(hr == S_OK, "frame %u Commit %#lx\n", i, hr);
    }
    hr = IWICBitmapEncoder_Commit(e);
    ok(hr == S_OK, "encoder Commit %#lx\n", hr);
    check_frames(s, &GUID_WICPixelFormat24bppBGR, 3, 24, 10, px, 72, "streamed 3");
    IWICBitmapEncoder_Release(e);
    IStream_Release(s);
}

static void test_jpeg_cmyk_handoff(void)
{
    BYTE px[16 * 4 * 16];
    IStream *s = new_stream();
    IWICBitmapEncoder *e = new_encoder(&CLSID_WICJpegEncoder, s);
    IWICBitmapFrameEncode *f = NULL;
    IWICBitmapDecoder *d = NULL;
    IWICBitmapFrameDecode *fd;
    LARGE_INTEGER zero = {{0}};
    GUID g = GUID_WICPixelFormat32bppCMYK;
    UINT i, w, h;
    HRESULT hr;

    for (i = 0; i < sizeof(px); i++) px[i] = (BYTE)(i * 5);
    hr = IWICBitmapEncoder_CreateNewFrame(e, &f, NULL);
    ok(hr == S_OK, "CreateNewFrame %#lx\n", hr);
    hr = IWICBitmapFrameEncode_Initialize(f, NULL);
    ok(hr == S_OK, "Initialize %#lx\n", hr);
    hr = IWICBitmapFrameEncode_SetSize(f, 16, 16);
    ok(hr == S_OK, "SetSize %#lx\n", hr);
    hr = IWICBitmapFrameEncode_SetPixelFormat(f, &g);
    ok(hr == S_OK && IsEqualGUID(&g, &GUID_WICPixelFormat32bppCMYK), "SetPixelFormat %#lx %s\n", hr, wine_dbgstr_guid(&g));
    hr = IWICBitmapFrameEncode_WritePixels(f, 16, 64, sizeof(px), px);
    ok(hr == S_OK, "WritePixels %#lx\n", hr);
    hr = IWICBitmapFrameEncode_Commit(f);
    ok(hr == S_OK, "Commit %#lx\n", hr);
    hr = IWICBitmapEncoder_Commit(e);
    ok(hr == S_OK, "encoder Commit %#lx\n", hr);
    IWICBitmapFrameEncode_Release(f);

    hr = CoCreateInstance(&CLSID_WICJpegDecoder, NULL, CLSCTX_INPROC_SERVER, &IID_IWICBitmapDecoder, (void **)&d);
    ok(hr == S_OK, "decoder %#lx\n", hr);
    IStream_Seek(s, zero, STREAM_SEEK_SET, NULL);
    hr = IWICBitmapDecoder_Initialize(d, s, WICDecodeMetadataCacheOnDemand);
    ok(hr == S_OK, "decoder Initialize %#lx\n", hr);
    hr = IWICBitmapDecoder_GetFrame(d, 0, &fd);
    ok(hr == S_OK, "GetFrame %#lx\n", hr);
    if (hr == S_OK)
    {
        IWICBitmapFrameDecode_GetSize(fd, &w, &h);
        ok(w == 16 && h == 16, "size %ux%u\n", w, h);
        IWICBitmapFrameDecode_GetPixelFormat(fd, &g);
        ok(IsEqualGUID(&g, &GUID_WICPixelFormat32bppCMYK), "decoded format %s\n", wine_dbgstr_guid(&g));
        IWICBitmapFrameDecode_Release(fd);
    }
    IWICBitmapDecoder_Release(d);
    IWICBitmapEncoder_Release(e);
    IStream_Release(s);
}

static void test_bmp_write_pixels_checks(void)
{
    BYTE px[8 * 3 * 4];
    IStream *s = new_stream();
    IWICBitmapEncoder *e = new_encoder(&CLSID_WICBmpEncoder, s);
    IWICBitmapFrameEncode *f = NULL;
    GUID g = GUID_WICPixelFormat24bppBGR;
    HRESULT hr;

    memset(px, 0x5a, sizeof(px));
    IWICBitmapEncoder_CreateNewFrame(e, &f, NULL);
    IWICBitmapFrameEncode_Initialize(f, NULL);
    IWICBitmapFrameEncode_SetSize(f, 8, 4);
    IWICBitmapFrameEncode_SetPixelFormat(f, &g);
    if (ours)
    {
        hr = IWICBitmapFrameEncode_WritePixels(f, 2, 23, sizeof(px), px);
        ok(hr == E_INVALIDARG, "stride below the row %#lx\n", hr);
        hr = IWICBitmapFrameEncode_WritePixels(f, 2, 24, 47, px);
        ok(hr == E_INVALIDARG, "buffer below two rows %#lx\n", hr);
    }
    hr = IWICBitmapFrameEncode_WritePixels(f, 4, 24, 96, px);
    ok(hr == S_OK, "WritePixels %#lx\n", hr);
    hr = IWICBitmapFrameEncode_Commit(f);
    ok(hr == S_OK, "Commit %#lx\n", hr);
    IWICBitmapFrameEncode_Release(f);
    IWICBitmapEncoder_Release(e);
    IStream_Release(s);
}

START_TEST(encfallback)
{
    char v[8];

    ours = GetEnvironmentVariableA("VMMATE_WIC2", v, sizeof(v)) && v[0] == '1'
        && !GetEnvironmentVariableA("VMMATE_WINDOWSCODECS_WINE", v, sizeof(v));
    CoInitializeEx(NULL, COINIT_APARTMENTTHREADED);
    test_block_reader_refused();
    test_tiff_ccitt_handoff();
    test_tiff_streamed_frames();
    test_tiff_streamed_commit();
    if (ours) test_tiff_prgba_after_written_frame();
    test_jpeg_cmyk_handoff();
    test_bmp_write_pixels_checks();
    CoUninitialize();
}
