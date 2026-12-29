// Wave operations in a pixel shader (helper lanes must not take part, as in D3D).

float4 PSMain(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target
{
    uint id = (uint)pos.x + (uint)pos.y * 7;
    float s = WaveActiveSum(uv.x);
    uint m = WaveActiveMin(id);
    int mx = WaveActiveMax((int)id - 5);
    uint b = WaveActiveBitOr(id) & WaveActiveBitAnd(id | 1);
    uint4 ballot = WaveActiveBallot(uv.y > 0.5);
    uint c = WaveActiveCountBits(uv.x > 0.25) + WavePrefixCountBits(uv.y > 0.25);
    float p = WavePrefixSum(uv.y) + WavePrefixProduct(uv.x);
    bool all = WaveActiveAllTrue(uv.x >= 0.0) && WaveActiveAnyTrue(uv.y < 0.1);
    bool eq = WaveActiveAllEqual(id);
    float f = WaveReadLaneFirst(uv.x) + QuadReadAcrossX(uv.y);
    return float4(s + p + f, m + mx, b + ballot.x + c, (all ? 1.0f : 0.0f) + (eq ? 2.0f : 0.0f) + (WaveIsFirstLane() ? 4.0f : 0.0f));
}
