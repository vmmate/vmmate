// Graphics feature shaders (compile coverage): texture kinds and sample variants, comparison
// sampling, gather, loads, UAV stores from pixel shaders, discard, derivatives, depth output,
// multiple render targets, instancing and vertex IDs, clip distances, interpolation modes.

Texture2D<float4> Tex2D : register(t0);
Texture2DArray<float4> TexArr : register(t1);
TextureCube<float4> TexCube : register(t2);
Texture3D<float4> Tex3D : register(t3);
Texture2D<float> Depth : register(t4);
Texture2D<uint4> UTex : register(t5);
Texture2DMS<float4> MsTex : register(t6);
Texture1D<float4> Tex1D : register(t7);
Buffer<float4> TypedBuf : register(t8);
Texture2D<float4> Textures[4] : register(t10);
SamplerState Linear : register(s0);
SamplerComparisonState Shadow : register(s1);
RWTexture2D<float4> RwTex : register(u1);

cbuffer Frame : register(b0)
{
    float4x4 ViewProj;
    float4 Light;
    uint TexIndex;
};

struct VsIn
{
    float3 pos : POSITION;
    float2 uv : TEXCOORD0;
    float3 normal : NORMAL;
    uint instance : SV_InstanceID;
    uint vertex : SV_VertexID;
};

struct VsOut
{
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
    nointerpolation uint id : TEXCOORD1;
    noperspective float3 normal : NORMAL;
    centroid float4 color : COLOR0;
    float clip0 : SV_ClipDistance0;
};

VsOut VSMain(VsIn v)
{
    VsOut o;
    float4 p = float4(v.pos + float3(v.instance * 2.0, 0, 0), 1.0);
    o.pos = mul(p, ViewProj);
    o.uv = v.uv;
    o.id = v.vertex + v.instance * 1000;
    o.normal = normalize(v.normal);
    o.color = Light * dot(v.normal, Light.xyz);
    o.clip0 = dot(p, Light);
    return o;
}

struct PsOut
{
    float4 c0 : SV_Target0;
    uint4 c1 : SV_Target1;
    float depth : SV_Depth;
};

PsOut PSMain(VsOut i, bool front : SV_IsFrontFace)
{
    PsOut o;
    float4 c = Tex2D.Sample(Linear, i.uv);
    c += Tex2D.SampleLevel(Linear, i.uv, 2.0, int2(1, -1));
    c += Tex2D.SampleBias(Linear, i.uv, -0.5);
    c += Tex2D.SampleGrad(Linear, i.uv, ddx(i.uv), ddy_fine(i.uv));
    c += TexArr.Sample(Linear, float3(i.uv, i.id));
    c += TexCube.Sample(Linear, i.normal);
    c += Tex3D.SampleLevel(Linear, i.normal, 0);
    c += Tex1D.Sample(Linear, i.uv.x);
    c += Textures[TexIndex % 4].Sample(Linear, i.uv);
    c += Textures[NonUniformResourceIndex(i.id % 4)].Sample(Linear, i.uv);
    float s = Depth.SampleCmp(Shadow, i.uv, i.pos.z);
    s += Depth.SampleCmpLevelZero(Shadow, i.uv, 0.5);
    float4 g = Tex2D.GatherRed(Linear, i.uv) + Tex2D.GatherGreen(Linear, i.uv, int2(1, 1));
    g += Depth.GatherCmp(Shadow, i.uv, 0.25);
    uint4 u = UTex.Load(int3(i.pos.xy, 0));
    float4 ms = MsTex.Load(int2(i.pos.xy), 1);
    float4 tb = TypedBuf.Load(i.id);
    uint w, h, levels;
    Tex2D.GetDimensions(0, w, h, levels);
    float lod = Tex2D.CalculateLevelOfDetail(Linear, i.uv);
    if (c.a < 0.1)
        discard;
    RwTex[uint2(i.pos.xy)] = c;
    o.c0 = c * s + g + ms + tb + float4(w, h, levels, lod) + i.color + (front ? 1.0 : 0.0);
    o.c1 = u + uint4(i.id, w, 0, 1);
    o.depth = saturate(i.pos.z + ddx_coarse(i.pos.z));
    return o;
}
