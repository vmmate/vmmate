#ifndef CONSTS_HLSLI
#define CONSTS_HLSLI
cbuffer Frame : register(b0)
{
    float4x4 view_proj;
    float4 tint;
    float exposure;
};
#endif
