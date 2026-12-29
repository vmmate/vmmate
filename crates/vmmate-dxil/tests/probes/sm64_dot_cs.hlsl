// SM 6.4 packed dot products (dot4add_u8packed, dot4add_i8packed, dot2add)
RWStructuredBuffer<uint> o : register(u0);
RWStructuredBuffer<float> f : register(u1);
[numthreads(64, 1, 1)]
void main(uint i : SV_DispatchThreadID) {
    o[i] = dot4add_u8packed(o[i], 0x01020304u, 7u) + (uint)dot4add_i8packed(o[i], 0xff7f0102u, 1);
    f[i] = dot2add(half2(f[i], 1), half2(2, 3), 0.5f);
}
