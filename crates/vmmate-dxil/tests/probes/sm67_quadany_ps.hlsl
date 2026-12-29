// SM 6.7 QuadAny and QuadAll
float4 main(float4 c : COLOR0) : SV_Target {
    if (QuadAll(c.x > 0.5)) return c;
    return QuadAny(c.y > 0.5) ? c.yxzw : 0;
}
