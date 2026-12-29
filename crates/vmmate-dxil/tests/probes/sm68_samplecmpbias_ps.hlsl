// SM 6.8 SampleCmpBias and SampleCmpGrad (SampleCmpGradientOrBias)
Texture2D<float> d : register(t0);
SamplerComparisonState sc : register(s0);
float4 main(float2 uv : TEXCOORD0) : SV_Target {
    float a = d.SampleCmpBias(sc, uv, 0.5, 0.25);
    float b = d.SampleCmpGrad(sc, uv, 0.5, ddx(uv), ddy(uv));
    return float4(a, b, 0, 1);
}
