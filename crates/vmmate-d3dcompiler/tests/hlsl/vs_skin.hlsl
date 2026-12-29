// vs_4_0 main
#include "consts.hlsli"
float4x4 bones[32];
float4 main(float3 p : POSITION, uint4 idx : BLENDINDICES, float4 w : BLENDWEIGHT) : SV_Position
{
    float4 q = float4(p, 1.0);
    float4 s = mul(q, bones[idx.x]) * w.x + mul(q, bones[idx.y]) * w.y;
    return mul(s, view_proj);
}
