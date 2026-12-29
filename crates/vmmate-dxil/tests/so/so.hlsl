// DXIL stream-output translation tests (crates/vmmate-dxil/tests/so.rs) and the shaders of the
// D3D12 SO probes (tests/probes/d3d12-so). Build: tests/so/build.sh (DXC, SM 6.0).

cbuffer Scale : register(b0) { float4 scale; };

struct VIn { float3 pos : POSITION; float2 uv : TEXCOORD; uint vid : SV_VertexID; };
struct VOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; float4 color : COLOR; nointerpolation uint vid : VID; };

// the vertex shader of every probe, and the VS-only SO probe's last pre-raster stage
VOut vs_main(VIn i)
{
    VOut o;
    o.pos = float4(i.pos, 1.0) * scale;
    o.uv = i.uv;
    o.color = float4(i.uv, float(i.vid), 1.0);
    o.vid = i.vid;
    return o;
}

// two float2 outputs DXC packs into one signature register (.xy and .zw): the SO declaration's
// register lanes must reach the right element rows
struct POut { float4 pos : SV_Position; float2 a : TEXCOORD0; float2 b : TEXCOORD1; };

POut vs_packed(VIn i)
{
    POut o;
    o.pos = float4(i.pos, 1.0);
    o.a = i.uv;
    o.b = i.uv * 2.0 + float2(float(i.vid), 0.5);
    return o;
}

struct GOut { float4 pos : SV_Position; float4 color : COLOR; float2 uv : TEXCOORD0; };

// triangle in, the same triangle out (a fixed output of one primitive per invocation)
[maxvertexcount(3)]
void gs_fixed(triangle VOut i[3], uint prim : SV_PrimitiveID, inout TriangleStream<GOut> s)
{
    for (int k = 0; k < 3; k++) {
        GOut o;
        o.pos = i[k].pos;
        o.color = float4(i[k].color.rgb, float(prim));
        o.uv = i[k].uv;
        s.Append(o);
    }
}

// triangle in: odd primitives out, even ones dropped, and every third one doubled (an output
// count that varies: the append path)
[maxvertexcount(6)]
void gs_varying(triangle VOut i[3], uint prim : SV_PrimitiveID, inout TriangleStream<GOut> s)
{
    if ((prim & 1u) == 0u) {
        return;
    }
    uint n = (prim % 3u) == 0u ? 2u : 1u;
    for (uint c = 0; c < n; c++) {
        for (int k = 0; k < 3; k++) {
            GOut o;
            o.pos = i[k].pos + float4(float(c), 0, 0, 0);
            o.color = i[k].color;
            o.uv = i[k].uv;
            s.Append(o);
        }
        s.RestartStrip();
    }
}

// point in, a strip of two triangles out (strip to list order in the SO targets)
[maxvertexcount(4)]
void gs_points(point VOut i[1], inout TriangleStream<GOut> s)
{
    static const float2 d[4] = { float2(-1, -1), float2(-1, 1), float2(1, -1), float2(1, 1) };
    for (int k = 0; k < 4; k++) {
        GOut o;
        o.pos = float4(i[0].pos.xy + d[k], i[0].pos.zw);
        o.color = i[0].color;
        o.uv = d[k];
        s.Append(o);
    }
}

float4 ps_main(float4 color : COLOR) : SV_Target
{
    return color;
}
