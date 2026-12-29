/* iccvid (Cinepak) differential probe (docs/designs/c2rust-pilot.md): synthetic
 * Cinepak frames (well-formed geometry, seeded random codebooks, chunk kinds, flags and indices) decoded
 * through VfW (msvfw32 -> iccvid.dll's DriverProc) to 15/16/24/32 bpp, bottom-up and top-down, plus
 * the format negotiation messages; every answer and a hash of every output frame is printed so a run on
 * Wine's iccvid.dll and runs on vmmate's C2Rust translation can be compared line for line
 * (scripts/module-harness.py test iccvid --probe tests/engine/c2r_cvidprobe.c --libs msvfw32).
 * "bench N" decodes N 320x240 frames to 32 bpp and prints ns per frame ("bench ..." lines).
 * The last line names the build that served (vmmate_iccvid_{arm64,ec,x86}.dll) or "impl=wine". */
#include <windows.h>
#include <vfw.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stddef.h>

static unsigned seed = 4242;
static unsigned rnd(void) { seed = seed * 1103515245u + 12345u; return seed >> 8; }

static unsigned fnv(const void *p, size_t n)
{
    const unsigned char *b = p;
    unsigned h = 2166136261u;
    while (n--) h = (h ^ *b++) * 16777619u;
    return h;
}

static BYTE *put16(BYTE *p, unsigned v) { p[0] = v >> 8; p[1] = v; return p + 2; }
static BYTE *put32(BYTE *p, unsigned v) { p[0] = v >> 24; p[1] = v >> 16; p[2] = v >> 8; p[3] = v; return p + 4; }

/* one chunk: id, then `n` payload bytes from fill() */
static BYTE *chunk(BYTE *p, unsigned id, unsigned n)
{
    unsigned i;
    p = put16(p, id);
    p = put16(p, n + 4);
    for (i = 0; i < n; i++) *p++ = rnd();
    return p;
}

