// G19: SV_Barycentrics without SV_Position, noperspective
float4 main(noperspective float3 b : SV_Barycentrics) : SV_Target {
    return float4(b, 1);
}
