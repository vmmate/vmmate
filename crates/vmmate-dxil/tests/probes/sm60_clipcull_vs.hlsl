// SM 6.0 clip and cull distances (8 in total, the D3D maximum)
struct O { float4 p : SV_Position; float4 c0 : SV_ClipDistance0; float2 c1 : SV_ClipDistance1; float2 k : SV_CullDistance0; };
O main(float4 p : POSITION) {
    O o;
    o.p = p;
    o.c0 = p;
    o.c1 = p.xy;
    o.k = p.zw;
    return o;
}
