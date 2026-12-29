// Typed buffers through heap records (docs/designs/b3-dx12-ue5.md §11.2): vmmate-gpu
// tests/bindless.rs runs it with Metal's texture buffers and with the address path
// (Executor::force_typed_address_path) and compares the two, and reads the last texel of a
// view of more than 2^28 texels (address path only).
cbuffer C : register(b0) {
  uint f_i; uint u_i; uint s_i; uint o_i;
  uint wf_i; uint wu_i; uint last; uint a_i;
};

[numthreads(64, 1, 1)]
void CSMain(uint3 id : SV_DispatchThreadID) {
  Buffer<float4> F = ResourceDescriptorHeap[f_i];
  Buffer<uint4> U = ResourceDescriptorHeap[u_i];
  Buffer<int4> S = ResourceDescriptorHeap[s_i];
  RWStructuredBuffer<uint4> O = ResourceDescriptorHeap[o_i];
  RWBuffer<float4> WF = ResourceDescriptorHeap[wf_i];
  RWBuffer<uint4> WU = ResourceDescriptorHeap[wu_i];
  uint i = id.x == 63 ? last : id.x;
  O[id.x * 3 + 0] = asuint(F[i]);
  O[id.x * 3 + 1] = U[i];
  O[id.x * 3 + 2] = asuint(S[i]);
  float t = id.x / 63.0;
  WF[id.x] = float4(t, -t, id.x * 0.25 - 4.0, 0.5);
  WU[id.x] = uint4(id.x, id.x * 3, 70000 + id.x, 255 - id.x);
  RWBuffer<uint> A = ResourceDescriptorHeap[a_i];
  uint old;
  InterlockedAdd(A[1], id.x + 1, old);
  InterlockedMax(A[0], old);
}
