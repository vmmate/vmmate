// SM 6.6 IsHelperLane
float4 main(float4 c : COLOR0) : SV_Target {
    return IsHelperLane() ? float4(0, 0, 0, 0) : c + ddx(c);
}
