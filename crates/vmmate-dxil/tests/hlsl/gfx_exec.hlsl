// A full-screen triangle through translated VS + PS: SV_VertexID, stage linkage by semantic,
// perspective-correct interpolation (clip w = 2), D3D's SV_Position.w in the pixel shader,
// nointerpolation integers and a pixel shader constant buffer.

struct V
{
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
    nointerpolation uint id : TEXCOORD1;
};

V VSMain(uint vid : SV_VertexID)
{
    float2 uv = float2((vid << 1) & 2, vid & 2);
    V o;
    o.pos = float4(uv * float2(2, -2) + float2(-1, 1), 0.5, 1) * 2.0f;
    o.uv = uv;
    o.id = 7 + vid * 0;
    return o;
}

cbuffer C : register(b0)
{
    float4 Tint;
};

float4 PSMain(V i) : SV_Target
{
    return float4(i.uv.x * Tint.x, i.uv.y * Tint.y, i.pos.w, (float)i.id + i.pos.z);
}
