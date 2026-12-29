// DXIL geometry shader GPU tests (crates/vmmate-gpu/tests/geometry.rs): the D3D11 geometry
// tests' shapes in HLSL. Build: tests/gs/build.sh (DXC, SM 6.0).

cbuffer Scale : register(b0) { float4 scale; };

struct VIn { float2 pos : POSITION; float4 color : COLOR; uint vid : SV_VertexID; };
struct VOut { float4 pos : SV_Position; float4 color : COLOR; nointerpolation uint vid : VID; };

VOut vs_main(VIn i)
{
    VOut o;
    o.pos = float4(i.pos, 0.0, 1.0);
    o.color = i.color * scale;
    o.vid = i.vid;
    return o;
}

struct GOut { float4 color : COLOR; float4 pos : SV_Position; };

// point in, a 0.5 x 0.5 (NDC) quad around it in its colour
[maxvertexcount(4)]
void gs_quad(point VOut i[1], inout TriangleStream<GOut> s)
{
    static const float2 d[4] = { float2(-0.25, -0.25), float2(-0.25, 0.25), float2(0.25, -0.25), float2(0.25, 0.25) };
    for (int k = 0; k < 4; k++) {
        GOut o;
        o.pos = float4(i[0].pos.xy + d[k], i[0].pos.zw);
        o.color = i[0].color;
        s.Append(o);
    }
    s.RestartStrip();
}

struct LOut { float4 pos : SV_Position; float4 color : COLOR; uint layer : SV_RenderTargetArrayIndex; };

// triangle in: into layer 0 in its colour, into layer 1 in green
[maxvertexcount(6)]
void gs_layers(triangle VOut i[3], inout TriangleStream<LOut> s)
{
    for (uint layer = 0; layer < 2; layer++) {
        for (int k = 0; k < 3; k++) {
            LOut o;
            o.pos = i[k].pos;
            o.color = layer == 0 ? i[k].color : float4(0, 1, 0, 1);
            o.layer = layer;
            s.Append(o);
        }
        s.RestartStrip();
    }
}

// triangle in, passed through: red = primitive id / 4, blue = the first vertex's
// SV_VertexID / 8 (integer bits through the payload), two GS instances, the second one
// shifted right by 1 (NDC)
[maxvertexcount(3)]
[instance(2)]
void gs_pass(triangle VOut i[3], uint prim : SV_PrimitiveID, uint inst : SV_GSInstanceID, inout TriangleStream<GOut> s)
{
    for (int k = 0; k < 3; k++) {
        GOut o;
        o.pos = i[k].pos + float4(inst == 1 ? 1.0 : 0.0, 0, 0, 0);
        o.color = float4(prim / 4.0, i[k].color.g, i[0].vid / 8.0, 1);
        s.Append(o);
    }
}

float4 ps_main(float4 color : COLOR) : SV_Target
{
    return color;
}
