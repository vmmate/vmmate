/* Engine probe (perf-v1 lane, engine patch 0198, lane patch 0002 before the merge): DirectMusic audio paths of one kind share the
 * performance's synth port. Game Maker 7 plays each sound through a new audio path; when every
 * CreateStandardAudioPath made a new port, the previous port's synth sink thread was stopped and
 * joined and a new one started and rendered (~50 ms each on the native engine: Iji at 12 FPS).
 *   dmpath.exe    InitAudio, then 40 CreateStandardAudioPath + Release cycles of one kind: each
 *                 must succeed and the 40 together must take < 400 ms (Windows: a few ms); then 40
 *                 cycles alternating DYNAMIC_MONO and DYNAMIC_STEREO, same bound (a stereo port
 *                 serves mono paths); then, on a performance without audio paths, AddPort(NULL),
 *                 AssignPChannelBlock(0) to an application port and AddPort(NULL) again must give
 *                 PChannels 0-15 back to a default port (the remembered port is forgotten).
 * Prints one line per check; exit 0 when all pass, 1 otherwise (2: no DirectMusic/audio, skipped).
 * i686-w64-mingw32-gcc -O1 -o dmpath32.exe dmpath.c -lole32 -ldxguid -luuid (also x86_64) */
#define COBJMACROS
#define INITGUID
#include <windows.h>
#include <stdio.h>
#include <dmusici.h>

static int path_cycles(IDirectMusicPerformance8 *perf, const LARGE_INTEGER *f, BOOL alternate)
{
    IDirectMusicAudioPath *path;
    LARGE_INTEGER t0, t1;
    int i, failures = 0;
    HRESULT hr;
    double ms;

    QueryPerformanceCounter(&t0);
    for (i = 0; i < 40; i++)
    {
        DWORD type = alternate && (i & 1) ? DMUS_APATH_DYNAMIC_MONO : DMUS_APATH_DYNAMIC_STEREO;

        hr = IDirectMusicPerformance8_CreateStandardAudioPath(perf, type, 16, TRUE, &path);
        if (FAILED(hr))
        {
            printf("FAIL CreateStandardAudioPath %d (type %lu): %#lx\n", i, type, hr);
            return 1;
        }
        IDirectMusicAudioPath_Release(path);
    }
    QueryPerformanceCounter(&t1);
    ms = (double)(t1.QuadPart - t0.QuadPart) * 1000.0 / (double)f->QuadPart;
    printf("%s 40 %s audio paths created and released in %.1f ms\n", ms < 400 ? "ok  " : "FAIL",
            alternate ? "mono/stereo alternating" : "stereo", ms);
    failures += ms >= 400;
    return failures;
}

static int assigned_block(void)
{
    DMUS_PORTPARAMS params = {.dwSize = sizeof(params), .dwValidParams = DMUS_PORTPARAMS_CHANNELGROUPS,
            .dwChannelGroups = 1};
    IDirectMusicPerformance8 *perf = NULL;
    IDirectMusicPort *app_port = NULL, *port = NULL;
    IDirectMusic *dmusic = NULL;
    IDirectMusic8 *dmusic8 = NULL;
    DWORD group, channel;
    int failures = 0;
    GUID guid;
    HRESULT hr;

    if (FAILED(hr = CoCreateInstance(&CLSID_DirectMusicPerformance, NULL, CLSCTX_INPROC_SERVER,
            &IID_IDirectMusicPerformance8, (void **)&perf))
            || FAILED(hr = IDirectMusicPerformance8_Init(perf, &dmusic, NULL, NULL))
            || FAILED(hr = IDirectMusic_QueryInterface(dmusic, &IID_IDirectMusic8, (void **)&dmusic8))
            || FAILED(hr = IDirectMusicPerformance8_AddPort(perf, NULL))
            || FAILED(hr = IDirectMusic8_GetDefaultPort(dmusic8, &guid))
            || FAILED(hr = IDirectMusic8_CreatePort(dmusic8, &guid, &params, &app_port, NULL)))
    {
        printf("skip assigned block: setup failed (%#lx)\n", hr);
        goto done;
    }
    if (FAILED(hr = IDirectMusicPerformance8_AssignPChannelBlock(perf, 0, app_port, 1)))
    {
        printf("FAIL AssignPChannelBlock: %#lx\n", hr);
        failures++;
        goto done;
    }
    hr = IDirectMusicPerformance8_AddPort(perf, NULL);
    if (SUCCEEDED(hr))
        hr = IDirectMusicPerformance8_PChannelInfo(perf, 0, &port, &group, &channel);
    if (FAILED(hr) || !port || port == app_port)
    {
        printf("FAIL AddPort(NULL) after AssignPChannelBlock left PChannel 0 on the application port (hr %#lx)\n", hr);
        failures++;
    }
    else
        printf("ok   AddPort(NULL) after AssignPChannelBlock gives PChannel 0 a default port\n");
done:
    if (port) IDirectMusicPort_Release(port);
    if (app_port) IDirectMusicPort_Release(app_port);
    if (dmusic8) IDirectMusic8_Release(dmusic8);
    if (perf)
    {
        IDirectMusicPerformance8_CloseDown(perf);
        IDirectMusicPerformance8_Release(perf);
    }
    if (dmusic) IDirectMusic_Release(dmusic);
    return failures;
}

int main(void)
{
    IDirectMusicPerformance8 *perf = NULL;
    LARGE_INTEGER f;
    int failures = 0;
    HRESULT hr;

    CoInitialize(NULL);
    hr = CoCreateInstance(&CLSID_DirectMusicPerformance, NULL, CLSCTX_INPROC_SERVER,
            &IID_IDirectMusicPerformance8, (void **)&perf);
    if (FAILED(hr))
    {
        printf("skip no DirectMusic performance (%#lx)\n", hr);
        return 2;
    }
    hr = IDirectMusicPerformance8_InitAudio(perf, NULL, NULL, NULL, DMUS_APATH_SHARED_STEREOPLUSREVERB, 64,
            DMUS_AUDIOF_ALL, NULL);
    if (FAILED(hr))
    {
        printf("skip InitAudio failed (%#lx): no audio output\n", hr);
        IDirectMusicPerformance8_Release(perf);
        return 2;
    }
    QueryPerformanceFrequency(&f);
    failures += path_cycles(perf, &f, FALSE);
    failures += path_cycles(perf, &f, TRUE);
    IDirectMusicPerformance8_CloseDown(perf);
    IDirectMusicPerformance8_Release(perf);
    failures += assigned_block();
    CoUninitialize();
    printf("%s\n", failures ? "FAILED" : "PASSED");
    return failures != 0;
}
