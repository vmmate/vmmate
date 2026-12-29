/* SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE) */
/* K6d: differential fuzz of Wine's context_to_server/context_from_server (extracted from the lane tree's
 * dlls/ntdll/unix/thread.c into wine_ctx.inc) against vmmate-nt's (vmm_context_to/from_server).
 * Built and run by ctxfuzz.sh (this directory); wine_ctx.inc is generated in its output directory, never committed. Prints one summary line: "ctxfuzz: N cases, M mismatches". */
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <time.h>
#include "ntstatus.h"
#define WIN32_NO_STATUS
#include "windef.h"
#include "winternl.h"
#include "wine/server_protocol.h"

#include "wine_ctx.inc"

uint32_t vmm_context_to_server(void *to, uint32_t to_machine, const void *src, uint32_t from_machine);
uint32_t vmm_context_from_server(void *dst, const void *from, uint32_t machine);
size_t vmm_context_span(const void *ctx, uint32_t machine);

C_ASSERT( sizeof(struct context_data) == 0x6b8 );

static uint64_t s = 0x9e3779b97f4a7c15ull;
static uint64_t rnd(void) { s ^= s >> 12; s ^= s << 25; s ^= s >> 27; return s * 0x2545f4914f6cdd1dull; }
static void fill(void *p, size_t n) { unsigned char *b = p; for (size_t i = 0; i < n; i++) b[i] = rnd(); }

static const USHORT machines[] = { IMAGE_FILE_MACHINE_I386, IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARMNT,
                                   IMAGE_FILE_MACHINE_ARM64, 0x1234 };
static size_t ctx_size(USHORT m)
{
    switch (m)
    {
    case IMAGE_FILE_MACHINE_I386: return sizeof(I386_CONTEXT);
    case IMAGE_FILE_MACHINE_AMD64: return sizeof(AMD64_CONTEXT);
    case IMAGE_FILE_MACHINE_ARMNT: return sizeof(ARM_CONTEXT);
    case IMAGE_FILE_MACHINE_ARM64: return sizeof(ARM64_NT_CONTEXT);
    }
    return 0;
}
static DWORD arch_bit(USHORT m)
{
    switch (m)
    {
    case IMAGE_FILE_MACHINE_I386: return CONTEXT_i386;
    case IMAGE_FILE_MACHINE_AMD64: return CONTEXT_AMD64;
    case IMAGE_FILE_MACHINE_ARMNT: return CONTEXT_ARM;
    case IMAGE_FILE_MACHINE_ARM64: return CONTEXT_ARM64;
    }
    return 0;
}

/* random flags; with XSTATE a CONTEXT_EX after the context pointing at an XSTATE right behind it */
static size_t flags_off(USHORT m) { return m == IMAGE_FILE_MACHINE_AMD64 ? offsetof(AMD64_CONTEXT, ContextFlags) : 0; }

static void shape(unsigned char *buf, USHORT m)
{
    size_t n = ctx_size(m);
    DWORD f = arch_bit(m) | (rnd() & 0x7f);
    static const DWORD hi[] = { 0, CONTEXT_EXCEPTION_REQUEST, CONTEXT_EXCEPTION_REPORTING,
                                CONTEXT_EXCEPTION_REPORTING | CONTEXT_SERVICE_ACTIVE,
                                CONTEXT_EXCEPTION_REPORTING | CONTEXT_EXCEPTION_ACTIVE,
                                CONTEXT_EXCEPTION_REQUEST | CONTEXT_EXCEPTION_ACTIVE | CONTEXT_SERVICE_ACTIVE };
    if (!n) return;
    f |= hi[rnd() % 6];
    if (rnd() % 4 == 0) f &= ~0x40u;
    memcpy( buf + flags_off(m), &f, 4 );
    if (f & 0x40)
    {
        LONG off = 32;
        static const ULONG64 cm[] = { 0, 0, 4, 3, 7, 0x8000000000000004ull, 0x8000000000000003ull };
        ULONG64 c = cm[rnd() % 7], mask = rnd() & 7;
        memcpy( buf + n + 16, &off, 4 );
        memcpy( buf + n + 32, &mask, 8 );
        memcpy( buf + n + 40, &c, 8 );
        if (rnd() % 3 == 0) memset( buf + n + 32 + 64, 0, 256 );
    }
}

static double now(void) { struct timespec t; clock_gettime( CLOCK_MONOTONIC, &t ); return t.tv_sec + t.tv_nsec * 1e-9; }

