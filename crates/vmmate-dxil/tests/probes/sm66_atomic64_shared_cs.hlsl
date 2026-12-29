// SM 6.6 64-bit atomics on groupshared memory (AtomicInt64OnGroupShared)
groupshared uint64_t g;
RWStructuredBuffer<uint64_t> o : register(u0);
[numthreads(64, 1, 1)]
void main(uint t : SV_GroupThreadID, uint gi : SV_GroupID) {
    if (t == 0) g = 0;
    GroupMemoryBarrierWithGroupSync();
    InterlockedMax(g, ((uint64_t)t << 40) | gi);
    GroupMemoryBarrierWithGroupSync();
    if (t == 0) o[gi] = g;
}
