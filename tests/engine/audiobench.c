/* WASAPI render microbench: setup latency, event cadence, clock quality and CPU of
 * shared-mode render streams, for Wine's CoreAudio driver vs vmmate's Rust engine (VMMATE_AUDIO=1).
 *
 *   audiobench.exe [streams] [seconds] [rate]     (default 4 streams, 5 s, 44100 Hz int16 stereo)
 *
 * Each stream is event-driven, 20 ms buffer, fed a -80 dBFS sine (inaudible, not silence) by its own
 * thread. Volumes are never touched (Wine's driver would set the Mac's device volume). Prints
 * key=value lines and "AUDIOBENCH DONE". AUDIOBENCH_PERIOD_FRAMES=n initialises each stream through
 * IAudioClient3 at n frames a period instead. */
#define COBJMACROS
#define CINTERFACE
#include <windows.h>
#include <initguid.h>
#include <mmdeviceapi.h>
#include <audioclient.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>

static IMMDevice *dev;
static double qpf;
static LONG underruns, events_total;
static volatile LONG stop_all;

static double now_ms(void)
{
    LARGE_INTEGER c;
    QueryPerformanceCounter(&c);
    return c.QuadPart * 1000.0 / qpf;
}

struct st
{
    IAudioClient *ac;
    IAudioRenderClient *rc;
    IAudioClock *clk;
    HANDLE ev;
    UINT32 bufsize;
    WAVEFORMATEX fmt;
    double phase;
    double first_event_ms, max_gap_ms, sum_gap, sum_gap2;
    int gaps;
    UINT64 last_pos;
    int pos_backwards, pos_distinct;
    double clk_err_max;
};

static void fill(struct st *s, UINT32 frames)
{
    BYTE *p;
    UINT32 i;
    if (FAILED(IAudioRenderClient_GetBuffer(s->rc, frames, &p))) return;
    for (i = 0; i < frames; i++)
    {
        short v = (short)(3.3 * sin(s->phase)); /* -80 dBFS */
        s->phase += 2 * 3.14159265358979 * 440.0 / s->fmt.nSamplesPerSec;
        ((short *)p)[2 * i] = v;
        ((short *)p)[2 * i + 1] = v;
    }
    IAudioRenderClient_ReleaseBuffer(s->rc, frames, 0);
}

static DWORD WINAPI feeder(void *arg)
{
    struct st *s = arg;
    double t0 = now_ms(), last = 0, start;
    UINT64 freq, pos, qpc;
    IAudioClock_GetFrequency(s->clk, &freq);
    start = t0;
    while (!stop_all)
    {
        UINT32 pad;
        double t;
        if (WaitForSingleObject(s->ev, 500) != WAIT_OBJECT_0) continue;
        t = now_ms();
        InterlockedIncrement(&events_total);
        if (!s->first_event_ms) s->first_event_ms = t - start;
        if (last)
        {
            double g = t - last;
            s->sum_gap += g;
            s->sum_gap2 += g * g;
            s->gaps++;
            if (g > s->max_gap_ms) s->max_gap_ms = g;
        }
        last = t;
        IAudioClient_GetCurrentPadding(s->ac, &pad);
        if (pad == 0 && s->gaps > 5) InterlockedIncrement(&underruns);
        fill(s, s->bufsize - pad);
        if (SUCCEEDED(IAudioClock_GetPosition(s->clk, &pos, &qpc)))
        {
            /* the stream position extrapolated to now must match the data actually fed */
            if (pos < s->last_pos) s->pos_backwards++;
            if (pos != s->last_pos) s->pos_distinct++;
            s->last_pos = pos;
        }
    }
    return 0;
}

