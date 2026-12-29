/* WIC probe corpus, JPEG part: host tool, ImageIO's encoder.
 *   clang -O1 -o jpeg-corpus jpeg-corpus.c -framework ApplicationServices -framework ImageIO
 *   ./jpeg-corpus <out dir> [--bench]   (--bench adds the large benchmark images)
 * Writes j-*.jpg: baseline at two qualities and sizes (odd 37x23, 640x480), progressive, gray, CMYK,
 * and the large files the hardware path (ImageIO) takes: j-big-*.jpg at 1600x1200
 * (RGB, gray, progressive: stays with zune-jpeg) and 1280x1024 Display P3 with EXIF orientation 6
 * (the decoder must neither rotate it nor colour-match it: WIC returns the stored samples), and
 * j-big-2mp-q90.jpg at 2048x1536 (3.1 MP, ~1.9 bits per pixel: inside the native faces' default
 * hardware gate, 2-20 MP from 1.2 bits per pixel, so the harness covers AppleJPEG without
 * VMMATE_WIC_IMAGEIO_MIN). */
#include <ApplicationServices/ApplicationServices.h>
#include <ImageIO/ImageIO.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static CGImageRef synth(int w, int h, CGColorSpaceRef cs, int comps)
{
    unsigned char *p = malloc((size_t)w * h * 4);
    unsigned s = 1;
    CGContextRef c;
    CGImageRef img;
    for (int y = 0; y < h; y++)
        for (int x = 0; x < w; x++)
        {
            unsigned char *q = p + ((size_t)y * w + x) * (comps == 1 ? 1 : 4);
            s = s * 1103515245 + 12345;
            int n = (s >> 16) & 15;
            q[0] = (unsigned char)(128 + 100 * sin(x * 0.03) + n);
            if (comps == 1) continue;
            q[1] = (unsigned char)(128 + 100 * cos(y * 0.041) + n);
            q[2] = (unsigned char)((x ^ y) & 255);
            q[3] = comps == 4 ? (unsigned char)(x * 3 + y) : 255;
        }
    c = CGBitmapContextCreate(p, w, h, 8, w * (comps == 1 ? 1 : 4), cs,
                              comps == 1 ? (CGBitmapInfo)kCGImageAlphaNone
                              : comps == 4 ? (CGBitmapInfo)kCGImageAlphaNone : (CGBitmapInfo)kCGImageAlphaNoneSkipLast);
    img = CGBitmapContextCreateImage(c);
    CGContextRelease(c);
    free(p);
    return img;
}

static void save_o(CGImageRef img, const char *dir, const char *name, double q, int progressive, int orientation)
{
    char path[1024];
    CFURLRef u;
    CGImageDestinationRef d;
    CFNumberRef qn = CFNumberCreate(NULL, kCFNumberDoubleType, &q);
    CFMutableDictionaryRef o = CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks,
                                                         &kCFTypeDictionaryValueCallBacks);
    snprintf(path, sizeof path, "%s/%s", dir, name);
    u = CFURLCreateFromFileSystemRepresentation(NULL, (const UInt8 *)path, strlen(path), false);
    d = CGImageDestinationCreateWithURL(u, CFSTR("public.jpeg"), 1, NULL);
    CFDictionarySetValue(o, kCGImageDestinationLossyCompressionQuality, qn);
    if (orientation)
    {
        CFNumberRef on = CFNumberCreate(NULL, kCFNumberIntType, &orientation);
        CFMutableDictionaryRef t = CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks,
                                                             &kCFTypeDictionaryValueCallBacks);
        CFDictionarySetValue(t, kCGImagePropertyTIFFOrientation, on);
        CFDictionarySetValue(o, kCGImagePropertyTIFFDictionary, t);
        CFDictionarySetValue(o, kCGImagePropertyOrientation, on);
        CFRelease(t);
        CFRelease(on);
    }
    if (progressive)
    {
        CFMutableDictionaryRef j = CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks,
                                                             &kCFTypeDictionaryValueCallBacks);
        CFDictionarySetValue(j, kCGImagePropertyJFIFIsProgressive, kCFBooleanTrue);
        CFDictionarySetValue(o, kCGImagePropertyJFIFDictionary, j);
        CFRelease(j);
    }
    CGImageDestinationAddImage(d, img, o);
    if (!CGImageDestinationFinalize(d)) fprintf(stderr, "jpeg-corpus: %s failed\n", path);
    CFRelease(o);
    CFRelease(qn);
    CFRelease(d);
    CFRelease(u);
}

static void save(CGImageRef img, const char *dir, const char *name, double q, int progressive)
{
    save_o(img, dir, name, q, progressive, 0);
}

int main(int argc, char **argv)
{
    CGColorSpaceRef rgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGColorSpaceRef gray = CGColorSpaceCreateWithName(kCGColorSpaceGenericGrayGamma2_2);
    CGColorSpaceRef cmyk = CGColorSpaceCreateDeviceCMYK();
    CGImageRef a, b, g, k;
    if (argc < 2) return 2;
    a = synth(37, 23, rgb, 3);
    b = synth(640, 480, rgb, 3);
    g = synth(64, 48, gray, 1);
    k = synth(40, 30, cmyk, 4);
    save(a, argv[1], "j-odd-q85.jpg", 0.85, 0);
    save(a, argv[1], "j-odd-q100.jpg", 1.0, 0);
    save(b, argv[1], "j-640-q85.jpg", 0.85, 0);
    save(b, argv[1], "j-640-q100.jpg", 1.0, 0);
    save(b, argv[1], "j-640-prog.jpg", 0.8, 1);
    save(g, argv[1], "j-gray.jpg", 0.9, 0);
    save(k, argv[1], "j-cmyk.jpg", 0.9, 0);
    {
        CGColorSpaceRef p3 = CGColorSpaceCreateWithName(kCGColorSpaceDisplayP3);
        CGImageRef big = synth(1600, 1200, rgb, 3), bg = synth(1600, 1200, gray, 1), bp = synth(1280, 1024, p3, 3);
        CGImageRef b2 = synth(2048, 1536, rgb, 3);
        save(b2, argv[1], "j-big-2mp-q90.jpg", 0.9, 0);
        CGImageRelease(b2);
        save(big, argv[1], "j-big-q85.jpg", 0.85, 0);
        save(big, argv[1], "j-big-prog.jpg", 0.85, 1);
        save(bg, argv[1], "j-big-gray.jpg", 0.85, 0);
        save_o(bp, argv[1], "j-big-p3-orient6.jpg", 0.9, 0, 6);
        CGImageRelease(big); CGImageRelease(bg); CGImageRelease(bp);
        CGColorSpaceRelease(p3);
    }
    if (argc > 2 && !strcmp(argv[2], "--bench"))
    {
        CGImageRef big = synth(4000, 3000, rgb, 3);
        save(big, argv[1], "x-photo12mp.jpg", 0.9, 0);
        CGImageRelease(big);
    }
    CGImageRelease(a); CGImageRelease(b); CGImageRelease(g); CGImageRelease(k);
    CGColorSpaceRelease(rgb); CGColorSpaceRelease(gray); CGColorSpaceRelease(cmyk);
    return 0;
}
