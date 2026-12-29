/* XInput differential fuzz target (scripts/diff-fuzz.py; protocol: dfz.h).
 * Both arms see no pad (Wine's module: none in a headless environment; ours: VMMATE_INPUT_FAKE=0), so the
 * cases compare argument checking and the no-pad answers of xinput1_4, xinput1_3 and xinput9_1_0: every export
 * (by name and the ordinals 100-108), user indices 0-5, XUSER_INDEX_ANY, wild values, NULL out pointers,
 * flags and device types, XInputEnable on and off. Each case ends with XInputEnable(TRUE) on every module. */
#define DFZ_CASE_LEN 96
#include "dfz.h"

static const char *MODS[] = { "xinput1_4.dll", "xinput1_3.dll", "xinput9_1_0.dll" };
static HMODULE mods[3];
/* XInputGetAudioDeviceIds is a stub in Wine's xinput1_4 (EXCEPTION_WINE_STUB ends the process) and ours
 * forwards it there, so both arms crash on every call: off unless DFZ_XINPUT_IDS=1 (2026-11-03). */
static int with_ids;
typedef DWORD (WINAPI *fn2)(DWORD, void *);
typedef DWORD (WINAPI *fn3)(DWORD, DWORD, void *);
typedef DWORD (WINAPI *fn4)(DWORD, DWORD, DWORD, void *);
typedef DWORD (WINAPI *fnids)(DWORD, WCHAR *, UINT *, WCHAR *, UINT *);
typedef DWORD (WINAPI *fnds)(DWORD, GUID *, GUID *);
typedef DWORD (WINAPI *fnbatt)(DWORD, BYTE, void *);
typedef void (WINAPI *fnen)(BOOL);

static void dfz_init(void)
{
    int i;
    char v[8];
    for (i = 0; i < 3; i++) mods[i] = LoadLibraryA(MODS[i]);
    with_ids = GetEnvironmentVariableA("DFZ_XINPUT_IDS", v, sizeof(v)) && v[0] == '1';
}

static DWORD user(dfz_in *in)
{
    uint32_t r = dfz_u8(in);
    if (r < 200) return r % 6;
    if (r < 230) return 0xff;
    if (r < 240) return 0xffffffff;
    return dfz_u32(in);
}

