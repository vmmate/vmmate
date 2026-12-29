/* vfwenum: Video for Windows decoder enumeration. Lists every installed
 * VIDC codec with ICInfo, opens each for decompression (ICOpen, ICMODE_DECOMPRESS) and closes it,
 * then asks ICLocate for a decompressor of a few common FourCCs (IV50 = ir50_32, the codec whose
 * winegstreamer import aborted every VfW user while vmmate's winegstreamer.dll forwarder lacked
 * winegstreamer_create_video_decoder). A codec that cannot open is fine (Windows without it says
 * the same); the process must not abort. Writes "<n> codecs, <m> opened", one line per codec, and
 * "vfwenum ok" last to the report file argv[1] (or stdout). Exit 0. */
#include <windows.h>
#include <vfw.h>
#include <stdio.h>

static void fourcc(DWORD f, char *s)
{
    int i;
    for (i = 0; i < 4; i++) { char c = (char)(f >> (8 * i)); s[i] = (c >= 32 && c < 127) ? c : '?'; }
    s[4] = 0;
}

int main(int argc, char **argv)
{
    FILE *out = argc > 1 ? fopen(argv[1], "w") : stdout;
    static const DWORD probe[] = { mmioFOURCC('I','V','5','0'), mmioFOURCC('c','v','i','d'),
                                   mmioFOURCC('M','S','V','C'), mmioFOURCC('I','4','2','0') };
    ICINFO info;
    int n = 0, opened = 0;
    DWORD i;
    char fc[5];
    if (!out) return 2;
    for (i = 0; ICInfo(ICTYPE_VIDEO, i, &info); i++)
    {
        HIC h = ICOpen(ICTYPE_VIDEO, info.fccHandler, ICMODE_DECOMPRESS);
        fourcc(info.fccHandler, fc);
        fprintf(out, "codec %s open %s\n", fc, h ? "yes" : "no");
        fflush(out);
        if (h) { opened++; ICClose(h); }
        n++;
    }
    fprintf(out, "%d codecs, %d opened\n", n, opened);
    for (i = 0; i < sizeof(probe) / sizeof(probe[0]); i++)
    {
        BITMAPINFOHEADER in = { sizeof(in), 64, 64, 1, 24, probe[i], 64 * 64 * 3 };
        HIC h = ICLocate(ICTYPE_VIDEO, 0, &in, NULL, ICMODE_DECOMPRESS);
        fourcc(probe[i], fc);
        fprintf(out, "locate %s %s\n", fc, h ? "found" : "none");
        fflush(out);
        if (h) ICClose(h);
    }
    fprintf(out, "vfwenum ok\n");
    if (out != stdout) fclose(out);
    return 0;
}
