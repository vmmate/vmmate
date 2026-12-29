// SM 6.0 64-bit integer arithmetic (Int64Ops)
RWStructuredBuffer<uint64_t> o : register(u0);
[numthreads(1, 1, 1)]
void main(uint i : SV_DispatchThreadID) {
    uint64_t a = o[i];
    o[i] = (a * 0x100000001ull) ^ (a >> 7) + (a / 3);
}
