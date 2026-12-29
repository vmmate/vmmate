#include <metal_stdlib>
using namespace metal;

struct ClearParams {
    uint4 pattern[3];
    uint lo;
    uint hi;
    uint2 unused;
};

// One thread per 16 bytes. The 48 bytes of pattern repeat; only bytes lo up to hi are written.
// The ends are stored byte by byte rather than read, merged and stored: a neighbouring byte may
// be written by other GPU work at the same time.
kernel void vmmate_clear_buffer(device uchar *dst [[buffer(0)]],
                                constant ClearParams &p [[buffer(1)]],
                                uint i [[thread_position_in_grid]]) {
    uint at = i * 16;
    uint4 quad = p.pattern[i % 3];
    if (at >= p.lo && at + 16 <= p.hi) {
        *(device uint4 *)(dst + at) = quad;
        return;
    }
    for (uint b = 0; b < 16; b++) {
        if (at + b >= p.lo && at + b < p.hi) {
            dst[at + b] = uchar(quad[b / 4] >> (8 * (b % 4)));
        }
    }
}
