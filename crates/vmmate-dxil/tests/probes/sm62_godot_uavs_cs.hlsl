// Godot 4's D3D12 compute shape (godot-platformer census, cs 4e7710fffb100c12): 15 typed UAVs
// (3D, an array of 8 among them, uint and float, typed loads of additional formats) and 2 raw
// ones at NIR-to-DXIL registers in space 0. Binds through the register map (typed UAVs numbered
// apart at slots 16-31); a map that numbers both kinds together runs out at the raw ones.
RWTexture3D<uint> a : register(u100000);
RWTexture3D<uint> b : register(u200000);
RWTexture3D<float4> c[8] : register(u300000);
RWTexture3D<uint> d : register(u400000);
RWTexture3D<uint> e : register(u500000);
RWTexture3D<uint> f : register(u600000);
RWTexture3D<float4> g : register(u700000);
RWTexture3D<uint> h : register(u800000);
RWByteAddressBuffer p : register(u1000000);
RWByteAddressBuffer q : register(u1100000);
[numthreads(4, 4, 4)]
void main(uint3 i : SV_DispatchThreadID) {
    uint k = p.Load(0) % 8;
    uint v = a[i] + b[i] + d[i] + e[i] + f[i];
    g[i] = c[k][i] + float(v);
    h[i] = v;
    q.Store(i.x * 4, v);
}
