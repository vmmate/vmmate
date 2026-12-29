// G19: SM 6.6 compute derivatives over 1D quads (numthreads 32x1x1): no thread ID remap
Texture2D<float4> t : register(t0);
SamplerState s : register(s0);
RWStructuredBuffer<float4> o : register(u0);
[numthreads(32, 1, 1)]
void main(uint3 dt : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    float2 uv = float2(gi & 1, gi >> 1) / 16.0;
    o[dt.x] = t.Sample(s, uv) + ddy(uv).xyxy;
}
