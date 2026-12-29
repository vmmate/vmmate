// SM 6.1 SV_ViewID (ViewID, view instancing)
cbuffer C : register(b0) { float4x4 vp[4]; };
float4 main(float4 p : POSITION, uint view : SV_ViewID) : SV_Position {
    return mul(vp[view & 3], p);
}
