// SM 6.1 SV_Barycentrics and GetAttributeAtVertex (Barycentrics)
float4 main(float3 b : SV_Barycentrics, nointerpolation float4 c : COLOR0) : SV_Target {
    return b.x * GetAttributeAtVertex(c, 0) + b.y * GetAttributeAtVertex(c, 1)
         + b.z * GetAttributeAtVertex(c, 2);
}
