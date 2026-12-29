/* WIC probe corpus, HEIF part: host tool, ImageIO's HEIC encoder (HEVC).
 *   clang -O1 -o heif-corpus heif-corpus.c -framework ApplicationServices -framework ImageIO
 *   ./heif-corpus <out dir>
 * Writes h-*.heic: 640x480 and odd 37x23 sRGB, 4000x3000 (a grid of HEVC tiles), Display P3 with
 * orientation 6 (irot: the decoder applies it, as Windows' HEIF decoder and the HEIF spec do),
 * alpha (an auxiliary alpha plane), 16-bit source (a 10-bit HEVC file), two images (the primary
 * one is frame 0), and an embedded thumbnail. Beside each, h-*.heic.bmp: the host's own ImageIO
 * decode of the primary image (CGImageSourceCreateImageAtIndex) drawn by CoreGraphics with the
 * orientation applied as a CTM (an implementation independent of ours), 32-bit BGRA, top-down
 * (the probe's reference). ImageIO's thumbnail-with-transform path is not used: it resamples. */
#include <ApplicationServices/ApplicationServices.h>
#include <ImageIO/ImageIO.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static CGImageRef synth(int w, int h, CGColorSpaceRef cs, int alpha, int bits)
{
    size_t bpc = bits / 8, row = (size_t)w * 4 * bpc;
    unsigned char *p = malloc(row * h);
    unsigned s = 1;
    CGContextRef c;
    CGImageRef img;
    for (int y = 0; y < h; y++)
        for (int x = 0; x < w; x++)
        {
            double v[4];
            s = s * 1103515245 + 12345;
            int n = (s >> 16) & 7;
            v[0] = 128 + 90 * sin(x * 0.021) + n;
            v[1] = 128 + 90 * cos(y * 0.017) + n;
            v[2] = (x * 255.0 / w + y * 128.0 / h);
            if (v[2] > 255) v[2] -= 255;
            v[3] = alpha ? (x * 255.0 / w) : 255;
            for (int k = 0; k < 4; k++)
            {
                /* premultiplied for the context (alpha: kCGImageAlphaPremultipliedLast) */
                double q = k < 3 && alpha ? v[k] * v[3] / 255 : v[k];
                if (bpc == 1) p[y * row + x * 4 + k] = (unsigned char)q;
                else ((unsigned short *)(p + y * row))[x * 4 + k] = (unsigned short)(q * 257);
            }
        }
    c = CGBitmapContextCreate(p, w, h, bits, row, cs,
                              (alpha ? kCGImageAlphaPremultipliedLast : kCGImageAlphaNoneSkipLast) |
                              (bpc == 2 ? kCGBitmapByteOrder16Little : 0));
    img = CGBitmapContextCreateImage(c);
    CGContextRelease(c);
    free(p);
    return img;
}

static CFMutableDictionaryRef dict(void)
{
    return CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
}

static void path_of(char *out, size_t n, const char *dir, const char *name, const char *ext)
{
    snprintf(out, n, "%s/%s%s", dir, name, ext);
}

/* the reference: ImageIO's decode of the primary image, orientation applied by CoreGraphics,
 * BGRA top-down (orientations 1 and 6: the corpus') */
static void reference(const char *dir, const char *name)
{
    char path[1024];
    CFURLRef u;
    CGImageSourceRef src;
    CGImageRef img;
    size_t idx, w, h;
    CFDictionaryRef props;
    CFMutableDictionaryRef o = dict();
    path_of(path, sizeof path, dir, name, "");
    u = CFURLCreateFromFileSystemRepresentation(NULL, (const UInt8 *)path, strlen(path), false);
    src = CGImageSourceCreateWithURL(u, NULL);
    CFRelease(u);
    if (!src) { fprintf(stderr, "heif-corpus: %s unreadable\n", path); exit(1); }
    int orient = 1;
    idx = CGImageSourceGetPrimaryImageIndex(src);
    props = CGImageSourceCopyPropertiesAtIndex(src, idx, NULL);
    {
        CFNumberRef on = CFDictionaryGetValue(props, kCGImagePropertyOrientation);
        if (on) CFNumberGetValue(on, kCFNumberIntType, &orient);
    }
    CFRelease(props);
    CFRelease(o);
    if (orient != 1 && orient != 6) { fprintf(stderr, "heif-corpus: orientation %d not drawn\n", orient); exit(1); }
    img = CGImageSourceCreateImageAtIndex(src, idx, NULL);
    w = CGImageGetWidth(img);
    h = CGImageGetHeight(img);
    {
        size_t iw = w, ih = h;
        if (orient == 6) { w = ih; h = iw; }
        /* the image's own colour space: the stored samples, no colour matching */
        CGColorSpaceRef cs = CGImageGetColorSpace(img);
        size_t row = w * 4;
        unsigned char *p = calloc(row, h);
        CGContextRef c = CGBitmapContextCreate(p, w, h, 8, row, cs,
                                               kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little);
        FILE *f;
        unsigned char hdr[54] = {'B', 'M'};
        unsigned v;
        CGContextSetBlendMode(c, kCGBlendModeCopy);
        CGContextSetInterpolationQuality(c, kCGInterpolationNone);
        if (orient == 6)
        {
            /* a quarter turn clockwise (y up: the stored top-left lands top-right) */
            CGContextTranslateCTM(c, 0, (CGFloat)iw);
            CGContextRotateCTM(c, -M_PI / 2);
        }
        CGContextDrawImage(c, CGRectMake(0, 0, iw, ih), img);
        CGContextRelease(c);
        /* un-premultiply (WIC's 32bppBGRA is straight alpha) */
        for (size_t i = 0; i < row * h; i += 4)
        {
            unsigned a = p[i + 3];
            if (a && a < 255)
                for (int k = 0; k < 3; k++) p[i + k] = (unsigned char)((p[i + k] * 255 + a / 2) / a);
        }
        path_of(path, sizeof path, dir, name, ".bmp");
        f = fopen(path, "wb");
        v = 54 + (unsigned)(row * h); memcpy(hdr + 2, &v, 4);
        v = 54; memcpy(hdr + 10, &v, 4);
        v = 40; memcpy(hdr + 14, &v, 4);
        v = (unsigned)w; memcpy(hdr + 18, &v, 4);
        v = (unsigned)-(int)h; memcpy(hdr + 22, &v, 4);
        hdr[26] = 1; hdr[28] = 32;
        fwrite(hdr, 1, 54, f);
        fwrite(p, 1, row * h, f);
        fclose(f);
        free(p);
    }
    CGImageRelease(img);
    CFRelease(src);
}

