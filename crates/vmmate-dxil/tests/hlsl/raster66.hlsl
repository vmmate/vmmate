// SM 6.6: a ROV through ResourceDescriptorHeap (vmmate-dxil tests/raster.rs: refused when
// ROVs are ordered, d3d12-raster.md).
uint index;

float4 ps_rov_heap(float4 pos : SV_Position) : SV_Target {
    RasterizerOrderedTexture2D<float4> t = ResourceDescriptorHeap[index];
    uint2 p = uint2(pos.xy);
    t[p] = t[p] + 1;
    return 0;
}
