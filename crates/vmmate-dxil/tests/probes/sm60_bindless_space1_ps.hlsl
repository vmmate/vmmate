// SM 6.0 bindless: an unbounded SRV array in register space 1 (SM 5.1-style descriptor tables)
Texture2D<float4> tex[] : register(t0, space1);
SamplerState s : register(s0);
cbuffer C : register(b0) { uint idx; };
float4 main(float2 uv : TEXCOORD0, nointerpolation uint m : MATERIAL) : SV_Target {
    return tex[NonUniformResourceIndex(m)].Sample(s, uv) + tex[idx].Sample(s, uv);
}
