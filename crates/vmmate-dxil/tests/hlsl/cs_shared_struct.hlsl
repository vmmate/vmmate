// Groupshared arrays written and read at constant indices only (the loops unroll after the
// struct was split into per-member arrays): the constant GEPs on those globals land in the
// function's own constant block (ids past the module's values), as in Wicked Engine's
// surfel GI shader ("value 5 is not a known pointer", d3d12.md 12.21).
struct L1 { float4 r; float4 g; float4 b; };
groupshared L1 shared_sh;
groupshared float shared_w;
RWStructuredBuffer<float> o : register(u0);

[numthreads(64, 1, 1)]
void main(uint i : SV_GroupIndex)
{
    if (i == 0) {
        [unroll]
        for (uint k = 0; k < 4; k++) {
            shared_sh.r[k] = o[k];
            shared_sh.g[k] = o[4 + k];
            shared_sh.b[k] = o[8 + k];
        }
        shared_w = o[12];
    }
    GroupMemoryBarrierWithGroupSync();
    float s = shared_w;
    [unroll]
    for (uint k = 0; k < 4; k++) {
        s += shared_sh.r[k] * 2 + shared_sh.g[k] * 3 + shared_sh.b[k] * 5;
    }
    o[16 + i] = s;
}
