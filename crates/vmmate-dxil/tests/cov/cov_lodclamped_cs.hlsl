// G19: clamped CalculateLevelOfDetail in compute (refused: the sampler's LOD range is not visible)
Texture2D<float4> t : register(t0);
SamplerState s : register(s0);
RWStructuredBuffer<float> o : register(u0);
[numthreads(8, 8, 1)]
void main(uint3 dt : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    o[gi] = t.CalculateLevelOfDetail(s, dt.xy / 64.0);
}
