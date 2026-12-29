// SM 6.0 wave intrinsics in compute (WaveOps)
RWStructuredBuffer<uint> o : register(u0);
[numthreads(64, 1, 1)]
void main(uint i : SV_DispatchThreadID) {
    uint v = o[i];
    uint s = WaveActiveSum(v);
    uint p = WavePrefixSum(v);
    uint r = WaveReadLaneAt(v, 3);
    uint4 b = WaveActiveBallot(v > 7);
    o[i] = s + p + r + b.x + (WaveIsFirstLane() ? 1u : 0u) + WaveGetLaneCount();
}
