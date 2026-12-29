// SM 6.5 amplification shader
struct P { uint ids[32]; };
groupshared P pay;
[numthreads(32, 1, 1)]
void main(uint t : SV_GroupThreadID, uint g : SV_GroupID) {
    pay.ids[t] = g * 32 + t;
    DispatchMesh(1, 1, 1, pay);
}
