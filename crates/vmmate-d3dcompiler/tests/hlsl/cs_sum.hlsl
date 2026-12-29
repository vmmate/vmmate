// cs_5_0 main
RWStructuredBuffer<uint> buf : register(u0);
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    buf[id.x] = buf[id.x] * 3u + id.x;
}