/* a frame of w x h (multiples of 4) in `buf`; returns its size */
static unsigned make_frame(BYTE *buf, unsigned w, unsigned h, int key)
{
    static const unsigned cb_ids[] = { 0x2000, 0x2200, 0x2400, 0x2600, 0x2100, 0x2300, 0x2500, 0x2700 };
    unsigned strips = 1 + rnd() % 3, s, y = 0, blocks;
    BYTE *p = buf + 10, *sp;
    if (h / 4 < strips) strips = 1;
    for (s = 0; s < strips; s++)
    {
        unsigned sh = s == strips - 1 ? h - y : ((h / strips) & ~3u), c, nc = 1 + rnd() % 3;
        sp = p;
        p += 12;
        for (c = 0; c < nc; c++)
        {
            unsigned id = cb_ids[rnd() % (key ? 4 : 8)];
            unsigned entries = (rnd() & 1) ? 256 : 1 + rnd() % 256;
            unsigned esz = (id & 0x0400) ? 4 : 6;
            if (id & 0x0100)    /* selective update: a flag word per 32 entries, entries for set bits */
            {
                unsigned words = 1 + rnd() % 8, wi, bit;
                BYTE *cp = p;
                p += 4;
                for (wi = 0; wi < words; wi++)
                {
                    unsigned f = rnd() ^ (rnd() << 16);
                    p = put32(p, f);
                    for (bit = 0; bit < 32; bit++) if (f & (0x80000000u >> bit)) { int k; for (k = 0; k < esz; k++) *p++ = rnd(); }
                }
                put16(cp, id);
                put16(cp + 2, (unsigned)(p - cp));
            }
            else p = chunk(p, id, entries * esz);
        }
        blocks = (w / 4) * (sh / 4);
        switch (rnd() % (key ? 2 : 3))
        {
        case 0:  /* 0x3200: one V1 index per block */
            p = chunk(p, 0x3200, blocks);
            break;
        case 1:  /* 0x3000: flag words, V4 (4 bytes) or V1 (1 byte) per block */
        {
            BYTE *cp = p;
            unsigned b = 0, bit;
            p += 4;
            while (b < blocks)
            {
                unsigned f = rnd() ^ (rnd() << 16);
                p = put32(p, f);
                for (bit = 0; bit < 32 && b < blocks; bit++, b++)
                {
                    int k, n = (f & (0x80000000u >> bit)) ? 4 : 1;
                    for (k = 0; k < n; k++) *p++ = rnd();
                }
            }
            put16(cp, 0x3000);
            put16(cp + 2, (unsigned)(p - cp));
            break;
        }
        default: /* 0x3100: inter frame, codes 0 = skip, 10 = V1 (1 byte), 11 = V4 (4 bytes); a new flag
                  * word starts where the next code bit is needed. Encoded exactly: the decoder's inner
                  * loop does not check the chunk size, so random bits make Wine itself read past the
                  * chunk, lose the strip framing and write outside the frame. */
        {
            BYTE *cp = p, *word = NULL;
            unsigned b, bit = 32;
            p += 4;
#define EMIT(v) do { if (bit == 32) { word = p; memset(p, 0, 4); p += 4; bit = 0; } \
                     if (v) word[bit / 8] |= 0x80 >> (bit % 8); bit++; } while (0)
            for (b = 0; b < blocks; b++)
            {
                unsigned kind = rnd() % 3, k;
                EMIT(kind != 0);
                if (kind)
                {
                    EMIT(kind == 2);
                    for (k = 0; k < (kind == 2 ? 4u : 1u); k++) *p++ = rnd();
                }
            }
#undef EMIT
            put16(cp, 0x3100);
            put16(cp + 2, (unsigned)(p - cp));
            break;
        }
        }
        if (rnd() % 8 == 0) p = chunk(p, 0x4000 + rnd() % 256, rnd() % 16);  /* an unknown chunk */
        put16(sp, key ? 0x1000 : 0x1100);
        put16(sp + 2, (unsigned)(p - sp));
        put16(sp + 4, 0);
        put16(sp + 6, 0);
        put16(sp + 8, sh);
        put16(sp + 10, w);
        y += sh;
    }
    buf[0] = (key ? 0 : 1) | (rnd() % 4 == 0 ? 1 : 0);
    s = (unsigned)(p - buf);
    buf[1] = s >> 16; buf[2] = s >> 8; buf[3] = s;
    put16(buf + 4, w);
    put16(buf + 6, h);
    put16(buf + 8, strips);
    return s;
}

struct fmt { int bpp; int bitfields; int topdown; };

