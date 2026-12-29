// G19: SM 6.7 GatherRaw on a 64-bit view (R32G32_UINT): refused
Texture2D<uint64_t> r : register(t0);
SamplerState s : register(s0);
float4 main(float2 uv : TEXCOORD0) : SV_Target {
    uint64_t4 g = r.GatherRaw(s, uv);
    return float4(g & 0xff);
}
