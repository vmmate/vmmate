// SM 6.2 native 16-bit types, built with -enable-16bit-types (NativeLowPrecision)
RWStructuredBuffer<half4> h : register(u0);
RWStructuredBuffer<uint16_t2> u : register(u1);
[numthreads(64, 1, 1)]
void main(uint i : SV_DispatchThreadID) {
    half4 a = h[i];
    h[i] = a * (half)0.5 + (half)1.0;
    uint16_t2 v = u[i];
    u[i] = v * (uint16_t)3 + (uint16_t)(i & 0xff);
}
