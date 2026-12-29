// SM 6.6 dynamic resources: ResourceDescriptorHeap / SamplerDescriptorHeap.

struct Params
{
    uint tex;
    uint smp;
    uint buf;
    uint outbuf;
};
ConstantBuffer<Params> P : register(b0);

[numthreads(64, 1, 1)]
void CSMain(uint3 tid : SV_DispatchThreadID)
{
    ByteAddressBuffer src = ResourceDescriptorHeap[P.buf];
    RWByteAddressBuffer dst = ResourceDescriptorHeap[P.outbuf];
    StructuredBuffer<uint2> pairs = ResourceDescriptorHeap[P.buf + 1];
    uint v = src.Load(tid.x * 4) + pairs[tid.x].y;
    dst.Store(tid.x * 4, v * 2 + 1);
}

struct VsOut
{
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

float4 PSMain(VsOut i) : SV_Target
{
    Texture2D<float4> t = ResourceDescriptorHeap[P.tex];
    SamplerState s = SamplerDescriptorHeap[P.smp];
    return t.Sample(s, i.uv);
}
