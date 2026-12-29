// The D3D12 raster block's translator probes (docs/designs/d3d12-raster.md; vmmate-dxil
// tests/raster.rs). Built by tests/hlsl/build.sh into tests/raster/raster-<entry>.cso.

Texture2D<float4> t0 : register(t0);
SamplerState s0 : register(s0);
RasterizerOrderedTexture2D<float4> rov_tex : register(u0);
RasterizerOrderedByteAddressBuffer rov_raw : register(u1);
RWTexture2D<float4> plain : register(u2);

// a blend done in the shader: read, combine, write (order matters per pixel)
float4 ps_rov(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    uint2 p = uint2(pos.xy);
    float4 src = t0.Sample(s0, uv);
    float4 dst = rov_tex[p];
    rov_tex[p] = src * src.a + dst * (1 - src.a);
    uint at = (p.y * 64 + p.x) * 4;
    rov_raw.Store(at, rov_raw.Load(at) + 1);
    plain[p] = src;
    return src;
}

RasterizerOrderedBuffer<float4> rov_typed : register(u3);
RasterizerOrderedStructuredBuffer<uint2> rov_struct : register(u4);
RasterizerOrderedByteAddressBuffer rov_atomic : register(u5);

// the other ROV kinds: a typed buffer, a structured buffer, atomics on a raw buffer
float4 ps_rov_kinds(float4 pos : SV_Position) : SV_Target {
    uint i = uint(pos.y) * 64 + uint(pos.x);
    float4 v = rov_typed[i];
    rov_typed[i] = v + 1;
    uint2 s = rov_struct[i];
    rov_struct[i] = s + uint2(1, 2);
    uint old;
    rov_atomic.InterlockedAdd(i * 4, 1, old);
    return v + float(old);
}

RasterizerOrderedTexture2D<float> rov_array[2] : register(u6);

float4 ps_rov_array(float4 pos : SV_Position) : SV_Target {
    uint2 p = uint2(pos.xy);
    uint k = p.x & 1;
    rov_array[k][p] = rov_array[k][p] + 1;
    return 0;
}

// a pixel shader writing its own stencil reference
uint ps_stencil(float4 pos : SV_Position, uint ref : REF) : SV_StencilRef {
    return ref + uint(pos.x) % 4;
}

struct LayerOut {
    float4 pos : SV_Position;
    uint layer : SV_RenderTargetArrayIndex;
    uint vp : SV_ViewportArrayIndex;
};

// a vertex shader choosing its layer and viewport (cube / VSM single pass)
LayerOut vs_layer(float4 pos : POSITION, uint inst : SV_InstanceID) {
    LayerOut o;
    o.pos = pos;
    o.layer = inst % 6;
    o.vp = inst / 6;
    return o;
}
