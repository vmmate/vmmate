# Godot Movie Maker subject

A deterministic Godot 4.7.2-stable Forward+ scene for render verdicts on vmmate's Direct3D 12.
`main.gd` builds it in code and says what it draws. `build.sh <outdir>` exports it for Windows x86_64 and arm64 with the
official release templates, which are pinned by sha256. The harness runs the exe with Godot's Movie Maker:

    moviemaker.exe --write-movie C:\mm\out\f.png --fixed-fps 30 --quit-after <frames> --rendering-driver d3d12 --rendering-method forward_plus

Movie Maker steps time by 1/30 s per frame, whatever the real frame time is. The scene holds still for the first 60 frames
while Godot finishes compiling its pipelines in the background, so frame N (N >= 60) is meant to be the same image in every
run. The harness (test-ops `mmcheck.sh`, `mmarm.py`, `mmjudge.py`) compares runs by the PNG files' sha256.

## What a PASS covers

A PASS says that two runs drew the same frames, frame for frame. It does not say the frames are right. A run is compared
with the committed reference list of a reviewed run only where the judge reports it.

Covered:
- D3D12 device, swap chain and present.
- Descriptor heaps, graphics and compute PSOs (Forward+ builds its light clusters with compute).
- Depth-only shadow passes.
- Placed resources and mipmapped texture uploads.
- Alpha blending, glow and tonemap.
- Sky and radiance: the procedural sky (ProceduralSkyMaterial, process mode QUALITY) renders a cubemap and runs the
  compute radiance filter.
- One readback per frame.

Not covered:
- ExecuteIndirect and MSAA.
- SSAO, SSR, GI, volumetric fog, TAA, FSR, VRS.
- Queries, bundles, mesh shaders, ray tracing, HDR.

The frame size is 640x360.

vmmate's Direct3D 12 still replays through the Direct3D 11 executor ("d3d12: device created (phase 1a: replay on the D3D11
executor path ...)" in the log), so a PASS here says nothing about a native Direct3D 12 executor.