int main(int argc, char **argv)
{
    int n = argc > 1 ? atoi(argv[1]) : 4, secs = argc > 2 ? atoi(argv[2]) : 5, i, k;
    int rate = argc > 3 ? atoi(argv[3]) : 44100;
    IMMDeviceEnumerator *en;
    struct st *s = calloc(n, sizeof(*s));
    HANDLE *th = calloc(n, sizeof(*th));
    WAVEFORMATEX *mix, *closest;
    double t, isfmt_us, init_ms;
    FILETIME c, e, k0, u0, k1, u1;
    LARGE_INTEGER f;
    HRESULT hr;

    QueryPerformanceFrequency(&f);
    qpf = (double)f.QuadPart;
    CoInitializeEx(NULL, COINIT_MULTITHREADED);
    hr = CoCreateInstance(&CLSID_MMDeviceEnumerator, NULL, CLSCTX_INPROC_SERVER, &IID_IMMDeviceEnumerator, (void **)&en);
    if (FAILED(hr) || FAILED(IMMDeviceEnumerator_GetDefaultAudioEndpoint(en, eRender, eMultimedia, &dev)))
    {
        printf("no render endpoint hr=%08lx\nAUDIOBENCH DONE\n", hr);
        return 0;
    }
    for (i = 0; i < n; i++)
    {
        s[i].fmt.wFormatTag = WAVE_FORMAT_PCM;
        s[i].fmt.nChannels = 2;
        s[i].fmt.nSamplesPerSec = rate;
        s[i].fmt.wBitsPerSample = 16;
        s[i].fmt.nBlockAlign = 4;
        s[i].fmt.nAvgBytesPerSec = rate * 4;
        IMMDevice_Activate(dev, &IID_IAudioClient, CLSCTX_INPROC_SERVER, NULL, (void **)&s[i].ac);
    }
    IAudioClient_GetMixFormat(s[0].ac, &mix);
    printf("mix_format=%lu Hz %u ch %u bit\n", mix->nSamplesPerSec, mix->nChannels, mix->wBitsPerSample);

    t = now_ms();
    for (k = 0; k < 20; k++)
    {
        closest = NULL;
        hr = IAudioClient_IsFormatSupported(s[0].ac, AUDCLNT_SHAREMODE_SHARED, &s[0].fmt, &closest);
        CoTaskMemFree(closest);
    }
    isfmt_us = (now_ms() - t) * 1000.0 / 20;
    printf("isformatsupported_us=%.1f hr=%08lx\n", isfmt_us, hr);

    t = now_ms();
    for (i = 0; i < n; i++)
    {
        char pf[16];
        DWORD period_frames = GetEnvironmentVariableA("AUDIOBENCH_PERIOD_FRAMES", pf, sizeof(pf)) ? atoi(pf) : 0;
        if (period_frames)
        {
            /* the low-latency path (VMMATE_AUDIO_LOWLAT=1): IAudioClient3 at this period */
            IAudioClient3 *ac3;
            hr = IAudioClient_QueryInterface(s[i].ac, &IID_IAudioClient3, (void **)&ac3);
            if (SUCCEEDED(hr))
            {
                hr = IAudioClient3_InitializeSharedAudioStream(ac3, AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                                                               period_frames, &s[i].fmt, NULL);
                IAudioClient3_Release(ac3);
            }
        }
        else
            hr = IAudioClient_Initialize(s[i].ac, AUDCLNT_SHAREMODE_SHARED,
                                         AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                                         200000, 0, &s[i].fmt, NULL);
        if (FAILED(hr))
        {
            printf("initialize failed hr=%08lx\nAUDIOBENCH DONE\n", hr);
            return 0;
        }
        s[i].ev = CreateEventW(NULL, FALSE, FALSE, NULL);
        IAudioClient_SetEventHandle(s[i].ac, s[i].ev);
        IAudioClient_GetBufferSize(s[i].ac, &s[i].bufsize);
        IAudioClient_GetService(s[i].ac, &IID_IAudioRenderClient, (void **)&s[i].rc);
        IAudioClient_GetService(s[i].ac, &IID_IAudioClock, (void **)&s[i].clk);
    }
    init_ms = (now_ms() - t) / n;
    {
        REFERENCE_TIME lat = 0;
        IAudioClient_GetStreamLatency(s[0].ac, &lat);
        printf("initialize_ms=%.2f bufsize=%u stream_latency_ms=%.2f\n", init_ms, s[0].bufsize, lat / 10000.0);
    }

    GetProcessTimes(GetCurrentProcess(), &c, &e, &k0, &u0);
    t = now_ms();
    for (i = 0; i < n; i++)
    {
        fill(&s[i], s[i].bufsize);
        th[i] = CreateThread(NULL, 0, feeder, &s[i], 0, NULL);
        IAudioClient_Start(s[i].ac);
    }
    Sleep(secs * 1000);
    stop_all = 1;
    WaitForMultipleObjects(n, th, TRUE, 2000);
    GetProcessTimes(GetCurrentProcess(), &c, &e, &k1, &u1);
    {
        double wall = now_ms() - t;
        double cpu = ((((ULONGLONG)k1.dwHighDateTime << 32 | k1.dwLowDateTime) - ((ULONGLONG)k0.dwHighDateTime << 32 | k0.dwLowDateTime)) +
                      (((ULONGLONG)u1.dwHighDateTime << 32 | u1.dwLowDateTime) - ((ULONGLONG)u0.dwHighDateTime << 32 | u0.dwLowDateTime))) / 10000.0;
        double mg = 0, sd = 0, first = 0;
        int back = 0, distinct = 0;
        for (i = 0; i < n; i++)
        {
            double m = s[i].gaps ? s[i].sum_gap / s[i].gaps : 0;
            mg += m;
            if (s[i].gaps) sd += sqrt(s[i].sum_gap2 / s[i].gaps - m * m);
            first += s[i].first_event_ms;
            back += s[i].pos_backwards;
            distinct += s[i].pos_distinct;
        }
        printf("streams=%d seconds=%d rate=%d\n", n, secs, rate);
        printf("cpu_ms=%.1f cpu_pct=%.2f\n", cpu, 100.0 * cpu / wall);
        printf("events=%ld event_gap_ms=%.2f event_gap_sd_ms=%.2f first_event_ms=%.2f\n", events_total, mg / n, sd / n, first / n);
        printf("underruns=%ld position_backwards=%d position_steps=%d\n", underruns, back, distinct);
    }
    for (i = 0; i < n; i++)
    {
        IAudioClient_Stop(s[i].ac);
        IAudioRenderClient_Release(s[i].rc);
        IAudioClock_Release(s[i].clk);
        IAudioClient_Release(s[i].ac);
    }
    printf("AUDIOBENCH DONE\n");
    return 0;
}
