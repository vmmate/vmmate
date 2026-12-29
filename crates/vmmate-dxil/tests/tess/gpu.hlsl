// Tessellation GPU tests (docs/designs/d3d12.md 12.22). build.sh compiles these with DXC.
// Vertex shader: positions in clip space plus a per-vertex color.
struct VsIn { float2 pos : POSITION; float4 col : COLOR; };
struct Cp { float4 pos : CPPOS; float4 col : COLOR; };

Cp vs_main(VsIn i) { Cp o; o.pos = float4(i.pos, 0.5, 1); o.col = i.col; return o; }

cbuffer Factors : register(b0) { float4 edges; float2 inside; uint mode; uint pad; };

struct TriConst { float e[3] : SV_TessFactor; float i : SV_InsideTessFactor; float4 tint : TINT; };
struct QuadConst { float e[4] : SV_TessFactor; float i[2] : SV_InsideTessFactor; float4 tint : TINT; };

TriConst tri_const(InputPatch<Cp, 3> ip, OutputPatch<Cp, 3> op, uint pid : SV_PrimitiveID) {
    TriConst c;
    c.e[0] = edges.x; c.e[1] = edges.y; c.e[2] = edges.z; c.i = inside.x;
    // tint reads an input and an output control point and the patch id
    c.tint = float4(ip[0].col.r * 0.25 + op[2].col.g * 0.25 + (float)pid * 0.5, 0, 0, 0);
    return c;
}

[domain("tri")]
[partitioning("integer")]
[outputtopology("triangle_cw")]
[outputcontrolpoints(3)]
[patchconstantfunc("tri_const")]
Cp hs_tri(InputPatch<Cp, 3> ip, uint i : SV_OutputControlPointID, uint pid : SV_PrimitiveID) {
    Cp o = ip[i];
    return o;
}

// [maxtessfactor] is a float: 15.5 must not read as 15 (meta.rs hs_max_factor)
[domain("tri")]
[partitioning("fractional_odd")]
[outputtopology("triangle_cw")]
[outputcontrolpoints(3)]
[patchconstantfunc("tri_const")]
[maxtessfactor(15.5)]
Cp hs_tri_maxf(InputPatch<Cp, 3> ip, uint i : SV_OutputControlPointID) {
    return ip[i];
}

QuadConst quad_const(InputPatch<Cp, 4> ip) {
    QuadConst c;
    c.e[0] = edges.x; c.e[1] = edges.y; c.e[2] = edges.z; c.e[3] = edges.w;
    c.i[0] = inside.x; c.i[1] = inside.y;
    c.tint = ip[1].col;
    return c;
}

[domain("quad")]
[partitioning("fractional_odd")]
[outputtopology("triangle_cw")]
[outputcontrolpoints(4)]
[patchconstantfunc("quad_const")]
Cp hs_quad(InputPatch<Cp, 4> ip, uint i : SV_OutputControlPointID) {
    Cp o = ip[i];
    o.col = ip[i].col;
    return o;
}

struct DsOut { float4 pos : SV_Position; float4 col : COLOR; };

[domain("tri")]
DsOut ds_tri(TriConst c, float3 uvw : SV_DomainLocation, const OutputPatch<Cp, 3> p) {
    DsOut o;
    o.pos = p[0].pos * uvw.x + p[1].pos * uvw.y + p[2].pos * uvw.z;
    // the domain location as the color: checks D3D's barycentric convention
    o.col = float4(uvw, 1);
    if (mode == 1) o.col = float4(c.tint.x, 0, 0, 1);
    return o;
}

[domain("quad")]
DsOut ds_quad(QuadConst c, float2 uv : SV_DomainLocation, const OutputPatch<Cp, 4> p) {
    DsOut o;
    // p0 top-left, p1 top-right, p2 bottom-left, p3 bottom-right (u along x, v along y)
    float4 a = lerp(p[0].pos, p[1].pos, uv.x);
    float4 b = lerp(p[2].pos, p[3].pos, uv.x);
    o.pos = lerp(a, b, uv.y);
    o.col = float4(uv, 0, 1);
    if (mode == 1) o.col = c.tint;
    return o;
}

float4 ps_main(DsOut i) : SV_Target { return i.col; }

// Heap ranges in the tessellation stages (protocol 1.20; vmmate-gpu tests attach a slot map
// whose space-1 entry is heap table 0): the patch-constant function and the domain shader read
// records `mode` and `mode + 1`.
Buffer<float4> htint[] : register(t0, space1);

TriConst tri_const_heap(InputPatch<Cp, 3> ip) {
    TriConst c;
    c.e[0] = edges.x; c.e[1] = edges.y; c.e[2] = edges.z; c.i = inside.x;
    c.tint = htint[mode].Load(0);
    return c;
}

[domain("tri")]
[partitioning("integer")]
[outputtopology("triangle_cw")]
[outputcontrolpoints(3)]
[patchconstantfunc("tri_const_heap")]
Cp hs_tri_heap(InputPatch<Cp, 3> ip, uint i : SV_OutputControlPointID) {
    Cp o = ip[i];
    return o;
}

[domain("tri")]
DsOut ds_tri_heap(TriConst c, float3 uvw : SV_DomainLocation, const OutputPatch<Cp, 3> p) {
    DsOut o;
    o.pos = p[0].pos * uvw.x + p[1].pos * uvw.y + p[2].pos * uvw.z;
    o.col = float4(c.tint.x, htint[mode + 1].Load(0).y, 0, 1);
    return o;
}

// A domain shader reading and writing a heap-range UAV (Wicked's bindless RW buffers): green
// from word 0 of rw[mode - 1], word 1 counts the domain shader's invocations.
RWByteAddressBuffer rw[] : register(u0, space2);

[domain("tri")]
DsOut ds_tri_rw(TriConst c, float3 uvw : SV_DomainLocation, const OutputPatch<Cp, 3> p) {
    DsOut o;
    o.pos = p[0].pos * uvw.x + p[1].pos * uvw.y + p[2].pos * uvw.z;
    uint g = rw[mode - 1].Load(0);
    uint prev;
    rw[mode - 1].InterlockedAdd(4, 1, prev);
    o.col = float4(c.tint.x, asfloat(g), 0, 1);
    return o;
}

// A hull shader writing a heap-range UAV: its patch-constant
// function clears word 1 (the green of an earlier draw's tint) of rw[mode - 1] and culls every
// patch (factors 0), so its draw only writes memory.
TriConst tri_const_wr(InputPatch<Cp, 3> ip) {
    TriConst c;
    c.e[0] = 0; c.e[1] = 0; c.e[2] = 0; c.i = 0;
    c.tint = ip[0].col;
    rw[mode - 1].Store(4, 0u);
    return c;
}

[domain("tri")]
[partitioning("integer")]
[outputtopology("triangle_cw")]
[outputcontrolpoints(3)]
[patchconstantfunc("tri_const_wr")]
Cp hs_tri_wr(InputPatch<Cp, 3> ip, uint i : SV_OutputControlPointID) {
    return ip[i];
}
