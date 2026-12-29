// SM 6.6 dynamic resources: ResourceDescriptorHeap and SamplerDescriptorHeap
// (ResourceDescriptorHeapIndexing, SamplerDescriptorHeapIndexing)
cbuffer C : register(b0) { uint tex; uint smp; };
float4 main(float2 uv : TEXCOORD0) : SV_Target {
    Texture2D<float4> t = ResourceDescriptorHeap[tex];
    SamplerState s = SamplerDescriptorHeap[smp];
    return t.Sample(s, uv);
}
