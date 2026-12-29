// Slot-model collisions (tests/slots.rs): a UAV counter on u0 binds at buffer(8), the
// slot of a raw UAV u8; such a shader is refused cleanly (no Metal compile failure).
RWStructuredBuffer<uint> Items : register(u0);
RWByteAddressBuffer Raw8 : register(u8);

[numthreads(64, 1, 1)]
void counter_vs_raw8(uint3 id : SV_DispatchThreadID)
{
    uint i = Items.IncrementCounter();
    Items[i] = id.x;
    Raw8.Store(id.x * 4, i);
}

// The counter alone (u0, buffer 8) with a raw UAV at u1: translates.
RWByteAddressBuffer Raw1 : register(u1);

[numthreads(64, 1, 1)]
void counter_ok(uint3 id : SV_DispatchThreadID)
{
    uint i = Items.IncrementCounter();
    Items[i] = id.x;
    Raw1.Store(id.x * 4, i);
}

// An unbounded typed UAV array (u2 on): the slot model sizes it to the room the slot map
// gives (tests/slots.rs unbounded_uav_array_records_its_declared_slots).
RWTexture2D<float4> Unbounded[] : register(u2, space1);
cbuffer Pick : register(b0) { uint pick; };

[numthreads(8, 8, 1)]
void unbounded_uavs(uint3 id : SV_DispatchThreadID)
{
    Unbounded[pick][id.xy] = Unbounded[0][id.xy] + 1.0;
}
