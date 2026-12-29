// SM 6.5-6.6 operations the D3D12 caps contract needs lowered before HighestShaderModel says
// 6.6 (crates/vmmate-d3d12/src/caps.rs SM66_OPS): pack / unpack, WaveMatch, WaveMultiPrefix*,
// sample positions. CSMain runs on the GPU in crates/vmmate-metal/tests/dxil_compute.rs
// (sm66_pack_unpack_and_wave_match); PSMain is translated and compiled only.
// Built by crates/vmmate-dxil/tests/hlsl/build.sh with DXC into tests/corpus/feature/.

RWByteAddressBuffer Out : register(u0);
ByteAddressBuffer In : register(t0);

// 64 threads, 8 words each:
//  0 pack_u8(In bytes as int4, trunc)     1 pack_clamp_u8     2 pack_clamp_s8
//  3 unpack_s8s32(In).x + .y + .z + .w    4 unpack_u8u32(In).w
//  5 WaveMatch(tid.x % 3).x               6 WaveMultiPrefixSum(tid.x, partition by tid.x % 3)
//  7 WaveMultiPrefixCountBits((tid.x & 1) == 0, same partition)
[numthreads(64, 1, 1)]
void CSMain(uint3 tid : SV_DispatchThreadID)
{
    uint v = In.Load(tid.x * 4);
    int4 s = int4(int(v & 0xFF) - 128, int((v >> 8) & 0x3FF) - 512, int(v >> 20) - 2048, int(tid.x) - 32);
    uint o = tid.x * 32;
    Out.Store(o + 0, (uint)pack_u8(s));
    Out.Store(o + 4, (uint)pack_clamp_u8(s));
    Out.Store(o + 8, (uint)pack_clamp_s8(s));
    int4 us = unpack_s8s32((int8_t4_packed)v);
    Out.Store(o + 12, (uint)(us.x + us.y + us.z + us.w));
    uint4 uu = unpack_u8u32((uint8_t4_packed)v);
    Out.Store(o + 16, uu.w * 1000 + uu.x);
    uint key = tid.x % 3;
    uint4 m = WaveMatch(key);
    Out.Store(o + 20, m.x);
    Out.Store(o + 24, WaveMultiPrefixSum(tid.x, m));
    Out.Store(o + 28, WaveMultiPrefixCountBits((tid.x & 1) == 0, m));
}

Texture2DMS<float4> Ms : register(t1);

float4 PSMain(float4 pos : SV_Position) : SV_Target
{
    uint n = GetRenderTargetSampleCount();
    float2 a = GetRenderTargetSamplePosition(1);
    float2 b = Ms.GetSamplePosition(3);
    uint4 m = WaveMatch(pos.x);
    float p = WaveMultiPrefixProduct(pos.y, m);
    return float4(a + b, float(n) + p, float(m.x & 1));
}
