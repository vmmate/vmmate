// SM 6.0 64 UAVs per stage (D3D12 binding tier 1 at FL 11_1+ and tier 2; 64UAVs): 20 raw and
// 28 typed UAVs in space 0, u0-u47, past the slot model's 16 (VMMATE_DXIL_NEXT, dxil.md §9.4)
#define R(n) RWByteAddressBuffer b##n : register(u##n);
#define T(n) RWTexture2D<float4> t##n : register(u##n);
#define LR(n) s += b##n.Load(i.x * 4);
#define LT(n) c += t##n[i];
R(0) R(1) R(2) R(3) R(4) R(5) R(6) R(7) R(8) R(9) R(10) R(11) R(12) R(13) R(14) R(15) R(16) R(17) R(18) R(19)
T(20) T(21) T(22) T(23) T(24) T(25) T(26) T(27) T(28) T(29) T(30) T(31) T(32) T(33)
T(34) T(35) T(36) T(37) T(38) T(39) T(40) T(41) T(42) T(43) T(44) T(45) T(46) T(47)
[numthreads(8, 8, 1)]
void main(uint2 i : SV_DispatchThreadID) {
    uint s = 0;
    float4 c = 0;
    LR(0) LR(1) LR(2) LR(3) LR(4) LR(5) LR(6) LR(7) LR(8) LR(9) LR(10) LR(11) LR(12) LR(13) LR(14) LR(15) LR(16) LR(17) LR(18) LR(19)
    LT(20) LT(21) LT(22) LT(23) LT(24) LT(25) LT(26) LT(27) LT(28) LT(29) LT(30) LT(31) LT(32) LT(33)
    LT(34) LT(35) LT(36) LT(37) LT(38) LT(39) LT(40) LT(41) LT(42) LT(43) LT(44) LT(45) LT(46)
    t47[i] = c + s;
    b0.Store(32 + i.x * 4, s);
}
