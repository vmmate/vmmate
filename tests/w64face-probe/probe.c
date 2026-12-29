/* The W2 probe exe (docs/designs/d3d-wow64-native.md item 4): an i686 program that loads
 * vmmate_d3d.dll built with --features w64-mock (the in-process stand-in for the native provider),
 * resolves the faces' exports by name, creates a native device through the real D3D11CreateDevice
 * export (VMMATE_D3D_WOW64_NATIVE=1), and calls through the face vtables with the stack pointer
 * measured: plain calls, an F32 result in st0, inline AddRef/Release, a Detours trampoline (5 stolen
 * bytes replayed, then a jump to +5) and a vtable swap. The mock echoes 0x40000000 | method id; the ids
 * are contract rev 2's (GetType 288, GetResourceMinLOD 232). Prints "W64PROBE PASS" when every check holds.
 * Built and run by scripts/w64face-probe.sh under wine32. */
#include <windows.h>
#include <stdio.h>
#include <string.h>

typedef HRESULT(WINAPI *create_t)(void *, int, HMODULE, UINT, const int *, UINT, UINT, void **, int *, void **);

static int fails, checks;
#define CHECK(c, ...)                           \
    do {                                        \
        checks++;                               \
        if (!(c)) {                             \
            fails++;                            \
            printf("FAIL line %d: ", __LINE__); \
            printf(__VA_ARGS__);                \
            printf("\n");                       \
        }                                       \
    } while (0)

/* call_esp(f, words, n, out, fpu): pushes n words (words[0] = this), calls f;
 * out = {eax, edx, bytes popped by the callee, st0 when fpu} */
void __cdecl call_esp(void *f, const unsigned *w, unsigned n, unsigned *out, unsigned fpu);
__asm__(".intel_syntax noprefix\n"
        ".globl _call_esp\n"
        "_call_esp:\n"
        "push ebp\n mov ebp, esp\n push ebx\n push esi\n push edi\n"
        "mov ecx, [ebp+16]\n mov esi, [ebp+12]\n lea esi, [esi+ecx*4]\n"
        "2: test ecx, ecx\n jz 3f\n sub esi, 4\n push dword ptr [esi]\n dec ecx\n jmp 2b\n"
        "3: mov edi, esp\n call dword ptr [ebp+8]\n mov ecx, [ebp+20]\n mov [ecx], eax\n mov [ecx+4], edx\n"
        "mov eax, esp\n sub eax, edi\n mov [ecx+8], eax\n cmp dword ptr [ebp+24], 0\n je 4f\n fstp dword ptr [ecx+12]\n"
        "4: lea esp, [ebp-12]\n pop edi\n pop esi\n pop ebx\n pop ebp\n ret\n"
        ".att_syntax\n");

static HMODULE dll;
static void *ex(const char *name) {
    void *p = (void *)GetProcAddress(dll, name);
    CHECK(p != NULL, "export %s", name);
    return p;
}

static unsigned(WINAPI *tramp)(void *);
static int hits;
static unsigned WINAPI detour(void *self) {
    hits++;
    return tramp(self);
}

static void jmp(unsigned char *at, void *to) {
    unsigned rel = (unsigned)to - ((unsigned)at + 5);
    at[0] = 0xe9;
    memcpy(at + 1, &rel, 4);
}

static int slot_of(void **vtbl, void *fn, int max) {
    for (int k = 0; k < max; k++)
        if (vtbl[k] == fn) return k;
    return -1;
}

