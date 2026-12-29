// SM 6.0 quad and wave ops in a pixel shader (WaveOps)
float4 main(float4 c : COLOR0) : SV_Target {
    float x = QuadReadAcrossX(c.x);
    float y = QuadReadAcrossY(c.y);
    float d = QuadReadAcrossDiagonal(c.z);
    float l = QuadReadLaneAt(c.w, 2);
    return float4(x, y, d, l) + WaveActiveMax(c.x);
}
