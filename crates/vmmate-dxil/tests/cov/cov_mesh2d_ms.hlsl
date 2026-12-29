// G19: derivatives and a quad read in a mesh shader with 2D quads (numthreads 4x2): remapped
struct V { float4 p : SV_Position; };
[outputtopology("triangle")]
[numthreads(4, 2, 1)]
void main(uint gi : SV_GroupIndex, uint2 gt : SV_GroupThreadID, out vertices V v[8], out indices uint3 tri[2]) {
    SetMeshOutputCounts(8, 2);
    float2 uv = gt / 4.0;
    v[gi].p = float4(uv + ddx(uv), QuadReadAcrossX(uv.x), 1);
    if (gi < 2) tri[gi] = uint3(0, 1, 2);
}
