// Bindless heap ranges (d3d12.md 12.19-12.20): unbounded resource arrays in register spaces
// (Wicked Engine's pattern) read through descriptor heap records. Built by build.sh (DXC);
// the GPU tests (vmmate-gpu tests/bindless.rs) attach slot maps whose entries for spaces 1-6
// are heap ranges.

Texture2D<float4> tex[] : register(t0, space1);
ByteAddressBuffer raw[] : register(t0, space2);
StructuredBuffer<uint2> st[] : register(t0, space3);
Buffer<float4> typed[] : register(t0, space4);
SamplerState smp[] : register(s0, space1);
RWByteAddressBuffer outs[] : register(u0, space5);
RWTexture2D<float4> outt[] : register(u0, space6);

cbuffer P : register(b0)
{
    uint ti;   // texture index
    uint bi;   // raw / structured / typed buffer index
    uint si;   // sampler index
    uint oi;   // output buffer index
};

// thread i: out[i] = (texel colour as RGBA8, raw word i, structured element i (x + y), typed
// element i .x as bits); thread 0 also writes the texel to outt[oi] at (0, 0)
[numthreads(4, 1, 1)]
void cs_main(uint3 id : SV_DispatchThreadID)
{
    uint i = id.x;
    float4 c = tex[NonUniformResourceIndex(ti + (i & 1))].SampleLevel(smp[si], float2(0.5, 0.5), 0);
    uint4 q = uint4(round(saturate(c) * 255.0));
    uint packed = q.x | (q.y << 8) | (q.z << 16) | (q.w << 24);
    uint r = raw[bi].Load(i * 4);
    uint2 s = st[bi][i];
    float4 t = typed[bi].Load(i);
    outs[oi].Store4(i * 16, uint4(packed, r, s.x + s.y, asuint(t.x)));
    if (i == 0)
        outt[oi][uint2(0, 0)] = c;
}

float4 vs_main(uint vid : SV_VertexID) : SV_Position
{
    // a clockwise fullscreen triangle (D3D's front face)
    float2 p = float2((vid << 1) & 2, vid & 2);
    return float4(p.x * 2 - 1, 1 - p.y * 2, 0, 1);
}

float4 ps_main(float4 pos : SV_Position) : SV_Target
{
    return tex[ti].Sample(smp[si], float2(0.5, 0.5));
}

// D3D12 end to end (vmmate-d3d com/d3d12 tests): root constants (bi, oi) at b0, raw buffers
// in space 2 and RW buffers in space 5 as unbounded tables
cbuffer Q : register(b1)
{
    uint qbi;
    uint qoi;
};

[numthreads(4, 1, 1)]
void cs_buf(uint3 id : SV_DispatchThreadID)
{
    outs[qoi].Store(id.x * 4, raw[qbi].Load(id.x * 4) * 3 + 1);
}

// Reads the heap only (raw buffers through table 1, i.e. space 2), writes a slot UAV (u0,
// space 0): hazard sets declared for reading, then again when a writer follows in the same
// encoder (vmmate-gpu tests/bindless.rs heap_writer_after_reader_redeclares).
RWByteAddressBuffer plain : register(u0);

[numthreads(4, 1, 1)]
void cs_read(uint3 id : SV_DispatchThreadID)
{
    plain.Store(id.x * 4, raw[bi].Load(id.x * 4) + 7);
}
