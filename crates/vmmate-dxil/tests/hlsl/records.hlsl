// Texture records (tests/slots.rs): SRV ranges the slot model folds onto overlapping
// registers (t0[4] in space 0, t2 in space 1) keep the slot layout, as the record's
// member order and the executor's register-sorted ids would disagree.
Texture2D<float4> Four[4] : register(t0);
Texture2D<float4> Two : register(t2, space1);
SamplerState S : register(s0);
cbuffer Pick : register(b0) { uint pick; };

float4 overlap(float4 pos : SV_Position) : SV_Target
{
    float2 uv = pos.xy / 64.0;
    return Four[pick].Sample(S, uv) + Two.Sample(S, uv);
}

// No overlap (t0[2], t3): the record path.
Texture2D<float4> Pair[2] : register(t0, space2);
Texture2D<float4> Three : register(t3, space2);

float4 disjoint(float4 pos : SV_Position) : SV_Target
{
    float2 uv = pos.xy / 64.0;
    return Pair[pick].Sample(S, uv) + Three.Sample(S, uv);
}

// An unbounded SRV array: the MSL sizes it to the slot model's room, not its D3D count, so
// the shader keeps the slot layout (vmmate-gpu's records_layout_matches).
Texture2D<float4> Many[] : register(t2, space4);

float4 unbounded(float4 pos : SV_Position) : SV_Target
{
    return Many[pick].Sample(S, pos.xy / 64.0);
}