int main(void) {
    static const unsigned char prologue[6] = {0x8b, 0xff, 0x55, 0x8b, 0xec, 0x5d};
    unsigned out[4];
    dll = LoadLibraryA("vmmate_d3d.dll");
    CHECK(dll != NULL, "LoadLibrary vmmate_d3d.dll: %lu", GetLastError());
    if (!dll) return 2;
    ex("vmm_w64_call");
    ex("vmm_w64_probe");
    ex("vmm_w64_wait");
    ex("vmm_w64_av");
    unsigned char *gettype = ex("vmm_w64_ID3D11DeviceContext_GetType");
    void *minlod = ex("vmm_w64_ID3D11DeviceContext_GetResourceMinLOD");
    void *addref = ex("vmm_w64_IUnknown_AddRef"), *release = ex("vmm_w64_IUnknown_Release");
    void *qi = ex("vmm_w64_IUnknown_QueryInterface");
    if (fails) return 1;
    CHECK(!memcmp(gettype, prologue, 6), "GetType starts with the hot-patch prologue");

    create_t create = (create_t)ex("D3D11CreateDevice");
    void *dev = NULL, *ctx = NULL;
    int level = 0;
    HRESULT hr = create(NULL, 1, NULL, 0, NULL, 0, 7, &dev, &level, &ctx);
    CHECK(hr == 0 && dev && ctx && level == 0xb000, "native device: hr %#lx level %#x", hr, level);
    if (!dev || !ctx) return 1;
    void **dvt = *(void ***)dev, **cvt = *(void ***)ctx;
    CHECK(dvt[0] == qi && dvt[1] == addref && dvt[2] == release, "device vtable starts with our IUnknown exports");
    int ks = slot_of(cvt, gettype, 160), kl = slot_of(cvt, minlod, 160);
    CHECK(ks > 0 && kl > 0, "context vtable holds GetType (%d) and GetResourceMinLOD (%d)", ks, kl);
    if (ks < 0 || kl < 0) return 1;

    unsigned w[2] = {(unsigned)ctx, 0};
    call_esp(cvt[ks], w, 1, out, 0);
    CHECK(out[0] == 0x40000120 && out[2] == 4, "GetType: eax %#x popped %u", out[0], out[2]);
    w[1] = 0x1234;
    call_esp(cvt[kl], w, 2, out, 1);
    float st0;
    memcpy(&st0, &out[3], 4);
    CHECK(st0 == 232.0f && out[2] == 8, "GetResourceMinLOD: st0 %f popped %u", st0, out[2]);
    call_esp(cvt[1], w, 1, out, 0);
    CHECK(out[0] == 2 && out[2] == 4, "AddRef inline: %u", out[0]);
    call_esp(cvt[2], w, 1, out, 0);
    CHECK(out[0] == 1 && out[2] == 4, "Release inline: %u", out[0]);

    /* Detours: the 5 stolen bytes replayed in a trampoline, then a jump to +5 (pop ebp) */
    unsigned char *t = VirtualAlloc(NULL, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
    unsigned char saved[5];
    DWORD old;
    memcpy(saved, gettype, 5);
    memcpy(t, gettype, 5);
    jmp(t + 5, gettype + 5);
    tramp = (void *)t;
    VirtualProtect(gettype, 5, PAGE_EXECUTE_READWRITE, &old);
    jmp(gettype, (void *)detour);
    FlushInstructionCache(GetCurrentProcess(), gettype, 5);
    call_esp(cvt[ks], w, 1, out, 0);
    CHECK(out[0] == 0x40000120 && out[2] == 4 && hits == 1, "trampoline: eax %#x popped %u hits %d", out[0], out[2], hits);
    memcpy(gettype, saved, 5);
    VirtualProtect(gettype, 5, old, &old);
    FlushInstructionCache(GetCurrentProcess(), gettype, 5);

    /* a vtable swap, as overlays do */
    tramp = (void *)gettype;
    VirtualProtect(&cvt[ks], 4, PAGE_READWRITE, &old);
    cvt[ks] = (void *)detour;
    call_esp(cvt[ks], w, 1, out, 0);
    CHECK(out[0] == 0x40000120 && out[2] == 4 && hits == 2, "vtable swap: eax %#x hits %d", out[0], hits);
    cvt[ks] = gettype;
    VirtualProtect(&cvt[ks], 4, old, &old);

    printf("%s checks=%d fails=%d\n", fails ? "W64PROBE FAIL" : "W64PROBE PASS", checks, fails);
    return fails != 0;
}
