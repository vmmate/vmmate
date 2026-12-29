// G19: CalculateLevelOfDetailUnclamped in compute with a static anisotropic sampler (root signature)
#define RS "DescriptorTable(SRV(t0)), DescriptorTable(UAV(u0)), StaticSampler(s0, filter = FILTER_ANISOTROPIC, maxAnisotropy = 8)"
Texture2D<float4> t : register(t0);
SamplerState s : register(s0);
RWStructuredBuffer<float> o : register(u0);
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 dt : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    o[gi] = t.CalculateLevelOfDetailUnclamped(s, dt.xy / float2(64, 16));
}
