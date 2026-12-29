/* capdev: how many audio capture and render devices a Windows program sees (design mac-file-grants.md 1.4: no
 * capture device without the environment's microphone grant), and the render devices' names (engine patch 0155: no
 * render device that also has input streams on the Mac without the grant, since an output unit on such a device
 * makes coreaudiod ask macOS for the Microphone). Only enumerates and reads endpoint properties: it never opens or
 * starts a stream, so it can never make macOS ask for the microphone. Prints "capture N", "render N", one
 * "rendername <UTF-8 name>" per render device, "wavein N", "waveout N". Exit 0. */
#define COBJMACROS
#include <windows.h>
#include <initguid.h>
#include <mmdeviceapi.h>
#include <functiondiscoverykeys_devpkey.h>
#include <mmsystem.h>
#include <stdio.h>

static UINT count(IMMDeviceEnumerator *e, EDataFlow flow)
{
    IMMDeviceCollection *c;
    UINT n = 0;
    if (FAILED(IMMDeviceEnumerator_EnumAudioEndpoints(e, flow, DEVICE_STATE_ACTIVE, &c))) return 0;
    IMMDeviceCollection_GetCount(c, &n);
    IMMDeviceCollection_Release(c);
    return n;
}

static void render_names(IMMDeviceEnumerator *e)
{
    IMMDeviceCollection *c;
    UINT n = 0, i;
    if (FAILED(IMMDeviceEnumerator_EnumAudioEndpoints(e, eRender, DEVICE_STATE_ACTIVE, &c))) return;
    IMMDeviceCollection_GetCount(c, &n);
    for (i = 0; i < n; i++)
    {
        IMMDevice *d;
        IPropertyStore *ps;
        PROPVARIANT v;
        char name[512];
        if (FAILED(IMMDeviceCollection_Item(c, i, &d))) continue;
        if (SUCCEEDED(IMMDevice_OpenPropertyStore(d, STGM_READ, &ps)))
        {
            PropVariantInit(&v);
            if (SUCCEEDED(IPropertyStore_GetValue(ps, &PKEY_Device_FriendlyName, &v)) && v.vt == VT_LPWSTR
                && WideCharToMultiByte(CP_UTF8, 0, v.pwszVal, -1, name, sizeof(name), NULL, NULL))
                printf("rendername %s\n", name);
            PropVariantClear(&v);
            IPropertyStore_Release(ps);
        }
        IMMDevice_Release(d);
    }
    IMMDeviceCollection_Release(c);
}

int main(void)
{
    IMMDeviceEnumerator *e = NULL;
    CoInitializeEx(NULL, COINIT_MULTITHREADED);
    if (SUCCEEDED(CoCreateInstance(&CLSID_MMDeviceEnumerator, NULL, CLSCTX_INPROC_SERVER, &IID_IMMDeviceEnumerator,
                                   (void **)&e)))
    {
        printf("capture %u\n", count(e, eCapture));
        printf("render %u\n", count(e, eRender));
        render_names(e);
        IMMDeviceEnumerator_Release(e);
    }
    else printf("capture -1\nrender -1\n");
    printf("wavein %u\nwaveout %u\n", waveInGetNumDevs(), waveOutGetNumDevs());
    fflush(stdout);
    return 0;
}
