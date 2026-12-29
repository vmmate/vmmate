// SM 6.0 hull shader, isoline domain (Metal has no isoline tessellation)
struct CP { float4 p : POSITION; };
struct PC { float e[2] : SV_TessFactor; };
PC pc(InputPatch<CP, 2> ip) {
    PC o;
    o.e[0] = 1;
    o.e[1] = ip[0].p.w;
    return o;
}
[domain("isoline")] [partitioning("integer")] [outputtopology("line")]
[outputcontrolpoints(2)] [patchconstantfunc("pc")]
CP main(InputPatch<CP, 2> ip, uint i : SV_OutputControlPointID) { return ip[i]; }
