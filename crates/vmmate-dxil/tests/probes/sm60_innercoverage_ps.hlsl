// SM 6.0 SV_InnerCoverage input (InnerCoverage, conservative rasterization tier 3)
float4 main(float4 p : SV_Position, uint ic : SV_InnerCoverage) : SV_Target {
    return ic ? p : float4(0, 0, 0, 1);
}
