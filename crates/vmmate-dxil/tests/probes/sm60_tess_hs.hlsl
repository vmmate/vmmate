// SM 6.0 hull shader, quad domain
struct CP { float4 p : POSITION; };
struct PC { float e[4] : SV_TessFactor; float i[2] : SV_InsideTessFactor; };
PC pc(InputPatch<CP, 4> ip) {
    PC o;
    [unroll] for (int k = 0; k < 4; k++) o.e[k] = ip[k].p.w;
    o.i[0] = o.i[1] = 2;
    return o;
}
[domain("quad")] [partitioning("fractional_odd")] [outputtopology("triangle_cw")]
[outputcontrolpoints(4)] [patchconstantfunc("pc")]
CP main(InputPatch<CP, 4> ip, uint i : SV_OutputControlPointID) { return ip[i]; }
