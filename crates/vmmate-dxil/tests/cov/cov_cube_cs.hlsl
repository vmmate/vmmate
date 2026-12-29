// G19: implicit-LOD cube and 3D sampling in compute (gradientcube / gradient3d)
TextureCube<float4> tc : register(t0);
Texture3D<float4> t3 : register(t1);
SamplerState s : register(s0);
RWStructuredBuffer<float4> o : register(u0);
[numthreads(4, 1, 1)]
void main(uint gi : SV_GroupIndex) {
    float3 v = float3(gi, 1, 0.5);
    o[gi] = tc.Sample(s, v) + t3.Sample(s, v * 0.1);
}
