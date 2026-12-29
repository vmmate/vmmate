// SM 6.8 work graphs: a broadcasting node (lib_6_8)
struct Rec { uint3 grid : SV_DispatchGrid; uint v; };
RWStructuredBuffer<uint> o : register(u0);
[Shader("node")]
[NodeLaunch("broadcasting")]
[NodeMaxDispatchGrid(64, 1, 1)]
[NumThreads(32, 1, 1)]
void entry(DispatchNodeInputRecord<Rec> r, uint i : SV_DispatchThreadID) {
    o[i] = r.Get().v + i;
}
