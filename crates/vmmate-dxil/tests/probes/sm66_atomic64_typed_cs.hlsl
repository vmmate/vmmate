// SM 6.6 64-bit atomics on a typed UAV (AtomicInt64OnTypedResource)
RWTexture2D<uint64_t> vis : register(u0);
[numthreads(8, 8, 1)]
void main(uint2 i : SV_DispatchThreadID) {
    uint64_t key = ((uint64_t)i.x << 32) | i.y;
    InterlockedMax(vis[i], key);
}
