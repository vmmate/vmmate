struct Payload { uint ids[32]; };
struct BigPayload { uint ids[5000]; };
groupshared Payload s_p;
groupshared BigPayload s_big;
[numthreads(32,1,1)]
void divergent(uint gtid : SV_GroupThreadID, uint gid : SV_GroupID) {
  s_p.ids[gtid] = gid;
  if (gid & 1) { DispatchMesh(1, 1, 1, s_p); }
}
[numthreads(32,1,1)]
void big(uint gtid : SV_GroupThreadID, uint gid : SV_GroupID) {
  s_big.ids[gtid] = gid;
  DispatchMesh(gid, 70000, 1, s_big);
}