static void bench(void)
{
    static ARM64_NT_CONTEXT c __attribute__((aligned(16)));
    static I386_CONTEXT w;
    struct context_data d;
    const int n = 2000000;
    volatile unsigned sink = 0;
    double t0;
    for (int impl = 0; impl < 2; impl++)
    {
        c.ContextFlags = CONTEXT_ARM64_FULL; w.ContextFlags = CONTEXT_I386_ALL;
        t0 = now();
        for (int i = 0; i < n; i++)
        {
            if (impl) { vmm_context_to_server( &d, IMAGE_FILE_MACHINE_ARM64, &c, IMAGE_FILE_MACHINE_ARM64 ); vmm_context_from_server( &c, &d, IMAGE_FILE_MACHINE_ARM64 ); }
            else { context_to_server( &d, IMAGE_FILE_MACHINE_ARM64, &c, IMAGE_FILE_MACHINE_ARM64 ); context_from_server( &c, &d, IMAGE_FILE_MACHINE_ARM64 ); }
            sink += d.flags;
        }
        printf( "%s arm64 to+from: %.1f ns\n", impl ? "rust" : "wine", (now() - t0) * 1e9 / n );
        t0 = now();
        for (int i = 0; i < n; i++)
        {
            if (impl) { vmm_context_to_server( &d, IMAGE_FILE_MACHINE_I386, &w, IMAGE_FILE_MACHINE_I386 ); vmm_context_from_server( &w, &d, IMAGE_FILE_MACHINE_I386 ); }
            else { context_to_server( &d, IMAGE_FILE_MACHINE_I386, &w, IMAGE_FILE_MACHINE_I386 ); context_from_server( &w, &d, IMAGE_FILE_MACHINE_I386 ); }
            sink += d.flags;
        }
        printf( "%s i386 to+from: %.1f ns\n", impl ? "rust" : "wine", (now() - t0) * 1e9 / n );
    }
}

int main(int argc, char **argv)
{
    if (argc > 2 && !strcmp( argv[2], "bench" )) { bench(); return 0; }
    long iters = argc > 1 ? atol( argv[1] ) : 200000, cases = 0, bad = 0;
    static unsigned char src[4096] __attribute__((aligned(16))), d1[4096] __attribute__((aligned(16))),
        d2[4096] __attribute__((aligned(16)));
    struct context_data a, b;

    for (long it = 0; it < iters; it++)
    {
        USHORT fm = machines[rnd() % 5], tm = machines[rnd() % 5];
        NTSTATUS sa, sb;

        /* to server */
        fill( src, sizeof(src) );
        shape( src, fm );
        fill( &a, sizeof(a) ); fill( &b, sizeof(b) );
        sa = context_to_server( &a, tm, src, fm );
        sb = vmm_context_to_server( &b, tm, src, fm );
        cases++;
        if (sa != sb || memcmp( &a, &b, sizeof(a) ))
        {
            size_t i = 0;
            while (i < sizeof(a) && ((unsigned char *)&a)[i] == ((unsigned char *)&b)[i]) i++;
            if (bad++ < 20) printf( "to   %04x->%04x flags %08x: status %x/%x first diff at %#zx\n", fm, tm,
                                    *(DWORD *)(src + flags_off(fm)), (unsigned)sa, (unsigned)sb, i );
        }

        /* from server: a random record of one machine into a context of another */
        fill( &a, sizeof(a) );
        a.machine = machines[rnd() % 5];
        a.flags = rnd() & 0xff;
        a.exec_space.space.space = rnd() % 4;
        fill( d1, sizeof(d1) );
        shape( d1, tm );
        memcpy( d2, d1, sizeof(d2) );
        sa = context_from_server( d1, &a, tm );
        sb = vmm_context_from_server( d2, &a, tm );
        cases++;
        if (sa != sb || memcmp( d1, d2, sizeof(d1) ))
        {
            size_t i = 0;
            while (i < sizeof(d1) && d1[i] == d2[i]) i++;
            if (bad++ < 20) printf( "from %04x->%04x flags %08x srvflags %02x: status %x/%x first diff at %#zx\n",
                                    (unsigned)a.machine, tm, *(DWORD *)(d2 + flags_off(tm)), a.flags, (unsigned)sa, (unsigned)sb, i );
        }
        if (ctx_size( tm ) && vmm_context_span( d1, tm ) == 0 && (*(DWORD *)(d1 + flags_off(tm)) & 0x40) &&
            (tm == IMAGE_FILE_MACHINE_I386 || tm == IMAGE_FILE_MACHINE_AMD64))
        {
            if (bad++ < 20) printf( "span 0 for a contiguous XSTATE (%04x)\n", tm );
        }
    }
    printf( "ctxfuzz: %ld cases, %ld mismatches\n", cases, bad );
    return bad != 0;
}
