// G19: SM 6.7 GatherRaw on a 16-bit integer view (R16_UINT)
Texture2D<uint16_t> r : register(t0);
SamplerState s : register(s0);
float4 main(float2 uv : TEXCOORD0) : SV_Target {
    uint16_t4 g = r.GatherRaw(s, uv);
    return float4(g);
}
