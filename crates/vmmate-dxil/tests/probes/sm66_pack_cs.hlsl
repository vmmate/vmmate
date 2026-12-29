// SM 6.6 pack and unpack intrinsics (pack_u8, pack_clamp_s8, unpack_s8s32)
RWStructuredBuffer<uint> o : register(u0);
[numthreads(64, 1, 1)]
void main(uint i : SV_DispatchThreadID) {
    uint4 v = uint4(i, i + 1, i + 2, i + 3);
    int4 u = unpack_s8s32((int8_t4_packed)o[i]);
    o[i] = (uint)pack_u8(v) ^ (uint)pack_clamp_s8(u * 3);
}
