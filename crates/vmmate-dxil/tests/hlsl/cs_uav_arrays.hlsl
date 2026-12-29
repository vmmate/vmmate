// Typed UAV arrays (Godot's image arrays): consecutive UAV slots, texture(112 + # + i),
// indexed by a constant and by a dynamic (clamped) index.
RWTexture2D<float4> Images[4] : register(u1);
RWByteAddressBuffer Out : register(u0);
cbuffer Params : register(b0) { uint pick; };

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    float4 v = Images[1][id.xy];
    Images[pick][id.xy] = v + 1.0;
    Out.Store(id.x * 4, asuint(v.x));
}
