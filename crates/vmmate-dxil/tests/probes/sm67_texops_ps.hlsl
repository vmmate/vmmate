// SM 6.7 advanced texture ops: SampleCmpLevel and raw gather (AdvancedTextureOps)
Texture2D<float> d : register(t0);
Texture2D<uint> r : register(t1);
SamplerComparisonState sc : register(s0);
SamplerState s : register(s1);
float4 main(float2 uv : TEXCOORD0) : SV_Target {
    float a = d.SampleCmpLevel(sc, uv, 0.5, 1.0);
    uint4 g = r.GatherRaw(s, uv);
    return float4(a, g.x, g.y, g.z);
}
