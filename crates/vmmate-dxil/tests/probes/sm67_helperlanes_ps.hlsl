// SM 6.7 [WaveOpsIncludeHelperLanes]
[WaveOpsIncludeHelperLanes]
float4 main(float4 c : COLOR0) : SV_Target {
    return WaveActiveSum(c) + (IsHelperLane() ? 1 : 0);
}
