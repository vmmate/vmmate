// SM 6.0 minimum precision types without -enable-16bit-types (MinimumPrecision)
Texture2D<min16float4> t : register(t0);
SamplerState s : register(s0);
min16float4 main(float2 uv : TEXCOORD0) : SV_Target {
    min16float4 c = t.Sample(s, uv);
    return c * (min16float)0.5 + (min16float)0.25;
}
