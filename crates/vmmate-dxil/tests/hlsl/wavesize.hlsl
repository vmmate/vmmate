// [WaveSize] (tests/slots.rs wave_size_*): Apple GPUs run 32-lane SIMD groups, so a shader that
// requires another wave size is refused instead of computing wrong wave results.
RWByteAddressBuffer Out : register(u0);

[WaveSize(64)]
[numthreads(64, 1, 1)]
void w64(uint3 t : SV_DispatchThreadID) { Out.Store(t.x * 4, WaveActiveSum(t.x)); }

[WaveSize(32)]
[numthreads(64, 1, 1)]
void w32(uint3 t : SV_DispatchThreadID) { Out.Store(t.x * 4, WaveActiveSum(t.x)); }

[WaveSize(4, 16)]
[numthreads(64, 1, 1)]
void r4_16(uint3 t : SV_DispatchThreadID) { Out.Store(t.x * 4, WaveActiveSum(t.x)); }

[WaveSize(16, 64, 32)]
[numthreads(64, 1, 1)]
void r16_64(uint3 t : SV_DispatchThreadID) { Out.Store(t.x * 4, WaveActiveSum(t.x)); }
