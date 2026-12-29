// ps_5_0 main
float4 main(float4 c : COLOR) : SV_Target
{
    float x;
    float4 r = c;
    for (int i = 0; i < 2; i++) { r += i; }
    return r;
}
