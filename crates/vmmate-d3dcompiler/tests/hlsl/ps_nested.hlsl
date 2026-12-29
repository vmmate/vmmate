// ps_5_0 main
#include "common.hlsli"
#include "consts.hlsli"
float4 main(float4 c : COLOR) : SV_Target
{
    return float4(tonemap(c.rgb) * tint.rgb, 1.0);
}
