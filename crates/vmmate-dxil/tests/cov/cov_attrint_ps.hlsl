// G19: GetAttributeAtVertex of an integer attribute (vertex 2) beside a flat read of it
float4 main(nointerpolation uint4 c : COLOR0, float3 b : SV_Barycentrics) : SV_Target {
    uint4 v = GetAttributeAtVertex(c, 2);
    return float4(v) * b.x + float4(c);
}
