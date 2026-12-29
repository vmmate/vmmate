// SM 6.5 WaveMatch and WaveMultiPrefix ops
RWStructuredBuffer<uint> o : register(u0);
[numthreads(64, 1, 1)]
void main(uint i : SV_DispatchThreadID) {
    uint v = o[i];
    uint4 m = WaveMatch(v & 7);
    o[i] = WaveMultiPrefixSum(v, m) + WaveMultiPrefixCountBits(v > 3, m);
}
