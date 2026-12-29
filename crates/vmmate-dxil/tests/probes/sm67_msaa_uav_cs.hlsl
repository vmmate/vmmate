// SM 6.7 writable MSAA textures (WriteableMSAATextures)
RWTexture2DMS<float4, 4> ms : register(u0);
[numthreads(8, 8, 1)]
void main(uint2 i : SV_DispatchThreadID) {
    ms.sample[1][i] = ms.sample[0][i] * 0.5;
}
