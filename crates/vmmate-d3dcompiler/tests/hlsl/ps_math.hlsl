// ps_5_0 main
float4 a, b;
float4 main() : SV_Target
{
    return float4(dot(a.xyz, b.xyz), length(a), saturate(a.w * b.w), sqrt(abs(b.x)));
}
