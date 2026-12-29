// SM 6.5 inline ray tracing (DXR 1.1 RayQuery; Raytracing_Tier_1_1)
RaytracingAccelerationStructure scene : register(t0);
RWStructuredBuffer<float> o : register(u0);
[numthreads(64, 1, 1)]
void main(uint i : SV_DispatchThreadID) {
    RayQuery<RAY_FLAG_CULL_NON_OPAQUE | RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH> q;
    RayDesc r;
    r.Origin = float3(i, 0, 0);
    r.Direction = float3(0, 0, 1);
    r.TMin = 0;
    r.TMax = 100;
    q.TraceRayInline(scene, RAY_FLAG_NONE, 0xff, r);
    q.Proceed();
    o[i] = q.CommittedStatus() == COMMITTED_TRIANGLE_HIT ? q.CommittedRayT() : -1;
}
