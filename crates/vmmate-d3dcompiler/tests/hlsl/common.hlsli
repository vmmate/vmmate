#ifndef COMMON_HLSLI
#define COMMON_HLSLI
#include "consts.hlsli"
float3 tonemap(float3 c) { return c / (c + 1.0); }
#endif
