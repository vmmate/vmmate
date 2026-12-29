// SM 6.6 dynamic resources (ResourceDescriptorHeap) read or written per stage: the
// translator's write classification (Translated::heap_uavs, d3d12.md 12.28). Built by
// build.sh; the .cso files are committed.

cbuffer C : register(b0) { uint a; uint b; uint sel; };

struct Vs { float4 pos : SV_Position; };
struct Cp { float4 pos : POS; };
struct TriConst { float e[3] : SV_TessFactor; float i : SV_InsideTessFactor; };

// a read-only bindless hull shader: a UAV-typed heap view only loaded, an SRV sampled-free
TriConst tri_const(InputPatch<Cp, 3> ip) {
    ByteAddressBuffer f = ResourceDescriptorHeap[a];
    RWByteAddressBuffer r = ResourceDescriptorHeap[b];
    float t = asfloat(f.Load(0)) + asfloat(r.Load(4));
    TriConst c;
    c.e[0] = t; c.e[1] = t; c.e[2] = t; c.i = t;
    return c;
}

[domain("tri")]
[partitioning("integer")]
[outputtopology("triangle_cw")]
[outputcontrolpoints(3)]
[patchconstantfunc("tri_const")]
Cp hs_read(InputPatch<Cp, 3> ip, uint i : SV_OutputControlPointID) {
    return ip[i];
}

// a hull shader whose patch-constant function writes through the heap
TriConst tri_const_wr(InputPatch<Cp, 3> ip) {
    RWByteAddressBuffer r = ResourceDescriptorHeap[b];
    r.Store(0, 1u);
    TriConst c;
    c.e[0] = 1; c.e[1] = 1; c.e[2] = 1; c.i = 1;
    return c;
}

[domain("tri")]
[partitioning("integer")]
[outputtopology("triangle_cw")]
[outputcontrolpoints(3)]
[patchconstantfunc("tri_const_wr")]
Cp hs_write(InputPatch<Cp, 3> ip, uint i : SV_OutputControlPointID) {
    return ip[i];
}

// a vertex shader counting its invocations through the heap (atomic)
Vs vs_write(float4 p : POS) {
    RWByteAddressBuffer r = ResourceDescriptorHeap[a];
    uint prev;
    r.InterlockedAdd(0, 1, prev);
    Vs o;
    o.pos = p;
    return o;
}

// a vertex shader only reading the heap
Vs vs_read(float4 p : POS) {
    Buffer<float4> f = ResourceDescriptorHeap[a];
    Vs o;
    o.pos = p + f.Load(0);
    return o;
}

// a domain shader storing through the heap (typed RWBuffer)
[domain("tri")]
Vs ds_write(TriConst c, float3 uvw : SV_DomainLocation, const OutputPatch<Cp, 3> p) {
    RWBuffer<uint> r = ResourceDescriptorHeap[b];
    r[uvw.x > 0.5 ? 1 : 0] = 7;
    Vs o;
    o.pos = p[0].pos * uvw.x + p[1].pos * uvw.y + p[2].pos * uvw.z;
    return o;
}

// a domain shader only reading the heap
[domain("tri")]
Vs ds_read(TriConst c, float3 uvw : SV_DomainLocation, const OutputPatch<Cp, 3> p) {
    ByteAddressBuffer f = ResourceDescriptorHeap[b];
    Vs o;
    o.pos = p[0].pos * uvw.x + p[1].pos * uvw.y + p[2].pos * uvw.z + asfloat(f.Load(0));
    return o;
}

// a pixel shader writing through a handle merged from two heap views (phi / select)
float4 ps_merge(float4 pos : SV_Position) : SV_Target {
    RWByteAddressBuffer r0 = ResourceDescriptorHeap[a];
    RWByteAddressBuffer r1 = ResourceDescriptorHeap[b];
    float v = asfloat(r0.Load(0));
    RWByteAddressBuffer w;
    if (pos.x > float(sel)) {
        w = r0;
    } else {
        w = r1;
    }
    w.Store(8, asuint(v));
    return v;
}

// a read-only bindless pixel shader with a merged handle
float4 ps_merge_read(float4 pos : SV_Position) : SV_Target {
    RWByteAddressBuffer r0 = ResourceDescriptorHeap[a];
    RWByteAddressBuffer r1 = ResourceDescriptorHeap[b];
    RWByteAddressBuffer w = pos.x > float(sel) ? r0 : r1;
    return asfloat(w.Load(0));
}

// a compute shader reading the heap and writing only a declared (bound) UAV
RWByteAddressBuffer o : register(u0);

[numthreads(64, 1, 1)]
void cs_read(uint i : SV_DispatchThreadID) {
    ByteAddressBuffer f = ResourceDescriptorHeap[a];
    o.Store(i * 4, f.Load(i * 4));
}