static void formats(HIC hic)
{
    char buffer[offsetof(BITMAPINFO, bmiColors[256])];
    BITMAPINFOHEADER in = { sizeof(BITMAPINFOHEADER), 320, 240, 1, 24, mmioFOURCC('c','v','i','d') };
    BITMAPINFO *out = (BITMAPINFO *)buffer;
    ICINFO info;
    LRESULT r;
    static const int depths[] = { 1, 4, 8, 15, 16, 24, 32, 48 };
    unsigned i;

    memset(&info, 0, sizeof(info));
    r = ICGetInfo(hic, &info, sizeof(info));
    printf("getinfo %Id size %lu type %lx handler %lx flags %lx version %lx icm %lx name %ls desc %ls\n", r,
           info.dwSize, info.fccType, info.fccHandler, info.dwFlags, info.dwVersion, info.dwVersionICM,
           info.szName, info.szDescription);
    printf("getinfo small %Id\n", ICGetInfo(hic, &info, 8));
    printf("query null %Id getformat null %Id\n", ICDecompressQuery(hic, &in, NULL),
           ICDecompressGetFormat(hic, &in, NULL));
    memset(buffer, 0xcc, sizeof(buffer));
    r = ICDecompressGetFormat(hic, &in, out);
    printf("getformat %Id %lu %ldx%ld planes %u bpp %u comp %lx size %lu clr %x\n", r, out->bmiHeader.biSize,
           out->bmiHeader.biWidth, out->bmiHeader.biHeight, out->bmiHeader.biPlanes, out->bmiHeader.biBitCount,
           out->bmiHeader.biCompression, out->bmiHeader.biSizeImage, out->bmiColors[0].rgbRed);
    for (i = 0; i < ARRAYSIZE(depths); i++)
    {
        out->bmiHeader.biBitCount = depths[i];
        out->bmiHeader.biCompression = BI_RGB;
        printf("query depth %d rgb %Id", depths[i], ICDecompressQuery(hic, &in, out));
        out->bmiHeader.biCompression = BI_BITFIELDS;
        ((DWORD *)out->bmiColors)[0] = 0xf800; ((DWORD *)out->bmiColors)[1] = 0x07e0; ((DWORD *)out->bmiColors)[2] = 0x001f;
        printf(" 565 %Id", ICDecompressQuery(hic, &in, out));
        ((DWORD *)out->bmiColors)[0] = 0x7c00; ((DWORD *)out->bmiColors)[1] = 0x03e0; ((DWORD *)out->bmiColors)[2] = 0x001f;
        printf(" 555 %Id", ICDecompressQuery(hic, &in, out));
        ((DWORD *)out->bmiColors)[0] = 0xff; ((DWORD *)out->bmiColors)[1] = 0xff00;
        printf(" odd %Id\n", ICDecompressQuery(hic, &in, out));
    }
    out->bmiHeader.biBitCount = 24;
    out->bmiHeader.biCompression = BI_RGB;
    {
        static const int dims[][2] = { {320, 240}, {320, -240}, {640, 480}, {160, 120}, {320, -480}, {0, 0}, {321, 240} };
        for (i = 0; i < ARRAYSIZE(dims); i++)
        {
            out->bmiHeader.biWidth = dims[i][0];
            out->bmiHeader.biHeight = dims[i][1];
            printf("query %dx%d %Id\n", dims[i][0], dims[i][1], ICDecompressQuery(hic, &in, out));
        }
    }
    out->bmiHeader.biWidth = 320;
    out->bmiHeader.biHeight = 240;
    printf("exquery %Id %Id %Id %Id %Id\n",
           ICDecompressExQuery(hic, 0, &in, NULL, 0, 0, 320, 240, NULL, NULL, 0, 0, 0, 0),
           ICDecompressExQuery(hic, 0, &in, NULL, 0, 0, 32, 24, NULL, NULL, 0, 0, 0, 0),
           ICDecompressExQuery(hic, 0, &in, NULL, 20, 0, 320, 240, NULL, NULL, 0, 0, 0, 0),
           ICDecompressExQuery(hic, 0, &in, NULL, 0, 0, 320, 240, &out->bmiHeader, NULL, 0, 0, 320, 240),
           ICDecompressExQuery(hic, 0, &in, NULL, 0, 0, 320, 240, &out->bmiHeader, NULL, 20, 20, 320, 240));
    in.biCompression = mmioFOURCC('m','s','v','c');
    printf("query other fourcc %Id\n", ICDecompressQuery(hic, &in, out));
    printf("configure %Id compressquery %Id\n", ICSendMessage(hic, ICM_CONFIGURE, 0, 0),
           ICSendMessage(hic, ICM_COMPRESS_QUERY, (DWORD_PTR)&in, 0));
}

/* decode `n` frames of w x h to format f; returns the hash of every return and output */
static unsigned decode_run(HIC hic, unsigned w, unsigned h, const struct fmt *f, unsigned n, BYTE *frame,
                           BYTE *outbuf)
{
    char buffer[offsetof(BITMAPINFO, bmiColors[3])];
    BITMAPINFOHEADER in = { sizeof(BITMAPINFOHEADER), w, h, 1, 24, mmioFOURCC('c','v','i','d') };
    BITMAPINFO *out = (BITMAPINFO *)buffer;
    unsigned stride = ((f->bpp == 15 ? 16 : f->bpp) * w + 31) / 32 * 4, i, hsh = 0;
    LRESULT r;

    memset(buffer, 0, sizeof(buffer));
    out->bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    out->bmiHeader.biWidth = w;
    out->bmiHeader.biHeight = f->topdown ? -(LONG)h : (LONG)h;
    out->bmiHeader.biPlanes = 1;
    out->bmiHeader.biBitCount = f->bpp == 15 ? 16 : f->bpp;
    out->bmiHeader.biCompression = f->bitfields ? BI_BITFIELDS : BI_RGB;
    out->bmiHeader.biSizeImage = stride * h;
    if (f->bitfields)
    {
        DWORD *m = (DWORD *)out->bmiColors;
        if (f->bpp == 15) { m[0] = 0x7c00; m[1] = 0x03e0; m[2] = 0x001f; }
        else { m[0] = 0xf800; m[1] = 0x07e0; m[2] = 0x001f; }
    }
    r = ICDecompressBegin(hic, &in, out);
    hsh = r;
    for (i = 0; i < n; i++)
    {
        unsigned sz = make_frame(frame, w, h, i % 5 == 0);
        in.biSizeImage = sz;
        memset(outbuf, 0x11, stride * h);
        r = ICDecompress(hic, 0, &in, frame, &out->bmiHeader, outbuf);
        hsh = hsh * 33 + (unsigned)r;
        hsh = hsh * 33 + fnv(outbuf, stride * h);
    }
    hsh = hsh * 33 + (unsigned)ICDecompressEnd(hic);
    return hsh;
}

