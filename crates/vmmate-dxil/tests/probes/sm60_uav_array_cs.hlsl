// SM 6.0 a typed UAV array across the slot model's 16 (u10-u21, dynamically indexed): the slot
// model cuts it to 6 elements; a register map binds all 12 (VMMATE_DXIL_NEXT, dxil.md §9.4)
RWTexture2D<float4> t[12] : register(u10);
RWByteAddressBuffer o : register(u0);
[numthreads(8, 8, 1)]
void main(uint2 i : SV_DispatchThreadID) {
    uint k = o.Load(0) % 12;
    t[k][i] = t[(k + 7) % 12][i] * 2.0;
}
