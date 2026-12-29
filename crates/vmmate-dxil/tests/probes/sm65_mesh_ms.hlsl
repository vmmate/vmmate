// SM 6.5 mesh shader
struct V { float4 p : SV_Position; float4 c : COLOR0; };
[outputtopology("triangle")]
[numthreads(32, 1, 1)]
void main(uint t : SV_GroupThreadID, out vertices V v[3], out indices uint3 tri[1]) {
    SetMeshOutputCounts(3, 1);
    if (t < 3) {
        v[t].p = float4(t, t & 1, 0, 1);
        v[t].c = float4(1, 0, 0, 1);
    }
    if (t == 0) tri[0] = uint3(0, 1, 2);
}
