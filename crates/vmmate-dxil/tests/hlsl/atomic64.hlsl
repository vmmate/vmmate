// SM 6.6 64-bit atomics (docs/designs/b3-dx12-ue5.md §11): Metal's ulong min/max with an unused
// result. CSMain runs in vmmate-metal tests/dxil_compute.rs::atomic64_min_max; the refused_*
// entries pin the refusal classes (tests/slots.rs).
RWTexture2D<uint64_t> Vis : register(u0);
RWStructuredBuffer<uint64_t> St : register(u1);
RWByteAddressBuffer Raw : register(u2);
RWStructuredBuffer<uint> Out : register(u3);

[numthreads(64, 1, 1)]
void CSMain(uint3 id : SV_DispatchThreadID) {
  uint64_t v = (uint64_t(id.x) << 40) | 0x123456789ull;
  InterlockedMax(Vis[uint2(1, 0)], v);
  InterlockedMin(Vis[uint2(0, 0)], v);
  InterlockedMax(St[0], v);
  InterlockedMin(St[1], v);
  Raw.InterlockedMax64(0, v);
  Raw.InterlockedMin64(8, v);
  // a 64-bit texel store and load through the (lo, hi) pair
  if (id.x == 5) {
    Vis[uint2(2, 0)] = v + 1;
  }
  AllMemoryBarrierWithGroupSync();
  if (id.x == 0) {
    uint64_t r = Vis[uint2(2, 0)];
    Out[0] = uint(r);
    Out[1] = uint(r >> 32);
  }
}

[numthreads(1, 1, 1)]
void refused_used(uint3 id : SV_DispatchThreadID) {
  uint64_t o;
  InterlockedMax(St[0], uint64_t(id.x), o);
  Out[0] = uint(o);
}

RWStructuredBuffer<int64_t> Si : register(u4);
[numthreads(1, 1, 1)]
void refused_signed(uint3 id : SV_DispatchThreadID) {
  InterlockedMax(Si[0], int64_t(id.x) - 5);
}

[numthreads(1, 1, 1)]
void refused_add(uint3 id : SV_DispatchThreadID) {
  InterlockedAdd(St[0], uint64_t(id.x));
}

// SM 6.6 heap-indexed 64-bit texture atomic (UE5 Nanite's visibility buffer through
// ResourceDescriptorHeap): the record's ATOMIC64 tag guards it (tests/slots.rs)
[numthreads(8, 8, 1)]
void heap_tex(uint3 id : SV_DispatchThreadID) {
  RWTexture2D<uint64_t> V = ResourceDescriptorHeap[3];
  InterlockedMax(V[id.xy], (uint64_t(id.x) << 32) | id.y);
}
