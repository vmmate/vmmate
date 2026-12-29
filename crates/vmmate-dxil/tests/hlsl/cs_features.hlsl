// Compute feature shaders for vmmate-dxil execution tests (crates/vmmate-metal/tests/
// dxil_compute.rs). Each entry point writes per-thread results the test recomputes on the CPU.
// Built by crates/vmmate-dxil/tests/hlsl/build.sh with DXC into tests/corpus/feature/.

RWByteAddressBuffer Out : register(u0);
ByteAddressBuffer In : register(t0);
StructuredBuffer<float4> SIn : register(t1);
RWStructuredBuffer<float4> SOut : register(u1);

cbuffer Params : register(b0)
{
    uint4 Table[8];
    uint Count;
    float Scale;
};

// out[i] = i * 3 + 1, with a load from In added
[numthreads(64, 1, 1)]
void basic(uint3 tid : SV_DispatchThreadID)
{
    uint v = In.Load(tid.x * 4);
    Out.Store(tid.x * 4, tid.x * 3 + 1 + v);
}

// structured buffers and float math
[numthreads(32, 1, 1)]
void structured(uint3 tid : SV_DispatchThreadID)
{
    float4 v = SIn[tid.x];
    SOut[tid.x] = v * Scale + float4(tid.x, 1.0, -2.0, 0.5);
}

uint collatz_steps(uint n)
{
    uint steps = 0;
    [loop] while (n != 1 && steps < 1000)
    {
        if (n & 1)
            n = 3 * n + 1;
        else
            n >>= 1;
        steps++;
    }
    return steps;
}

// loops with break / continue, a switch, nested loops, early return
[numthreads(64, 1, 1)]
void control(uint3 tid : SV_DispatchThreadID)
{
    uint i = tid.x;
    uint acc = 0;
    if (i == 63)
    {
        Out.Store(i * 4, 0xabcdu);
        return;
    }
    [loop] for (uint a = 0; a < 8; a++)
    {
        if (a == i % 5)
            continue;
        [loop] for (uint b = 0; b < 8; b++)
        {
            if (b > a)
                break;
            acc += a * b;
        }
        if (acc > 200)
            break;
    }
    switch (i % 4)
    {
    case 0: acc += 1000; break;
    case 1: acc += 2000; break;
    case 2: acc ^= 0x55; // falls into 3
    case 3: acc += 7; break;
    }
    acc += collatz_steps(i + 1) << 16;
    Out.Store(i * 4, acc);
}

groupshared uint Shared[64];
groupshared uint Total;

// groupshared memory, barriers, atomics on groupshared memory
[numthreads(64, 1, 1)]
void shared_reduce(uint3 gtid : SV_GroupThreadID, uint3 gid : SV_GroupID)
{
    uint i = gtid.x;
    if (i == 0)
        Total = 0;
    Shared[i] = i * i + gid.x;
    GroupMemoryBarrierWithGroupSync();
    [unroll] for (uint s = 32; s > 0; s >>= 1)
    {
        if (i < s)
            Shared[i] += Shared[i + s];
        GroupMemoryBarrierWithGroupSync();
    }
    InterlockedAdd(Total, i);
    GroupMemoryBarrierWithGroupSync();
    if (i == 0)
    {
        Out.Store(gid.x * 8, Shared[0]);
        Out.Store(gid.x * 8 + 4, Total);
    }
}

// buffer atomics
[numthreads(64, 1, 1)]
void atomics(uint3 tid : SV_DispatchThreadID)
{
    uint old;
    Out.InterlockedAdd(0, tid.x, old);
    Out.InterlockedMax(4, tid.x * 7 % 61);
    Out.InterlockedMin(8, tid.x + 5);
    Out.InterlockedOr(12, 1u << (tid.x % 32));
    uint prev;
    Out.InterlockedCompareExchange(16, tid.x, tid.x + 1, prev);
}

// integer and bit operations
[numthreads(64, 1, 1)]
void intops(uint3 tid : SV_DispatchThreadID)
{
    uint x = In.Load(tid.x * 4);
    int s = (int)x;
    uint r = firstbithigh(x) ^ (firstbitlow(x) << 5) ^ (countbits(x) << 10);
    r += reversebits(x) >> 16;
    r ^= (uint)(s >> 3);
    r += (x % 7) * (x / 5);
    r += (uint)(s / -3);
    r += f32tof16((float)(x & 0xffff) / 3.0);
    r += (uint)max(s, -100) + min(x, 77u);
    Out.Store(tid.x * 4, r);
}

// cbuffer arrays indexed by a thread value
[numthreads(32, 1, 1)]
void cbuf(uint3 tid : SV_DispatchThreadID)
{
    uint4 t = Table[tid.x % 8];
    uint v = t.x + t.y * 2 + t.z * 3 + t.w * 4 + Count;
    Out.Store(tid.x * 4, v + (uint)(Scale * 10.0));
}

// SIMD-group (wave) operations
[numthreads(64, 1, 1)]
void waves(uint3 tid : SV_DispatchThreadID)
{
    uint lane = WaveGetLaneIndex();
    uint sum = WaveActiveSum(tid.x);
    uint pre = WavePrefixSum(tid.x);
    uint first = WaveReadLaneFirst(tid.x * 10);
    uint mx = WaveActiveMax(tid.x ^ 5);
    uint4 ballot = WaveActiveBallot((tid.x & 3) == 1);
    uint bits = countbits(ballot.x) + countbits(ballot.y);
    uint cnt = WaveGetLaneCount();
    Out.Store(tid.x * 32 + 0, lane);
    Out.Store(tid.x * 32 + 4, sum);
    Out.Store(tid.x * 32 + 8, pre);
    Out.Store(tid.x * 32 + 12, first);
    Out.Store(tid.x * 32 + 16, mx);
    Out.Store(tid.x * 32 + 20, bits);
    Out.Store(tid.x * 32 + 24, cnt);
    Out.Store(tid.x * 32 + 28, WaveIsFirstLane() ? 1u : 0u);
}

// hostile addresses: In[0] = 0xFFFFFFFD, In[1] = 0xFFFFFFFC, In[2] = 0x10000000 (a structured
// index whose byte address wraps to 0 in 32 bits). Every access is out of range: loads read 0,
// stores and atomics do nothing, atomics return 0.
[numthreads(1, 1, 1)]
void hostile(uint3 tid : SV_DispatchThreadID)
{
    uint a = In.Load(0);
    uint b = In.Load(4);
    uint i = In.Load(8);
    uint v = Out.Load(a) | Out.Load(b) | Out.Load2(b).y;
    Out.Store(a, 0x11111111u);
    Out.Store(b, 0x22222222u);
    Out.Store2(b, uint2(3, 4));
    uint o;
    Out.InterlockedAdd(b, 5u, o);
    uint p;
    Out.InterlockedCompareExchange(a, 0u, 9u, p);
    SOut[i] = float4(1, 2, 3, 4);
    float4 s = SIn[i];
    Out.Store(8, v);
    Out.Store(12, o | p);
    Out.Store(16, asuint(s.x) | asuint(s.w));
}
