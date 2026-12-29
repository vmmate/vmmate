// 64-bit wave reductions (Metal has none: vmmate-dxil emulates them from 32-bit ones).
// Thread i of 32 (one SIMD group): x = (i << 40) + 0xFFFFFFFF + i; out[0..] = active sum,
// min, max (unsigned), signed min of -x, prefix sum at each lane; out[36..39] = active bit
// and, or, xor (Metal has no 64-bit simd bit ops either: per 32-bit word).
RWStructuredBuffer<uint64_t> outs : register(u0);

[numthreads(32, 1, 1)]
void cs_main(uint i : SV_GroupIndex)
{
    uint64_t x = ((uint64_t)i << 40) + 0xFFFFFFFFull + i;
    uint64_t s = WaveActiveSum(x);
    uint64_t mn = WaveActiveMin(x);
    uint64_t mx = WaveActiveMax(x);
    int64_t smn = WaveActiveMin(-(int64_t)x);
    uint64_t p = WavePrefixSum(x);
    uint64_t ba = WaveActiveBitAnd(x);
    uint64_t bo = WaveActiveBitOr(x);
    uint64_t bx = WaveActiveBitXor(x);
    if (i == 0) {
        outs[36] = ba;
        outs[37] = bo;
        outs[38] = bx;
        outs[0] = s;
        outs[1] = mn;
        outs[2] = mx;
        outs[3] = (uint64_t)smn;
    }
    outs[4 + i] = p;
}
