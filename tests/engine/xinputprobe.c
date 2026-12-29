/* XInput probe for the module harness (scripts/module-harness.py): prints one XInput
 * module's answers (return codes and out-data) for every export, every user index and the bad
 * arguments Wine's tests check, then which build served them (impl=...).
 *
 *   XPROBE_MODULE=xinput1_4 (default) | xinput1_3 | xinput1_2 | xinput1_1 | xinput9_1_0
 *   XPROBE_BENCH=N      also time N XInputGetState(0) calls and print ns per call (not compared)
 *
 * Built by the harness for aarch64, x86-64 (ARM64EC face) and i386 with llvm-mingw. */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct { WORD b; BYTE lt, rt; SHORT lx, ly, rx, ry; } PAD;
typedef struct { DWORD packet; PAD g; } STATE;
typedef struct { WORD l, r; } VIB;
typedef struct { BYTE type, sub; WORD flags; PAD g; VIB v; } CAPS;
typedef struct { CAPS c; WORD vid, pid, ver, u1; DWORD u2; } CAPSEX;
typedef struct { WORD vk, uni, flags; BYTE user, hid; } KEY;
typedef struct { BYTE type, level; } BATT;

static void pad(const char *tag, const PAD *g)
{
    printf("  %s b=%04x lt=%u rt=%u l=(%d,%d) r=(%d,%d)\n", tag, g->b, g->lt, g->rt, g->lx, g->ly, g->rx, g->ry);
}

int main(void)
{
    fprintf(stderr, "pid=%lu\n", (unsigned long)GetCurrentProcessId()); /* module-harness: this process's counters */
    char mod[64] = "xinput1_4", bench[32] = "";
    WCHAR wmod[80], impl[3][96];
    HMODULE h;
    DWORD (WINAPI *get)(DWORD, STATE *), (WINAPI *getex)(DWORD, STATE *), (WINAPI *set)(DWORD, VIB *);
    DWORD (WINAPI *caps)(DWORD, DWORD, CAPS *), (WINAPI *capsex)(DWORD, DWORD, DWORD, CAPSEX *);
    DWORD (WINAPI *batt)(DWORD, BYTE, BATT *), (WINAPI *key)(DWORD, DWORD, KEY *);
    DWORD (WINAPI *ds)(DWORD, GUID *, GUID *);
    void (WINAPI *enable)(BOOL);
    DWORD i, r;
    int pass;

    GetEnvironmentVariableA("XPROBE_MODULE", mod, sizeof(mod));
    GetEnvironmentVariableA("XPROBE_BENCH", bench, sizeof(bench));
    MultiByteToWideChar(CP_ACP, 0, mod, -1, wmod, 80);
    if (!(h = LoadLibraryW(wmod))) { printf("no %s\n", mod); return 1; }
    get = (void *)GetProcAddress(h, "XInputGetState");
    getex = (void *)GetProcAddress(h, (LPCSTR)100);
    set = (void *)GetProcAddress(h, "XInputSetState");
    caps = (void *)GetProcAddress(h, "XInputGetCapabilities");
    capsex = (void *)GetProcAddress(h, (LPCSTR)108);
    batt = (void *)GetProcAddress(h, "XInputGetBatteryInformation");
    key = (void *)GetProcAddress(h, "XInputGetKeystroke");
    ds = (void *)GetProcAddress(h, "XInputGetDSoundAudioDeviceGuids");
    enable = (void *)GetProcAddress(h, "XInputEnable");
    printf("%s exports: getex=%d capsex=%d batt=%d key=%d ds=%d enable=%d\n", mod, !!getex, !!capsex, !!batt,
           !!key, !!ds, !!enable);

    for (pass = 0; pass < 2; pass++)
    {
        printf("pass %d%s\n", pass, pass ? " (after XInputEnable(FALSE))" : "");
        if (pass && enable) enable(FALSE);
        for (i = 0; i <= 5; i++)
        {
            STATE s; CAPS c; BATT b; KEY k; CAPSEX cx; VIB v = {0, 0};
            memset(&s, 0xcc, sizeof(s));
            r = get(i, &s);
            printf(" get(%lu)=%lu packet>0=%d\n", i, r, !r && s.packet > 0);
            if (!r) pad("state", &s.g);
            if (getex)
            {
                memset(&s, 0xcc, sizeof(s));
                r = getex(i, &s);
                printf(" getex(%lu)=%lu\n", i, r);
                if (!r) pad("stateex", &s.g);
            }
            printf(" set(%lu)=%lu\n", i, set(i, &v));
            memset(&c, 0xcc, sizeof(c));
            r = caps(i, 1, &c);
            printf(" caps(%lu)=%lu\n", i, r);
            if (!r)
            {
                printf("  type=%u sub=%u flags=%#x vib=%u/%u\n", c.type, c.sub, c.flags, c.v.l, c.v.r);
                pad("caps", &c.g);
            }
            if (capsex)
            {
                memset(&cx, 0xcc, sizeof(cx));
                r = capsex(1, i, 0, &cx);
                printf(" capsex(%lu)=%lu", i, r);
                if (!r) printf(" vid=%04x pid=%04x", cx.vid, cx.pid);
                printf("\n");
            }
            if (batt)
            {
                memset(&b, 0, sizeof(b)); /* as Wine's test: Wine leaves it untouched when not connected */
                r = batt(i, 0, &b);
                printf(" batt(%lu)=%lu type=%u level=%u\n", i, r, b.type, b.level);
            }
            if (key)
            {
                memset(&k, 0, sizeof(k));
                r = key(i, 0, &k);
                printf(" key(%lu)=%lu", i, r);
                if (!r) printf(" vk=%04x flags=%u user=%u", k.vk, k.flags, k.user);
                printf("\n");
            }
            if (ds)
            {
                GUID g1, g2;
                memset(&g1, 0xff, sizeof(g1));
                memset(&g2, 0xff, sizeof(g2));
                r = ds(i, &g1, &g2);
                printf(" ds(%lu)=%lu\n", i, r);
            }
        }
        if (key)
        {
            KEY k;
            r = key(0xff, 0, &k);
            printf(" key(any)=%lu\n", r);
        }
        if (ds) printf(" ds(0,NULL)=%lu\n", ds(0, NULL, NULL));
        printf(" get(0,NULL)=%lu\n", get(0, NULL));
        if (pass && enable) enable(TRUE);
    }

    if (bench[0])
    {
        LARGE_INTEGER f, t0, t1;
        STATE s;
        int n = atoi(bench), j;
        QueryPerformanceFrequency(&f);
        get(0, &s);
        QueryPerformanceCounter(&t0);
        for (j = 0; j < n; j++) get(j & 3, &s);
        QueryPerformanceCounter(&t1);
        printf("bench %s XInputGetState: %.1f ns/call over %d calls\n", mod,
                (double)(t1.QuadPart - t0.QuadPart) * 1e9 / f.QuadPart / n, n);
    }

    swprintf(impl[0], 96, L"vmmate_%hs_arm64.dll", mod);
    swprintf(impl[1], 96, L"vmmate_%hs_ec.dll", mod);
    swprintf(impl[2], 96, L"vmmate_%hs_x86.dll", mod);
    printf("impl=%s\n", GetModuleHandleW(impl[0]) ? "arm64" : GetModuleHandleW(impl[1]) ? "ec"
                      : GetModuleHandleW(impl[2]) ? "x86" : "wine");
    fflush(stdout);
    return 0;
}
