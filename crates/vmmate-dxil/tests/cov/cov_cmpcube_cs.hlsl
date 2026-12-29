// G19: implicit-LOD compare sampling in compute: cube, cube array (gradientcube), 2D with an offset and a
// LOD clamp, 2D array with a clamp (gradient2d + min_lod_clamp)
TextureCube<float> dc : register(t0);
TextureCubeArray<float> dca : register(t1);
Texture2D<float> d : register(t2);
Texture2DArray<float> da : register(t3);
SamplerComparisonState sc : register(s0);
RWStructuredBuffer<float> o : register(u0);
[numthreads(4, 1, 1)]
void main(uint gi : SV_GroupIndex) {
    float3 v = float3(gi, 1, 0.5);
    o[gi] = dc.SampleCmp(sc, v, 0.5) + dca.SampleCmp(sc, float4(v, 1), 0.5)
          + d.SampleCmp(sc, v.xy, 0.5, int2(1, 0), 2.0) + da.SampleCmp(sc, v, 0.5, int2(0, 0), 1.0);
}
