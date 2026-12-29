// SM 6.0 domain shader, quad domain
struct CP { float4 p : POSITION; };
struct PC { float e[4] : SV_TessFactor; float i[2] : SV_InsideTessFactor; };
[domain("quad")]
float4 main(PC pc, float2 uv : SV_DomainLocation, const OutputPatch<CP, 4> q) : SV_Position {
    return lerp(lerp(q[0].p, q[1].p, uv.x), lerp(q[3].p, q[2].p, uv.x), uv.y);
}
