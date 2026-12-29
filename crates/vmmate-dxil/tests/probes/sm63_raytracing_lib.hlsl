// SM 6.3 DXR 1.0 library: ray generation, closest hit and miss shaders
RaytracingAccelerationStructure scene : register(t0);
RWTexture2D<float4> outp : register(u0);
struct Payload { float4 c; };
[shader("raygeneration")]
void rg() {
    RayDesc r;
    r.Origin = float3(DispatchRaysIndex().xy, 0);
    r.Direction = float3(0, 0, 1);
    r.TMin = 0;
    r.TMax = 1000;
    Payload p = { float4(0, 0, 0, 0) };
    TraceRay(scene, RAY_FLAG_NONE, 0xff, 0, 1, 0, r, p);
    outp[DispatchRaysIndex().xy] = p.c;
}
[shader("closesthit")]
void ch(inout Payload p, BuiltInTriangleIntersectionAttributes a) { p.c = float4(a.barycentrics, 0, 1); }
[shader("miss")]
void ms(inout Payload p) { p.c = float4(0, 0, 1, 1); }