static void save(CGImageRef *imgs, int n, const char *dir, const char *name, double q, int orientation,
                 int thumb)
{
    char path[1024];
    CFURLRef u;
    CGImageDestinationRef d;
    CFNumberRef qn = CFNumberCreate(NULL, kCFNumberDoubleType, &q);
    CFMutableDictionaryRef o = dict();
    path_of(path, sizeof path, dir, name, "");
    u = CFURLCreateFromFileSystemRepresentation(NULL, (const UInt8 *)path, strlen(path), false);
    d = CGImageDestinationCreateWithURL(u, CFSTR("public.heic"), n, NULL);
    if (!d) { fprintf(stderr, "heif-corpus: no HEIC encoder\n"); exit(1); }
    CFDictionarySetValue(o, kCGImageDestinationLossyCompressionQuality, qn);
    if (orientation)
    {
        CFNumberRef on = CFNumberCreate(NULL, kCFNumberIntType, &orientation);
        CFDictionarySetValue(o, kCGImagePropertyOrientation, on);
        CFRelease(on);
    }
    if (thumb)
    {
        int m = 160;
        CFNumberRef mn = CFNumberCreate(NULL, kCFNumberIntType, &m);
        CFDictionarySetValue(o, kCGImageDestinationEmbedThumbnail, kCFBooleanTrue);
        CFDictionarySetValue(o, kCGImageDestinationImageMaxPixelSize, mn);
        CFRelease(mn);
        CFDictionaryRemoveValue(o, kCGImageDestinationImageMaxPixelSize);
    }
    for (int i = 0; i < n; i++) CGImageDestinationAddImage(d, imgs[i], o);
    if (!CGImageDestinationFinalize(d)) { fprintf(stderr, "heif-corpus: %s failed\n", path); exit(1); }
    CFRelease(o);
    CFRelease(qn);
    CFRelease(d);
    CFRelease(u);
    reference(dir, name);
}

int main(int argc, char **argv)
{
    CGColorSpaceRef rgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGColorSpaceRef p3 = CGColorSpaceCreateWithName(kCGColorSpaceDisplayP3);
    CGImageRef a, odd, big, alpha, deep, two[2], pp;
    if (argc < 2) return 2;
    a = synth(640, 480, rgb, 0, 8);
    odd = synth(37, 23, rgb, 0, 8);
    big = synth(4000, 3000, rgb, 0, 8);
    alpha = synth(320, 240, rgb, 1, 8);
    deep = synth(640, 480, p3, 0, 16);
    pp = synth(640, 480, p3, 0, 8);
    two[0] = a;
    two[1] = synth(320, 200, rgb, 0, 8);
    save(&a, 1, argv[1], "h-640.heic", 0.8, 0, 0);
    save(&odd, 1, argv[1], "h-odd.heic", 0.9, 0, 0);
    save(&big, 1, argv[1], "h-big.heic", 0.7, 0, 0);
    save(&pp, 1, argv[1], "h-p3-orient6.heic", 0.8, 6, 0);
    save(&alpha, 1, argv[1], "h-alpha.heic", 0.9, 0, 0);
    save(&deep, 1, argv[1], "h-deep.heic", 0.8, 0, 0);
    save(two, 2, argv[1], "h-two.heic", 0.8, 0, 0);
    save(&a, 1, argv[1], "h-thumb.heic", 0.8, 0, 1);
    CGImageRelease(a); CGImageRelease(odd); CGImageRelease(big); CGImageRelease(alpha);
    CGImageRelease(deep); CGImageRelease(two[1]); CGImageRelease(pp);
    CGColorSpaceRelease(rgb); CGColorSpaceRelease(p3);
    return 0;
}