int main(int argc, char **argv)
{
    fprintf(stderr, "pid=%lu\n", (unsigned long)GetCurrentProcessId()); /* module-harness: this process's counters */
    const char *impl;
    static const struct fmt fmts[] = { {32, 0, 0}, {32, 0, 1}, {24, 0, 0}, {24, 0, 1}, {16, 0, 0}, {16, 1, 0},
                                       {15, 1, 1}, {16, 1, 1} };
    static const unsigned sizes[][2] = { {64, 48}, {320, 240}, {4, 4}, {176, 144}, {100, 60} };
    BITMAPINFOHEADER in = { sizeof(BITMAPINFOHEADER), 320, 240, 1, 24, mmioFOURCC('c','v','i','d') };
    BYTE *frame = calloc(1, 4 << 20), *outbuf = calloc(1, 640 * 480 * 4 + 64);
    HIC hic = ICLocate(ICTYPE_VIDEO, mmioFOURCC('c','v','i','d'), &in, NULL, ICMODE_DECOMPRESS);
    unsigned i, j;

    setvbuf(stdout, NULL, _IONBF, 0);
    if (!hic) { printf("no codec\n"); return 1; }
    if (argc > 2 && !strcmp(argv[1], "bench"))
    {
        unsigned n = atoi(argv[2]);
        LARGE_INTEGER fq, t0, t1;
        QueryPerformanceFrequency(&fq);
        QueryPerformanceCounter(&t0);
        j = decode_run(hic, 320, 240, &fmts[0], n, frame, outbuf);
        QueryPerformanceCounter(&t1);
        /* the frame generator's share, measured alone */
        {
            LARGE_INTEGER g0, g1;
            QueryPerformanceCounter(&g0);
            for (i = 0; i < n; i++) make_frame(frame, 320, 240, i % 5 == 0);
            QueryPerformanceCounter(&g1);
            printf("bench frames %u ns/frame %.0f (generator %.0f) hash %x\n", n,
                   (double)(t1.QuadPart - t0.QuadPart) * 1e9 / fq.QuadPart / n,
                   (double)(g1.QuadPart - g0.QuadPart) * 1e9 / fq.QuadPart / n, j);
        }
    }
    else
    {
        formats(hic);
        for (j = 0; j < ARRAYSIZE(sizes); j++)
            for (i = 0; i < ARRAYSIZE(fmts); i++)
                printf("decode %ux%u bpp %d bf %d td %d: %08x\n", sizes[j][0], sizes[j][1], fmts[i].bpp,
                       fmts[i].bitfields, fmts[i].topdown,
                       decode_run(hic, sizes[j][0], sizes[j][1], &fmts[i], 40, frame, outbuf));
    }
    /* while the driver is open: msvfw32 frees it (and its Rust build) on the last ICClose */
    impl = GetModuleHandleW(L"vmmate_iccvid_arm64.dll") ? "arm64"
         : GetModuleHandleW(L"vmmate_iccvid_ec.dll") ? "ec"
         : GetModuleHandleW(L"vmmate_iccvid_x86.dll") ? "x86" : "wine";
    ICClose(hic);
    printf("impl=%s\n", impl);
    fflush(stdout);
    return 0;
}
