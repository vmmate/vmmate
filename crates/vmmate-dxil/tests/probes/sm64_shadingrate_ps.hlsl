// SM 6.4 SV_ShadingRate input (ShadingRate, variable rate shading tier 2)
float4 main(float4 p : SV_Position, uint rate : SV_ShadingRate) : SV_Target {
    return float4(p.xy, (float)rate, 1);
}
