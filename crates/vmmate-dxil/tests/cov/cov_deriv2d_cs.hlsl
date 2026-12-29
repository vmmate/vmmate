// G19: SM 6.6 compute derivatives over 2D quads (numthreads 8x4): fine/coarse ddx/ddy, SampleBias,
// SampleCmp, CalculateLevelOfDetailUnclamped, an array texture and a quad read in the remapped layout
Texture2D<float4> t : register(t0);
Texture2DArray<float4> ta : register(t1);
Texture2D<float> d : register(t2);
SamplerState s : register(s0);
SamplerComparisonState sc : register(s1);
RWStructuredBuffer<float4> o : register(u0);
[numthreads(8, 4, 1)]
void main(uint3 dt : SV_DispatchThreadID, uint3 gt : SV_GroupThreadID, uint gi : SV_GroupIndex) {
    float2 uv = dt.xy / 64.0;
    float4 a = t.SampleBias(s, uv, 0.5) + ta.Sample(s, float3(uv, 1));
    float c = d.SampleCmp(sc, uv, 0.25);
    float l = t.CalculateLevelOfDetailUnclamped(s, uv);
    float q = QuadReadAcrossX(uv.x);
    o[gi] = a + float4(ddx_fine(uv.x), ddy_fine(uv.y), ddx_coarse(uv.y) + c, l + q + gt.x);
}
