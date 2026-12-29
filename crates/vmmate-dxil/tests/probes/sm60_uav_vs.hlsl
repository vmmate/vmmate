// SM 6.0 a UAV written from a vertex shader (UAVsAtEveryStage)
RWByteAddressBuffer counter : register(u1);
float4 main(float4 p : POSITION, uint id : SV_VertexID) : SV_Position {
    counter.InterlockedAdd(0, 1);
    counter.Store(4 + 4 * (id & 15), id);
    return p;
}
