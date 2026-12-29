// SM 6.5 sampler feedback (SamplerFeedback)
Texture2D<float4> t : register(t0);
FeedbackTexture2D<SAMPLER_FEEDBACK_MIN_MIP> fb : register(u1);
SamplerState s : register(s0);
float4 main(float2 uv : TEXCOORD0) : SV_Target {
    fb.WriteSamplerFeedback(t, s, uv);
    return t.Sample(s, uv);
}
