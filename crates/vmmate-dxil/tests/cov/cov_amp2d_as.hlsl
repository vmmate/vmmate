// G19: an SM 6.6 quad read in an amplification shader with 2D quads (numthreads 2x2): remapped
struct P { uint x; };
groupshared P p;
[numthreads(2, 2, 1)]
void main(uint gi : SV_GroupIndex, uint2 gt : SV_GroupThreadID) {
    uint q = QuadReadAcrossY(gt.y);
    if (gi == 0) p.x = q;
    DispatchMesh(1, 1, 1, p);
}
