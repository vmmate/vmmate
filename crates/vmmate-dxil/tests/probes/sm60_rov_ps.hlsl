// SM 6.0 rasterizer ordered views (ROVs)
RasterizerOrderedTexture2D<float4> accum : register(u1);
void main(float4 p : SV_Position, float4 c : COLOR0) {
    uint2 xy = (uint2)p.xy;
    accum[xy] = accum[xy] * 0.5 + c;
}
