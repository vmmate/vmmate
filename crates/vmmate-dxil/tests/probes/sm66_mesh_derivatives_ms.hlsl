// SM 6.6 derivatives and implicit-LOD sampling in a mesh shader (DerivativesInMeshAndAmpShaders)
Texture2D<float4> t : register(t0);
SamplerState s : register(s0);
struct V { float4 p : SV_Position; float4 c : COLOR0; };
[outputtopology("triangle")]
[numthreads(4, 1, 1)]
void main(uint i : SV_GroupThreadID, out vertices V v[4], out indices uint3 tri[2]) {
    SetMeshOutputCounts(4, 2);
    float2 uv = float2(i & 1, i >> 1);
    v[i].p = float4(uv, 0, 1);
    v[i].c = t.Sample(s, uv) + ddx(uv).xyxy;
    if (i < 2) tri[i] = i == 0 ? uint3(0, 1, 2) : uint3(1, 3, 2);
}
