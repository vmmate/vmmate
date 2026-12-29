// SM 6.0 SV_StencilRef output (StencilRef)
struct O { float4 c : SV_Target; uint s : SV_StencilRef; };
O main(float4 p : SV_Position) {
    O o;
    o.c = p;
    o.s = (uint)p.x & 255;
    return o;
}
