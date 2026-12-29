// G19: SM 6.6 quad reads in a 2D-layout compute shader without derivatives (remapped)
RWStructuredBuffer<uint> o : register(u0);
[numthreads(4, 4, 1)]
void main(uint3 gt : SV_GroupThreadID, uint gi : SV_GroupIndex) {
    o[gi] = QuadReadAcrossY(gt.y) + (QuadAny(gt.x == 1) ? 1u : 0u);
}