static void dfz_case(dfz_in *in)
{
    static UCHAR a[256], b[256];
    int ops = 0, i;
    while (dfz_more(in) && ops++ < 24)
    {
        int mi = dfz_pick(in, 3);
        HMODULE m = mods[mi];
        uint32_t op = dfz_pick(in, 10);
        DWORD u = user(in), r;
        UCHAR *p = (dfz_u8(in) & 7) ? a : NULL;
        void *f;
        if (!m) { dfz_rec("nomod %d", mi); continue; }
        if (op == 8 && !with_ids) op = 0;
        dfz_fill(a, sizeof(a));
        switch (op)
        {
        case 0: case 1: /* XInputGetState / GetStateEx (ordinal 100) */
            f = GetProcAddress(m, op ? (LPCSTR)100 : "XInputGetState");
            if (!f) { dfz_rec("m%d op%u absent", mi, op); break; }
            SetLastError(0xdeadbeef);
            r = ((fn2)f)(u, p);
            dfz_rec("m%d %s %lu p%d = %lu le=%lx", mi, op ? "getex" : "get", u, !!p, r, GetLastError());
            dfz_buf("state", p, op ? 20 : 16);
            break;
        case 2: { /* XInputSetState */
            WORD vib[2] = { (WORD)dfz_u16(in), (WORD)dfz_u16(in) };
            f = GetProcAddress(m, "XInputSetState");
            SetLastError(0xdeadbeef);
            r = ((fn2)f)(u, p ? (void *)vib : NULL);
            dfz_rec("m%d set %lu p%d = %lu le=%lx", mi, u, !!p, r, GetLastError());
            break; }
        case 3: { /* XInputGetCapabilities */
            DWORD fl = dfz_u8(in) < 200 ? dfz_pick(in, 3) : dfz_u32(in);
            f = GetProcAddress(m, "XInputGetCapabilities");
            SetLastError(0xdeadbeef);
            r = ((fn3)f)(u, fl, p);
            dfz_rec("m%d caps %lu %lx p%d = %lu le=%lx", mi, u, fl, !!p, r, GetLastError());
            dfz_buf("caps", p, 20);
            break; }
        case 4: { /* XInputGetCapabilitiesEx (ordinal 108) */
            DWORD one = dfz_u8(in) < 200 ? 1 : dfz_u32(in), fl = dfz_pick(in, 3);
            f = GetProcAddress(m, (LPCSTR)108);
            if (!f) { dfz_rec("m%d capsex absent", mi); break; }
            SetLastError(0xdeadbeef);
            r = ((fn4)f)(one, u, fl, p);
            dfz_rec("m%d capsex %lu %lu %lx p%d = %lu le=%lx", mi, one, u, fl, !!p, r, GetLastError());
            dfz_buf("capsex", p, 32);
            break; }
        case 5: { /* XInputGetBatteryInformation */
            BYTE ty = dfz_u8(in) < 200 ? dfz_pick(in, 3) : dfz_u8(in);
            f = GetProcAddress(m, "XInputGetBatteryInformation");
            if (!f) { dfz_rec("m%d batt absent", mi); break; }
            SetLastError(0xdeadbeef);
            r = ((fnbatt)f)(u, ty, p);
            dfz_rec("m%d batt %lu %u p%d = %lu le=%lx", mi, u, ty, !!p, r, GetLastError());
            dfz_buf("batt", p, 2);
            break; }
        case 6: { /* XInputGetKeystroke */
            DWORD res = dfz_u8(in) < 220 ? 0 : dfz_u32(in);
            f = GetProcAddress(m, "XInputGetKeystroke");
            if (!f) { dfz_rec("m%d key absent", mi); break; }
            SetLastError(0xdeadbeef);
            r = ((fn3)f)(u, res, p);
            dfz_rec("m%d key %lu %lx p%d = %lu le=%lx", mi, u, res, !!p, r, GetLastError());
            dfz_buf("key", p, 8);
            break; }
        case 7: { /* XInputGetDSoundAudioDeviceGuids */
            f = GetProcAddress(m, "XInputGetDSoundAudioDeviceGuids");
            if (!f) { dfz_rec("m%d ds absent", mi); break; }
            dfz_fill(b, sizeof(b));
            SetLastError(0xdeadbeef);
            {
                GUID *cap = (dfz_u8(in) & 7) ? (GUID *)b : NULL;
                r = ((fnds)f)(u, p ? (GUID *)a : NULL, cap);
                dfz_rec("m%d ds %lu p%d%d = %lu le=%lx", mi, u, !!p, !!cap, r, GetLastError());
            }
            dfz_buf("render", p, 16);
            dfz_buf("capture", b, 16);
            break; }
        case 8: { /* XInputGetAudioDeviceIds */
            UINT rc = dfz_len(in, 64, 128), cc = dfz_len(in, 64, 128);
            int w = dfz_u8(in);
            f = GetProcAddress(m, "XInputGetAudioDeviceIds");
            if (!f) { dfz_rec("m%d ids absent", mi); break; }
            dfz_fill(b, sizeof(b));
            SetLastError(0xdeadbeef);
            r = ((fnids)f)(u, (w & 1) ? (WCHAR *)a : NULL, (w & 2) ? &rc : NULL, (w & 4) ? (WCHAR *)b : NULL,
                           (w & 8) ? &cc : NULL);
            dfz_rec("m%d ids %lu %x = %lu le=%lx rc=%u cc=%u", mi, u, w & 15, r, GetLastError(), rc, cc);
            dfz_buf("rid", a, 256);
            dfz_buf("cid", b, 256);
            break; }
        case 9: { /* XInputEnable */
            BOOL on = dfz_u8(in) & 1;
            f = GetProcAddress(m, "XInputEnable");
            if (!f) { dfz_rec("m%d enable absent", mi); break; }
            SetLastError(0xdeadbeef);
            ((fnen)f)(on);
            dfz_rec("m%d enable %d le=%lx", mi, on, GetLastError());
            break; }
        }
    }
    for (i = 0; i < 3; i++)
    {
        void *f = mods[i] ? (void *)GetProcAddress(mods[i], "XInputEnable") : NULL;
        if (f) ((fnen)f)(TRUE);
    }
}
