// SM 6.0 render target array and viewport index from a vertex shader
// (ViewportAndRTArrayIndexFromAnyShaderFeedingRasterizer)
struct O { float4 p : SV_Position; uint rt : SV_RenderTargetArrayIndex; uint vp : SV_ViewportArrayIndex; };
O main(float4 p : POSITION, uint inst : SV_InstanceID) {
    O o;
    o.p = p;
    o.rt = inst;
    o.vp = inst & 3;
    return o;
}
