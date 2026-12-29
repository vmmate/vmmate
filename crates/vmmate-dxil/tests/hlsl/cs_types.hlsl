// 16-bit (SM 6.2, -enable-16bit-types) and 64-bit integer compute shaders.

RWByteAddressBuffer Out : register(u0);
ByteAddressBuffer In : register(t0);

[numthreads(64, 1, 1)]
void types16(uint3 tid : SV_DispatchThreadID)
{
    uint16_t a = In.Load<uint16_t>(tid.x * 2);
    int16_t b = (int16_t)(a - 300);
    half h = (half)a * (half)0.5;
    float16_t2 v = float16_t2(h, (half)b);
    uint16_t m = (uint16_t)(a * 3 + (uint16_t)b);
    Out.Store<uint16_t>(tid.x * 8, m);
    Out.Store<uint16_t>(tid.x * 8 + 2, (uint16_t)(b >> 2));
    Out.Store<half>(tid.x * 8 + 4, v.x + v.y);
    Out.Store<uint16_t>(tid.x * 8 + 6, (uint16_t)(a > 1000 ? 1 : 2));
}

[numthreads(64, 1, 1)]
void types64(uint3 tid : SV_DispatchThreadID)
{
    uint64_t a = In.Load<uint64_t>(tid.x * 8);
    int64_t s = (int64_t)a;
    uint64_t r = a * 0x9E3779B97F4A7C15ull;
    r ^= r >> 29;
    r += (uint64_t)(s >> 7);
    r += a / 3;
    Out.Store<uint64_t>(tid.x * 8, r);
}
