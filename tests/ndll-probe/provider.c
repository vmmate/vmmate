/* W4 engine probe: a slot-1 test provider for xtajit's ABI 3
 * (ABI 2's call record plus a trailing per-thread word this provider never reads).
 * Loaded through VMMATE_X86_NDLL_D3D_LIB with VMMATE_D3D_WOW64_NATIVE=1 in place of libvmmate_d3d_ndll.dylib;
 * it binds w4probe.dll's exports (w4probe.c). Test only: never installed into an engine or shipped. */
#include <stddef.h>
#include <stdint.h>

typedef struct {
    const char *module, *name;
    uint32_t id;
    const char *aux[2];
} NdllExport;

typedef struct {
    uint64_t args[4], teb32, aux[2];
    uint32_t eax, pop;
    uint64_t target, arg0, esp;
} NdllCall;

typedef struct {
    uint32_t size, abi;
    int32_t (*copy_in)(uint8_t *dst, uint64_t src, size_t n);
    int32_t (*copy_out)(uint64_t dst, const uint8_t *src, size_t n);
    int32_t (*bound)(uint64_t addr);
    uint64_t (*landed)(void);
} NdllHost;

_Static_assert(sizeof(NdllExport) == 40, "NdllExport");
_Static_assert(sizeof(NdllCall) == 88 && offsetof(NdllCall, esp) == 80, "NdllCall");
_Static_assert(sizeof(NdllHost) == 40, "NdllHost");

enum { RETURN = 0, TAIL = 2, DECLINE = 1 };

static const NdllHost *H;
static const NdllExport E[] = {
    {"w4probe.dll", "Sum9", 1, {0, 0}},
    {"w4probe.dll", "Tail1", 2, {"TailTarget", 0}},
    {"w4probe.dll", "Fault1", 3, {0, 0}},
    {"w4probe.dll", "Out1", 4, {0, 0}},
};

uint32_t vmm_ndll_abi(void) { return 3; }

const NdllExport *vmm_ndll_exports(uint32_t *n)
{
    *n = sizeof(E) / sizeof(E[0]);
    return E;
}

uint32_t vmm_ndll_host(const NdllHost *h)
{
    if (h->size < sizeof(NdllHost) || h->abi != 3) return 1;
    H = h;
    return 0;
}

uint32_t vmm_ndll_call(uint32_t id, NdllCall *c)
{
    uint32_t a[9], v, i, s = 0;
    if (H->landed()) return DECLINE;
    switch (id) {
    case 1: /* Sum9: 4 arguments inline, 5 read from the guest stack */
        for (i = 0; i < 4; i++) a[i] = (uint32_t)c->args[i];
        if (H->copy_in((uint8_t *)&a[4], c->esp + 4 + 16, 20)) return DECLINE;
        for (i = 0; i < 9; i++) s += a[i] * (i + 1);
        c->eax = s ^ 0x5eed;
        c->pop = 36;
        return RETURN;
    case 2: /* Tail1: jump to TailTarget with the stack untouched */
        c->target = c->aux[0];
        return TAIL;
    case 3: /* Fault1: a fault-safe read; a fault declines before any state change */
        if (H->copy_in((uint8_t *)&v, c->args[0], 4)) return DECLINE;
        c->eax = v ^ 0xf00d;
        c->pop = 4;
        return RETURN;
    case 4: /* Out1: an output written through copy_out */
        v = (uint32_t)c->args[1];
        if (H->copy_out(c->args[0], (const uint8_t *)&v, 4)) return DECLINE;
        c->eax = 0x0c0c;
        c->pop = 8;
        return RETURN;
    }
    return DECLINE;
}
