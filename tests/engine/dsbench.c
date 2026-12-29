/* DirectSound mixing microbench: the CPU a process spends while dsound mixes N playing
 * secondary buffers, for Wine's dsound vs vmmate's (VMMATE_AUDIO=1; the i386 build's mixing kernel
 * runs natively under VMMate's emulator).
 *
 *   dsbench.exe [buffers] [seconds] [rate] [channels]     (default 8 buffers, 5 s, 44100 Hz, stereo)
 *
 * Each buffer: 1 s of 16-bit PCM at `rate` holding a -80 dBFS sine (inaudible, not silence: no
 * zero shortcut), looping, with volume/pan/frequency control and a pan of its own, so every pass
 * resamples to the device rate and applies gains as a game's sound effects do (SCP:CB plays its
 * FMOD mix through such a buffer). Prints key=value lines and "DSBENCH DONE":
 *   create_ms        DirectSoundCreate8 + SetCooperativeLevel
 *   cpu_ms, cpu_pct  the process's user+kernel time over the play period (GetProcessTimes)
 *   pos_moves        how often a buffer's play cursor moved between two samples (mixing runs) */
#define COBJMACROS
#define CINTERFACE
#include <windows.h>
#include <initguid.h>
#include <mmsystem.h>
#include <dsound.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>

static double qpf;

static double now_ms(void)
{
    LARGE_INTEGER c;
    QueryPerformanceCounter(&c);
    return c.QuadPart * 1000.0 / qpf;
}

static double cpu_ms(void)
{
    FILETIME c, e, k, u;
    GetProcessTimes(GetCurrentProcess(), &c, &e, &k, &u);
    return (((ULONGLONG)k.dwHighDateTime << 32 | k.dwLowDateTime) +
            ((ULONGLONG)u.dwHighDateTime << 32 | u.dwLowDateTime)) / 10000.0;
}

int main(int argc, char **argv)
{
    int n = argc > 1 ? atoi(argv[1]) : 8;
    int secs = argc > 2 ? atoi(argv[2]) : 5;
    int rate = argc > 3 ? atoi(argv[3]) : 44100;
    int ch = argc > 4 ? atoi(argv[4]) : 2;
    IDirectSound8 *ds = NULL;
    IDirectSoundBuffer **b;
    LARGE_INTEGER f;
    WAVEFORMATEX wfx = {0};
    DSBUFFERDESC d = {0};
    double t0, c0, c1, t1;
    int i, k, moves = 0;
    HRESULT hr;
    DWORD *last;

    QueryPerformanceFrequency(&f);
    qpf = (double)f.QuadPart;
    b = calloc(n, sizeof(*b));
    last = calloc(n, sizeof(*last));
    t0 = now_ms();
    hr = DirectSoundCreate8(NULL, &ds, NULL);
    if (FAILED(hr)) { printf("error=DirectSoundCreate8 hr=%08lx\n", hr); return 1; }
    hr = IDirectSound8_SetCooperativeLevel(ds, GetDesktopWindow(), DSSCL_PRIORITY);
    printf("create_ms=%.2f coop_hr=%08lx\n", now_ms() - t0, hr);
    wfx.wFormatTag = WAVE_FORMAT_PCM;
    wfx.nChannels = ch;
    wfx.nSamplesPerSec = rate;
    wfx.wBitsPerSample = 16;
    wfx.nBlockAlign = ch * 2;
    wfx.nAvgBytesPerSec = rate * wfx.nBlockAlign;
    d.dwSize = sizeof(d);
    d.dwFlags = DSBCAPS_CTRLVOLUME | DSBCAPS_CTRLPAN | DSBCAPS_CTRLFREQUENCY | DSBCAPS_GETCURRENTPOSITION2 |
                DSBCAPS_GLOBALFOCUS;
    d.dwBufferBytes = wfx.nAvgBytesPerSec;
    d.lpwfxFormat = &wfx;
    for (i = 0; i < n; i++)
    {
        void *p1, *p2;
        DWORD n1, n2, j;
        hr = IDirectSound8_CreateSoundBuffer(ds, &d, &b[i], NULL);
        if (FAILED(hr)) { printf("error=CreateSoundBuffer hr=%08lx\n", hr); return 1; }
        IDirectSoundBuffer_Lock(b[i], 0, 0, &p1, &n1, &p2, &n2, DSBLOCK_ENTIREBUFFER);
        for (j = 0; j < n1 / 2; j++)
            ((short *)p1)[j] = (short)(3.3 * sin(2 * 3.14159265358979 * (220.0 + 20 * i) * (j / ch) / rate));
        IDirectSoundBuffer_Unlock(b[i], p1, n1, p2, n2);
        IDirectSoundBuffer_SetPan(b[i], (i % 5 - 2) * 1000);
        IDirectSoundBuffer_SetVolume(b[i], -100 * (i % 4));
    }
    for (i = 0; i < n; i++)
        IDirectSoundBuffer_Play(b[i], 0, 0, DSBPLAY_LOOPING);
    Sleep(300); /* the mixer is running; measure the steady state */
    c0 = cpu_ms();
    t1 = now_ms();
    for (k = 0; k < secs * 10; k++)
    {
        Sleep(100);
        for (i = 0; i < n; i++)
        {
            DWORD play = 0, write = 0;
            IDirectSoundBuffer_GetCurrentPosition(b[i], &play, &write);
            if (play != last[i]) moves++;
            last[i] = play;
        }
    }
    c1 = cpu_ms();
    t1 = now_ms() - t1;
    printf("buffers=%d rate=%d channels=%d cpu_ms=%.1f cpu_pct=%.2f pos_moves=%d of=%d\n", n, rate, ch, c1 - c0,
           100.0 * (c1 - c0) / t1, moves, secs * 10 * n);
    for (i = 0; i < n; i++)
    {
        IDirectSoundBuffer_Stop(b[i]);
        IDirectSoundBuffer_Release(b[i]);
    }
    IDirectSound8_Release(ds);
    printf("DSBENCH DONE\n");
    return 0;
}
