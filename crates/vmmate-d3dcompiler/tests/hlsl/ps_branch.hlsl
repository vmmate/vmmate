// ps_4_0 main
float4 colour;
float4 main(float4 pos : SV_Position) : SV_Target
{
    float4 r = colour;
#ifdef BRIGHT
    r *= 2.0;
#endif
    if (pos.x > 10.0)
        r = r.yzwx;
    for (int i = 0; i < 4; ++i)
        r += 0.125 * i;
    return r;
}
