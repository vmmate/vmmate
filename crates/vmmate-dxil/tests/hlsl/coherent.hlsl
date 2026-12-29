// globallycoherent UAVs (tests/slots.rs coherent_*): thread group 0 publishes data and
// a flag, every other group spin-waits on the flag. The coherent views are declared
// device-coherent (MSL 3.2); the plain views beside them are not.
globallycoherent RWByteAddressBuffer Flags : register(u0);
RWByteAddressBuffer Plain : register(u1);
globallycoherent RWStructuredBuffer<uint> Items : register(u2);
globallycoherent RWTexture2D<uint> Tex : register(u3);
RWTexture2D<uint> PlainTex : register(u4);

[numthreads(64, 1, 1)]
void slots(uint3 id : SV_DispatchThreadID, uint3 g : SV_GroupID)
{
    if (g.x == 0) {
        Items[id.x] = id.x;
        Tex[id.xy] = id.x;
        DeviceMemoryBarrier();
        Flags.Store(0, 1);
    } else {
        while (Flags.Load(0) == 0) {}
        Plain.Store(id.x * 4, Items[id.x % 64] + Tex[uint2(id.x % 64, 0)]);
        PlainTex[id.xy] = Plain.Load(0);
    }
}

#if __SHADER_TARGET_MINOR >= 6
// The same through SM 6.6 ResourceDescriptorHeap (heap records; DxilResourceProperties bit 14).
[numthreads(64, 1, 1)]
void heap(uint3 id : SV_DispatchThreadID, uint3 g : SV_GroupID)
{
    globallycoherent RWByteAddressBuffer flags = ResourceDescriptorHeap[0];
    RWByteAddressBuffer plain = ResourceDescriptorHeap[1];
    globallycoherent RWTexture2D<uint> tex = ResourceDescriptorHeap[2];
    RWTexture2D<uint> plainTex = ResourceDescriptorHeap[3];
    if (g.x == 0) {
        tex[id.xy] = id.x;
        DeviceMemoryBarrier();
        flags.Store(0, 1);
    } else {
        while (flags.Load(0) == 0) {}
        plain.Store(id.x * 4, tex[uint2(id.x % 64, 0)]);
        plainTex[id.xy] = plain.Load(0);
    }
}
#endif
