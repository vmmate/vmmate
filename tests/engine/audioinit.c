/* audioinit: audio output setup never hangs a Windows program (engine patch 0153,
 * audio-resilience lane patch 0001 before the merge: winecoreaudio's bounded AudioUnit calls). Opens the default render endpoint through mmdevapi
 * <rounds> times (default 2), <gap> ms apart (default 0): GetMixFormat (the first round's when it fails),
 * IsFormatSupported, Initialize,
 * Start, 100 ms of silence, Stop, Release, timing each call. Only render: it never lists or opens a capture
 * device, so it never makes macOS ask for the microphone. Prints one line per round:
 *   round N isfmt <hr> <ms> init <hr> <ms> start <hr> release <ms>
 * then "audioinit done <total ms>". Exit 0. */
#define COBJMACROS
#include <windows.h>
#include <initguid.h>
#include <mmdeviceapi.h>
#include <audioclient.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static double now_ms(void)
{
    static LARGE_INTEGER f;
    LARGE_INTEGER c;
    if (!f.QuadPart) QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&c);
    return (double)c.QuadPart * 1000.0 / (double)f.QuadPart;
}

/* the first round's mix format, used when a later GetMixFormat fails (while a unit is late, it does), so that
 * IsFormatSupported and Initialize are still called */
static WAVEFORMATEX *cached;

static WAVEFORMATEX *copy_format(const WAVEFORMATEX *f)
{
    WAVEFORMATEX *r;
    if (!f) return NULL;
    if ((r = CoTaskMemAlloc(sizeof(*f) + f->cbSize))) memcpy(r, f, sizeof(*f) + f->cbSize);
    return r;
}

int main(int argc, char **argv)
{
    int rounds = argc > 1 ? atoi(argv[1]) : 2, gap = argc > 2 ? atoi(argv[2]) : 0, i;
    IMMDeviceEnumerator *e = NULL;
    double t0 = now_ms();

    CoInitializeEx(NULL, COINIT_MULTITHREADED);
    if (FAILED(CoCreateInstance(&CLSID_MMDeviceEnumerator, NULL, CLSCTX_INPROC_SERVER, &IID_IMMDeviceEnumerator,
                                (void **)&e)))
    {
        printf("no enumerator\naudioinit done %.0f\n", now_ms() - t0);
        return 0;
    }
    for (i = 1; i <= rounds; i++)
    {
        IMMDevice *dev = NULL;
        IAudioClient *ac = NULL;
        WAVEFORMATEX *mix = NULL, *closest = NULL;
        HRESULT hr_fmt = E_FAIL, hr_init = E_FAIL, hr_start = E_FAIL;
        double t, ms_fmt = 0, ms_init = 0, ms_rel = 0;

        if (i > 1 && gap) Sleep(gap);
        if (FAILED(IMMDeviceEnumerator_GetDefaultAudioEndpoint(e, eRender, eConsole, &dev)))
        {
            printf("round %d no render device\n", i);
            fflush(stdout);
            continue;
        }
        if (SUCCEEDED(IMMDevice_Activate(dev, &IID_IAudioClient, CLSCTX_INPROC_SERVER, NULL, (void **)&ac))
            && (SUCCEEDED(IAudioClient_GetMixFormat(ac, &mix)) || (mix = copy_format(cached))))
        {
            if (!cached) cached = copy_format(mix);
            t = now_ms();
            hr_fmt = IAudioClient_IsFormatSupported(ac, AUDCLNT_SHAREMODE_SHARED, mix, &closest);
            ms_fmt = now_ms() - t;
            t = now_ms();
            hr_init = IAudioClient_Initialize(ac, AUDCLNT_SHAREMODE_SHARED, 0, 1000000, 0, mix, NULL);
            ms_init = now_ms() - t;
            if (SUCCEEDED(hr_init))
            {
                hr_start = IAudioClient_Start(ac);
                Sleep(100);
                IAudioClient_Stop(ac);
            }
        }
        t = now_ms();
        if (ac) IAudioClient_Release(ac);
        ms_rel = now_ms() - t;
        CoTaskMemFree(mix);
        CoTaskMemFree(closest);
        IMMDevice_Release(dev);
        printf("round %d isfmt 0x%08lx %.0f init 0x%08lx %.0f start 0x%08lx release %.0f\n", i,
               (unsigned long)hr_fmt, ms_fmt, (unsigned long)hr_init, ms_init, (unsigned long)hr_start, ms_rel);
        fflush(stdout);
    }
    IMMDeviceEnumerator_Release(e);
    CoTaskMemFree(cached);
    printf("audioinit done %.0f\n", now_ms() - t0);
    fflush(stdout);
    return 0;
}
