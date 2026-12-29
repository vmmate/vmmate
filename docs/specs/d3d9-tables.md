# Behaviour specification: Direct3D 9 tables (state blocks, fullscreen window style, texture transforms, Direct3D 8 usages, multisampling)

Specification, written on 11 Nov 2026 by an author who did not write the implementation.
This file describes
behaviour only. It contains no code from Wine, vkd3d, DXVK or the modules it replaces. Every table is built
from Microsoft's documentation and Microsoft's headers (through the `windows` crate 0.62.2, which is
generated from Microsoft's metadata), in the numeric order of Microsoft's enumerations.

The parts to replace (named by the licence audit):

| Part | Module today | Section |
|---|---|---|
| State-block contents and capture rules | `crates/vmmate-d3d/src/d3d9/stateblock.rs` and its callers in `com.rs` | A |
| Fullscreen device-window style | `crates/vmmate-d3d/src/d3d9/fullscreen9.rs`, the two style functions | B |
| Fixed-function texture-coordinate transform | `crates/vmmate-d3d9/src/ff/mod.rs`, `texture_matrix` | C |
| Direct3D 8 register-to-usage mapping | `crates/vmmate-d3d9/src/d3d8.rs`, `register_usage` | D |
| Multisample answers | `crates/vmmate-d3d9/src/msaa.rs` | E |
| DXGI fullscreen window style | `crates/vmmate-d3d/src/com/fullscreen.rs`, the style functions and the restore | H (added 11 Nov 2026) |
| D3D7/D3D8 stage-state numbering and z-bias | `crates/vmmate-d3d9/src/tss8.rs` | I (added 11 Nov 2026) |
| Direct3D 7 face: retired texture render states, Get answers, state blocks | the `d7_` functions in `crates/vmmate-d3d/src/d3d9/ddraw.rs` and `Rs7`, `render_state`, `stage_answer`, `zbias_answer` in `crates/vmmate-d3d9/src/ddraw.rs` | J (added 12 Nov 2026) |
| FVF codes and vertex declarations | `crates/vmmate-d3d9/src/fvf.rs`: `from_fvf`, `fvf_stride`, `to_fvf`, `parse_decl` | Q (added 12 Nov 2026) |

## Source tags

| Tag | Meaning |
|---|---|
| MS | Microsoft's documentation (learn.microsoft.com), by page title, or Microsoft's headers. |
| AMD | AMD's public paper "Advanced DX9 Capabilities for ATI Radeon Cards" (AMD Graphics Products Group; the RESZ, INTZ, DF16 and DF24 extensions), the 12-page PDF with sha256 `18bae7ec19e9226384c9616d64edfbc3981dcfbed5496e04752b95eec2970134` (mirrored on theretroweb.com; checked by the author on 11 Nov 2026). |
| OWN | Our own design choice where Microsoft leaves the behaviour to the driver or device. |
| NEEDS-SOURCE | The only source we know is Wine: its implementation, or a Wine conformance test that asserts what Windows does. Not restated here. To be settled as below before anything relies on it. |
| WIN | Observed on real Windows by one of our probes ([windows-probes.md](windows-probes.md)); the result names the runner image, the Windows build and the `d3d9.dll` version. |
| BOARD | A pass or fail, by test name, of a conformance test on our board (route 2 below); the test's source is not read. |
| TODAY | Observed by one of our probes (`probes/sbtt`) on the reference engine with the DLLs of main before the rewrite (build A of acceptance B, main 42ba59c7b), as a black box: what main answers, never how. It is the retained value where Microsoft is silent and the board passes main; the record is in the rule's section. |

**How a NEEDS-SOURCE rule is settled** (decided 11 Nov 2026). Two routes, both black-box.
Route 1: a probe program of ours runs on real Windows (hosted Windows runners) and prints the
answer; each NEEDS-SOURCE rule names its probe in [windows-probes.md](windows-probes.md), and the results
come back to this file's author through the lead, never to an implementing lane directly. Route 2: the d3d9
and d3d8 conformance tests on our board (the existing test executables run against our DLL) give pass or
fail for a named test; the test's name is the source of the rule.
Until a rule is settled, the implementation keeps today's answer, and the rule is listed in section F as
**unconfirmed, value retained**, so that every such value can be found.

**Windows runs cited in this file.** "WIN, runs 3 and 4" means the probe runs on GitHub-hosted
runners of 11 Nov 2026: run 3 (GitHub Actions run 43050938865, commit 9dd9fdeb) and run 4 (run 43058021762).
The runners were Windows Server 2025 Datacenter 24H2 (build 26100.33674, x64) and Windows 11 Enterprise 25H2
(build 26200.9725, Arm64). The probes were built for x86-64 and, on Arm64, also for AArch64; run 4 added
32-bit (x86) builds on both runners. Direct3D 9 ran on the Microsoft Basic Render Driver (`d3d10warp.dll`
10.0.26100.33648 on x64, 10.0.26100.9711 on Arm64), on a HAL device with software vertex processing. The
probes did not print the `d3d9.dll` version; WP-23 adds it. The state-block and window-style lines of all
eight outputs are identical, apart from the z-order (FS-3).

## A. State blocks

### A.1 Contents

- SB-1. `IDirect3DDevice9::CreateStateBlock(type)` makes a block that contains the states of `type` and
  holds their values at creation. `D3DSBT_ALL` = 1, `D3DSBT_PIXELSTATE` = 2, `D3DSBT_VERTEXSTATE` = 3. [MS
  "D3DSTATEBLOCKTYPE enumeration", "IDirect3DDevice9::CreateStateBlock"] The result for any other value
  is NEEDS-SOURCE.
- SB-2. **Pixel state** is: the render states of table A.2 with P; the texture stage states `COLOROP` (1),
  `COLORARG1` (2), `COLORARG2` (3), `ALPHAOP` (4), `ALPHAARG1` (5), `ALPHAARG2` (6), `BUMPENVMAT00` to
  `BUMPENVMAT11` (7-10), `TEXCOORDINDEX` (11), `BUMPENVLSCALE` (22), `BUMPENVLOFFSET` (23),
  `TEXTURETRANSFORMFLAGS` (24), `COLORARG0` (26), `ALPHAARG0` (27) and `RESULTARG` (28) of each of the 8
  stages; the sampler states `ADDRESSU` (1) to `ELEMENTINDEX` (12) of each sampler; the current pixel
  shader; every pixel shader float, integer and boolean constant. [MS "Saving Pixel State With a
  StateBlock"]
- SB-3. **Vertex state** is: the render states of table A.2 with V; the texture stage states
  `TEXCOORDINDEX` (11) and `TEXTURETRANSFORMFLAGS` (24) of each stage; the sampler state `DMAPOFFSET` (13)
  of each sampler; the N-patch mode (`SetNPatchMode`); every light defined when the block is made, with
  whether it is enabled; the current vertex shader and every vertex shader float, integer and boolean
  constant; the frequency divider of each stream (`SetStreamSourceFreq`); the current vertex declaration.
  [MS "Saving Vertex States With a StateBlock"]
- SB-3a. Windows (runs 3 and 4, WP-2, on stage 0 and sampler 0) confirms the texture stage states of SB-2
  and SB-3 and the sampler states 1 to 12 of SB-2. It differs from SB-3 for `DMAPOFFSET` (13): sampler 0's
  `DMAPOFFSET` is in `D3DSBT_ALL` blocks only, and in neither PIXEL nor VERTEX blocks. So `DMAPOFFSET` of
  samplers 0 to 15 belongs to ALL blocks only [WIN, runs 3 and 4; samplers 1 to 15 are assumed to behave
  as sampler 0 until WP-23 confirms them]. Today it is vertex state on every sampler. For the displacement
  map sampler (256) and the vertex texture samplers (257 to 260) it is unconfirmed, value retained: vertex
  state, as today (WP-4, WP-23).
- SB-4. The only states that are both pixel and vertex state are `D3DRS_FOGDENSITY`, `D3DRS_FOGSTART`,
  `D3DRS_FOGEND`, `D3DTSS_TEXCOORDINDEX` and `D3DTSS_TEXTURETRANSFORMFLAGS`. [MS "D3DSTATEBLOCKTYPE
  enumeration", Remarks] This contradicts the pages of SB-2 and SB-3 for some render states; see A.3.
- SB-5. **All state** is pixel state, vertex state, and: the texture of each sampler, including the vertex
  texture samplers and the displacement map sampler; the current texture palette; for each vertex stream the
  vertex buffer, the `SetStreamSource` arguments and the frequency divider; the index buffer; the viewport;
  the scissor rectangle; the world, view and projection matrices; the texture transforms; the clip planes;
  the material. [MS "Saving All Device States with a StateBlock"]
- SB-6. Samplers are numbered 0-15 (pixel), `D3DDMAPSAMPLER` (256) and `D3DVERTEXTEXTURESAMPLER0` to `3`
  (257-260). [MS "IDirect3DDevice9::SetSamplerState"] Today the device keeps sampler and texture state for
  0-15 and 257-260 only. Whether the displacement map sampler's texture and states belong in blocks (SB-5
  names "each displacement map texture") is NEEDS-SOURCE.
- SB-7. Transform states a block can hold: `D3DTS_VIEW` (2), `D3DTS_PROJECTION` (3), `D3DTS_TEXTURE0` to
  `7` (16-23), and the world matrices `D3DTS_WORLDMATRIX(0)` to `(255)` (256-511; `D3DTS_WORLD` is 256).
  [MS "D3DTRANSFORMSTATETYPE", "D3DTS_WORLDMATRIX"] Whether all 256 world matrices, or only
  `D3DTS_WORLD`, belong to an ALL block is NEEDS-SOURCE (SB-5 says "the world ... matrices"); today all 256.
  Microsoft's vertex-state page (SB-3) names no transform, and the pixel-state page (SB-2) names none
  either. SB-7a replaces the "today" of this rule and of section F with build A's recorded answers: all
  256 world matrices are in ALL blocks, and no transform is in a PIXEL or VERTEX block.
- SB-8. Shader constants in a block: the float constants the device offers (`D3DCAPS9.MaxVertexShaderConst`
  for vertex shaders; 224 for pixel shaders, the ps_3_0 register count), 16 integer and 16 boolean constants
  of each shader type. [MS "D3DCAPS9", "Registers - ps_3_0", "Registers - vs_3_0"]

### A.2 Render states, in Microsoft's order

P = on the pixel page (MS "Saving Pixel State With a StateBlock"), V = on the vertex page (MS "Saving
Vertex States With a StateBlock"), - = on neither. "MS" in the last column: the pages, SB-4 and today's
behaviour agree. "disputed": see A.3. Every state of this table belongs to a `D3DSBT_ALL` block, except
`D3DRS_DEBUGMONITORTOKEN` (165, a debug-runtime state): the device stores its value, but no block type
contains it [WIN, runs 3 and 4; as today]. Windows (runs 3 and 4, WP-2) confirms every row whose status is
MS: each is in ALL blocks, and in PIXEL and VERTEX blocks exactly as its Pages column says.

| Value | State | Pages | Status |
|---|---|---|---|
| 7 | D3DRS_ZENABLE | P | MS |
| 8 | D3DRS_FILLMODE | P | MS |
| 9 | D3DRS_SHADEMODE | P | disputed |
| 14 | D3DRS_ZWRITEENABLE | P | MS |
| 15 | D3DRS_ALPHATESTENABLE | P | MS |
| 16 | D3DRS_LASTPIXEL | P | MS |
| 19 | D3DRS_SRCBLEND | P | MS |
| 20 | D3DRS_DESTBLEND | P | MS |
| 22 | D3DRS_CULLMODE | V | MS |
| 23 | D3DRS_ZFUNC | P | MS |
| 24 | D3DRS_ALPHAREF | P | MS |
| 25 | D3DRS_ALPHAFUNC | P | MS |
| 26 | D3DRS_DITHERENABLE | P | MS |
| 27 | D3DRS_ALPHABLENDENABLE | P | MS |
| 28 | D3DRS_FOGENABLE | - | disputed |
| 29 | D3DRS_SPECULARENABLE | P | disputed |
| 34 | D3DRS_FOGCOLOR | V | MS |
| 35 | D3DRS_FOGTABLEMODE | V | MS |
| 36 | D3DRS_FOGSTART | P, V | MS |
| 37 | D3DRS_FOGEND | P, V | MS |
| 38 | D3DRS_FOGDENSITY | P, V | MS |
| 48 | D3DRS_RANGEFOGENABLE | V | MS |
| 52 | D3DRS_STENCILENABLE | P | MS |
| 53 | D3DRS_STENCILFAIL | P | MS |
| 54 | D3DRS_STENCILZFAIL | P | MS |
| 55 | D3DRS_STENCILPASS | P | MS |
| 56 | D3DRS_STENCILFUNC | P | MS |
| 57 | D3DRS_STENCILREF | P | MS |
| 58 | D3DRS_STENCILMASK | P | MS |
| 59 | D3DRS_STENCILWRITEMASK | P | MS |
| 60 | D3DRS_TEXTUREFACTOR | P | MS |
| 128 | D3DRS_WRAP0 | P | MS |
| 129 | D3DRS_WRAP1 | P | MS |
| 130 | D3DRS_WRAP2 | P | MS |
| 131 | D3DRS_WRAP3 | P | MS |
| 132 | D3DRS_WRAP4 | P | MS |
| 133 | D3DRS_WRAP5 | P | MS |
| 134 | D3DRS_WRAP6 | P | MS |
| 135 | D3DRS_WRAP7 | P | MS |
| 136 | D3DRS_CLIPPING | V | MS |
| 137 | D3DRS_LIGHTING | V | MS |
| 139 | D3DRS_AMBIENT | V | MS |
| 140 | D3DRS_FOGVERTEXMODE | V | MS |
| 141 | D3DRS_COLORVERTEX | V | MS |
| 142 | D3DRS_LOCALVIEWER | P, V | disputed |
| 143 | D3DRS_NORMALIZENORMALS | - | disputed |
| 145 | D3DRS_DIFFUSEMATERIALSOURCE | P, V | disputed |
| 146 | D3DRS_SPECULARMATERIALSOURCE | P, V | disputed |
| 147 | D3DRS_AMBIENTMATERIALSOURCE | P, V | disputed |
| 148 | D3DRS_EMISSIVEMATERIALSOURCE | P, V | disputed |
| 151 | D3DRS_VERTEXBLEND | V | MS |
| 152 | D3DRS_CLIPPLANEENABLE | V | MS |
| 154 | D3DRS_POINTSIZE | V | MS |
| 155 | D3DRS_POINTSIZE_MIN | V | MS |
| 156 | D3DRS_POINTSPRITEENABLE | V | MS |
| 157 | D3DRS_POINTSCALEENABLE | V | MS |
| 158 | D3DRS_POINTSCALE_A | V | MS |
| 159 | D3DRS_POINTSCALE_B | V | MS |
| 160 | D3DRS_POINTSCALE_C | V | MS |
| 161 | D3DRS_MULTISAMPLEANTIALIAS | V | MS |
| 162 | D3DRS_MULTISAMPLEMASK | V | MS |
| 163 | D3DRS_PATCHEDGESTYLE | V | MS |
| 165 | D3DRS_DEBUGMONITORTOKEN | - | MS |
| 166 | D3DRS_POINTSIZE_MAX | V | MS |
| 167 | D3DRS_INDEXEDVERTEXBLENDENABLE | V | MS |
| 168 | D3DRS_COLORWRITEENABLE | P | MS |
| 170 | D3DRS_TWEENFACTOR | V | MS |
| 171 | D3DRS_BLENDOP | P | MS |
| 172 | D3DRS_POSITIONDEGREE | V | MS |
| 173 | D3DRS_NORMALDEGREE | V | MS |
| 174 | D3DRS_SCISSORTESTENABLE | P | MS |
| 175 | D3DRS_SLOPESCALEDEPTHBIAS | P | MS |
| 176 | D3DRS_ANTIALIASEDLINEENABLE | P | MS |
| 178 | D3DRS_MINTESSELLATIONLEVEL | V | MS |
| 179 | D3DRS_MAXTESSELLATIONLEVEL | V | MS |
| 180 | D3DRS_ADAPTIVETESS_X | V | MS |
| 181 | D3DRS_ADAPTIVETESS_Y | V | MS |
| 182 | D3DRS_ADAPTIVETESS_Z | V | MS |
| 183 | D3DRS_ADAPTIVETESS_W | V | MS |
| 184 | D3DRS_ENABLEADAPTIVETESSELLATION | V | MS |
| 185 | D3DRS_TWOSIDEDSTENCILMODE | P | MS |
| 186 | D3DRS_CCW_STENCILFAIL | P | MS |
| 187 | D3DRS_CCW_STENCILZFAIL | P | MS |
| 188 | D3DRS_CCW_STENCILPASS | P | MS |
| 189 | D3DRS_CCW_STENCILFUNC | P | MS |
| 190 | D3DRS_COLORWRITEENABLE1 | P | MS |
| 191 | D3DRS_COLORWRITEENABLE2 | P | MS |
| 192 | D3DRS_COLORWRITEENABLE3 | P | MS |
| 193 | D3DRS_BLENDFACTOR | P | MS |
| 194 | D3DRS_SRGBWRITEENABLE | P | MS |
| 195 | D3DRS_DEPTHBIAS | P | MS |
| 198 | D3DRS_WRAP8 | P | MS |
| 199 | D3DRS_WRAP9 | P | MS |
| 200 | D3DRS_WRAP10 | P | MS |
| 201 | D3DRS_WRAP11 | P | MS |
| 202 | D3DRS_WRAP12 | P | MS |
| 203 | D3DRS_WRAP13 | P | MS |
| 204 | D3DRS_WRAP14 | P | MS |
| 205 | D3DRS_WRAP15 | P | MS |
| 206 | D3DRS_SEPARATEALPHABLENDENABLE | P | MS |
| 207 | D3DRS_SRCBLENDALPHA | P | MS |
| 208 | D3DRS_DESTBLENDALPHA | P | MS |
| 209 | D3DRS_BLENDOPALPHA | P | MS |

### A.3 Disputed memberships

For these states Microsoft's two pages and its D3DSTATEBLOCKTYPE remark (SB-4) disagree, or the state is
on neither page. "Today" is what the current implementation does, as seen through Apply and Get calls. It
is given so that the implementer knows which answer the conformance board passes today; it is not a source.

| State | On the pixel page | On the vertex page | SB-4 | Today | Windows, runs 3 and 4 |
|---|---|---|---|---|---|
| D3DRS_SHADEMODE (9) | yes | no | not named | pixel and vertex | pixel and vertex |
| D3DRS_FOGENABLE (28) | no | no | not named | vertex | vertex |
| D3DRS_SPECULARENABLE (29) | yes | no | not named | vertex | vertex |
| D3DRS_LOCALVIEWER (142) | yes | yes | not named | vertex | vertex |
| D3DRS_NORMALIZENORMALS (143) | no | no | not named | vertex | vertex |
| D3DRS_DIFFUSEMATERIALSOURCE (145) | yes | yes | not named | vertex | vertex |
| D3DRS_SPECULARMATERIALSOURCE (146) | yes | yes | not named | vertex | vertex |
| D3DRS_AMBIENTMATERIALSOURCE (147) | yes | yes | not named | vertex | vertex |
| D3DRS_EMISSIVEMATERIALSOURCE (148) | yes | yes | not named | vertex | vertex |
| D3DTSS_CONSTANT (32) | no | no | not named | pixel | **in no block type**, not even ALL |

SB-D. The implementation uses the membership Windows has, the last column [WIN, runs 3 and 4, WP-2]. For
the nine render states it equals today's. `D3DTSS_CONSTANT` differs from today: the device stores the
value (a Get returns what was set), but no block type contains it, not even `D3DSBT_ALL`. That was
observed on stage 0; stages 1 to 7 are assumed to behave the same until WP-23 confirms them. The change
can move the board's `d3d9:stateblock` result, so the implementing lane reports that result before and
after it. SB-4 supports "vertex only" for `LOCALVIEWER` and the four `*MATERIALSOURCE` states, as Windows
has it. [MS for the conflict; WIN for the resolution]

SB-D2. SB-D concerns the block types of `CreateStateBlock` only. Whether a recorded block (`BeginStateBlock`
... `EndStateBlock`) holds a `SetTextureStageState(stage, D3DTSS_CONSTANT, v)` made during the recording:
Microsoft's pages list `SetTextureStageState` among the recorded calls (SB-9) without naming any stage
state as an exception, and do not decide this one, which Windows keeps out of every block type.
Unconfirmed, value retained [MS for SB-9's general rule, until WP-23 step 8]: it is recorded like every other
texture stage state, so `Apply` sets it and `Capture` updates it. Test SB-T11.

### A.4 Recording, capture and apply

- SB-9. `BeginStateBlock` starts recording. These calls are recorded: `LightEnable`, `SetClipPlane`,
  `SetCurrentTexturePalette`, `SetFVF`, `SetIndices`, `SetLight`, `SetMaterial`, `SetNPatchMode`,
  `SetPixelShader` and its three constant setters, `SetRenderState`, `SetSamplerState`, `SetScissorRect`,
  `SetStreamSource`, `SetStreamSourceFreq`, `SetTexture`, `SetTextureStageState`, `SetTransform`,
  `SetViewport`, `SetVertexDeclaration`, `SetVertexShader` and its three constant setters. `EndStateBlock`
  returns a block that contains exactly the states set in between. A state set several times keeps the last
  value. The order in which a block applies its states is not defined. [MS
  "IDirect3DDevice9::BeginStateBlock", "State Blocks Save and Restore State"]
- SB-10. `IDirect3DStateBlock9::Apply` sets the contained states and no others. `Capture` replaces the
  contained states' values with the device's current values and adds no state. Both return
  D3DERR_INVALIDCALL while the device is recording. [MS "IDirect3DStateBlock9::Apply", "::Capture"]
- SB-11. `Capture` does not capture lights created after the block was made, whether by `SetLight` or
  implicitly by `LightEnable`. [MS "IDirect3DStateBlock9::Capture", Remarks]
- SB-12. `LightEnable` on an index with no light creates a directional light with diffuse (1, 1, 1, 0),
  direction (0, 0, 1) and every other member 0, and sets its enable flag. [MS "IDirect3DDevice9::LightEnable",
  Remarks] In a recording, the light it creates is recorded together with the enable flag (SB-9 and SB-12);
  a later `SetLight` on the same index in the same recording replaces it (last value counts).
- SB-13. While recording, whether a recorded call changes the device's current state (so that Get calls
  return the new value): NEEDS-SOURCE. Today the device does not change while recording.
- SB-14. During a recording, calls that change state as a side effect without being one of SB-9's calls
  (for example `MultiplyTransform`, the viewport reset of `SetRenderTarget`, the stream reset of
  `DrawPrimitiveUP`): whether they change the device and whether they are recorded. NEEDS-SOURCE.
- SB-15. For a block made by `CreateStateBlock`, whether `Capture` updates the streams' offsets.
  NEEDS-SOURCE.
- SB-16. For a block whose captured vertex declaration is NULL, whether `Apply` sets a NULL declaration or
  leaves the device's declaration alone. NEEDS-SOURCE.
- SB-17. `BeginStateBlock` while recording, `EndStateBlock` while not recording, `EndStateBlock` with a
  NULL out pointer: the HRESULTs, and whether recording stops. NEEDS-SOURCE (MS lists D3DERR_INVALIDCALL as
  a possible result of both calls without saying when).
- SB-18. A block holds references: a captured texture, vertex buffer, index buffer, declaration or shader
  stays alive while the block holds it, and `Apply` binds the same object, so a Get after Apply returns that
  pointer with the reference counting of the Get call. [MS "IDirect3DDevice9::GetTexture" and the other Get
  pages: the call increases the object's reference count] Whether the references a block holds show in the
  reference count the application sees (the values `AddRef` and `Release` return) is NEEDS-SOURCE: the
  Microsoft pages do not say. Retained until WP-21 settles it: they do not show, as today; creating,
  capturing, applying or releasing a block leaves every object's application-visible count where it was,
  apart from the counts that `Apply`'s own bindings change (SB-T8 asserts this).
- SB-19. A Set call from SB-9's list that fails while a block is recording (it returns an error, for example
  `SetLight` with a NULL pointer, `SetStreamSourceFreq` with a frequency of 0, or a shader constant range that
  runs past the last register): whether the block records the states the call names is NEEDS-SOURCE; the
  Microsoft pages do not say. Retained until WP-22 settles it: as today, the block records each state the
  call names that the device holds, with the value that state has after the failed call (which is
  unchanged), and a later `Apply` sets that value. States the device does not hold are not recorded, and at
  most as many shader constants are recorded as the largest constant file has.
- SB-7a. **Transforms in blocks, as build A answers** [TODAY, sbprobe; WIN when WP-26 runs]. Acceptance B
  (12 Nov 2026) found that the board's checks `d3d9:stateblock` at stateblock.c:1005 and `d3d8:stateblock`
  at stateblock.c:945 pass on main and fail with the unit, with the messages "Chain stage 2, matrix
  World0" and "... World255" [BOARD]. The unit follows SB-7's "today" sentence, so that sentence is not
  what main does. Until WP-26 runs on Windows, the implementation gives build A's answer for every case of
  `probes/sbtt/sbprobe.c`, with both software and hardware vertex processing. For each of `D3DTS_VIEW`,
  `D3DTS_PROJECTION`, `D3DTS_TEXTURE0`, `D3DTS_TEXTURE7` and `D3DTS_WORLDMATRIX(0)`, `(1)` and `(255)`, the
  cases are:
  - s1: membership of a `CreateStateBlock` block of each type: set A, create, set B, `Apply`, `Get`;
  - s2: `Capture` on that block: set C, `Capture`, set B, `Apply`, `Get`;
  - r0, r1, r2: a recorded `SetTransform`: the `Get` during and after the recording, `Apply`, and
    `Capture` then `Apply`;
  - r3: a recorded block that holds only a render state leaves the transform alone on `Apply`, also after
    `Capture`;
  - r4: two recordings in a row: the first holds only a render state and the second the transform, and
    each block applies only its own;
  - m1: `MultiplyTransform` during a recording (SB-14): the `Get` after it, after `EndStateBlock`, and
    after `Apply`;
  - w0: `D3DTS_WORLD` and `D3DTS_WORLDMATRIX(0)` are one state.
  Build A's answers (sbprobe 2 on ref1 r47, 12 Nov 2026, run by the Mac operator). They are the same
  with software and hardware vertex processing and in 64-bit and WoW64 processes, and the same for each of
  the seven transforms. A is the value before the block, B the value set after it, and C the value
  captured:

  | Case | Answer |
  |---|---|
  | s1 ALL / PIXEL / VERTEX | A / B / B: only an ALL block holds a transform |
  | s2 ALL / PIXEL / VERTEX | C / B / B |
  | r0, during the recording and after `EndStateBlock` | the value from before the recording: the device does not change (SB-13) |
  | r1, r2 | A, then C: a recorded `SetTransform` is held, and `Capture` updates it |
  | r3 | B: not held |
  | r4 | B after the first block, A after the second |
  | m1 | `MultiplyTransform` changes the device at once (also seen after `EndStateBlock`) and is not recorded: after the transform is reset, `Apply` leaves it reset (SB-14) |
  | w0 | one state |

  `SetTransform(D3DTS_WORLDMATRIX(255))` returns D3D_OK, although the device reports
  `MaxVertexBlendMatrixIndex` 0.

  **The rule.** A `D3DSBT_ALL` block holds every transform of SB-7, including all 256 world matrices.
  `D3DSBT_PIXELSTATE` and `D3DSBT_VERTEXSTATE` blocks hold no transform, which matches Microsoft's two
  pages: neither names one (SB-2, SB-3). A recorded block holds the transforms set by `SetTransform`
  during the recording, and only those. Direct3D 8 blocks (`IDirect3DDevice8::CreateStateBlock`,
  `BeginStateBlock`) follow the same rule. They were not probed separately; the board's `d3d8:stateblock`
  check is their test.

  The unit (build B) differs only in s1 and s2 for VERTEX blocks and the world matrices: it puts the 256
  world matrices into VERTEXSTATE blocks. That is the change the unit must make. [TODAY; MS for SB-2,
  SB-3, SB-5, SB-9 and SB-10]

### A.5 Tests

Existing tests: the null-pointer tests in `crates/vmmate-d3d/src/d3d9/null_out_tests.rs` that create
`D3DSBT_ALL` blocks, and the conformance board's `d3d9:stateblock` and `d3d9:device` results (pass or fail
by name). New tests:

| # | Steps | Expected |
|---|---|---|
| SB-T1 | for each render state of A.2 whose status is MS: set value X, create a PIXEL and a VERTEX block, set Y, apply each block in turn and Get | X after applying a block whose column has the state, Y after the other |
| SB-T2 | the same for every texture stage state and sampler state of SB-2 and SB-3, on stages 0 and 7 and samplers 0, 15 and 257 | as SB-T1, except `DMAPOFFSET`: on samplers 0 and 15 only an ALL block restores it, on sampler 257 a VERTEX block as well (SB-3a) |
| SB-T3 | Begin; SetRenderState(ZENABLE, TRUE); End; SetRenderState(ZENABLE, FALSE); Capture; SetRenderState(ZENABLE, TRUE); Apply; Get | FALSE (MS Capture example) |
| SB-T4 | create a VERTEX block; SetLight(5, L); Capture; Apply | light 5 is still L and its enable flag is unchanged (SB-11) |
| SB-T5 | Begin; LightEnable(3, TRUE) with no light 3; End; on a fresh device Apply | light 3 is SB-12's default light, enabled |
| SB-T6 | Begin; Capture on another block; Apply on another block; End | INVALIDCALL, INVALIDCALL; End succeeds |
| SB-T7 | Begin; SetRenderState(CULLMODE, NONE), then (CULLMODE, CW); End; set CCW; Apply | CW |
| SB-T8 | an ALL block over a device with textures, streams, indices, viewport, scissor, matrices, clip planes, material and palette set; change all; Apply | each restored; each object's reference count back to its earlier value once the block is released |
| SB-T9 | each A.3 row, `D3DTSS_CONSTANT` on stages 0 and 7, and `D3DRS_DEBUGMONITORTOKEN`: set X, create an ALL, a PIXEL and a VERTEX block, set Y, apply each and Get | X exactly for the block types of A.3's Windows column; Y after every block for `D3DTSS_CONSTANT` and `D3DRS_DEBUGMONITORTOKEN`; the test cites "WIN, runs 3 and 4" |
| SB-T11 | Begin; `SetTextureStageState(0, D3DTSS_CONSTANT, X)` and the same on stage 7; End; set Y on both; Apply; Get; then set Z, Capture, set Y, Apply, Get | X on both, then Z on both (SB-D2, citing the retained value) |
| SB-T12 | every case of SB-7a, with software and hardware vertex processing | the answer of SB-7a's table for build A, and the board's `d3d9:stateblock` and `d3d8:stateblock` checks at stateblock.c:1005 and :945 pass as on main |
| SB-T10 | light 1 and constant 250 set first; while recording: `SetLight(1, NULL)`, `SetVertexShaderConstantF(250, v, 10)` (both fail); end; set light 1 and constant 250 to new values; Apply | as SB-19's retained value: light 1 and constant 250 are put back to their values from the recording, and constants above 255 are not touched |

## B. Fullscreen device-window style

- FS-1. When a swap chain becomes fullscreen (`Windowed = FALSE` at `CreateDevice` or `Reset`), Direct3D 9
  makes the device window cover the screen. For fullscreen the focus window must be a top-level window. [MS
  "IDirect3D9::CreateDevice", hFocusWindow] The rest of this section comes from Windows runs (FS-2, FS-4) or is
  unconfirmed, value retained (FS-3, FS-5).
- FS-2. The device window's style and extended style [WIN, runs 3 and 4, WP-1; observed values in FS-4].
  Two masks: `FS_STYLE` = `WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MINIMIZEBOX |
  WS_MAXIMIZEBOX` (0x80CF0000) and `FS_EXSTYLE` = `WS_EX_TOOLWINDOW | WS_EX_WINDOWEDGE | WS_EX_CLIENTEDGE`
  (0x00000380).
  - FS-2a. Going fullscreen (`CreateDevice`, `CreateDeviceEx`, `Reset` or `ResetEx` with `Windowed` = FALSE)
    from windowed or at creation (FS-2e for an entry from fullscreen): the device records `cleared = style &
    FS_STYLE` and `cleared_ex = exstyle & FS_EXSTYLE`, replacing what an earlier entry recorded. It sets the
    style to `style & ~FS_STYLE` and the extended style to `exstyle & ~FS_EXSTYLE`, and places the window over
    the screen (FS-1, FS-5). It adds no style bit: it does not set `WS_POPUP`, and it clears `WS_POPUP` when
    the window had it.
  - FS-2b. Going windowed (`Reset` or `ResetEx` with `Windowed` = TRUE), or the device's release while it is
    fullscreen: the style becomes the window's current style `| cleared`, and the extended style the current extended
    style `| cleared_ex`. Every other change the application made while fullscreen stays. The window's position and
    size are not restored: it keeps the fullscreen rectangle. At the release of a fullscreen device, a window that is
    minimized (a focus loss minimized it while fullscreen) stays minimized where it is (`IsIconic` TRUE, rectangle
    -32000,-32000,-31840,-31972), so the release neither restores nor moves it; a window that is not minimized keeps
    the fullscreen rectangle (0,0,800,600 in an 800x600 mode), while the display mode goes back to the desktop's
    (1024x768). Both hold for `Direct3DCreate9` and `Direct3DCreate9Ex` devices alike (FS-2d). [WIN: run 13, nprobe
    step C8, the `released` lines of arr=9/same/0, 9ex/same/0, 9/split/0 and 9ex/split/0 (the device had `Windowed` =
    FALSE at its last `Release`) in WIN-nprobe-r13-x64-i686, -x64-x86_64, -arm64-i686 and -arm64-x86_64.txt;
    on the Arm64 runner, where the window never became the foreground window
    (FS-3), the split device window was minimized too and stayed so; the line records no style or z-order, so FS-2b's
    style answer and FS-3 are unchanged] The release of a windowed device changes nothing.
  - FS-2c. With `D3DCREATE_NOWINDOWCHANGES`, going fullscreen, going windowed and the release change none
    of the style, the extended style, the window rectangle and the z-order.
  - FS-2d. Devices of `Direct3DCreate9` and of `Direct3DCreate9Ex` behave the same in FS-2a to FS-2c.
  - FS-2e. An entry while the device is already fullscreen on the same window (`Reset` or `ResetEx` with
    `Windowed` = FALSE from fullscreen: the usual Reset after a lost device, or a change of resolution) keeps
    the earlier record. The `FS_STYLE` and `FS_EXSTYLE` bits the window has now (set by the application
    while fullscreen) are added to `cleared` and `cleared_ex` and cleared from the window, and the window is
    placed over the screen for the new back buffer (FS-1, FS-5). FS-2b then puts back the union. A fullscreen
    entry on another window records that window afresh. Unconfirmed, value retained [OWN until WP-23 step
    7]: runs 3 and 4 entered fullscreen only from windowed (FS-4 steps 1, 3, 6 and 8), and FS-2a's "replacing
    what an earlier entry recorded", read for this case, would record no cleared bits, because the first
    entry already cleared them, so the window would never get its frame back. Test FS-T4.
- FS-3. Z-order: unconfirmed, value retained.
  - On the x64 runner, where the window was the foreground window, going fullscreen made it topmost
    (`WS_EX_TOPMOST`). It stayed topmost after going windowed and after the release, for both kinds of
    device.
  - On the Arm64 runner the window never became the foreground window and was never made topmost.
  - The foreground state and the Windows build are confounded; WP-23 separates them.

  Retained, as today: going fullscreen without `D3DCREATE_NOWINDOWCHANGES` makes the window topmost.
  Going windowed, or the release, leaves it topmost for a `Direct3DCreate9` device; for a
  `Direct3DCreate9Ex` device it puts back the topmost state and the visibility the window had before it
  went fullscreen.
- FS-3a. Activation: going fullscreen, going windowed and the release do not activate the device window.
  Unconfirmed, value retained [OWN until WP-23 step 2, which records the foreground window after every
  step]. (Added 12 Nov 2026: the rule was missing from FS-2 and FS-3.) NF-2 of
  d3d9-tables-n.md answers the other way when the focus window is the device window (going fullscreen
  makes it the foreground window); WP-23 step 2 and NF-2's probe settle both, and the one the record contradicts
  changes.
- FS-4. Observed values (x64, run 3; both kinds of device). W1 was made with `WS_OVERLAPPEDWINDOW |
  WS_VISIBLE`, W2 with `WS_POPUP | WS_CAPTION | WS_THICKFRAME | WS_VISIBLE`, both with `WS_EX_WINDOWEDGE |
  WS_EX_CLIENTEDGE | WS_EX_APPWINDOW`; Windows adds `WS_CLIPSIBLINGS`. The Arm64 values are the same apart
  from the `WS_EX_TOPMOST` bit 0x00000008 (FS-3); run 4 and the 32-bit builds give the same lines. Style /
  extended style after each step:

  | Step | W1 | W2 |
  |---|---|---|
  | before step 1 | 14CF0000 / 00040300 | 94C40000 / 00040300 |
  | 1. `CreateDevice`, fullscreen | 14000000 / 00040008 | 14000000 / 00040008 |
  | 2. `Reset` to windowed | 14CF0000 / 00040308 | 94C40000 / 00040308 |
  | 3. `Reset` to fullscreen | 14000000 / 00040008 | 14000000 / 00040008 |
  | 4. the application sets style 0x94080000 and extended style 0x00000080 (`SetWindowLongW`) | 94080000 / 00000088 | 94080000 / 00000088 |
  | 5. `Reset` to windowed | 94CF0000 / 00000388 | 94CC0000 / 00000388 |
  | 6. `Reset` to fullscreen | 14000000 / 00000008 | 14000000 / 00000008 |
  | 7. `Release` (fullscreen) | 94CF0000 / 00000388 | 94CC0000 / 00000388 |
  | 8. a new device, fullscreen | 14000000 / 00000008 | 14000000 / 00000008 |
  | 9. `Reset` to windowed | 94CF0000 / 00000388 | 94CC0000 / 00000388 |
  | 10. `Release` (windowed) | 94CF0000 / 00000388 | 94CC0000 / 00000388 |

  The window rectangle was (100, 80)-(500, 380) before step 1 and (0, 0)-(1024, 768) from step 1 on. With
  `D3DCREATE_NOWINDOWCHANGES` no step changes the style, the extended style or the rectangle (from step 4
  on they stay as the application set them).
- FS-5. Also unconfirmed, value retained, until WP-23:
  1. Style and extended style bits the probe windows did not have (for example `WS_CLIPCHILDREN`,
     `WS_HSCROLL`, `WS_EX_DLGMODALFRAME`, `WS_EX_LAYERED`): kept, as FS-2a's masks say. [OWN until then]
  2. Whether going fullscreen shows a hidden window: today it does, unless `D3DCREATE_NOWINDOWCHANGES`.
  3. The fullscreen rectangle: observed only with a 1024 x 768 back buffer on a 1024 x 768 primary display.
     Today: (0, 0) and the back buffer's width and height.
- FS-T. Existing test: `d3d9_fullscreen_device_mode_and_focus_window` (display mode and focus loss, which
  this item keeps; ignored on the base until the window part is rewritten). Main's style test was
  deleted with the redaction; FS-4 gives the expected values instead. New tests, on the style
  words alone, citing "WIN, runs 3 and 4": FS-T1, W1's and W2's sequences of FS-4 step by step; FS-T2,
  the same sequences with `D3DCREATE_NOWINDOWCHANGES`, where every word stays; FS-T3, a style the
  application set while fullscreen survives going windowed with the cleared bits added (steps 4 and 5),
  and the next entry records the new cleared bits (steps 6 and 7); FS-T4 (FS-2e, citing the retained value):
  W1 fullscreen, `Reset` to fullscreen (same size, then another back buffer size), then `Reset` to windowed
  gives W1's style and extended style of FS-4 step 2; the same with `SetWindowLongW(GWL_STYLE, style |
  WS_CAPTION)` between the two fullscreen entries ends with the caption bits present as well.
- FS-N. Decided (11 Nov 2026): this item waited for WP-1. WP-1 ran (runs 3 and 4), so FS-2 is now
  written from it, and `fullscreen_style`, `fullscreen_exstyle` and the restore on leaving fullscreen can
  be rewritten from FS-2, FS-3 and FS-5. Today's code differs from FS-2: it sets `WS_POPUP` and
  `WS_SYSMENU` instead of clearing them, keeps `WS_EX_TOOLWINDOW`, records the style once per device,
  restores it only when the application did not change it while fullscreen, and still moves and sizes the
  window under `D3DCREATE_NOWINDOWCHANGES`. The board's `d3d9:device` and `d3d9:d3d9ex` results can
  therefore move, so the implementing lane reports them before and after. The base now holds them as stubs
  (redacted 11 Nov 2026), so the Direct3D lane writes them from
  FS-2 to FS-5; the crate stays own-pending until that rewrite is reviewed. The probe is WP-1 of
  [windows-probes.md](windows-probes.md).

## C. Fixed-function texture-coordinate transform

The observable behaviour is the texture coordinate that reaches the rasterizer for a given input
coordinate, texture transform matrix (`D3DTS_TEXTURE0` to `7`) and `D3DTSS_TEXTURETRANSFORMFLAGS` value.
How the implementation computes it (a matrix prepared on the CPU, shader code, anything else) is its own
design.

- TT-1. `D3DTTFF_DISABLE` (0): the coordinate is passed to the rasterizer unchanged. [MS
  "D3DTEXTURETRANSFORMFLAGS enumeration"]
- TT-2. `D3DTTFF_COUNTn` (n = 1 to 4): the coordinate is multiplied by the stage's 4x4 matrix as a row vector
  (Direct3D's convention: MS "Transforms (Direct3D 9)"), and the first n elements of the result are passed to
  the rasterizer. [MS "Texture Coordinate Transformations (Direct3D 9)"]
- TT-3. `D3DTTFF_PROJECTED` (256) with `COUNTn`: the rasterizer divides the elements passed in by the last of
  them, the n-th; with `COUNT3`, the first two are divided by the third. It is honoured by the fixed-function
  pixel pipeline and by ps_1_1 to ps_1_3. [MS "D3DTEXTURETRANSFORMFLAGS enumeration", "Texture Coordinate
  Formats"]
- TT-4. The transform applies to untransformed vertices only; pre-transformed (`D3DFVF_XYZRHW`) vertices are
  not modified. [MS "Texture Coordinate Transformations (Direct3D 9)", Note]
- TT-5. Generated coordinates (`D3DTSS_TCI_CAMERASPACENORMAL`, `CAMERASPACEPOSITION`,
  `CAMERASPACEREFLECTIONVECTOR`, `SPHEREMAP`) have three elements before the transform. [MS "D3DTSS_TCI",
  "Auto-generated texture coordinates (Direct3D 9)"]
- TT-6. The values used for the elements a vertex does not supply, in the multiplication: NEEDS-SOURCE.
  The Direct3D lane's choice (from public documentation, 11 Nov 2026): a coordinate with c < 4 elements is
  multiplied as (e1, ..., ec, 1, 0, ...), a 1 right after the last supplied element and 0 after it.
- TT-7. The values the rasterizer and pixel shader see for elements past n: NEEDS-SOURCE. The lane's
  choice: elements past the count n are 0; with `D3DTTFF_PROJECTED`, w carries the n-th element and the
  pixel stage divides by it.
- TT-8. `D3DTTFF_PROJECTED` without a count (alone, or with a count of 0 or above 4), and counts above 4:
  NEEDS-SOURCE. The lane's choice: a count of 0 with `PROJECTED`, or a count above 4, uses the identity, and
  the pixel stage still divides by w.
- TT-9. The probe for TT-6 to TT-8 (route 1: WP-11 of [windows-probes.md](windows-probes.md), or route 2 with the board's `d3d9:visual` and `d3d8:visual`
  texture-transform results): draw a full-screen quad whose one texture coordinate set has 1, 2, 3 or 4
  elements, sampling a texture whose texels encode their own coordinates, for every flags value 0 to 5 and
  256 to 260 and for an identity, a translation and a projective matrix; read back the centre pixel.
- TT-T. No crate test exercises the transform directly today; the board's visual tests do. New crate
  tests: for flags values of TT-1 to TT-3 and the matrices identity, scale (2, 3, 4, 5), translation
  (0.25, 0.5, 0.75) and one with a non-trivial fourth column, the coordinate the generated fixed-function
  pipeline outputs (through the crate's own shader model or a CPU model of the generated shader) equals the
  MS rule, with TT-3's division done in the pixel stage.

### C.2 Programmable stages and `D3DTTFF_PROJECTED` (added 12 Nov 2026)

Section C above covers fixed-function vertex processing. These rules cover the combinations with a vertex
shader and with pixel shaders. Acceptance B (12 Nov 2026) found that the board's check `d3d9:visual` at
visual.c:28870 fails with the unit: 144 times on x86_64, where main has 0, and 156 times on i386, where main
has 12. Its messages name an attribute count, a vertex-shader mode, a pixel-shader mode and flags
`0x1xx`, that is, `D3DTTFF_PROJECTED` with a count [BOARD].

- TT-10. With a programmable vertex shader no texture matrix is applied: each texture coordinate register
  the shader writes reaches the rasterizer as written. The count part of `D3DTSS_TEXTURETRANSFORMFLAGS`
  (`COUNT1` to `COUNT4`) "is used by fixed function vertex processing; it should be set to 0 when using a
  programmable vertex shader". [MS "D3DTEXTURETRANSFORMFLAGS enumeration", "Texture Coordinate
  Transformations (Direct3D 9)"]
- TT-11. Where the division of `D3DTTFF_PROJECTED` happens, whatever the vertex processing (fixed
  function or a vertex shader). [MS "D3DTEXTURETRANSFORMFLAGS enumeration"; MS "texld - ps_1_4"; MS
  "texldp - ps"]
  - The flag is honoured by the fixed-function pixel pipeline and by ps_1_1 to ps_1_3.
  - ps_1_4 always ignores it; that version projects with the `_dz` and `_dw` modifiers of `texld` and
    `texcrd`.
  - Microsoft's page names no later version. From ps_2_0 on, a shader projects with `texldp`, which
    divides by the coordinate's fourth element, and plain `texld` does not divide, whatever the flag says.
- TT-12. When the division is honoured, the divisor is the element that TT-3 names for fixed-function
  vertex processing with `COUNT1` to `COUNT4`. For the other cases Microsoft gives no answer: a vertex
  shader with `PROJECTED` and any count; `PROJECTED` alone (count 0) with fixed-function vertex
  processing; and coordinates with fewer elements than the count. There the implementation gives build A's
  answer for every case of parts 1 and 2 of `probes/sbtt/ttprobe.c` [TODAY; WIN when WP-27 runs]. The probe
  draws a quad for every combination of:
  - the coordinate's element count n, 1 to 4, from the vertex declaration's `FLOAT1` to `FLOAT4`;
  - the vertex mode: fixed function, vs_1_1, vs_2_0 or vs_3_0, each shader passing the coordinate through;
  - the pixel mode: fixed function, ps_1_1, ps_1_3, ps_1_4, ps_2_0 or ps_3_0 sampling a texture that
    encodes its coordinates, plus ps_2_0 and ps_3_0 writing the interpolated coordinate itself;
  - the flags: 0 to 4 and 0x100 to 0x104.
  It reads the centre pixel back. ttprobe 2 adds fixed-function vertex processing with two non-identity
  texture matrices, T (the identity with row 4 = 0.1, 0.2, 0.3, 1.4) and S (diagonal 2, 3, 4, 5). The input
  coordinate is the first n of (0.5, 0.25, 2, 4).

  Build A's answers (ttprobe 2 on ref1 r47, 12 Nov 2026, run by the Mac operator) are the same in
  64-bit and WoW64 processes. They give these rules, with c the count part of the flags (`flags & 0xFF`)
  and P = `D3DTTFF_PROJECTED`:

  - TT-12a. **Fixed-function vertex processing, c = 2, 3 or 4.** The coordinate is extended to four
    elements as TT-6 says (a 1 right after the last element the vertex supplies, 0 after it), multiplied
    by the stage's matrix as a row vector, and elements 1 to c of the result reach the rasterizer. The
    elements past c are 0. With P, the fourth element is replaced by element c of the result (TT-7). The
    unit already does this.
  - TT-12b. **Fixed-function vertex processing, c = 0 or 1, with or without P.** `COUNT1` behaves as a
    count of 0: the texture matrix is **not** applied. The coordinate reaches the rasterizer as the vertex
    supplies it, and every element past the n it supplies is 0, the fourth included. With P, the fourth
    element is replaced by element n, the last one the vertex supplies. Examples, with n = 2 and any
    matrix: flags 0 and 1 give (0.5, 0.25, 0, 0), and flags 0x100 and 0x101 give (0.5, 0.25, 0, 0.25). With
    n = 4, every one of these flags gives (0.5, 0.25, 2, 4). This replaces TT-8 for counts 0 and 1, and it
    makes TT-1 precise: "unchanged" means unsupplied elements are 0, not (0, 0, 1).
  - TT-12c. **The pixel stage.** When P is set, the fixed-function pixel pipeline and ps_1_1 to ps_1_3
    sample at (x / w, y / w), whatever the count, with w the fourth element that reaches the rasterizer;
    ps_1_4, ps_2_0 and ps_3_0 do not divide (TT-11). The division is a floating-point division, and the
    result is addressed like any other coordinate: with w = 0 and clamp addressing, the texel at the far
    edge is sampled.
  - TT-12d. **A vertex shader (vs_1_1, vs_2_0 or vs_3_0).** No matrix is applied and nothing is cut
    (TT-10). The fourth element is the one the shader writes; a pass-through of a shorter input gives 1
    there (TT-13). With P, the pixel stage of TT-12c divides by it whatever the count. The unit already
    does this.
  - TT-12e. Counts above 4, and P with a count above 4: not probed. TT-8's choice stays (unconfirmed,
    value retained).
  - TT-12f. **A coordinate set the vertex does not supply** (added 12 Nov 2026). When the stage's
    `D3DTSS_TEXCOORDINDEX` names a coordinate set that the vertex declaration or FVF does not contain (no
    TEXCOORD element at all, or only set 0 while the stage reads set 1), every element of the coordinate is
    0: (0, 0, 0, 0) reaches the rasterizer for every count and flag, P included, with the identity and with
    matrix T (a zero vector, multiplied or not, stays 0). [TODAY: ttprobe 3, part 3, lines `src=none` and
    `src=set1`; WIN when WP-27 runs] With P, TT-12c's division is 0 / 0 there; the fixed-function pixel
    stage of build A gives the colour of coordinate (0, 0). The implementation does not divide for such a
    set and samples at (0, 0), so no NaN reaches the sampler. [TODAY for the result; OWN for not dividing]
    The probe clears to 0, the colour of texel (0, 0), so its record cannot tell that texel from an
    undrawn pixel; every draw returned `D3D_OK` and the `src=campos` draws with the same setup did draw.
  - TT-12g. **Generated coordinates** (added 12 Nov 2026). A coordinate that TT-5 generates
    (`D3DTSS_TCI_CAMERASPACENORMAL`, `CAMERASPACEPOSITION`, `CAMERASPACEREFLECTIONVECTOR`, `SPHEREMAP`) is
    handled as a supplied coordinate of n = 3 elements (g1, g2, g3): with c = 0 or 1, TT-12b gives
    (g1, g2, g3, 0), and with P the fourth element is g3; with c = 2 to 4, TT-12a extends it to
    (g1, g2, g3, 1) and multiplies by the matrix. [TODAY: ttprobe 3, part 3, lines `src=campos`, camera-space
    position (0, 0, 0.5) at the probed pixel; WIN when WP-27 runs] Examples with matrix T: flags 0x100 give
    (0, 0, 0.5, 0.5), 0x003 give (0.1, 0.2, 0.8, 0) and 0x103 (0.1, 0.2, 0.8, 0.8). With P and g3 = 0 the
    divisor is 0 as in TT-12c; where an element and the divisor are both 0, the pixel stage takes 0 for that
    element of the quotient, as TT-12f's record shows for (0, 0, 0, 0), so no NaN reaches the sampler. [OWN
    for the 0 / 0 case, which the probe does not reach with a generated coordinate]

  The unit (build B) differs from build A in 114 of the 1,441 cases, all with fixed-function vertex
  processing, and every one comes from TT-12b:
  - with flags 0 (DISABLE) and n < 4, B writes 1 into the fourth element;
  - with `COUNT1`, B applies the matrix and keeps one element;
  - with P and a count of 0 or 1, B uses w = 1, not element n.
  Those are the changes the unit must make. [TODAY; MS for TT-10, TT-11 and TT-13]

  The records are `probes/sbtt/records/A-sbprobe.txt`, `A-ttprobe2.txt` and `A-ttprobe3-part3.txt` (build
  A, 64-bit, the same as WoW64; ttprobe 3's parts 1 and 2 are identical to ttprobe 2's record).
- TT-13. A vertex input with fewer than four elements is expanded before a vertex shader reads it:
  `FLOAT1` to (x, 0, 0, 1), `FLOAT2` to (x, y, 0, 1), `FLOAT3` to (x, y, z, 1). [MS "D3DDECLTYPE
  enumeration"]
- TT-T2. A crate test covers each fixed-function case of the record (TT-12a and TT-12b, both matrices and
  the identity; flags 0 to 4 and 0x100 to 0x104; n = 1 to 4). Through the crate's shader model or the
  generated shaders' CPU model, the coordinate that reaches the pixel stage equals the record's `raw`
  line, and TT-12c's division gives its `texel` line. The board's `d3d9:visual` check at visual.c:28870
  fails no more often than on main (0 on x86_64, 12 on i386).
  Texel boundaries (added 12 Nov 2026). Most of the record's coordinates are exact binary fractions, so
  the arithmetic is exact and a coordinate that lands on a texel boundary (128.0, 64.0, 32.0) must give
  the record's texel exactly; a half-texel error shows there. Matrix T's 0.1, 0.2, 0.3 and 1.4 are not
  binary fractions: where the exact decimal value of a coordinate times the texture size (256) is an
  integer k, the float result lies on either side of k by rounding alone, and Microsoft does not specify
  the transform's precision or order of operations. For such a coordinate the test accepts texel k - 1
  or k; in a test, a model value within 1e-3 of an integer counts as such a coordinate only for matrix T.
  In today's record that is three coordinates: `m=T n=4 ff ff flags=0x103`, u = 72 and v = 84 (accept 71
  or 72 and 83 or 84; build A gave 72 and 84), and `m=T n=4 ff ff flags=0x104`, v = 48 (accept 47 or 48;
  build A gave 47). The `raw` lines of these cases still match to their four decimals, so the projection
  itself stays tested; no re-measurement or other matrix is needed. [OWN test tolerance; MS silent]
- TT-T3. Every `src=` line of `A-ttprobe3-part3.txt` (TT-12f and TT-12g; flags 0 to 4 and 0x100 to 0x104;
  the identity and matrix T; raw and fixed-function pixel modes): the coordinate that reaches the pixel stage
  equals the `raw` line and the sampled texel the `texel` line, with TT-T2's tolerance for matrix T (it
  applies to `m=T src=campos ff ff` flags 0x102, u on 128, and 0x103, u on 32 and v on 64). No NaN
  reaches the sampler.

## D. Direct3D 8 vertex declaration registers

- D8-1. A `D3DVSD_REG(reg, type)` token binds input register `reg` to a Direct3D 9 usage and usage index as
  below. [MS "Map between D3D9 and D3D8 declarations"; register numbers from Microsoft's DirectX 8.1 SDK
  header `d3d8types.h` (sha256 `6c03f80228539ad1a78390186ae9ebeae40d5c02559a39b58ed8ec4738a7b957`, mirrored
  at github.com/apitrace/dxsdk); usage values from MS "D3DDECLUSAGE enumeration". Do not take D3D8 headers
  from MinGW-w64 or Wine: some are derived from Wine's.]

| Register (D3D8 name) | D3D9 usage | Usage index |
|---|---|---|
| 0 (D3DVSDE_POSITION) | D3DDECLUSAGE_POSITION (0) | 0 |
| 1 (D3DVSDE_BLENDWEIGHT) | D3DDECLUSAGE_BLENDWEIGHT (1) | 0 |
| 2 (D3DVSDE_BLENDINDICES) | D3DDECLUSAGE_BLENDINDICES (2) | 0 |
| 3 (D3DVSDE_NORMAL) | D3DDECLUSAGE_NORMAL (3) | 0 |
| 4 (D3DVSDE_PSIZE) | D3DDECLUSAGE_PSIZE (4) | 0 |
| 5 (D3DVSDE_DIFFUSE) | D3DDECLUSAGE_COLOR (10) | 0 |
| 6 (D3DVSDE_SPECULAR) | D3DDECLUSAGE_COLOR (10) | 1 |
| 7-14 (D3DVSDE_TEXCOORD0-7) | D3DDECLUSAGE_TEXCOORD (5) | register - 7 |
| 15 (D3DVSDE_POSITION2) | D3DDECLUSAGE_POSITION (0) | 1 |
| 16 (D3DVSDE_NORMAL2) | D3DDECLUSAGE_NORMAL (3) | 1 |

- D8-2. A register above 16: the HRESULT of `CreateVertexShader`. NEEDS-SOURCE (today the declaration is
  refused with D3DERR_INVALIDCALL).
- D8-3. A Direct3D 8 declaration that binds one register twice (two `D3DVSD_REG` tokens with the same register, on
  one stream or on two) maps through D8-1 to a repeated (usage, usage index) pair. Direct3D 8's `CreateVertexShader`
  refuses it with `D3DERR_INVALIDCALL` and makes no shader: register 0 twice on stream 0, and register 5 on streams 0
  and 1, are refused, while the same declaration without the repeat is accepted and draws. [WIN: WP-20 step 10,
  d8lifeprobe run 19 (43355707536; WIN-d8lifeprobe-r19-x64-i686 and -arm64-i686, the same lines on both runners);
  this changes the answer retained before, `D3D_OK` with both elements kept in token order] FV-5 is
  `CreateVertexDeclaration`'s answer to a Direct3D 9 application and is not applied to the Direct3D 8 face's
  converted elements: the face refuses only what this section and section T refuse (D8-2's register above 16, and
  this rule's repeated register). FV-5's other new refusals cannot arise from a conversion (D8-1's usage indices are
  at most 7 and its usages are below `SAMPLE`). This rule is shared by sections Q and T. [32-bit only, as a 64-bit
  process gets no `IDirect3D8` (CP-5)]
- D8-T. Existing test: `declarations_become_d3d9_elements` in `crates/vmmate-d3d9/src/d3d8.rs` (its register cases
  follow D8-1). New: one case per row of D8-1, and registers 17 and 31; for D8-3, register 0 twice on stream 0 and
  register 5 on streams 0 and 1, each refused by `CreateVertexShader` with `D3DERR_INVALIDCALL` and no shader made,
  and the same declaration without the repeat accepted.

- D8-S. What the Direct3D 8 split leaves in vmmate-d3d9 (added 12 Nov 2026). The split (lane D8L,
  docs/designs/d3d8-lgpl-dll.md; not yet on main) moves the rest of
  `crates/vmmate-d3d9/src/d3d8.rs` (presentation parameters, declaration and shader conversion, the D3D8
  formats and caps) unchanged into the LGPL crate vmmate-d3d8 (`src/rules.rs`), and
  `crates/vmmate-d3d/src/d3d9/d3d8.rs` (the COM wrappers, their lifetimes and `LockRect` answers) into its
  `src/com.rs`. Those parts leave this crate and need no specification here. Two items stay, and both are
  specified already: `register_usage` in `src/d3d8_regs.rs` (D8-1, D8-2)
  and `ZBIAS_UNIT` in `src/tss8.rs` (ZB-2, NEEDS-SOURCE, WP-25). The D3D8 face reaches
  this crate only through vmmate-d3d's own `vmmate_d3d8_host` table. This holds for the shipped DLL only
  once the split's switch is flipped: while vmmate-d3d's `d3d8-face` feature is on, vmmate-d3d8 is linked
  into vmmate_d3d.dll, which is D8L's matter, not this specification's.

## E. Multisampling

### E.1 `IDirect3D9::CheckDeviceMultiSampleType`

- MS-1. A `MultiSampleType` above `D3DMULTISAMPLE_16_SAMPLES` (16) gives D3DERR_INVALIDCALL. [MS
  "IDirect3D9::CheckDeviceMultiSampleType": "D3DERR_INVALIDCALL is returned if the Adapter or MultiSampleType
  parameters are invalid"; "D3DMULTISAMPLE_TYPE enumeration"]
- MS-2. A technique the device does not support gives D3DERR_NOTAVAILABLE. [MS, same page]
- MS-3. The supported sample counts are 2 and 4, on every Apple GPU: Metal guarantees 4, and 2 was measured
  on M1 and M2; the D3D11 face answers the same set. A count type (2 to 16) is supported
  when its count is in that set and the format multisamples (MS-5). [OWN]
- MS-4. `pQualityLevels` is the number of quality levels; valid qualities are 0 to levels - 1. A supported
  count type has 1 level. `D3DMULTISAMPLE_NONMASKABLE` (1) has as many levels as there are supported counts
  (2), and quality q selects the (q+1)-th supported count in ascending order, so a higher quality never has
  fewer samples. Microsoft leaves the meaning of quality levels to the device. [MS
  "CheckDeviceMultiSampleType" (pQualityLevels), "D3DPRESENT_PARAMETERS" (MultiSampleQuality); OWN for the
  choice]
- MS-5. Formats that multisample: the colour render-target formats, the display formats, the depth formats
  and the attachment-less `NULL` FOURCC format that the executor can render to or depth-test, except the
  lockable depth formats (`D16_LOCKABLE`, `D32F_LOCKABLE`), compressed formats, formats the device keeps on
  the CPU only, depth textures that shaders read (`INTZ`, `DF16`, `DF24`, the `RESZ` FOURCC) and the 32-bit
  float colour formats (`R32F`, `G32R32F`, `A32B32G32R32F`), which Apple7 and Apple8 GPUs (M1, M2) can render
  multisampled but cannot resolve. [OWN, from the executor's capabilities; DXVK's zlib-licensed D3D9 adapter
  is prior art for leaving out lockable depth, INTZ and DXT]
- MS-6. `D3DMULTISAMPLE_NONE` with a known format gives D3D_OK with 1 level. With `D3DFMT_UNKNOWN` (0), or a
  value that is no format at all: NEEDS-SOURCE (today UNKNOWN gives D3DERR_INVALIDCALL, and an unknown
  value with NONE gives D3D_OK).
- MS-7. What is written to `*pQualityLevels` when the answer is D3DERR_NOTAVAILABLE or D3DERR_INVALIDCALL:
  NEEDS-SOURCE (today 1 for NOTAVAILABLE, nothing for INVALIDCALL).
- MS-8. `Windowed` does not change the answer. [OWN: the executor makes no difference between the two]

### E.2 Resources and swap chains

- MS-9. `CreateRenderTarget`, `CreateDepthStencilSurface`, `CreateDevice`, `CreateAdditionalSwapChain` and
  `Reset` accept a (type, quality) exactly when `CheckDeviceMultiSampleType` for that format and type
  succeeds and the quality is below its levels; otherwise D3DERR_INVALIDCALL. [MS "D3DPRESENT_PARAMETERS",
  MultiSampleQuality: "Passing a larger value returns the error D3DERR_INVALIDCALL"; MS "D3DMULTISAMPLE_TYPE
  enumeration", the method table] That `D3DMULTISAMPLE_NONE` accepts any quality is NEEDS-SOURCE (today
  it does).
- MS-10. A swap chain's `MultiSampleType` must be `D3DMULTISAMPLE_NONE` unless `SwapEffect` is
  `D3DSWAPEFFECT_DISCARD` (1). [MS "D3DPRESENT_PARAMETERS"; "D3DMULTISAMPLE_TYPE enumeration": multisampling
  is valid only on a swap chain created or reset with D3DSWAPEFFECT_DISCARD] The HRESULT otherwise is
  NEEDS-SOURCE (today D3DERR_INVALIDCALL).
- MS-11. A swap chain with `D3DPRESENTFLAG_LOCKABLE_BACKBUFFER` and a type other than NONE: NEEDS-SOURCE
  (today D3DERR_INVALIDCALL).

- MS-13. `UpdateSurface` with a source or destination surface created with a multisample type other
  than `D3DMULTISAMPLE_NONE` gives D3DERR_INVALIDCALL. [MS "IDirect3DDevice9::UpdateSurface", Remarks:
  "Neither surface can be created with multisampling. The only valid flag for both surfaces is
  D3DMULTISAMPLE_NONE"; D3DERR_INVALIDCALL is the method's only failure value] "Created with" means the
  multisample type the device gave the surface, the one its `GetDesc` reports. With `VMMATE_D3D9_MSAA` off
  (our switch; MS-1 to MS-11 apply only with it on), the device creates every surface without
  multisampling. A `D3DMULTISAMPLE_NONMASKABLE` request then gives a surface whose `GetDesc` reports
  `D3DMULTISAMPLE_NONE`, and other types are refused at creation, so `UpdateSurface` accepts that surface,
  as today. With the switch on, a type other than NONE always means at least 2 samples (MS-3, MS-4), so
  testing the reported type or the sample count gives the same answer. [OWN for the switch]

### E.3 RESZ

- MS-12. With the extension on, the `RESZ` FOURCC is answered by `CheckDeviceFormat` (usage
  `D3DUSAGE_RENDERTARGET`, resource type `D3DRTYPE_SURFACE`) as supported, and setting `D3DRS_POINTSIZE` to
  `0x7fa05000` resolves the current depth buffer into the depth stencil texture bound at sampler 0. The
  texture formats that can receive the resolve are `D3DFMT_D24S8`, `D3DFMT_D24X8`, `DF16`, `DF24` and
  `INTZ`. A multisampled depth buffer resolves by copying the depth value of the first sample only; a depth
  buffer that is not multisampled is copied. [AMD, section "Multisampled Depth Buffer Resolve: RESZ"]
- MS-14. What the resolve does when the texture at sampler 0 is not one of MS-12's formats, has another size
  than the depth buffer, or has a depth format that differs from the depth buffer's (for example a `DF16`
  texture with a `D24S8` buffer): NEEDS-SOURCE; AMD's paper does not say. The Direct3D lane's choice:
  the texture is left unchanged.

### E.4 Tests

Existing tests in `crates/vmmate-d3d9/src/msaa.rs`:
`formats_that_multisample`, `every_answered_type_creates`,
`swap_chain_rules`, `depth_textures_answer_only_with_the_switch`, `resz_answers_only_with_the_switch`,
`replicating_samplers_read_x_everywhere`, `resz_targets`. In `crates/vmmate-d3d/src/d3d9/msaa_tests.rs`:
`multisample_answers_off_are_the_old_ones`, `multisample_answers_on_ms_1_to_7_ms_12_of_5`,
`d3d8_forwards_the_multisample_answers`, `multisampled_surfaces_create_resolve_and_refuse_cpu_access`,
`multisampled_swap_chain_presents_and_resets`, `intz_textures_and_resz`. The executor tests in
`msaa_core_tests.rs` are not in scope and must keep passing. Cases (format names are `D3DFMT_` values;
"Check" is CheckDeviceMultiSampleType, "create" a render target or depth surface):

| # | Call | Expected |
|---|---|---|
| MS-T1 | Check(X8R8G8B8, NONE) | OK, 1 level |
| MS-T2 | Check(X8R8G8B8, NONMASKABLE) | OK, 2 levels |
| MS-T3 | Check(X8R8G8B8, 2) and Check(X8R8G8B8, 4) | OK, 1 level |
| MS-T4 | Check(A8R8G8B8, n) for n = 3, 5, 6, 7, 8, 9, 15, 16 | NOTAVAILABLE |
| MS-T5 | Check(X8R8G8B8, 17) and Check(X8R8G8B8, 65536) | INVALIDCALL |
| MS-T6 | Check(DXT5, 2) | NOTAVAILABLE |
| MS-T7 | Check(f, 4) for A8R8G8B8, X8R8G8B8, R5G6B5, A16B16G16R16F, D24S8, D24X8, D16, D32, NULL | OK, 1 level |
| MS-T8 | Check(f, 2) for D16_LOCKABLE, D32F_LOCKABLE, DXT1, DXT3, YUY2, ATI2, INTZ, DF16, DF24, RESZ, R32F, G32R32F, A32B32G32R32F, L8, P8, V8U8 and the value 65536 | NOTAVAILABLE, and create with (2, 0) gives INVALIDCALL |
| MS-T9 | create X8R8G8B8 with (NONE, 0) and (NONE, 7) | 1 sample |
| MS-T10 | create X8R8G8B8 with (NONMASKABLE, 0), then (NONMASKABLE, 1) | 2 samples, then 4 |
| MS-T11 | create X8R8G8B8 with (NONMASKABLE, 2), (NONMASKABLE, 0xFFFFFFFF), (2, 1), (15, 0), (8, 0), (17, 0), (0xFFFFFFFF, 0) | INVALIDCALL |
| MS-T12 | create X8R8G8B8 with (2, 0) and (4, 0); D24S8 with (4, 0) | 2, 4 and 4 samples |
| MS-T13 | for every type 0 to 17 and formats A8R8G8B8, D24S8, DXT1: if Check gives OK with L levels, each quality below L creates and quality L does not (except NONE); if Check fails, (type, 0) does not create | holds |
| MS-T14 | swap chain A8R8G8B8, (2, 0), DISCARD | 2 samples |
| MS-T15 | swap chain with FLIP (2), COPY (3) or FLIPEX (5), type 4 or NONMASKABLE | INVALIDCALL |
| MS-T16 | swap chain (NONE, 0) with a lockable back buffer | 1 sample (the other MS-11 cases follow its resolution) |
| MS-T17 | `VMMATE_D3D9_MSAA` off: a render target created with `D3DMULTISAMPLE_NONMASKABLE`, quality 0, then `UpdateSurface` from an image surface to it | the surface's `GetDesc` reports `D3DMULTISAMPLE_NONE`, and `UpdateSurface` succeeds (MS-13) |

## F. What could not be specified without Wine as the only source

Every rule below is **unconfirmed, value retained** until its Windows probe (route 1) or a named board
test (route 2) settles it: the implementation gives today's answer, as stated in the rule, so that the
board does not regress. These are the rules whose source is still open. When a result arrives, the rule is rewritten
with the tag WIN or BOARD.

| Rule | What is retained until settled | Windows probe |
|---|---|---|
| SB-1 | other block types: today's HRESULT | WP-3 |
| SB-6 | displacement map sampler: today, not in blocks | WP-4 |
| SB-7, SB-7a | transforms in blocks: build A's answers to sbprobe (SB-7a's table); every transform, all 256 world matrices included, is in ALL blocks only, replacing "all 256 in ALL and VERTEXSTATE blocks" | WP-26 (WP-5 is part of it) |
| SB-3a (`DMAPOFFSET` of samplers 256 to 260) | today: vertex state | WP-4, WP-23 |
| SB-3a and SB-D on other samplers and stages | not retained but assumed: `DMAPOFFSET` of samplers 1 to 15 and `D3DTSS_CONSTANT` of stages 1 to 7 as observed on sampler 0 and stage 0 | WP-23 |
| SB-13 | today, the device does not change while recording | WP-6 |
| SB-14 | today's handling of side effects while recording | WP-7 |
| SB-15 | today, Capture keeps the streams' offsets of a CreateStateBlock block | WP-8 |
| SB-16 | today, Apply leaves the device's declaration alone for a captured NULL | WP-9 |
| SB-17 | today's HRESULTs | WP-10 |
| FS-3 (z-order) | today's z-order handling, as FS-3 states it | WP-23 (first) |
| FS-5 | the values FS-5 states | WP-23 |
| FS-2e (fullscreen entry from fullscreen) | the earlier record kept, newly set bits added | WP-23 step 7 |
| SB-D2 (`D3DTSS_CONSTANT` in a recorded block) | recorded, as SB-9's general rule | WP-23 step 8 |
| LR-10 (what the device draws with while a Direct3D 7 Set is recorded; the Get answers are settled) | unchanged, as SB-13 | a drawing case, not yet written |
| LR-13, LR-13a (the HRESULTs of out-of-order recording calls and of an apply or capture during a recording, also of one that names no block) | refused with the DirectX 7 errors LR-13 and LR-13a name; nothing applied, captured or recorded; for a handle that names no block, the recording is checked first (`D3DERR_INBEGINSTATEBLOCK`) | WP-25 step J2 |
| LR-11 (which states Direct3D 7 `D3DSBT_PIXELSTATE` and `D3DSBT_VERTEXSTATE` blocks hold) | the membership of the Direct3D 9 state each is set on: the converted stage states and ZBIAS in pixel-state blocks only | WP-25 step J2 |
| DX-5 (DXGI window style) | independent style policy, existing placement and restoration; not a Windows measurement | WP-24 |
| TT-6 to TT-8, TT-12 | build A's answers to ttprobe 2 (TODAY): TT-6 and TT-7 hold for counts 2 to 4 (TT-12a), and counts 0 and 1 follow TT-12b; only counts above 4 keep the lane's TT-8 choice (TT-12e) | WP-11, WP-27; route 2: `d3d9:visual` at visual.c:28870 |
| TT-12f (a coordinate set the vertex does not supply) | build A's answer (TODAY, ttprobe 3): (0, 0, 0, 0), sampled at (0, 0) with P | WP-27 (ttprobe 3 part 3) |
| TT-12g (generated coordinates) | build A's answer (TODAY, ttprobe 3): a supplied coordinate of three elements under TT-12a and TT-12b; an OWN 0 for 0 / 0 | WP-27 (ttprobe 3 part 3) |
| D8-2 | today, D3DERR_INVALIDCALL for a register above 16 | WP-12 |
| MS-6, MS-7 | today's answers as stated in the rules | WP-13 |
| MS-9 (NONE with any quality) | today, any quality accepted | WP-14 |
| MS-10 (the HRESULT) | today, D3DERR_INVALIDCALL | WP-15 |
| MS-11 | today, D3DERR_INVALIDCALL | WP-16 |
| SB-18 (block references in the application-visible reference count) | today: not visible | WP-21 |
| SB-19 (a Set call that fails while recording) | today: the named states are recorded with their unchanged values | WP-22 |
| MS-14 (RESZ with a texture whose format or size does not match) | the lane's choice: the texture is left unchanged | WP-17 step 2 (needs a vendor GPU); route 2 test name to be added from the board lists |
| K-2, K-3, the first group of K-5, K-17 (a stage reading a missing texture; the implicit texture alpha and the bump operations without a texture; modulate-add operations as alpha operations; a triangle with a negative rhw) | build A's answers, retained; WARP's differ | WP-18 and WP-19 on a GPU (not before RC1) |
| K-15 (`ProcessVertices`) | not specified; build A returns `D3DERR_INVALIDCALL`, and Windows' runtime crashed on ffprobe's calls | WP-19 with a corrected probe |
| K-8a, K-10a, K-10b, K-10c, K-10d, K-12a, K-12c (which w), K-12b, K-13a, K-13b (run 9 settled K-10e, K-12d and K-14a for software vertex processing, and run 11 its managed vertex buffer (K-14a's index range past the end is OWN); these others are in the run 9 records and are settled next; blending cases outside the record: fewer weights, a view matrix, lighting off, a singular matrix, an unblended non-affine matrix and a singular one, D3DCOLOR indices, indexing with DISABLE or 0WEIGHTS, an unset matrix, a tween factor outside 0 to 1, a missing POSITION1 or NORMAL1; a system-memory index buffer) | the answers each rule writes out | WP-19 step B2 (ffprobe 4) |
| FG-3 (pixel fog's clamp), FG-3a (d = start), FG-4 (the alpha test), FG-6d (the per-vertex clamp), FG-6e (predicated writes), FG-7a (vertex shaders); runs 9, 11, 12, 14, 15, 16 and 18 settled the rest of section M (FG-6e's values where Windows defines none are OWN) | the answers each rule writes out | WP-19 step B2 set (12) |
| FV-4 item 5 (an element of a usage outside the table after a set of higher index than the sets before it), FV-5 item 3 (the other methods with other types and usages); runs 9, 14, 15, 18, 21 and 23 settled the rest of section Q | the answers each rule writes out | not on a probe yet |
| LK-2a (irregular lock regions in the default pool; LK-2 and LK-3 settled by WP-28's first Windows record) | build A's answers (table L-1); WARP's differ | WP-28 step 1 on a GPU |
| AT-2 (ATI1N and ATI2N pitch with `VMMATE_D3D9_CAPS=1`; AT-3 and AT-4 settled) | build A's answer: one byte per texel | WP-28 step 3 on a GPU whose driver offers the formats |
| LK-3a, AT-3a, CU-2a, CU-2b, CU-4a, CU-5 (a block-format volume box off the grid; an ATI1N/ATI2N volume without the switch; a 32-bit cube map that is not a texture; a mipmapped cube map's own-face attachment; the cube map cap in a 64-bit process; `Load` between cube maps with different faces) | LK-3a, CU-2a, CU-2b and CU-4a: build A's answers; AT-3a and CU-5: the clean lane's | WP-28 step 5 |
| F8-1 (whether `CreateDevice` and `Reset` clear pending exceptions), F8-3 (a cube face's `LockRect`); run 19 (WP-20) settled the rest of section T's lifetimes, locks and copies | the answers each rule retains | not on a probe yet |

Where a retained value is not visible from the rule's text (SB-1, SB-14, SB-17), the
implementer takes it from the board: route 2 results on today's DLL, by test name, through the lead.

## G. Size, and what can be done without Windows

| Part | Size of the rewrite | Without a Windows run |
|---|---|---|
| A, state blocks | about 450 lines (tables from this file, block contents, capture and apply) plus 300 lines of tests | yes: A.2, A.3 and SB-3a are settled (runs 3 and 4); SB-13 to SB-17 keep today's answers until route 1 or 2 confirms them |
| B, fullscreen style | about 60 lines (the two masks, the recorded bits, going fullscreen and back) plus FS-T's tests | yes: WP-1 settled FS-2 (runs 3 and 4); FS-3 and FS-5 keep today's values until WP-23 |
| C, texture transform | about 80 lines plus tests | TT-1 to TT-5, yes; TT-6 to TT-8 need route 2 at least |
| D, D3D8 usages | about 25 lines | yes, completely |
| E, multisampling | about 150 lines plus the cases above | yes, except MS-6, MS-7, MS-11 and MS-14, which keep the stated answers until route 1 or 2 confirms them |
| H, DXGI window style | two transforms and DX-T replaced | yes for our policy; WP-24 for Windows parity |

## H. DXGI fullscreen window style

The part: `crates/vmmate-d3d/src/com/fullscreen.rs`, what it does to the swap chain's window when the
swap chain goes fullscreen and back (`fullscreen_style`, `fullscreen_exstyle`, the constants above them and
the restore of the saved window state). The display-mode handling in the same module is not part of it.

- DX-1. `IDXGISwapChain::SetFullscreenState(TRUE, pTarget)` makes the swap chain fullscreen on `pTarget`,
  or with `pTarget` NULL on the output DXGI chooses from the swap chain's device and the window's placement.
  `SetFullscreenState(FALSE, ...)` makes it windowed, and `pTarget` must then be NULL. When the switch is
  not possible now (examples Microsoft gives: Terminal Server, an occluded window, a window without the
  keyboard focus, another application already fullscreen) the call returns
  `DXGI_ERROR_NOT_CURRENTLY_AVAILABLE` and the swap chain stays windowed; during a transition it returns
  `DXGI_STATUS_MODE_CHANGE_IN_PROGRESS`. [MS "IDXGISwapChain::SetFullscreenState"]
- DX-2. `IDXGISwapChain::ResizeTarget` resizes the window of a windowed swap chain and changes the display
  mode of a fullscreen one; `DXGI_FORMAT_UNKNOWN` keeps the format. [MS "IDXGISwapChain::ResizeTarget"]
- DX-3. `IDXGIFactory::MakeWindowAssociation`: `DXGI_MWA_NO_WINDOW_CHANGES` stops DXGI from monitoring the
  window's message queue, `DXGI_MWA_NO_ALT_ENTER` stops its Alt+Enter switch. On a switch to fullscreen DXGI
  picks the smallest supported resolution at least as large as the back buffer. [MS
  "IDXGIFactory::MakeWindowAssociation"] With `DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH` the switch from
  windowed to fullscreen changes the display mode to match the window's dimensions. [MS "DXGI_SWAP_CHAIN_FLAG"]
- DX-4. An application must not release a swap chain while it is fullscreen; it goes windowed first. [MS
  "DXGI overview", Destroying a swap chain] What DXGI does to the window when an application releases one
  anyway is recorded by WP-24 step 6 and written into DX-5.
- DX-5. OWN policy:
  top-level windows become borderless popups without caption, system menu, sizing frame or min/max boxes.
  Strip the same frame and controls on children without adding a popup, to keep an output-sized
  client area. Remove modal, window, client and static edges from the extended style;
  keep other bits. Our existing placement still makes a top-level window topmost through `SetWindowPos`.
  Entry saves the previous style words and rectangle; exit or release restores them and the z-order class.
- DX-T. Check the style words and restoration, including a blocked owner and a later takeover. Windows
  parity, including application edits, child windows and release, still needs WP-24 of
  [windows-probes.md](windows-probes.md). No WP-24 result is implied.

## I. Direct3D 7 and 8 stage-state numbering and the z-bias

The part: `crates/vmmate-d3d9/src/tss8.rs` (the own D3D7 face's share of the old D3D8 module: `Tss`,
`texture_stage_state`, `ZBIAS_SCALE`, `zbias_from_depth_bias`). Sources: Microsoft's DirectX 7.0 and 8 SDK
headers `d3dtypes.h` and `d3d8types.h` (Copyright Microsoft Corporation; the copies the author read are in
github.com/apitrace/dxsdk, Include/, sha256 `639ceb41...a2b55a0` and `6c03f802...a7b957`), Microsoft's
DirectX 7 and Windows CE .NET 4.2 reference pages for `D3DTEXTURESTAGESTATETYPE` and the render states, the
WDK page "_D3DDDIRENDERSTATETYPE" (`D3DDDIRS_ZBIAS`), and the D3D9 values through the `windows` crate.

- TS-1. In Direct3D 7 and 8 the sampling states are texture stage states. Direct3D 9 made them sampler
  states, with the sampler index equal to the stage. A D3D7 or D3D8 stage state in this table is set on
  (and read from) the D3D9 sampler state in the same row, for the same stage number; the value passes
  unchanged except as TS-4 says. [MS headers]

  | D3D7/D3D8 `D3DTSS_` state | Number | D3D9 `D3DSAMP_` state | Number | In D3D7 | In D3D8 |
  |---|---|---|---|---|---|
  | ADDRESSU | 13 | ADDRESSU | 1 | yes | yes |
  | ADDRESSV | 14 | ADDRESSV | 2 | yes | yes |
  | BORDERCOLOR | 15 | BORDERCOLOR | 4 | yes | yes |
  | MAGFILTER | 16 | MAGFILTER | 5 | yes | yes |
  | MINFILTER | 17 | MINFILTER | 6 | yes | yes |
  | MIPFILTER | 18 | MIPFILTER | 7 | yes | yes |
  | MIPMAPLODBIAS | 19 | MIPMAPLODBIAS | 8 | yes | yes |
  | MAXMIPLEVEL | 20 | MAXMIPLEVEL | 9 | yes | yes |
  | MAXANISOTROPY | 21 | MAXANISOTROPY | 10 | yes | yes |
  | ADDRESSW | 25 | ADDRESSW | 3 | no | yes |

- TS-2. `D3DTSS_ADDRESS` (12) exists in Direct3D 7 only: "D3DTEXTUREADDRESS for both coordinates". Setting it sets
  the D3D9 sampler states ADDRESSU and ADDRESSV of that stage to the value. [MS `d3dtypes.h`] A Get of each of the
  three states returns the value last set on that state itself: after ADDRESSU and ADDRESSV are set to WRAP and
  ADDRESS to CLAMP, `GetTextureStageState` returns CLAMP (3) for ADDRESS and still WRAP (1) for ADDRESSU and
  ADDRESSV, each with `D3D_OK`, and the Set of ADDRESS returns `D3D_OK`. [WIN: WP-25, d7probe run 14 (43310492888;
  x86 on the x64 and Arm64 runners, the Direct3D T&L HAL device on WARP, two records with the same lines); this
  changes the answer retained before, an OWN choice that ADDRESS returns ADDRESSU's value and that ADDRESS's Set
  changes the Gets of ADDRESSU and ADDRESSV] So the face keeps ADDRESS's own value for its Get (TS-5), while the
  device draws with both address states at that value, as Microsoft says, until a later Set of ADDRESSU or ADDRESSV.
  [MS for the drawing] A later Set of ADDRESSU or ADDRESSV leaves the Get of ADDRESS at ADDRESS's own last value, and
  a later Set of ADDRESS leaves the Gets of ADDRESSU and ADDRESSV at theirs: after ADDRESSU and ADDRESSV WRAP and
  ADDRESS CLAMP, a Set of ADDRESSU to MIRROR gives Gets of CLAMP, MIRROR and WRAP (ADDRESS, ADDRESSU, ADDRESSV); then
  ADDRESS BORDER gives BORDER, MIRROR and WRAP, and ADDRESSV MIRROR gives BORDER, MIRROR and MIRROR, each Set and Get
  `D3D_OK`. [WIN: WP-25 step J4, d7probe run 18 (43345953811, WIN-d7probe-r18-x64-i686, one record); it confirms the
  answer retained before]
- TS-3. Every other stage state that the D3D7 or D3D8 enumeration defines keeps its number as a D3D9 texture
  stage state (1 to 11, 22 to 24, and in D3D8 26 to 28). [MS headers: same names and numbers in
  `d3d9types.h`]
- TS-4. Values. Direct3D 8's filter values are `D3DTEXTUREFILTERTYPE` with D3D9's numbers for NONE (0),
  POINT (1), LINEAR (2) and ANISOTROPIC (3). Direct3D 7's MAGFILTER, MINFILTER and MIPFILTER take other
  enumerations: `D3DTFG_` POINT 1, LINEAR 2, FLATCUBIC 3, GAUSSIANCUBIC 4, ANISOTROPIC 5; `D3DTFN_` POINT 1,
  LINEAR 2, ANISOTROPIC 3; `D3DTFP_` NONE 1, POINT 2, LINEAR 3. [MS `d3dtypes.h`] Wherever the D3D7 face
  hands such a value to a D3D9 sampler state, it gives the D3D9 filter of the same name. FLATCUBIC and
  GAUSSIANCUBIC (D3D7 3 and 4, D3D8 4 and 5) have no D3D9 filter of that name: they become LINEAR. [OWN]
- TS-5. Get. `GetTextureStageState` of a state that TS-1, TS-2 or TS-4 converts returns the value the application
  last set, in the application's own numbering and enumeration (a D3D7 `D3DTFG_FLATCUBIC` is returned as
  `D3DTFG_FLATCUBIC`, not as the D3D9 LINEAR it became), and the defaults of Microsoft's page before any Set. [MS:
  "Retrieves a state value for an assigned texture"; the conversion is not visible to the application (OWN)] So the
  face keeps the application's value; no reverse conversion is needed. [WIN: WP-25, d7probe run 14 (43310492888; x86
  on the x64 and Arm64 runners, the Direct3D T&L HAL device on WARP, two records with the same lines): on stage 0,
  MAGFILTER 1 to 5, MINFILTER 1 to 3 and MIPFILTER 1 to 3 each return `D3D_OK` for the Set and the Get, and the Get
  returns the value set, FLATCUBIC (3) and GAUSSIANCUBIC (4) included; it confirms the answer retained before] Test
  TS-T5. On a Direct3D 7 device, section J (LR-7) says which writes count as the last Set.
- ZB-1. `ZBIAS` (render state 47 in D3D7 and D3D8) takes an integer from 0 through 16 that makes coplanar polygons
  appear separate: polygons with a higher z-bias appear in front of those with a lower one. [MS DirectX 7
  "D3DRENDERSTATE_ZBIAS"; WDK "_D3DDDIRENDERSTATETYPE"] Direct3D 9 has no such state. The face sets D3D9's
  `D3DRS_DEPTHBIAS` (195) to `-n * s`, where `s` is ZB-2's size of one z-bias unit in depth units, a positive number,
  so a higher z-bias gives a more negative DEPTHBIAS, toward the viewer with the default `D3DCMP_LESSEQUAL`. [MS for
  the direction; ZB-2 for `s`]
- ZB-2. The size `s` of one z-bias unit, in the units of D3D9's `D3DRS_DEPTHBIAS`: `s` = 2^-15 = 0.000030517578125,
  so DEPTHBIAS is `-n * 2^-15` (-0.00048828125 at `n` = 16). [OWN, the lead's ruling of 13 Nov 2026 on the
  audit: Microsoft gives no number and the oracle cannot measure one, so the value is our choice, derived from
  Microsoft's text alone as follows. It replaces the value retained before; the implementing lane takes its constant
  from this rule.] (1) ZB-1's text: a polygon with a higher z-bias appears in front of a coplanar one with a lower
  z-bias, so one unit must change the depth the device stores by at least one step of the depth buffer in use,
  whatever its format. (2) MS "Depth Bias (Direct3D 9)": `Offset = m * D3DRS_SLOPESCALEDEPTHBIAS + D3DRS_DEPTHBIAS`
  is added to the z the device uses, its units depend on z-buffering (z from 0 to 1) or w-buffering, and the
  application must provide suitable values. (3) MS "Depth Bias" (Direct3D 10 and later): for a UNORM depth buffer one
  unit of bias is `r`, "the minimum representable value > 0 in the depth-buffer format", that is 2^-b for b depth
  bits. (4) The Direct3D 8 depth formats (MS8 "D3DFORMAT") have 15 (`D15S1`), 16 (`D16`, `D16_LOCKABLE`), 24
  (`D24S8`, `D24X8`, `D24X4S4`) or 32 (`D32`) depth bits. A fixed `s` that separates coplanar polygons on all of them
  must be at least the coarsest step, `D15S1`'s 2^-15; taking that smallest value keeps the largest offset (`n` = 16,
  2^-11 of the depth range) as small as the rule allows. One unit is then 2 steps of a 16-bit buffer and 512 of a
  24-bit one. (5) 2^-15 and its multiples up to 16 are exact in float32, and float32's spacing between 0 and 1 is at
  most 2^-24, so `z + DEPTHBIAS` keeps the offset to within 2^-25. A unit that follows the bound depth buffer
  (Direct3D 10's `r`) was not chosen: the face would have to rewrite DEPTHBIAS whenever the depth-stencil surface
  changes, and `D32`'s step, 2^-32, is below float32's spacing near 1, so one unit would not move such a polygon at
  all. Windows: WP-25's zbprobe8 cannot measure `s` on the oracle: in run 14 (x64 and arm64 runners, i686, WARP) no
  `ZBIAS n` from 1 to 16 moved a quad at any depth step, with D24S8 or D16 and at z0 0.25, 0.5 and 0.75, so WARP
  draws with no z-bias at all. [WIN zbprobe8 r14: offset=-1 for every n; the sign case's smallest passing step is
  1.5e-08] The Direct3D 7 device of d7probe (run 14, the same runners, a 16-bit z-buffer, z0 0.5) draws none either:
  for `D3DRENDERSTATE_ZBIAS` 1, 8 and 16 the biased quad never passes (offset=-1). [WIN: WP-25, d7probe run 14
  (43310492888; x86 on the x64 and Arm64 runners, the Direct3D T&L HAL device on WARP, two records with the same
  lines)] The visible effect is tested on the Mac GPU pass (ZB-T2).
- ZB-3. `GetRenderState(ZBIAS)` returns the integer the application last set (0 after creation). [MS: a Get returns
  the state's value] A value outside 0 to 16 is accepted as given: `SetRenderState` gives `D3D_OK` and a Get returns
  it unchanged (17 gives 17, 0xFFFFFFFF gives 0xFFFFFFFF). [WIN zbprobe8 r14, both runners, D24S8 and D16: range
  set17=0 get 17, set-1=0 get 4294967295] How such a value draws follows ZB-1 with `n` as given: NEEDS-SOURCE,
  retained (WARP draws no z-bias). The same holds on Direct3D 7: `SetRenderState(D3DRENDERSTATE_ZBIAS, 17)` after 5
  returns `D3D_OK` and a Get returns 17, and a Get after each Set of 1, 8 and 16 returns the value set. [WIN: WP-25,
  d7probe run 14 (43310492888; x86 on the x64 and Arm64 runners, the Direct3D T&L HAL device on WARP, two records
  with the same lines)] On a Direct3D 7 device, section J (LR-9) says which writes count as the last Set.
- TS-T. Tests: TS-T1, each row of TS-1 on stages 0 and 7 (D3D8 and D3D7 numbering), Set then the D3D9 sampler state's
  Get; TS-T2, D3D7 state 12 sets both D3D9 address states while the Gets of ADDRESSU and ADDRESSV keep their own
  values and ADDRESS's Get returns 12's value (TS-2; fails on the old answer, ADDRESSU's value), then WP-25 step J4's
  sequence (ADDRESSU MIRROR, ADDRESS BORDER, ADDRESSV MIRROR) with its recorded Gets; TS-T3, a TS-3 state keeps its
  number; TS-T4, each D3D7 filter value of TS-4 gives the D3D9 filter of the same name, and FLATCUBIC and
  GAUSSIANCUBIC give LINEAR; TS-T5, a Get after each of those Sets returns the value set (TS-5). ZB-T1, ZBIAS `n` in
  0 to 16 sets DEPTHBIAS to `-n * 2^-15` (ZB-2) and a Get returns `n`. ZB-T2, on the Mac GPU pass (WARP draws no
  z-bias), with D16 and with D24S8 at z0 0.25, 0.5 and 0.75: a coplanar decal drawn first with ZBIAS 1, then the base
  quad with ZBIAS 0 under `D3DCMP_LESSEQUAL`, leaves the decal's colour at the centre; with both at ZBIAS 0 the
  base's colour (equal depths pass); with ZBIAS 15 on the decal and 16 on the base, the base's; and zbprobe8's
  bisection on that device gives, for `n` = 1, 2, 4, 8 and 16, an offset within one depth step of `n * 2^-15`.

## J. The Direct3D 7 face: retired texture render states, Get answers and state blocks

Added 12 Nov 2026. The part: the Direct3D 7 device's `SetRenderState`, `GetRenderState`,
`SetTextureStageState`, `GetTextureStageState` and state-block methods for the states named below, which
are in `crates/vmmate-d3d/src/d3d9/ddraw.rs` (the `d7_` functions) and
`crates/vmmate-d3d9/src/ddraw.rs` (`Rs7`, `render_state`, `legacy_filter`, `StageValues`,
`stage_answer`, `zbias_answer`). We decided on 12 Nov 2026 to write this
glue again from this section before the source freeze; the rules below are complete without that code and
without its probe. Section I stays as it is (TS-1 to TS-5, ZB-1 to ZB-3); this section says what TS-5's and
ZB-3's "last set" means when more than one path writes a state. Sources: Microsoft's DirectX 7.0 SDK header
`d3dtypes.h` (section I's copy, sha256 `639ceb41...a2b55a0`) and Microsoft's DirectX 7 SDK reference pages
`D3DRENDERSTATETYPE`, `D3DTEXTURESTAGESTATETYPE` and the `IDirect3DDevice7` state-block methods. No
TODAY record exists for this face (`probes/sbtt` creates no Direct3D 7 device), so every rule is MS, OWN or
NEEDS-SOURCE; WP-25 steps J1 and J2 record Windows' answers.

### J.1 Which states, and which behaviour is our own

- LR-1. Microsoft's DirectX 7 header lists these render states under "retired renderstates - not supported
  for DX7 interfaces": TEXTUREHANDLE (1), TEXTUREADDRESS (3), WRAPU (5), WRAPV (6), MONOENABLE (11), ROP2
  (12), PLANEMASK (13), TEXTUREMAG (17), TEXTUREMIN (18), TEXTUREMAPBLEND (21), SUBPIXEL (31), SUBPIXELX
  (32), STIPPLEENABLE (39), BORDERCOLOR (43), TEXTUREADDRESSU (44), TEXTUREADDRESSV (45), MIPMAPLODBIAS
  (46), ANISOTROPY (49), FLUSHBATCH (50), TRANSLUCENTSORTINDEPENDENT (51) and STIPPLEPATTERN00 to
  STIPPLEPATTERN31 (64 to 95). The DirectX 7 `D3DRENDERSTATETYPE` page omits them. [MS `d3dtypes.h`; MS
  DirectX 7 "D3DRENDERSTATETYPE"] So `IDirect3DDevice7` on Windows does not support them; the HRESULTs it
  gives are recorded by WP-25 step J1 and do not change the rules below. ZBIAS (47) is not retired: it is a
  DirectX 7 render state (ZB-1).
- LR-2. Our face accepts the retired states of LR-3 and LR-5 on `IDirect3DDevice7`, for programs written
  against earlier interfaces that kept those calls when they moved to Direct3D 7, and refuses those of LR-6.
  Every rule below about a retired state is our own choice [OWN], because Windows gives no behaviour to
  follow. Nothing a supported state does depends on these choices: a program that never uses a retired state
  sees exactly section I.
- LR-3. Aliases. Each retired state in this table is an alias of texture stage states of stage 0. A
  `SetRenderState` of it is exactly the `SetTextureStageState(0, ...)` call or calls in its row, in that
  order, with their effect on the device, on Gets (LR-7) and on a recording (LR-10), and it returns their
  HRESULT (the first that fails, else `D3D_OK`). It does nothing else, and no retired state writes or reads
  stages 1 to 7. [OWN]

  | Retired state | Number | Alias on stage 0 | Value given to the alias |
  |---|---|---|---|
  | TEXTUREADDRESS | 3 | ADDRESS (12), so ADDRESSU and ADDRESSV (TS-2) | unchanged |
  | TEXTUREMAG | 17 | MAGFILTER (16) | LR-4 |
  | TEXTUREMIN | 18 | MINFILTER (17), then MIPFILTER (18) | LR-4 |
  | BORDERCOLOR | 43 | BORDERCOLOR (15) | unchanged |
  | TEXTUREADDRESSU | 44 | ADDRESSU (13) | unchanged |
  | TEXTUREADDRESSV | 45 | ADDRESSV (14) | unchanged |
  | MIPMAPLODBIAS | 46 | MIPMAPLODBIAS (19) | unchanged (the same 32 bits, a `D3DVALUE`) |
  | ANISOTROPY | 49 | MAXANISOTROPY (21) | unchanged |

  "Unchanged" rests on the header: each of those retired states takes the same type as its stage state
  (`D3DTEXTUREADDRESS`, `D3DCOLOR`, `D3DVALUE` and a DWORD anisotropy). [MS `d3dtypes.h`, the comments
  on both enumerations] Only TEXTUREMAG and TEXTUREMIN take another enumeration, `D3DTEXTUREFILTER`.
- LR-4. `D3DTEXTUREFILTER` values: NEAREST 1, LINEAR 2, MIPNEAREST 3, MIPLINEAR 4, LINEARMIPNEAREST 5,
  LINEARMIPLINEAR 6. [MS `d3dtypes.h`] Our face reads each name as a filter within one mipmap level (the
  last word: NEAREST or LINEAR) and a filter between levels (none; `MIP`: the nearest level; `LINEARMIP`:
  linear between the two nearest), and gives the stage states of this table. [OWN reading of Microsoft's
  names]

  | `D3DTEXTUREFILTER` | MAGFILTER (`D3DTFG_`) | MINFILTER (`D3DTFN_`) | MIPFILTER (`D3DTFP_`) |
  |---|---|---|---|
  | 1 NEAREST | POINT (1) | POINT (1) | NONE (1) |
  | 2 LINEAR | LINEAR (2) | LINEAR (2) | NONE (1) |
  | 3 MIPNEAREST | POINT (1) | POINT (1) | POINT (2) |
  | 4 MIPLINEAR | LINEAR (2) | LINEAR (2) | POINT (2) |
  | 5 LINEARMIPNEAREST | POINT (1) | POINT (1) | LINEAR (3) |
  | 6 LINEARMIPLINEAR | LINEAR (2) | LINEAR (2) | LINEAR (3) |

  TEXTUREMAG uses only the MAGFILTER column (magnification uses no mipmap). Any other value of TEXTUREMAG or
  TEXTUREMIN returns `DDERR_INVALIDPARAMS` and changes nothing. [OWN]
- LR-5. Remembered only. WRAPU, WRAPV, MONOENABLE, ROP2, PLANEMASK, SUBPIXEL, SUBPIXELX, STIPPLEENABLE,
  FLUSHBATCH, TRANSLUCENTSORTINDEPENDENT and STIPPLEPATTERN00 to STIPPLEPATTERN31: a Set returns `D3D_OK`
  and stores the value at once, also while a block records; a Get returns the last value stored, 0 before
  any. They change nothing else, no drawing depends on them, and no state block holds them. [OWN] WRAPU and
  WRAPV are not mapped onto WRAP0's `D3DWRAP_U` and `D3DWRAP_V` bits: WRAP0 is Direct3D 7's own state for
  that, and a program on this interface sets it.
- LR-6. Refused. TEXTUREHANDLE and TEXTUREMAPBLEND: `SetRenderState` and `GetRenderState` return
  `DDERR_INVALIDPARAMS`, and nothing changes. [OWN: a Direct3D 7 device has no texture handles, and our face
  gives TEXTUREMAPBLEND's modes no alias]

### J.2 Get answers when more than one path writes a state

- LR-7. A texture stage state that TS-1 or TS-2 converts has three writers on a Direct3D 7 device:
  `SetTextureStageState`; on stage 0 only, a retired state through LR-3; and `ApplyStateBlock` of a block that holds
  it (LR-12). The value TS-5 calls "the value the application last set" is the value of the last of these writes, in
  call order, in Direct3D 7's numbering and enumeration. So after TEXTUREMAG LINEAR the Get of stage 0's MAGFILTER
  returns `D3DTFG_LINEAR` whatever was set there before, and after an apply it returns the value the block holds
  (FLATCUBIC stays FLATCUBIC). ADDRESS (12) and its alias TEXTUREADDRESS write ADDRESS's own Get only: they are not
  writes of ADDRESSU or ADDRESSV here, though the device draws with them (TS-2). A Set while a block records is not a
  write here (LR-10). Before any write, a Get returns the default of Microsoft's page (TS-5): MAGFILTER POINT (1),
  MINFILTER POINT (1), MIPFILTER NONE (1), ADDRESS, ADDRESSU and ADDRESSV WRAP (1), BORDERCOLOR 0, MIPMAPLODBIAS 0.0,
  MAXMIPLEVEL 0 (the largest level, as the header's comment on `D3DTSS_MAXMIPLEVEL` says; consistent with TS-5),
  MAXANISOTROPY 1. [MS DirectX 7 "IDirect3DDevice7::GetTextureStageState" and "D3DTEXTURESTAGESTATETYPE"; MS
  `d3dtypes.h` for MAXMIPLEVEL; OWN for the retired writer]
- LR-8. `GetRenderState` of a retired state of LR-3 answers from the Get of its alias on stage 0 (LR-7), with that
  Get's HRESULT. TEXTUREADDRESS returns ADDRESS's value (TS-2); TEXTUREADDRESSU, TEXTUREADDRESSV, BORDERCOLOR,
  MIPMAPLODBIAS and ANISOTROPY return their alias's value. TEXTUREMAG returns NEAREST (1) when MAGFILTER is POINT and
  LINEAR (2) for any other MAGFILTER value. TEXTUREMIN returns the LR-4 row whose MINFILTER and MIPFILTER match,
  where a MINFILTER other than POINT counts as LINEAR and a MIPFILTER other than POINT or LINEAR counts as NONE.
  [OWN] So TEXTUREMIN reads back every value 1 to 6 that was set, and TEXTUREMAG reads back 1 or 2.
- LR-9. ZBIAS has two writers: `SetRenderState(ZBIAS)` and `ApplyStateBlock` of a block that holds it.
  ZB-3's "the integer the application last set" is the integer of the last of them (a block holds the
  integer, not the depth bias ZB-1 makes of it), and the device draws with ZB-1's depth bias for it. [MS
  DirectX 7 "IDirect3DDevice7::GetRenderState"; ZB-3]

### J.3 State blocks

- LR-10. Recording. Between `BeginStateBlock` and `EndStateBlock`, a Set of a stage state that TS-1 or TS-2
  converts (directly, or through a retired state's alias) and a Set of ZBIAS are recorded with the value
  written, in Direct3D 7's terms. They change neither what the device draws with nor any Get answer, as SB-13
  for Direct3D 9. [MS DirectX 7 "IDirect3DDevice7::BeginStateBlock" for the recording; WIN for the Get answers
  (d7probe step J2, run 9, x86 on both runners: `MAGFILTER` and `ZBIAS` read unchanged during and after the
  recording, and `ApplyStateBlock` sets the recorded values); what the device draws with during the recording:
  NEEDS-SOURCE, retained: unchanged] The LR-5 states behave as outside a
  recording.
- LR-11. Created and captured blocks. `CreateStateBlock(type)` makes a block that holds, for each state its
  type holds, the value a Get of it returns at that moment (LR-7, LR-9). `CaptureStateBlock` replaces each
  value a block holds with the value a Get returns at that moment and adds no state. [MS DirectX 7
  "IDirect3DDevice7::CreateStateBlock" and "IDirect3DDevice7::CaptureStateBlock"] A type of `D3DSBT_ALL`
  (1) holds every state of this section except LR-5's. Which of them `D3DSBT_PIXELSTATE` (2) and
  `D3DSBT_VERTEXSTATE` (3) hold: NEEDS-SOURCE; retained until WP-25 step J2 (section F): the membership of
  the Direct3D 9 state each is set on (section A), so the stage states of TS-1 and TS-2 and ZBIAS (as
  `D3DRS_DEPTHBIAS`) are in pixel-state blocks and not in vertex-state blocks.
- LR-12. Apply. `ApplyStateBlock` writes every state the block holds with the value it holds, as that
  state's Set outside a recording would: the device draws with TS-4's or ZB-1's conversion of it, and a Get
  returns the held value itself (LR-7, LR-9). States the block does not hold, the stages it holds nothing
  for, and the LR-5 states keep their values. [MS DirectX 7 "IDirect3DDevice7::ApplyStateBlock"; OWN for
  keeping Direct3D 7's values] A retired state's Set recorded into a block is held as its alias (LR-3), so
  there is no other retired-state value to apply.
- LR-13. Recording calls out of order (added 12 Nov 2026). `BeginStateBlock` while a block records and
  `EndStateBlock` with no recording are refused: they return `D3DERR_INBEGINSTATEBLOCK` and
  `D3DERR_NOTINBEGINSTATEBLOCK`, make no block, and leave the recording (or its absence), the device and
  every Get answer as they were. [the refusal as SB-17's retained Direct3D 9 answers; the HRESULTs are the
  DirectX 7 `d3d.h` errors 2101 and 2102 (sha256 `32b06570...2a4dd58`, the apitrace/dxsdk copy);
  NEEDS-SOURCE for Windows' exact answer until WP-25 step J2, section F]
- LR-13a. Capture and apply while recording (added 12 Nov 2026). While a block records,
  `CaptureStateBlock` and `ApplyStateBlock` are refused: they return `D3DERR_INBEGINSTATEBLOCK`, capture or
  apply nothing, are not recorded, and the recording, the device and every Get answer stay as they were, as
  SB-10 says of `Capture` and `Apply` on Direct3D 9. [MS for Direct3D 9 (SB-10); OWN for applying it to the
  Direct3D 7 face and for the HRESULT (DirectX 7 `d3d.h` error 2101); WP-25 step J2 records Windows]
  `ApplyStateBlock`, `CaptureStateBlock` and `DeleteStateBlock` of a handle that names no block return
  `D3DERR_INVALIDSTATEBLOCK` (error 2100). [MS DirectX 7 `d3d.h` for the name; OWN for the use]
  While a block records, `ApplyStateBlock` and `CaptureStateBlock` of a handle that names no block (0, or a
  deleted one) return `D3DERR_INBEGINSTATEBLOCK`: the recording is checked before the handle. Neither
  Microsoft's DirectX 7 pages nor `d3d.h` say which error wins. [OWN, retained: the Direct3D lane's order;
  NEEDS-SOURCE until WP-25 step J2, section F; test LR-T22]
- LR-13b. Create and delete while recording (added 12 Nov 2026). While a block records, `CreateStateBlock`
  and `DeleteStateBlock` are refused: they return `D3DERR_INBEGINSTATEBLOCK` (error 2101), make or delete no
  block, are not recorded, and the recording, the device, every existing block and every Get answer stay as
  they were. The recording is checked before the type or the handle, as in LR-13a, so `DeleteStateBlock(0)`
  while recording also returns `D3DERR_INBEGINSTATEBLOCK`. [WIN: d7probe step J3, run 9, x86 on both runners:
  `CreateStateBlock`, `DeleteStateBlock` of a block and `DeleteStateBlock(0)` while recording return
  0x88760835, the block made before stays usable, and the recorded block holds only the recorded Set]
  Interface: the state-block module answers whether a recording is open, that is, whether a
  `BeginStateBlock` succeeded and its `EndStateBlock` has not yet come. The query changes nothing. The glue
  asks it before `CreateStateBlock` and `DeleteStateBlock` and refuses both while the answer is yes.
- LR-14. Scope (added 12 Nov 2026). A stage above 7 and a stage state outside 12 to 21 belong to the
  caller, not to the part section J specifies: no retired state reaches them (LR-3), the states LR-7 lists are
  12 to 21 of stages 0 to 7 (TS-1, TS-2), and the other stage states keep their numbers and are passed on
  (TS-3). WRAP0 and every other render state that is neither retired (LR-1) nor ZBIAS are the caller's too
  (LR-5's last sentence). Section J.4's rows check only what section J specifies.

### J.4 Answer table

Each row starts on a newly created device (TS-5's defaults) and runs the calls in order; "Set X v" is
`SetRenderState` for a render state and `SetTextureStageState` for `stage.STATE`. The answers are the
HRESULT `D3D_OK` and these values unless the row says otherwise. Filter values are written as the
enumeration the call takes. LR-T13 and LR-T14 cite retained values (section F).

| Test | Calls | Answers | Rules |
|---|---|---|---|
| LR-T1 | Get TEXTUREMAG, TEXTUREMIN, TEXTUREADDRESS, ANISOTROPY, ZBIAS, 0.MAGFILTER, 0.MIPFILTER | 1, 1, 1, 1, 0, `D3DTFG_POINT`, `D3DTFP_NONE` | LR-7, LR-8, ZB-3 |
| LR-T2 | Set 0.MAGFILTER `D3DTFG_POINT`; Set TEXTUREMAG 2; Get 0.MAGFILTER, TEXTUREMAG | `D3DTFG_LINEAR`, 2 | LR-3, LR-7 |
| LR-T3 | Set TEXTUREMAG 2; Set 0.MAGFILTER `D3DTFG_FLATCUBIC`; Get 0.MAGFILTER, TEXTUREMAG | `D3DTFG_FLATCUBIC`, 2 | LR-7, LR-8 |
| LR-T4 | Set 1.MAGFILTER `D3DTFG_GAUSSIANCUBIC`; Set TEXTUREMAG 1; Get 1.MAGFILTER, 0.MAGFILTER | `D3DTFG_GAUSSIANCUBIC`, `D3DTFG_POINT` | LR-3 |
| LR-T5 | for v in 1 to 6: Set TEXTUREMIN v; Get 0.MINFILTER, 0.MIPFILTER, TEXTUREMIN | LR-4's row v, then v | LR-4, LR-8 |
| LR-T6 | for v in 3 to 6: Set TEXTUREMAG v; Get 0.MAGFILTER, TEXTUREMAG | LR-4's MAGFILTER of v; 1 for 3 and 5, 2 for 4 and 6 | LR-4, LR-8 |
| LR-T7 | Set TEXTUREMAG 0, TEXTUREMAG 7, TEXTUREMIN 7; Get TEXTUREMAG, TEXTUREMIN | each Set `DDERR_INVALIDPARAMS`; 1, 1 | LR-4 |
| LR-T8 | Set 0.MINFILTER `D3DTFN_ANISOTROPIC`, 0.MIPFILTER `D3DTFP_LINEAR`; Get TEXTUREMIN | 6 | LR-8 |
| LR-T9 | Set 0.ADDRESS `D3DTADDRESS_CLAMP`; Set TEXTUREADDRESSU `D3DTADDRESS_MIRROR`; Get 0.ADDRESSU, 0.ADDRESSV, 0.ADDRESS, TEXTUREADDRESS, TEXTUREADDRESSV | MIRROR, WRAP, CLAMP, CLAMP, WRAP | LR-3, LR-7, LR-8, TS-2 |
| LR-T10 | Set TEXTUREADDRESS `D3DTADDRESS_BORDER`; Get 0.ADDRESS, 0.ADDRESSU, 0.ADDRESSV, 1.ADDRESS; the D3D9 sampler states ADDRESSU and ADDRESSV of samplers 0 and 1 | BORDER, WRAP, WRAP, WRAP; BORDER and BORDER on sampler 0, WRAP on sampler 1 | LR-3, LR-7, TS-2 |
| LR-T11 | Set BORDERCOLOR 0x00ff0000, MIPMAPLODBIAS 0xbf800000 (-1.0), ANISOTROPY 4; Get 0.BORDERCOLOR, 0.MIPMAPLODBIAS, 0.MAXANISOTROPY and the three render states | the values set, each twice | LR-3, LR-8 |
| LR-T12 | Set WRAPU 1, STIPPLEPATTERN07 0x1234; Get WRAPU, STIPPLEPATTERN07; Set and Get TEXTUREHANDLE, TEXTUREMAPBLEND | 1, 0x1234, and the two Sets write nothing else (no stage state and no other render state; WRAP0 is the caller's, LR-14); `DDERR_INVALIDPARAMS` four times | LR-5, LR-6 |
| LR-T13 | Set 0.MAGFILTER `D3DTFG_FLATCUBIC`, ZBIAS 3; for type in ALL, PIXELSTATE, VERTEXSTATE: CreateStateBlock(type), Set 0.MAGFILTER `D3DTFG_POINT`, ZBIAS 7, Apply, Get 0.MAGFILTER, ZBIAS, then restore FLATCUBIC and 3 | ALL and PIXELSTATE: `D3DTFG_FLATCUBIC`, 3; VERTEXSTATE: `D3DTFG_POINT`, 7 | LR-11, LR-12 (PIXELSTATE and VERTEXSTATE retained) |
| LR-T14 | Set 2.MINFILTER `D3DTFN_ANISOTROPIC`, ZBIAS 4; Begin; Set 2.MINFILTER `D3DTFN_POINT`, ZBIAS 9, TEXTUREMAG 2; Get 2.MINFILTER, ZBIAS, TEXTUREMAG; End; the same Gets; Apply; the same Gets | `D3DTFN_ANISOTROPIC`, 4, 1; the same; `D3DTFN_POINT`, 9, 2 | LR-10 (retained), LR-12 |
| LR-T15 | Set TEXTUREMAG 2; CreateStateBlock(ALL); Set 0.MAGFILTER `D3DTFG_POINT`; Apply; Get TEXTUREMAG, 0.MAGFILTER | 2, `D3DTFG_LINEAR` | LR-3, LR-12 |
| LR-T16 | Set 0.MAGFILTER `D3DTFG_LINEAR`; CreateStateBlock(ALL); Set 0.MAGFILTER `D3DTFG_GAUSSIANCUBIC`; Capture; Set 0.MAGFILTER `D3DTFG_POINT`; Apply; Get 0.MAGFILTER | `D3DTFG_GAUSSIANCUBIC` | LR-11 |
| LR-T17 | Begin; Set 0.MAGFILTER `D3DTFG_LINEAR`; End; Set 0.MAGFILTER `D3DTFG_FLATCUBIC`, ZBIAS 5; Capture; Set 0.MAGFILTER `D3DTFG_POINT`, ZBIAS 0; Apply; Get 0.MAGFILTER, ZBIAS | `D3DTFG_FLATCUBIC`, 0 (the block holds no ZBIAS) | LR-11, LR-12 |
| LR-T18 | Set WRAPU 1; CreateStateBlock(ALL); Set WRAPU 0; Apply; Get WRAPU | 0 | LR-5 |
| LR-T19 | Set ZBIAS 100; Get ZBIAS | 100 | ZB-3 (retained outside 0 to 16) |
| LR-T20 | Set 0.MAGFILTER `D3DTFG_LINEAR`; End; Begin; Begin; Set 0.MAGFILTER `D3DTFG_POINT`; End; Get 0.MAGFILTER | first End `D3DERR_NOTINBEGINSTATEBLOCK`; second Begin `D3DERR_INBEGINSTATEBLOCK`; the last End `D3D_OK`; `D3DTFG_LINEAR` (the recorded Set left the device) | LR-13 (retained) |
| LR-T21 | Set 0.MAGFILTER `D3DTFG_FLATCUBIC`, ZBIAS 3; CreateStateBlock(ALL) as b; Set 0.MAGFILTER `D3DTFG_POINT`, ZBIAS 7; Begin; Apply b; Capture b; End as r; Get 0.MAGFILTER, ZBIAS; Apply b; Get both; Apply r; Get both; Apply 0 | Apply and Capture `D3DERR_INBEGINSTATEBLOCK`; `D3DTFG_POINT`, 7 (nothing applied); `D3DTFG_FLATCUBIC`, 3 (b was not captured during the recording); `D3DTFG_FLATCUBIC`, 3 (r holds nothing); Apply 0 `D3DERR_INVALIDSTATEBLOCK` | LR-13a |
| LR-T22 | CreateStateBlock(ALL) as b; DeleteStateBlock b; Begin; Apply 0; Capture 0; Apply b; Capture b; End as r; Apply 0; Delete r | the four calls inside the recording each `D3DERR_INBEGINSTATEBLOCK`; End `D3D_OK`; Apply 0 after End `D3DERR_INVALIDSTATEBLOCK`; Delete r `D3D_OK` | LR-13a |
| LR-T23 | CreateStateBlock(ALL) as b; Begin; CreateStateBlock(ALL); DeleteStateBlock b; DeleteStateBlock 0; End as r; Apply b; Delete r; Delete b | Create and both Deletes inside the recording each `D3DERR_INBEGINSTATEBLOCK`, and no block is made; End `D3D_OK`; Apply b `D3D_OK` (b still exists); Delete r and Delete b `D3D_OK` | LR-13b (retained) |

## K. Fixed-function choices (added 12 Nov 2026)

These rules replace section F's row "fixed-function choices in `crates/vmmate-d3d9/src/ff/mod.rs`". The sites
they replace are `ff/mod.rs` (`stage_op`, `blend_count` and the module doc), `ff/ps.rs` (`NO_TEXTURE` and its
reads) and `ff/vs.rs` (`blend_position`, `blend_normal` and the pre-transformed branch of `generate`).
Sources: Microsoft's pages (D3DTA, D3DTEXTUREOP, D3DVERTEXBLENDFLAGS, Geometry Blending, Indexed Vertex
Blending, Vertex Tweening), build A's ffprobe 2 records (`probes/ff/records/A-ffprobe2-32.txt`, and `-caps` with
`VMMATE_D3D9_CAPS=1`), and Windows' ffprobe 3 records from the oracle's run 43214490985
(`probes/ff/records/WIN-ffprobe3-x64-*.txt`, x86-64 and x86; the Arm64 runner's records agree wherever they
finished). The probe is WP-18 and WP-19 as ffprobe.c runs them.

Who answers. The texture stages, the pixel shader's samplers and the rasterizing of pre-transformed vertices are
the driver's work, WARP's on the oracle's runners: there Windows' record settles a rule only where it agrees with
build A, and elsewhere the rule keeps build A's answer and states WARP's. ffprobe's device uses software vertex
processing, so blending, indexed blending, tweening and drawing from a system-memory buffer are the Direct3D 9
runtime's work: there the WIN+WARP record settles the rule even where it differs from build A (decided 12 Nov
2026). Where Microsoft's page defines the answer, the rule follows Microsoft.

The examples use ffprobe's inputs: diffuse D = 0x80402010, specular S = 0x10204080, texture factor
T = 0x20406080, stage 1 reached through stage 0 selecting T (step A6), so that CURRENT differs from D. With no
texture involved, every `D3DTEXTUREOP` gives the same pixel on build A and WARP (layout L4 of steps A1 and A6)
except the operations K-3 to K-5 name, and `ValidateDevice` returns `D3D_OK` with one pass for every case on both.

### K.1 Texture stages

- K-1. What Microsoft says. `D3DTA_TEXTURE` is "the texture color for this texture stage" (MS "D3DTA").
  `D3DTOP_DISABLE` "disables output from this texture stage and all stages with a higher index", and setting the
  alpha operation to `D3DTOP_DISABLE` while colour blending is enabled "causes undefined behavior"
  (MS "D3DTEXTUREOP"). Microsoft does not say what a stage gives when it reads a texture that is not bound.
- K-2. A colour operation that reads `D3DTA_TEXTURE` (as an argument it uses: arg1 for `SELECTARG1`, arg2 for
  `SELECTARG2`, arg1 for `PREMODULATE` (K-4), arg0 to arg2 for `MULTIPLYADD` and `LERP`, arg1 and arg2 for the
  others) at a stage with no
  texture gives CURRENT's colour; the stage's alpha operation is computed as usual. An alpha operation that reads
  it gives CURRENT's alpha; the colour operation is computed as usual. An argument the operation does not use
  changes nothing (`SELECTARG2` with arg1 = `TEXTURE` gives arg2). At stage 1 of step A6: `SELECTARG1(TEXTURE)`
  for colour with alpha `SELECTARG1(DIFFUSE)` gives 0x80406080. [TODAY; NEEDS-SOURCE: WARP differs. WARP treats
  a stage whose colour operation reads the missing texture as disabled, alpha included (0x20406080), and reads
  the missing texture's alpha as 0 in an alpha operation (`SELECTARG1(TEXTURE)` gives alpha 0x00). A WARP answer
  is not enough here; a GPU record decides]
- K-3. Operations that read the stage's texture without naming it, at a stage with no texture:
  `BLENDTEXTUREALPHA` and `BLENDTEXTUREALPHAPM` take the texture's alpha as 1 (so they give arg1, 0x80402010 in
  layout L4), and `BUMPENVMAP` and `BUMPENVMAPLUMINANCE` give CURRENT. [TODAY; NEEDS-SOURCE: WARP takes that
  alpha as 0 (0x80406080 and 0x80808090) and gives 0x00000000 for both bump operations; a GPU record decides]
- K-4. `D3DTOP_PREMODULATE` at stage n: "The output of stage n is arg1. Additionally, if there is a texture in
  stage n + 1, any `D3DTA_CURRENT` in stage n + 1 is premultiplied by texture in stage n + 1" (MS
  "D3DTEXTUREOP"). The premultiplication applies to CURRENT's colour and alpha. [MS; WARP agrees on the colour
  of every case of step A4 (a 0x80808080 texture at stages 0 and 1 and `MODULATE(TEXTURE, CURRENT)` at stage 1
  gives 0x80202020). This changes build A, which computed `MODULATE(arg1, arg2)` (0x80100804). WARP also
  replaces the other channel group of CURRENT by the texture (alpha 0xFF with a white texture), which Microsoft's
  text does not describe; the rule does not follow it]
  `PREMODULATE` uses arg1 only, so a missing texture named in arg2 changes nothing (K-2's last sentence): at stage
  1 of step A6 with arg1 = `DIFFUSE` and arg2 = `TEXTURE`, the colour operation gives 0x80402010 and so does the
  alpha operation. K-4 decides this and K-2 does not, because which arguments an operation uses is Microsoft's
  definition of the operation, which the runtime applies before any texture is read; only a used argument that
  names a missing texture is K-2's driver question. [MS; WIN+WARP: record lines `A6 stage=1 color L2 op=17` and
  `A6 stage=1 alpha L2 op=17`, px=80402010 in both Windows records (the Arm64 alpha line hung, no answer). This
  changes build A, which counted arg2 as used and gave CURRENT (0x80406080 for colour, 0x20402010 for alpha)]
- K-4a. `D3DTA_ALPHAREPLICATE` on an argument of an alpha operation changes nothing: the stage's alpha is the same
  with the modifier as without it, with or without `D3DTA_COMPLEMENT`. [OWN, derived from Microsoft's text: MS
  "D3DTA": `D3DTA_ALPHAREPLICATE` replicates "the alpha information to all color channels before the operation
  completes", and `D3DTA_COMPLEMENT` takes "the complement of the argument x, (1.0 - x)"; MS
  "D3DTEXTURESTAGESTATETYPE": `D3DTSS_ALPHAOP` and its arguments make the stage's alpha. An alpha operation reads
  only its arguments' alpha, and the replicate leaves the alpha channel itself as it is (it copies alpha into the
  colour channels), so it cannot change what an alpha operation computes; the complement of a replicated alpha is the
  complement of the alpha] The device may keep the flag or drop it on an alpha argument: no rule depends on which,
  and the pixel is the same either way.
- K-5. Alpha operations. `MODULATEALPHA_ADDCOLOR` to `MODULATEINVCOLOR_ADDALPHA`, which Microsoft supports only
  for colour, apply their formula with every channel taken as alpha (0x90 in layout L4 at stage 0). [TODAY;
  WARP gives CURRENT's alpha, a driver answer to operations Microsoft does not define for alpha]
  `DOTPRODUCT3` as an alpha operation gives the dot product (0x6E), which Microsoft supports for alpha. [MS; WARP
  gives CURRENT's alpha] `BUMPENVMAP` and `BUMPENVMAPLUMINANCE` as alpha operations give CURRENT's alpha.
  [WARP agrees with build A]
- K-6. An alpha operation of `D3DTOP_DISABLE` while the colour operation is enabled gives CURRENT's alpha.
  [WARP agrees with build A; settled within Microsoft's "undefined"]
- K-7. A pixel shader that samples a sampler with no texture (ps_2_0 `texld`, ps_1_1 `tex`) reads
  (0, 0, 0, 0). [WARP agrees with build A; settled]

### K.2 Vertex blending

- K-8. The blend (MS "Geometry Blending", "D3DVERTEXBLENDFLAGS"). With `D3DRS_VERTEXBLEND` = `D3DVBF_nWEIGHTS`
  (n = 1 to 3) a vertex is transformed by `D3DTS_WORLDMATRIX(0)` to `(n)` and the results are blended: the
  weights for matrices 0 to n - 1 are the vertex's first n blend weights, and the weight of matrix n is 1 minus
  their sum. Further weights in the vertex are ignored. `D3DVBF_DISABLE` and `D3DVBF_0WEIGHTS` use `WORLDMATRIX(0)`
  alone (for indexed blending, K-12a). [MS; WIN+WARP settled, build A agrees]
  Weights are used as given, without clamping: weights (0.7, 0.7, 0.7) with `2WEIGHTS` give matrix 2 the weight
  -0.4, and weights (0.5, 0.25, 0.125) with `3WEIGHTS` give matrix 3 the weight 0.125. Microsoft says weights
  "range from 0.0 to 1.0" ("Geometry Blending"); the rule follows the record, which shows no clamping (record
  line `T XYZB3 vb=3 v=3`: matrix 3 gets -1.1). [WIN+WARP settled against MS's range]
- K-8a. Fewer weights than the mode needs. A vertex whose blend weight element (FVF `XYZBn` or a
  `BLENDWEIGHT` declaration element) has fewer weights than n reads each missing weight as 0, so matrix n gets 1
  minus the weights present. A vertex with no blend weight element uses `WORLDMATRIX(0)` alone. [NEEDS-SOURCE:
  every probed vertex has three weights (`XYZB3`, or `XYZB4` with `LASTBETA_UBYTE4`); retained: the declaration's
  fill of missing components with 0 (MS "D3DDECLTYPE") and build A's answer without the element; WP-19 step B2]
- K-9. Positions. Each matrix transforms (x, y, z, 1) into a four-component vector, w included, and the blended
  position is the weighted sum of those four-component vectors. That sum goes through `D3DTS_VIEW` and then
  `D3DTS_PROJECTION`, and the rasterizer divides the result by its w as for any vertex: no divide happens between
  the blend and the view matrix. With `_34` = 0.25 in `WORLDMATRIX(1)` (record set P) the blended w is not 1, and
  the point is drawn where that four-component sum, projected, puts it (record: set P draws at pixel (57, 36),
  set T, with `_34` = 0, at (59, 31), for the same vertex). Texture coordinates generated from
  `D3DTSS_TCI_CAMERASPACEPOSITION` are the x, y and z of the blended sum after the view matrix, not divided by its
  w: with `_34` = 0.25 in `WORLDMATRIX(1)`, position (1, 2, 3) and `1WEIGHTS` with weight 0.5 give (1.5, 3, 3).
  [WIN+WARP settled with `D3DTS_VIEW` = identity; for another view matrix, K-10a]
- K-10. Normals. Each matrix transforms the normal (x, y, z, 0) by the transpose of its own 4 x 4 inverse (MS:
  "a corresponding inverse world-view matrix"), the x, y and z of the results are blended with the same weights,
  and the result is normalized only when `D3DRS_NORMALIZENORMALS` is `TRUE`. For an affine matrix this is the
  inverse transpose of its 3 x 3 part; with `_34` = 0.25 and a translation of (0, 2, 0), normal (0.6, 0.8, 0)
  becomes (0.6, 0.8, 0.4). The camera-space normal of `D3DTSS_TCI_CAMERASPACENORMAL` is this normal. [MS;
  WIN+WARP settled with lighting on and `D3DTS_VIEW` = identity; the rest, K-10a to K-10c]
- K-10a. A view matrix other than identity. The matrix of K-9 and K-10 for blend matrix i is `WORLDMATRIX(i)` x
  `VIEW`: positions are blended after it (K-9), and the normal goes through the transpose of that product's
  inverse (MS's "inverse world-view"). Because (W x V)^-1^T = W^-1^T x V^-1^T, this equals blending the world
  normals of K-10 and then applying the view matrix's inverse transpose. [NEEDS-SOURCE: the record has view =
  identity only; retained: Microsoft's world-view statement as written here; WP-19 step B2]
- K-10b. Lighting off. With `D3DRS_LIGHTING` `FALSE`, a generated camera-space normal is the same as with
  lighting on (K-10, K-10a), and `D3DRS_NORMALIZENORMALS` still decides whether it is normalized. [NEEDS-SOURCE:
  every blending line of the record has lighting on; retained: the same transform, as written here; WP-19 step B2]
- K-10c. A matrix with no inverse (4 x 4 determinant 0). Its term in the normal blend is (0, 0, 0); its term in
  the position blend is unchanged. Every value stays finite. [NEEDS-SOURCE: no probed matrix is singular;
  retained: our own choice, no source (not derived from a record or from Microsoft); WP-19 step B2 can overrule
  it]
- K-10d. An unblended vertex (`D3DVBF_DISABLE`, or any mode under K-11) whose `WORLDMATRIX(0)` x `VIEW` is not
  affine (`_14`, `_24` or `_34` not 0, or `_44` not 1). Its normal goes through the transpose of that matrix's
  4 x 4 inverse, as K-10 states for one matrix of weight 1, not through the inverse transpose of its upper 3 x 3.
  [NEEDS-SOURCE: no record draws an unblended vertex with a non-affine matrix. Retained: K-10's 4 x 4 rule,
  because the record shows it for the nearest case: `1WEIGHTS` with weights (0, 0, 0) puts weight 1 on the
  non-affine `WORLDMATRIX(1)` alone, and normal (0.6, 0.8, 0) becomes (0.6, 0.8, 0.4) (line `B set=P XYZB3 vb=1
  idx=0 v=6`), where the 3 x 3 rule gives (0.6, 0.8, 0). For an affine matrix the two rules agree. This changes
  the clean lane's 3 x 3 for non-affine matrices only. WP-19 step B2 set (8) decides]
- K-10e. K-10d with a singular matrix (a 4 x 4 world-view matrix with no inverse; K-10c covers blend terms only).
  The normal is not transformed: it is used as the vertex gives it. [WIN: WP-19 step B2 set (8), its singular case
  (zero first column, `_34` = 0.25, lighting on, `DISABLE` and `0WEIGHTS`): normals (0, 0, 1) and (0.6, 0.8, 0) come
  out unchanged, where the transpose would give (0, 0.8, 0); this changes the clean lane's answer. Other singular
  matrices: NEEDS-SOURCE, retained: the same]
- K-11. Without `VMMATE_D3D9_CAPS=1` (`MaxVertexBlendMatrices` 0) every `D3DRS_VERTEXBLEND` value acts as
  `D3DVBF_DISABLE`. With it (4), K-8 to K-10 apply. [TODAY; OWN: Windows' software device reports 4, so no
  Windows record covers a device that reports 0]
- K-12. Indexed blending. With `D3DRS_INDEXEDVERTEXBLENDENABLE` `TRUE`, the matrices of K-8 are `WORLDMATRIX(i0)`
  to `WORLDMATRIX(in)`; the weights, the camera-space x, y and z of K-9 and the normals of K-10 are unchanged, but
  the position that goes through `VIEW` and `PROJECTION` has w = 1 (K-12c). The indices i0 to i3 come from the
  vertex's `BLENDINDICES` element: with an FVF, the last beta of `D3DFVF_LASTBETA_UBYTE4`, four bytes, i0 from the
  lowest byte (K-12d for `D3DCOLOR`). That element is never a weight, whether indexing is on or off:
  `XYZB4 | LASTBETA_UBYTE4` has three weights (record lines `idx=0`). Indices 3, 2, 1, 0 (lowest byte first) with weight 0.5 and `1WEIGHTS` blend
  matrices 3 and 2. [MS "Indexed Vertex Blending" for the matrices; Microsoft says only that the indices are
  "packed into a DWORD", so the byte order rests on the record alone; WIN+WARP settled on the software device,
  which reports `MaxVertexBlendMatrixIndex` 255. This changes build A, which ignored the indices (and blending)
  whenever the state was set. The caps build A reports (`MaxVertexBlendMatrixIndex` 0) are not part of this
  section]
- K-12c. Indexed blending and w. With indexing on, the w of the position that goes through `VIEW` and
  `PROJECTION` is 1, not K-9's weighted sum of the matrices' w; x, y and z are K-9's weighted sum. The records
  place every indexed point there: of the 24 lines `B set=P XYZB4_UBYTE4 idx=1` in each Windows record (x86-64
  and x86), w = 1 fits all 24, and the blended w misses 9 by more than a pixel; for example `vb=2 idx=1 v=3` is
  drawn at (78, 25), where w = 1 gives (78.1, 25.0) and the blended w gives (90.2, 14.3). The same lines' normals
  fit K-10's 4 x 4 inverse transpose (24 of 24; the 3 x 3 rule misses 5), so the non-affine matrix still counts
  for the normal. The non-indexed set P lines fit the blended w (48 of 48 per record), and the set T lines
  cannot tell, since every matrix there is affine. [WIN+WARP settled that the blended w is not used. Which w is:
  NEEDS-SOURCE. w = 1, the w of `WORLDMATRIX(i0)` and the w of `WORLDMATRIX(0)` give 1 in every probed vertex,
  because matrices 3 and 0 are affine; retained: w = 1; WP-19 step B2 set (9) separates the three]
- K-12a. Indexing on with `D3DVBF_DISABLE` or `0WEIGHTS`. `DISABLE` uses `WORLDMATRIX(0)` (MS "D3DVERTEXBLENDFLAGS":
  "only the world matrix set by D3DTS_WORLDMATRIX(0)"); `0WEIGHTS` uses `WORLDMATRIX(i0)` with weight 1 (K-12 with
  n = 0). [NEEDS-SOURCE: the record has these two modes with indexing off only; retained: as written here;
  WP-19 step B2]
- K-12b. An index naming a matrix that was never set. Every `WORLDMATRIX(i)` starts as identity, so such a matrix
  blends as identity. [NEEDS-SOURCE: the record's indices name matrices 0 to 3, all set; retained: identity, the
  initial value of every transform; WP-19 step B2]
- K-12d. `D3DCOLOR` indices. With `D3DFVF_LASTBETA_D3DCOLOR` the indices are i0 = bits 24-31, i1 = bits 0-7,
  i2 = bits 8-15 and i3 = bits 16-23 of the DWORD, each the byte's value 0 to 255: for 0x00030201, i0 = 0, i1 = 1, i2
  = 2 and i3 = 3, where K-12's `UBYTE4` gives i0 = 1. With `D3DRS_INDEXEDVERTEXBLENDENABLE` `TRUE` and a
  declaration whose `BLENDINDICES` element has type `D3DDECLTYPE_D3DCOLOR`, positions and normals are those
  of `WORLDMATRIX(0)` alone, as if every index were 0. [WIN: WP-19 step B2 set (10), `1WEIGHTS` and
  `3WEIGHTS`, eight vertices each, on four records. This changes the earlier reading (RGBA order, i0 = bits
  16-23) and the lane's answer (the lowest byte as i0); Microsoft's "D3DDECLTYPE" ("expanded to RGBA order") does not
  give this order, the record does] With indexing off, the `BLENDINDICES` element is not read and the vertex
  blends as K-8 and K-9 say, across `WORLDMATRIX(0)` to `WORLDMATRIX(n)`. [WIN: runs 12, 14 and 15
  (WIN-ffprobe4-r12-*, -r14-* and -r15-*, four records each), set (10), the `D3DCOLOR` declaration with indexing off
  under `1WEIGHTS` and `3WEIGHTS`: its 16 lines per record are compared with the lines of the same vertices in set
  (3)'s unindexed `XYZB3` draw (lighting off, no normalization) with that blend mode; 189 of the 190 pairs that both
  lines exist for are equal, and the 190th is a set (3) line cut short by a hang (Arm64 runner, x86-64, run 15); it
  confirms the answer retained before]
- K-13. Tweening. With `D3DRS_VERTEXBLEND` = `D3DVBF_TWEENING` the position is
  POSITION0 x (1 - f) + POSITION1 x f with f = `D3DRS_TWEENFACTOR`, and the normal likewise from NORMAL0 and
  NORMAL1, before the world matrix 0 and lighting (MS "Vertex Tweening"; the page names the streams POSITION1 and
  POSITION2). (1, 2, 3) and (3, 1, 3.5) with f = 0.25 and `WORLDMATRIX(0)` translating by (1, 0, 0) give
  (2.5, 1.75, 3.125). [MS; WIN+WARP settled. This changes build A, which ignored tweening (its caps do not
  report `D3DVTXPCAPS_TWEENING`; caps are not part of this section)]
- K-13a. A tween factor outside 0 to 1 is used as given, without clamping. [NEEDS-SOURCE: the record has
  f = 0.25 only; retained: no clamping, as for the weights of K-8; WP-19 step B2]
- K-13b. A declaration without `POSITION1` (or without `NORMAL1`) tweens nothing in that element: the missing one
  is taken equal to `POSITION0` (or `NORMAL0`), so the vertex keeps its untweened position (or normal).
  [NEEDS-SOURCE: the record's tween declaration has both; retained: our own choice, no source (not derived from
  a record or from Microsoft); WP-19 step B2 can overrule it]
- K-14. A draw with software vertex processing from a vertex buffer in `D3DPOOL_SYSTEMMEM` draws like one from a
  pointer or a default-pool buffer. [WIN+WARP settled. This changes build A, which drew nothing]
- K-14a. An indexed draw (`DrawIndexedPrimitive`) whose index buffer is in `D3DPOOL_SYSTEMMEM` reads its indices from
  that buffer's contents at the time of the draw, as from a default-pool index buffer, for `D3DFMT_INDEX16` and
  `INDEX32`, any start index, and a vertex buffer in `D3DPOOL_DEFAULT`, `MANAGED` or `SYSTEMMEM` ("any pool" means
  these three: a `SCRATCH` buffer "cannot be accessed by the Direct3D device", and `CreateVertexBuffer` refuses that
  pool with `D3DERR_INVALIDCALL`, so no draw reads one: section O's OC-8, from Microsoft's
  "IDirect3DDevice9::CreateVertexBuffer"); a `Lock` and `Unlock` between two draws changes what the second draw
  reads, with no new `SetIndices`. With hardware vertex processing the same. [MS "D3DPOOL": "All pool types are valid
  with all resources including: vertex buffers, index buffers", and for `D3DPOOL_SCRATCH` "these resources cannot be
  accessed by the Direct3D device"; that the draw reads the buffer: WIN for software vertex processing (WP-19 step B2
  set (11): both index formats, the vertex and the index buffer each in `SYSTEMMEM` and `DEFAULT`, start 0 and 1, and
  a rewrite between draws); and run 11 (WIN-ffprobe4-r11-*, four records), the same with a `MANAGED` vertex buffer;
  hardware vertex processing: NEEDS-SOURCE, retained: the same] An index range that runs past the end of the index
  buffer (start index plus the indices the primitive count needs is more than the buffer holds): indices past the end
  are not read, the primitives that need them are not drawn, the others are, and the draw returns `D3D_OK`. Nothing
  beyond the buffer's size is allocated or read. [OWN. Microsoft does not say:
  "IDirect3DDevice9::DrawIndexedPrimitive" asks only that the indices stay inside `MinVertexIndex` and `NumVertices`.
  Windows reads past the end: in run 11 (WIN-ffprobe4-r11-*, four records), set (11), the overrun draw (start 1, two
  points from a two-index buffer) returns `D3D_OK` and draws two points, the second from whatever follows the buffer
  (the records differ), and 2 of the 48 set (11) cases hung for 60 s on the Arm64 runner (which draw hung is not
  recorded). A result that depends on memory past the buffer cannot be matched, so the rule keeps the safe answer]
  This changes build A, whose system-memory index buffer has no executor buffer, so the draw binds no indices.
- K-15. `IDirect3DDevice9::ProcessVertices`: not specified. Every call ffprobe makes (into an `XYZRHW | DIFFUSE`
  buffer with a `POSITIONT` and `COLOR` declaration) returned `D3DERR_INVALIDCALL` on build A and crashed inside
  Windows' `d3d9.dll` (access violation, x86-64 and x86); a probe defect is not ruled out. [NEEDS-SOURCE]

### K.3 Pre-transformed vertices

- K-16. A pre-transformed vertex (`D3DFVF_XYZRHW`, `POSITIONT`) is drawn at its x and y whatever its rhw, and its
  attributes are interpolated with rhw as the perspective weight: a triangle with rhw 1, 1 and 4 gives the coordinate
  (0.1429, 0.5714) at pixel (30, 30) of ffprobe's triangle. An rhw of 0 counts as 1: the vertex is drawn and weighted
  as one with rhw 1. A point with a negative rhw is not drawn. [WIN: ffprobe 3 part C, run 43214490985 on the x64
  runner, x86_64 and i686 (WIN-ffprobe3-x64-*.txt): the point at rhw 0 is drawn at (40, 60) with the texture
  coordinate (0.25, 0.75), as at rhw 1 and 2, and the triangle whose third vertex has rhw 0 gives (0.25, 0.25) at
  pixel (30, 30), the value of rhw 1, where rhw 4 gives (0.1429, 0.5714); WARP agrees with build A; settled]
- K-17. A triangle with a negative rhw at one vertex. Build A treats each vertex as the homogeneous position
  (x / rhw, y / rhw, z / rhw, 1 / rhw), clips the triangle where that w is not positive, and draws what remains:
  855 pixels of ffprobe's triangle, beginning at (10, 0) outside its screen outline, where the coordinate is
  (0, 0.1) as that model predicts.
  [TODAY; NEEDS-SOURCE: WARP draws the whole screen triangle (3,240 pixels) and interpolates with the negative
  weight ((0.5, -0.5) at (30, 30)); a GPU record decides]
- K-T. Tests: per step and layout of part A, the pixels above for K-2 to K-7 (build A's values where WARP
  differs); the K-8 to K-13 positions and normals of every part B line of the Windows record (176 lines,
  including `_34` = 0.25, `0WEIGHTS`, the indexed cases and tweening), and with the switch off K-11's
  `WORLDMATRIX(0)` answers; K-14's draw; the part C points and triangles.

## L. Lock regions, ATI1N and ATI2N pitch, and DirectDraw cube face sets (added 12 Nov 2026)

These rules replace three statements in `crates/vmmate-d3d9` that named another implementation as their source:
the lock-region rule in `resource.rs` (line 529), the pitch of ATI1N and ATI2N in
`format.rs` (line 249), and the partial cube face sets in `ddraw.rs` (line 733).
Sources: Microsoft's pages, Microsoft's DirectX 7 SDK header `ddraw.h` (sha256
`7a9b9fa74602b424e0326fa4d358fe8e70bdc8cdb32936721126ed53ca21f265`, the apitrace/dxsdk copy), AMD's "Advanced
DX9 Capabilities for ATI Radeon Cards" (sha256 `18bae7ec19e9226384c9616d64edfbc3981dcfbed5496e04752b95eec2970134`),
build A's records of `probes/ff/resprobe.c` (`probes/ff/records/A-resprobe32*.txt`), and Windows' records of
resprobe 1 from the oracle's run 43207152186 (`probes/ff/records/WIN-resprobe-*.txt`: x86-64 and x86 on Windows
Server 2025 x64 and Windows 11 Arm64; the four agree except where L.3 says).

Who answers. resprobe creates a HAL device, and on the oracle's runners, which have no GPU, that device is
Microsoft's software driver WARP, so the record's header reads WIN+WARP. A WIN+WARP answer settles a rule only
where the driver does not decide it: the managed, system-memory and scratch pools, whose memory belongs to the
Direct3D 9 runtime (the scratch pool is never handed to the device: MS "D3DPOOL"), DirectDraw surfaces that
`ddraw.dll` answers the same way in system and in video memory, and the case of a driver that does not offer a
format, which WARP is. Default-pool locks and the formats a driver offers are driver answers: there the record is
WARP's, and a WARP answer alone does not settle the rule. Each rule names the label that is enough for it.

### L.1 Lock regions

- LK-1. What Microsoft says. `LockRect` and `LockBox` with no region lock the whole level (MS
  "IDirect3DSurface9::LockRect", "IDirect3DVolume9::LockBox"). With a rectangle, `pBits` points at its first
  texel (MS "D3DLOCKED_RECT"). For DXTn formats the pitch counts the bytes in one row of 4 x 4 blocks
  (D3DLOCKED_RECT remarks). An application must stay inside the rectangle it locked (MS "Width vs. Pitch"). A
  resource in `D3DPOOL_DEFAULT` can be locked only if it is a dynamic texture or an offscreen plain surface (MS
  "Accessing Surface Memory Directly"). Microsoft does not say what happens to a region that is empty, inverted,
  past the level's edge, or, for a block format, off the 4 x 4 grid.
- LK-1a. The pitch `LockRect` reports is the row pitch of the level's memory: for a format that is not a block
  format, the bytes of one row of the level's own layout, which may be more than width x bytes per texel (MS "Width
  vs. Pitch": pitch "is the distance, in bytes, between two memory addresses that represent the beginning of one
  bitmap line and the beginning of the next", and "it is not safe to assume that pitch is just the width multiplied
  by the number of bytes per pixel"); for a block format, the bytes of one row of 4 x 4 blocks (LK-1); for ATI1N and
  ATI2N while `VMMATE_D3D9_CAPS=1` offers them, AT-2's one byte per texel. [MS; AT-2 as tagged there]
- LK-2. Irregular rectangles, managed, system-memory and scratch pools. A rectangle is irregular if it is empty,
  inverted, extends past the level or lies wholly outside it, has a negative edge, or (block formats only) starts
  off the 4 x 4 grid or ends neither on the grid nor at the level's edge. `LockRect` accepts an irregular
  rectangle with `D3D_OK`, and `pBits` then depends only on the rectangle's left and top: the offset from the
  whole-level pointer is top x pitch + left x bytes per texel, or for a block format floor(top / 4) x pitch +
  floor(left / 4) x block bytes (floor rounds down, so a negative left gives a negative offset). [WIN+WARP is
  enough, and settled: Windows' records equal build A's for every rectangle of table L-1 in the three pools,
  WP-28 step 1]
- LK-2a. The default pool (a dynamic texture or an offscreen plain surface). The driver owns this memory and
  answers the lock, so Windows' record is WARP's. Build A and WARP agree that a `DXT1` default resource refuses
  every irregular rectangle with `D3DERR_INVALIDCALL` and accepts a rectangle inside the level that starts on
  the grid and ends on the grid or at the level's edge. They disagree three times (table L-1): WARP refuses
  the empty, inverted, past-the-edge, outside and negative rectangles of `A8R8G8B8` too, where build A accepts
  them as LK-2 does; WARP's `DXT1` offsets are top x pitch + left x 8 (1088 for (8, 8)), where build A gives
  LK-2's block offset (272); and WARP refuses to create a `DXT1` offscreen plain surface in the default pool
  (`D3DERR_INVALIDCALL`), which build A creates. Until a GPU driver's record answers, the rule keeps build A's
  answers. [TODAY: retained, not yet confirmed on a GPU driver; NEEDS-SOURCE: WARP is not enough, a WIN record
  on a GPU decides (WP-28 step 1; no GPU runner before RC1), section F]
- LK-3. Volumes. `LockBox` refuses a box that is empty (`Front` = `Back` or a zero width or height), inverted,
  or past the volume's edge with `D3DERR_INVALIDCALL`, in the managed and the system-memory pools. A box inside
  the volume gives the offset front x slice pitch + top x row pitch + left x bytes per texel. [WIN+WARP is
  enough, and settled: Windows' records equal build A's, WP-28 step 2. resprobe 2 adds a scratch volume, which
  the device never sees, as a check]
- LK-3a. Volumes in a block format (DXT1 to DXT5). A box that passes LK-3 but whose corner is off the 4 x 4
  block grid is refused with `D3DERR_INVALIDCALL`, in every pool. [NEEDS-SOURCE: no record locks a volume in a
  block format (resprobe 2 locks `A8R8G8B8` volumes only, WP-28 step 2). Build A's answer, the one its
  `volume_boxes` test expects, is retained (the clean lane, kept it). Textures are no guide: Windows
  accepts off-grid rectangles on DXT1 textures outside the default pool (table L-1), but it also accepts inverted
  ones there, which LK-3 refuses for volumes. WP-28 step 5 decides]
- LK-4. Whatever a lock accepts, its unlock copies to the device only the part of the region that lies inside the
  level. A write outside the level is the application's error (LK-1), and our own copies never read or write
  outside their allocation. [OWN]

Table L-1 (`A8R8G8B8` and `DXT1`, 64 x 64; pitch 256 and 128; offsets in bytes; IC = `D3DERR_INVALIDCALL`). The
first two columns are Windows' answers and build A's, which are equal; the last two give WARP's answer, then
build A's:

| Rectangle | `A8R8G8B8` managed, system memory, scratch | `DXT1` managed, system memory, scratch | `A8R8G8B8` default: WARP / A | `DXT1` default: WARP / A |
|---|---|---|---|---|
| (8, 8, 16, 16) | 2080 | 272 | 2080 / 2080 | 1088 / 272 |
| (0, 0, 64, 64) | 0 | 0 | 0 / 0 | 0 / 0 |
| (60, 60, 70, 70), past the edge | 15600 | 2040 | IC / 15600 | IC / IC |
| (70, 70, 80, 80), outside | 18200 | 2312 | IC / 18200 | IC / IC |
| (10, 10, 5, 5), inverted | 2600 | 272 | IC / 2600 | IC / IC |
| (8, 8, 8, 8), empty | 2080 | 272 | IC / 2080 | IC / IC |
| (-4, 0, 4, 4) | -16 | -8 | IC / -16 | IC / IC |
| (1, 1, 8, 8), start off the grid | 260 | 0 | 260 / 260 | IC / IC |
| (0, 0, 6, 6), end off the grid | 0 | 0 | 0 / 0 | IC / IC |
| (4, 4, 12, 12) | 1040 | 136 | 1040 / 1040 | 544 / 136 |

The `DXT1` default column is the dynamic texture's; on build A the offscreen plain surface answers the same, and
WARP does not create it. Level 5 (2 x 2) of a managed 64 x 64 `DXT1` texture reports pitch 8 and follows the same
formula: (8, 8, 16, 16) gives 32, (60, 60, 70, 70) 240 and (4, 4, 12, 12) 16. A box (4, 4, 4, 8, 8, 8) of a
16 x 16 x 16 `A8R8G8B8` volume (row pitch 64, slice pitch 1024) gives 4368. The boxes (12, 12, 12, 20, 20, 20),
(8, 8, 8, 4, 4, 4), (4, 4, 4, 4, 4, 4) and (4, 4, 4, 8, 8, 4) give `D3DERR_INVALIDCALL`. Windows and build A agree
on all of these.

### L.2 ATI1N and ATI2N

- AT-1. What AMD and Microsoft say. ATI1N (FOURCC `ATI1`) and ATI2N (`ATI2`) are formats that AMD's drivers
  expose: `CheckDeviceFormat` returns `D3D_OK` where the hardware has them, ATI2N is equivalent to BC5 and ATI1N
  to BC4 (AMD's document). AMD does not give their `LockRect` pitch. Microsoft says that proprietary driver
  formats that Direct3D 9 does not recognize can be locked (MS "IDirect3DTexture9::LockRect", remarks), and that
  scratch resources are "not bound by device size or format restrictions" (MS "D3DPOOL"). Windows does not apply
  that sentence to these two formats: with a driver that does not offer them, it refuses the scratch surface too
  (AT-3).
- AT-2. With `VMMATE_D3D9_CAPS=1` the formats are offered (`CheckDeviceFormat` returns `D3D_OK`), as by a driver that
  has them. `LockRect` on an ATI1N or ATI2N level, whether a scratch surface or a managed texture, then reports a
  pitch of one byte per texel (128 for a level 128 texels wide) and offsets per texel (top x pitch + left, with no
  grid: (60, 60) gives 7740 and (1, 1) gives 129). The memory still holds the block layout. Only while the formats
  are offered: without the switch no ATI1N or ATI2N resource exists (AT-3, AT-4), and no lock reports a per-texel
  pitch. [TODAY: build A's `-caps` record, retained, not yet confirmed on a GPU driver; NEEDS-SOURCE: WARP does not
  offer the formats (WP-28 step 3), so no WARP record can answer; a WIN record on a GPU whose driver offers them
  decides (no GPU runner before RC1)]
- AT-3. Without the switch (the default) the formats are not offered, as by WARP: `CheckDeviceFormat` returns
  `D3DERR_NOTAVAILABLE`, and creating a scratch surface or a managed texture in either format returns
  `D3DERR_INVALIDCALL`. [WIN+WARP is enough, and settled: the case is a driver without the formats, which WARP
  is; WP-28 step 3 on both runners and architectures. This changes build A, which created the scratch surface
  with the block layout of BC4 or BC5 (pitch 256 or 512 for a width of 128)]
- AT-4. Each switch state now has one answer for a scratch surface: AT-2 with the switch, AT-3 without it. The
  two no longer disagree on a question Windows answers alone; what remains open is only AT-2's pitch, a driver
  answer. [OWN, from AT-2 and AT-3]

- AT-3a. Volumes. Without the switch, creating an ATI1N or ATI2N volume texture returns `D3DERR_INVALIDCALL` in
  every pool, scratch included, as AT-3 does for surfaces and textures. [NEEDS-SOURCE: resprobe 2 creates a
  scratch surface and a managed texture in each format (record lines `P ATI1N scratch-surface create=8876086c`,
  `P ATI2N scratch-surface create=8876086c`, WIN+WARP) but no volume. The clean lane's answer is
  retained. WP-28 step 5 decides on WARP, which is a driver without the formats]

### L.3 DirectDraw cube maps (the Direct3D 7 face)

- CU-1. What Microsoft says. `DDSCAPS2_CUBEMAP` (0x200) marks a cubic environment map, and the face flags
  (+X 0x400, -X 0x800, +Y 0x1000, -Y 0x2000, +Z 0x4000, -Z 0x8000) go with it (MS "DDSCAPS2"). At
  `CreateSurface` time the face flags "define which of the six cube faces are required by the application", and
  after creation "each face in the cubemap will have exactly one of these bits set" (`ddraw.h`). Microsoft does
  not say whether faces that were not required are created.
- CU-2. A cube map request in a 32-bit process creates exactly the faces it names. `CreateSurface` returns the
  first named face in the order +X, -X, +Y, -Y, +Z, -Z (`dwCaps2` `DDSCAPS2_CUBEMAP` with that face's bit: +X for
  all faces and for +X -X +Z, -Z for -Z alone, +Y for -Y +Y). `EnumAttachedSurfaces` reports the other named
  faces, each with its own bit (Windows lists them from -Z back to -X; the order is not part of the rule).
  `GetAttachedSurface` finds each of them, and returns `DDERR_NOTFOUND` for the returned face and for every face
  that was not named (a cube map without mipmaps, which is what the record has; mipmapped: CU-2b). This holds in
  system and in video memory. [WIN is enough, and settled: WP-28 step 4, x86 on both runners, the same in both
  memories. This changes build A, which created all six faces for a partial set]
- CU-3. `DDSCAPS2_CUBEMAP` without a face flag returns `DDERR_INVALIDPARAMS` (0x80070057). A face flag without
  `DDSCAPS2_CUBEMAP` returns `DDERR_INVALIDCAPS` (0x88760064). A cube map whose width and height differ returns
  `DDERR_INVALIDPARAMS`. In each case nothing is created. [WIN is enough, and settled: WP-28 step 4, both
  architectures, both memories; build A agrees]
- CU-4. In a 64-bit process `IDirectDraw7::CreateSurface` refuses every cube map request that passes CU-3 with
  `E_NOINTERFACE` (0x80004002), in system and in video memory; the CU-3 errors are the same. [WIN is enough, and
  settled: WP-28 step 4, x86-64 on both runners. Build A's 64-bit record matched its 32-bit one]
- CU-2a. A 32-bit cube map request whose caps lack `DDSCAPS_TEXTURE` returns `DDERR_INVALIDCAPS`.
  [NEEDS-SOURCE: every cube request of resprobe 2 asks for a texture (WP-28 step 4). Build A's answer, the one
  its `cube_rules` test expects, is retained (the clean lane kept it). WP-28 step 5 decides]
- CU-2b. A mipmapped cube map in a 32-bit process. CU-2's face set and order apply, and `GetAttachedSurface`
  on the returned face with that face's own bit returns the face's level-1 sublevel (the surface below it in the
  face's mipmap chain); `DDERR_NOTFOUND` stays the answer for a face that was not named. [NEEDS-SOURCE: resprobe
  2's cube maps have no mipmaps (WP-28 step 4). Build A's answer, the one its ddraw-v4 fixture shows for -Z, is
  retained (the clean lane kept it). WP-28 step 5 decides]
- CU-4a. A 64-bit process still reports `D3DPTEXTURECAPS_CUBEMAP` in its Direct3D 7 device caps, although CU-4
  refuses every cube map. [NEEDS-SOURCE: no record reads the Direct3D 7 device caps. Build A's answer, which the
  clean lane's code keeps, is retained. WP-28 step 5 decides]
- CU-5. `IDirect3DDevice7::Load` from one cube map to another loads each face that both cube maps have and skips
  a face that either of them lacks. [NEEDS-SOURCE: no record calls `Load` (resprobe 2 creates the face sets and
  loads nothing). The clean lane's answer is retained. WP-28 step 5 decides]
- L-T. Tests: one per row of table L-1 and per volume box (LK-2, LK-2a, LK-3, LK-3a); the creation answers of
  AT-3 and AT-3a and the pitch and offsets of AT-2 for both formats; one per `CreateSurface` case of CU-2 to
  CU-4 (the face sets +X, -Z, +X -X +Z and -Y +Y, all faces, no face, a face without `DDSCAPS2_CUBEMAP`, 64 x
  32), in a 32-bit and a 64-bit process; CU-2a; CU-2b; CU-4a; one per `Load` pair of CU-5.

## M. Fog (added 12 Nov 2026)

These rules replace the fog of the earlier port in `crates/vmmate-d3d9` and `crates/vmmate-d3d`, which no table
covered and whose comments cited another implementation and its tests: in vmmate-d3d9 `ff/mod.rs` (`VsFog`, the fog
choice of `vs_key`, `fog_w` in `ps_key`, the fog constants of `vs_constants`), `ff/vs.rs` (the vertex fog factor and
`FOG0.y`), `ff/ps.rs` (`fog`), `abi.rs` (`PsVariant`'s `fog`, `fog_w` and `fog_z`) and `sm/translate.rs` (the vs_1/2
fog output and the pixel shader's fog); in vmmate-d3d `d3d9/core.rs` (`fog`, `fog_z` and the fog constants of
`ps_vmm`). Microsoft's pages are cited by title: "Fog Formulas", "Fog
Parameters", "Fog Blending", "Fog Color", "Vertex Fog", "Pixel Fog", "D3DRENDERSTATETYPE", "D3DFOGMODE" (all
"(Direct3D 9)") and "Output Registers" (vs, `oFog`). WP-19 step B2 set (12) (ffprobe 4) ran on WARP in run 9 (12 Nov
2026: x64 and Arm64 runners, x86-64 and x86, four identical records); the rules it settled carry WIN, and the rest
keep the answers written here.

- FG-1. States and defaults: `D3DRS_FOGENABLE` (28) `FALSE`, `FOGCOLOR` (34) 0, `FOGTABLEMODE` (35)
  and `FOGVERTEXMODE` (140) `D3DFOG_NONE`, `FOGSTART` (36) 0.0, `FOGEND` (37) 1.0, `FOGDENSITY`
  (38) 1.0, `RANGEFOGENABLE` (48) `FALSE`. `D3DFOGMODE`: `NONE` 0, `EXP` 1, `EXP2` 2,
  `LINEAR` 3; a mode value above 3 acts as `NONE` (WIN: run 11 (WIN-ffprobe4-r11-*, four records), set (12)
  step 11: `FOGTABLEMODE` 4 and `FOGVERTEXMODE` 4 each give FG-6b's f from the specular alpha, 0.25). START,
  END and DENSITY are floats stored as their bits. Their state-block classes are SB-4 and the section A table. [MS
  "D3DRENDERSTATETYPE", "D3DFOGMODE"]
- FG-2. No fog. With `FOGENABLE` `FALSE` nothing is fogged, whatever the modes, and no vertex or pixel output
  changes. [MS "Fog Blending": "You must enable fog blending for both pixel fog and vertex fog"] In particular v1.w,
  as a ps_1_x or ps_2_x shader reads it, has its fog-off value of FG-9: the `oD1` alpha with a vs_1_1 to vs_2_x
  shader, the specular alpha with the fixed-function pipeline.
- FG-3. The factor f for a depth d: `LINEAR` f = (end - d) / (end - start); `EXP` f = 1 / e^(d x density);
  `EXP2` f = 1 / e^((d x density)^2). f is clamped to 0 to 1 before blending. [MS "Fog Formulas", whose `LINEAR`
  "is 1.0 at start and 0.0 at end"; the clamp: MS "Output Registers" for `oFog`; WIN for vertex fog (set (12) step 1:
  a `LINEAR` f of -1 gives 0 and one of 2 gives 1); pixel fog: NEEDS-SOURCE, retained: clamped]
- FG-3a. `LINEAR` with end = start. Pixel fog: f = 1 where d < start and f = 0 where d > start. Vertex fog: f = 0 at
  every depth. [WIN: set (12) step 5, start = end = 0.5 at d = 0.25 and 0.75; the vertex fog answer changes the
  earlier one (f = 1 below start). d = start: NEEDS-SOURCE, retained: f = 0]
- FG-4. The blend. The fogged colour is f x C + (1 - f) x Cfog on red, green and blue, where C is the colour after
  the texture stages and the specular add (or the pixel shader's `oC0`) and Cfog is `FOGCOLOR`'s red, green and blue
  as 0 to 1. `FOGCOLOR`'s alpha is ignored. The alpha of the colour is not fogged, and alpha test and alpha blending
  see the fogged colour. [MS "Fog Formulas" (the blending equation), "Fog Color" ("The alpha component is ignored"),
  "D3DRENDERSTATETYPE" (`SPECULARENABLE`: the specular colour is added "after the texture cascade but before alpha
  blending"); WIN that the alpha is not fogged and that `FOGCOLOR`'s alpha is ignored (set (12) step 9: a diffuse
  alpha of 0.5 stays 0.5 with fog colour alpha 0 and 1); NEEDS-SOURCE that the alpha test sees the fogged colour;
  retained]
- FG-5. Which fog. With `FOGENABLE` `TRUE`: if `FOGTABLEMODE` is not `NONE`, pixel fog with that formula (FG-7), and
  the vertex fog of FG-6 is not computed; otherwise vertex fog (FG-6). [MS "Fog Parameters" (`FOGTABLEMODE` for
  pixel fog, `FOGVERTEXMODE` for vertex fog); WIN that pixel fog wins when both modes are set: set (12)
  step 6]
- FG-6. Vertex fog. The factor is computed per vertex and interpolated across the primitive.
  - FG-6a. Untransformed vertices through the fixed-function pipeline, `FOGVERTEXMODE` not `NONE`: f is FG-3 with
    that mode, START, END and DENSITY in camera space, and d the absolute camera-space z (|z| after `WORLD` and
    `VIEW`), or, with `RANGEFOGENABLE` `TRUE`, the distance from the camera-space origin to the vertex. The vertex's
    specular alpha is not used for fog. [MS "Fog Formulas" (d), "Fog Parameters" (camera space), "Vertex Fog"
    (range-based fog, which applies only to vertex fog through Direct3D's transformation and lighting)]
  - FG-6b. Untransformed vertices, `FOGVERTEXMODE` `NONE`: f is the vertex's specular alpha (the `D3DFVF_SPECULAR`
    colour, or the specular material source) as 0 to 1. [MS "Fog Formulas" note ("The system stores the fog factor in
    the alpha component of the specular color"); WIN: set (12) step 2, f = 0.25 from a specular alpha of 0.25]
  - FG-6c. Pre-transformed vertices (`XYZRHW`, `POSITIONT`): f is the vertex's specular alpha whatever
    `FOGVERTEXMODE` and `RANGEFOGENABLE` are. [MS "Vertex Fog": an application that does its own transformation and
    lighting "must perform fog calculations" and places the factor "in the alpha component of the specular color";
    WIN: set (12) step 3, modes `NONE` and `LINEAR`, range off and on]
  - FG-6d. A vertex shader: f is the shader's fog output (`oFog`.x for vs_1_1 to vs_2_x, the output declared
    `dcl_fog` for vs_3_0), clamped to 0 to 1; `FOGVERTEXMODE` and `RANGEFOGENABLE` are ignored. [MS
    "Vertex Fog" note ("When using a vertex shader, you must use vertex fog ... oFog"), "Output Registers" ("Only the
    scalar x-component ... clamped between zero and one"); WIN: run 11 (WIN-ffprobe4-r11-*, four records), set (12)
    step 7: a vs_1_1 shader writing `oFog` = 0.25 gives f = 0.25 with the fixed-function pixel stage and with
    ps_2_0, vertex modes `NONE` and `LINEAR`; a vs_3_0 shader with a `dcl_fog` output of 0.25 gives f =
    0.25 beside ps_2_0 and the fixed-function stage] The clamp applies per vertex, before interpolation
    [NEEDS-SOURCE, retained; a case with per-vertex fog values outside 0 to 1 on a line is still to write]. A vs_3_0
    shader that declares no fog output: f = 0, fully fogged. The case needs a rule, since FG-8 removes it only with
    ps_3_0: with hardware vertex processing vs_3_0 pairs only with ps_3_0 and nothing is fogged, but with software
    vertex processing it may run beside ps_1_x, ps_2_x or the fixed-function pixel stage. [MS "Shader model 3 (HLSL
    reference)": "If you are implementing shaders in hardware, you may not use vs_3_0 or ps_3_0 with any other shader
    versions, and you may not use either shader type with the fixed function pipeline ... The only exception is that
    software-only vs_3_0 shaders may be used with any pixel shader version"; we read "software-only" as run by
    software vertex processing. f = 0: WIN, run 11 (WIN-ffprobe4-r11-*, four records), set (12) step 7, vs30_nofog
    beside ps_2_0 and the fixed-function stage, vertex modes `NONE` and `LINEAR`, on the probe's
    software-vertex-processing device; this changes the retained f = 1]
  - FG-6e. A vs_1_1 to vs_2_x shader that writes no `oFog`. Microsoft does not say. f is the alpha the shader writes
    to `oD1`. [WIN: run 9 and run 11 (WIN-ffprobe4-r11-*, four records), set (12) step 7, f = 0.75 from an `oD1`
    alpha of 0.75, with the fixed-function pixel stage and with ps_2_0, vertex modes `NONE` and `LINEAR`] A shader
    that writes no `oD1`: f = 0, fully fogged. [WIN: run 11, vs11_nod1] A write of `oD1` under a write mask without
    .w leaves `oD1`.w as it was: f, and the alpha a pixel shader reads from `v1` (FG-9), are the .w of the last
    earlier write in the same shader that ran. [WIN: runs 12, 14 and 15 (WIN-ffprobe4-r12-*, -r14-* and -r15-*, four
    records each), set (12) step 7: vs11_d1two (a full write of c7, alpha 0.5, then c6, alpha 0.75, under .xyz) gives
    f = 0.5 under vertex modes `NONE` and `LINEAR`, and ps20_v1 with fog off reads v1 = (0, 0, 0, 0.5), the .xyz of
    the second write and the .w of the first; vs20_d1mif (the same .xyz write of c6 inside `if b0`, after the full
    write of c7) gives f = 0.5 and v1.w = 0.5 with b0 `FALSE` and `TRUE` (run 15). This changes the answer retained
    before for vs11_d1two, f = 0.75 (the masked write's .w), while v1.w = 0.5 was retained] When no earlier write in
    the shader wrote .w, Windows defines no value: WARP shows the .w an earlier draw left. vs11_d1rgb2, which writes
    c7 = (0.6, 0, 0, 0.5) under .xyz, gives f = 0.75 and v1 = (0.6, 0, 0, 0.75) (runs 12, 14 and 15; v1 in run 15),
    where 0.75 matches the .w that earlier draws' full writes of c6 left, not its own source's 0.5; vs11_d1rgb, which
    writes c6 under .xyz, gives the same 0.75 (and v1.w = 0.75 in run 15), so run 11's reading of it (f = the
    source's .w) is withdrawn. Ours: f = 0 and v1.w = 0 in that case, as for a shader that writes no `oD1`. [OWN;
    this changes the answer the rule gave from run 11 (f = the source's .w, 0.75 for vs11_d1rgb); v1.w = 0 was
    retained. Run 16 shows that WARP's value is the one the previous draw left: vs11_m33only, vs11_m32only and
    vs11_m43only, which write no .w and are drawn after vs11_d1m33 (alpha 0.5), give f = 0.5 and v1.w = 0.5] A write
    that does not run (inside a vs_2_x branch, call or loop that does not run) changes nothing, masked or not. [WIN
    for the masked write: vs20_d1mif, b0 `FALSE`, run 15] A shader whose only `oD1` write sits in such a branch still
    takes f from `oD1`.w; with the branch not run Windows again defines no value (vs20_d1if, `oD1` = c6 and a blue
    `oD0` written only inside `if b0`: with b0 `FALSE` the pixel is green, so the branch did not run, and f = 0.75,
    matching the value earlier draws left; with b0 `TRUE` the pixel is blue and f = 0.75 from c6; runs 14 and 15).
    Ours: f = 0. [OWN, as retained before; WIN for b0 `TRUE`] A predicated write changes only the components that its
    mask names and whose predicate lane (after the predicate swizzle) is true, so a predicated write under .xyz
    changes no .w. [The mask: as above; the lanes: NEEDS-SOURCE, retained. vs2x_d1pred0 and vs2x_d1pred1 drew nothing
    on any record of runs 15 and 18: `CreateVertexShader` refused both with `D3DERR_INVALIDCALL` ("# FOG shaders4="),
    although the device's `VS20Caps` report `D3DVS20CAPS_PREDICATION` (0x00000001). Run 18 refused vs2x_setp (setp
    alone, no predicated write) and vs2x_predtmp (a predicated write of a temporary register) the same way on all
    four records ("# FOG shaders7="), so the refusal comes with setp itself. Run 21 (43378575736,
    WIN-ffprobe4-r21a-*, four records) accepts vs2x_plain, the same vs_2_x version token without setp ("# FOG
    shaders8=00000000"), and it draws with f = 0.5 and v1.w = 0.5, so the version token is not the cause; whether
    WARP refuses setp or the probe's setp encoding is wrong is still open (the tokens follow Microsoft's "setp_comp -
    vs" and "Shader Code Format" pages); Run 23 (43392361532, WIN-ffprobe4-r23a-*, four records with the same "# FOG
    hlsl" lines) compiled four shaders with Microsoft's D3DCompile from the runner's d3dcompiler_47.dll (vs_2_a and
    vs_3_0 with an "if" marked [predicate], vs_2_a with [flatten] and with a select): the compiler emits no setp and
    no predicated instruction for any of them (it warns that [predicate] is unknown; its valid attributes are branch
    and flatten), `CreateVertexShader` accepts all four, and the vs_2_a ones draw f = 0.75 (the c6 write ran). So
    Microsoft's compiler gave no setp to compare with ours, and whether WARP refuses setp or the probe's encoding is
    wrong stays open. What would settle it: a setp token stream from an assembler, or a record from a GPU driver that
    offers predication; no further probe is planned before v1 (13 Nov 2026), so the lanes keep the retained answer]
    An instruction whose required mask leaves out .w writes `oD1` and hands on nothing: m3x2 (.xy), m3x3 and m4x3
    (.xyz) leave the destination's .w unaffected, so f is the .w of the last earlier write that ran, or 0 with none
    (OWN, as above), and the alpha a pixel shader reads is that earlier write's too. sincos and crs never write
    `oD1`: Microsoft requires a temporary register as their destination. `CreateVertexShader` refuses a shader whose
    crs names `oD1` with `D3DERR_INVALIDCALL` (run 18, below), and one whose sincos names `oD1` the same way
    (NEEDS-SOURCE, retained). [MS "m3x3 - vs": "leaving the other element of the destination register (dest.w)
    unaffected", and the same for m3x2 and m4x3; MS "sincos - vs": the destination "has to be a Temporary Register";
    MS "crs - vs": "dest must be a temporary register". WIN: run 16 (43335208628, WIN-ffprobe4-r16-*, four records
    with the same step 7 lines), set (12) step 7, vertex modes `NONE` and `LINEAR` and ps20_v1 with fog off:
    vs11_d1m33 (a full write of c7, alpha 0.5, then m3x3 under .xyz of v0 by c9 to c11) gives f = 0.5 and v1 = (0.5,
    0, 0.5, 0.5); vs11_m33only, vs11_m32only and vs11_m43only (the matrix write alone) give f = 0.5 and v1.w = 0.5,
    the .w the previous draw left (our answer there: 0, as above); m3x2 also leaves .z as the previous draw left it
    (v1.z = 0.5), and m4x3 writes .z (v1.z = 1); run 18 (43345953811, WIN-ffprobe4-r18-*, four records): vs20_crs_d1,
    a full write of alpha 0.5 and then crs under .xyz, refused with `D3DERR_INVALIDCALL` ("# FOG shaders6=")] "Writes
    `oFog`" is decided from the program text, not from what ran: an instruction that writes `oFog` counts even inside
    a vs_2_x branch, call or loop that does not run. [WIN: run 11 (WIN-ffprobe4-r11-*, four records), vs20_fogif
    (`oFog` = c4.x = 0.25 written only inside `if b0`, `oD1` alpha 0.75) gives f = 0.25 with b0 `FALSE` and with b0
    `TRUE`, never the `oD1` alpha; runs 12, 14 and 15 (WIN-ffprobe4-r12-*, -r14-* and -r15-*, four records each), set
    (12) step 7, vs20_fogif2] When that write does not run, Windows defines no value: vs20_fogif2 (`oFog` = c7.x =
    0.6 and a blue `oD0` written only inside `if b0`, `oD1` alpha 0.75 outside it) gives, with b0 `FALSE`, a green
    pixel (the branch did not run) with f = 0.25, matching the `oFog` that earlier draws (vs20_fogif, vs11_fogf)
    left, and with b0 `TRUE` a blue one with f = 0.6. Ours: f = 1, no fog. [OWN, as retained before; WIN for b0
    `TRUE`] WARP's f there is the one the previous draw left: vs20_fogif2 with b0 `FALSE` drawn right after the b0
    `TRUE` draw gives f = 0.6 (the green pixel fogged to 0xff669900 under `LINEAR` vertex fog), where the first b0
    `FALSE` draw gave 0.25. [WIN: run 18, four records; it confirms that Windows defines no value here, so ours stays
    OWN]
- FG-7. Pixel fog: f is FG-3 with `FOGTABLEMODE`'s formula per pixel, with d one of:
  - FG-7a. Eye-relative depth (w-fog) when the `PROJECTION` matrix's fourth column is not (0, 0, 0, 1): d is the
    pixel's w (1 / rhw), START and END in camera space. This holds for pre-transformed vertices and with a vertex
    shader too, since Direct3D reads the projection matrix even when it does not transform. Whether the device
    reports `D3DPRASTERCAPS_WFOG` is section P's. [MS "Pixel Fog", "Eye-Relative vs. Z-Based Depth"; WIN for
    pre-transformed vertices (set (12) step 4: z 0.3 and rhw 0.2 give d = 5 under a perspective projection, and d = z
    = 0.3 under the identity, FG-7b), which changes build A's answer (z); vertex shaders: NEEDS-SOURCE, retained: as
    written]
  - FG-7b. Z-based depth when that column is (0, 0, 0, 1): d is the pixel's device z (0 at the near plane, 1 at the
    far), START and END in device space 0 to 1. [MS "Pixel Fog", "Fog Parameters". Microsoft notes that "software
    devices always use z" and that the formulas "are driver-specific"; our device is a HAL device]
  - FG-7c. The z of FG-7b is the interpolated z / w of the vertex stage's output (for pre-transformed vertices,
    the vertex's own z), not clamped to 0 to 1, without the depth bias and without the viewport's `MinZ`/`MaxZ`
    mapping. [OWN: Microsoft leaves pixel fog's depth to the driver]
- FG-8. Fog and pixel shaders. Fog (vertex or pixel) is applied to `oC0` after a ps_1_1 to ps_2_x shader, and to
  the colour after the fixed-function stages; it is not applied after a ps_3_0 shader. [MS "Fog": "Fog blending is
  controlled by render states; it is not part of the programmable pixel pipeline"; WIN: applied after ps_2_0 and not
  after ps_3_0, set (12) steps 7 and 8]
- FG-9. The specular colour a ps_1_x or ps_2_x shader reads (v1). With a vs_1_1 to vs_2_x shader, v1.w is the alpha
  the shader writes to `oD1`, with fog on and with fog off alike, so fog off changes nothing here (FG-2), and
  `oFog` does not reach v1. [WIN: run 9 and run 11 (WIN-ffprobe4-r11-*, four records), set (12) step 7, vertex
  modes `NONE` and `LINEAR` and fog off: an `oD1` alpha of 0.75 gives v1.w = 0.75 both from vs11_nofog
  and from vs11_fogf, which also writes `oFog` = 0.25, on WARP, which reports
  `D3DPMISCCAPS_FOGANDSPECULARALPHA`. Microsoft's "Fog Color" says v1.w is 0 here for a device with that cap, and
  oFog for one without it if the shader writes `oFog`; the record is followed] With the fixed-function vertex
  pipeline, v1.w is the vertex's specular alpha with fog off, under vertex fog and under table fog. [WIN: run 11
  (WIN-ffprobe4-r11-*, four records), set (12) step 10, specular alpha 0.25 at z 0.5 gives v1.w = 0.25 in all three,
  while vertex and table LINEAR each fog the pixel with f = 0.5. This changes the answer taken from Microsoft's "Fog
  Color" for vertex fog ("v1.w ... equals the value set in fog renderstate"); the record is followed] vs_3_0 has
  neither `oD1` nor `oFog`: v1 is the output the pixel shader's declaration matches.
- FG-T. Tests: FG-2 on every path; FG-3's three formulas at d = start, end and between, and the clamp; FG-3a; FG-4
  with a fog colour whose alpha is not 0; FG-5 with both modes set; FG-6a with range off and on and a non-identity
  `VIEW`; FG-6b to FG-6d; FG-6e case by case: vs11_d1two (f = 0.5, v1.w = 0.5; fails on the old f = 0.75), vs20_d1mif
  with b0 FALSE and TRUE (0.5), vs11_d1rgb and vs11_d1rgb2 with no earlier .w write in the shader (f = 0 and v1.w =
  0; fails on the old f = 0.75 for vs11_d1rgb), vs20_d1if (b0 FALSE f = 0, TRUE f = 0.75), vs20_fogif and vs20_fogif2
  (b0 FALSE f = 0.25 and 1, the OWN value; TRUE 0.25 and 0.6), vs11_nod1 (0); vs20_crs_d1 (`CreateVertexShader`
  `D3DERR_INVALIDCALL`); vs11_d1m33 (f = 0.5, v1 = (0.5, 0, 0.5, 0.5)) and the three matrix-only shaders with no
  earlier .w write (f = 0, v1.w = 0, the OWN value); FG-7a with a perspective projection and pre-transformed
  vertices; FG-7b with an affine projection; FG-8 per shader version; FG-9's three cases. Each answer as set (12)
  records it on WARP.

## P. Device caps (added 12 Nov 2026)

What `IDirect3D9::GetDeviceCaps` and `IDirect3DDevice9::GetDeviceCaps` answer for adapter 0 and
`D3DDEVTYPE_HAL`, and the Direct3D 8 face's `D3DCAPS8`. Caps describe this device: a value is right when the
device implements what it advertises, so most answers are OWN, each checked against Microsoft's meaning of the field
(MS "D3DCAPS9", "D3DVSHADERCAPS2_0", "D3DPSHADERCAPS2_0") and compared with Windows' WARP device (capsprobe, run 9,
records WIN-capsprobe-*; caps8probe, runs 9 and 11, WIN-caps8probe-*). No other implementation is a source. Each
field has today's answer (switch off) and the answer of this section; the two differ in sixteen fields (CP-1).

- CP-1. The caps are the table's "P" column, field by field in `D3DCAPS9` order. "=WIN" means WARP's hardware device
  (both runners, both architectures, the same answer) gives the same value; "today" names the answer of before where
  it differs. Bit names are d3d9caps.h's as Microsoft's pages give them. A device created with software or mixed
  vertex processing answers the same caps (OWN; WARP's software device differs in MaxActiveLights 255,
  MaxUserClipPlanes 6, MaxVertexBlendMatrixIndex 255, MaxVertexShaderConst 8192, PrimitiveMiscCaps without
  CLIPPLANESCALEDPOINTS and VertexTextureFilterCaps). Other device types answer as today [retained]. An OWN row is
  the device's own claim, derived by CP-1a: the device must implement it, and a value it does not implement is a bug
  against this table, found by CP-T and acceptance's A/B.

| # | field | P | basis |
|---|---|---|---|
| 0 | DeviceType | 1 | =WIN |
| 1 | AdapterOrdinal | 0 | =WIN; the one adapter |
| 2 | Caps | 0 | OWN, CP-1a (c): not READ_SCANLINE (0x20000, "display hardware is capable of returning the current scan line", MS "D3DCAPS9"): no rule of this specification returns a scan line; WARP sets it |
| 3 | Caps2 | 0x60020000 | OWN, CP-1a (b) and (c): FULLSCREENGAMMA (macOS sets a display's gamma table, Apple "CGSetDisplayTransferByTable"), DYNAMICTEXTURES (LK-1: a dynamic texture in `D3DPOOL_DEFAULT` can be locked), CANAUTOGENMIPMAP (Apple `MTLBlitCommandEncoder` "generateMipmaps(for:)"); not CANSHARERESOURCE: no rule shares a resource between devices or processes; WARP has CANSHARERESOURCE, not FULLSCREENGAMMA |
| 4 | Caps3 | 0x320 | ALPHA_FULLSCREEN_FLIP_OR_DISCARD, COPY_TO_VIDMEM and COPY_TO_SYSTEMMEM, =WIN bits; not LINEAR_TO_SRGB_PRESENTATION (0x80), CP-1a (c): no rule converts a linear windowed back buffer to sRGB at `Present`; WARP has it |
| 5 | PresentationIntervals | 0x8000000f | =WIN; IMMEDIATE and ONE to FOUR (section N) |
| 6 | CursorCaps | 0 | =WIN |
| 7 | DevCaps | 0x19aff0 | WARP's bits, =WIN, without CANBLTSYSTONONLOCAL (0x20000), CP-1a (c): Apple GPUs have one unified memory (Apple "Choosing a Resource Storage Mode for Apple GPUs"), so there is no non-local video memory to blit to |
| 8 | PrimitiveMiscCaps | 0x2fcef2 | today 0x2eccf2; WARP's bits, =WIN, with CLIPTLVERTS (0x200: the device draws a pre-transformed vertex as a clip-space position, K-16, and clips it with every other primitive) and FOGANDSPECULARALPHA (0x10000: FG-9 keeps v1.w the specular alpha while fog is on, as WARP, which has the cap, does); not CLIPPLANESCALEDPOINTS (0x100), CP-1a (c): no rule cuts a point larger than one pixel at a user clip plane |
| 9 | RasterCaps | 0x7732190 | today 0x7332191; ZTEST, FOGVERTEX, FOGTABLE, MIPMAPLODBIAS, FOGRANGE, ANISOTROPY, WFOG, ZFOG, SCISSORTEST, SLOPESCALEDEPTHBIAS, DEPTHBIAS and COLORPERSPECTIVE, =WIN bits (COLORPERSPECTIVE, "iterates colors perspective correctly": Metal interpolates fragment inputs with perspective correction unless a shader asks otherwise, Apple "Metal Shading Language Specification", [[center_perspective]] the default); CP-1a (c): not DITHER (no rule dithers), not MULTISAMPLE_TOGGLE (no rule turns multisampling off and on inside a scene with `D3DRS_MULTISAMPLEANTIALIAS`; WARP has it), not ZBUFFERLESSHSR (=WIN) |
| 10 | ZCmpCaps | 0xff | =WIN |
| 11 | SrcBlendCaps | 0x3fff | ZERO to BLENDFACTOR, =WIN bits; not SRCCOLOR2 and INVSRCCOLOR2 (Direct3D 9Ex), CP-1a (c): no rule blends with a second source colour; WARP has them |
| 12 | DestBlendCaps | 0x27ff | as SrcBlendCaps without BOTHSRCALPHA and BOTHINVSRCALPHA, which MS "D3DBLEND" allows only as the source factor; WARP 0xffff |
| 13 | AlphaCmpCaps | 0xff | =WIN |
| 14 | ShadeCaps | 0x84208 | =WIN |
| 15 | TextureCaps | 0x1ecc5 | today 0x1ec85; =WIN: TEXREPEATNOTSCALEDBYSIZE (0x40) is set because the device samples with normalized coordinates and applies the address mode before the coordinates are scaled by the texture size (Metal samplers take normalized coordinates unless told otherwise, Apple `MTLSamplerDescriptor` "normalizedCoordinates"), which is the case MS "D3DCAPS9" describes under MaxTextureRepeat |
| 16 | TextureFilterCaps | 0x7030700 | =WIN |
| 17 | CubeTextureFilterCaps | 0x7030700 | =WIN |
| 18 | VolumeTextureFilterCaps | 0x3030300 | point and linear minification, magnification and mipmap filters, =WIN bits; not MINFANISOTROPIC and MAGFANISOTROPIC, CP-1a (c): no rule filters a volume texture anisotropically and Apple documents anisotropy for no texture type in particular; WARP has them |
| 19 | TextureAddressCaps | 0x3f | =WIN |
| 20 | VolumeTextureAddressCaps | 0x3f | =WIN |
| 21 | LineCaps | 0x1f | TEXTURE, ZTEST, BLEND, ALPHACMP and FOG, =WIN bits; not ANTIALIAS (0x20), CP-1a (c): no rule draws antialiased lines (`D3DRS_ANTIALIASEDLINEENABLE`); WARP has it |
| 22 | MaxTextureWidth | 0x4000 | =WIN |
| 23 | MaxTextureHeight | 0x4000 | =WIN |
| 24 | MaxVolumeExtent | 0x800 | CP-1a (d): 2048, Apple's limit for a 3D texture's width, height and depth on every Apple GPU family, M1 included (Apple "Metal Feature Set Tables"); WARP 16384 |
| 25 | MaxTextureRepeat | 0x2000 | today 0x8000; CP-1a (d), WARP's value, =WIN: Microsoft's description assumes a 27.5 fixed-point coordinate (MS "D3DCAPS9") and Apple gives no range for normalized float coordinates |
| 26 | MaxTextureAspectRatio | 0x4000 | CP-1a (d): Apple's largest 2D texture is 16384 x 16384 on M1 (Metal Feature Set Tables, Apple7) and a 16384 x 1 texture is allowed, so the ratio is the width limit; WARP 8192 |
| 27 | MaxAnisotropy | 0x10 | =WIN |
| 28 | MaxVertexW | 1e+10 | =WIN |
| 29 | GuardBandLeft | -32768 | CP-1a (d): `D3D11_VIEWPORT_BOUNDS_MIN`, the viewport range Microsoft fixes for the Direct3D 10 and later hardware class (MS "Direct3D 11.3 Functional Specification"; clipping in clip space, "or arbitrarily wider range if implementation uses a guard band", its section 15.4); the device clips in clip space, so a coordinate inside this range needs no clipping by the application; WARP -1e8 |
| 30 | GuardBandTop | -32768 | as GuardBandLeft; WARP -1e8 |
| 31 | GuardBandRight | 32767 | today 32768; `D3D11_VIEWPORT_BOUNDS_MAX`, as GuardBandLeft; WARP 1e8 |
| 32 | GuardBandBottom | 32767 | today 32768; as GuardBandRight; WARP 1e8 |
| 33 | ExtentsAdjust | 0 | =WIN |
| 34 | StencilCaps | 0x1ff | =WIN |
| 35 | FVFCaps | 0x100008 | =WIN: 8 texture sets, PSIZE (FV-2) |
| 36 | TextureOpCaps | 0x3ffffff | today 0x3feffff; every D3DTOP, PREMODULATE included now that K-4 specifies it; =WIN |
| 37 | MaxTextureBlendStages | 8 | =WIN |
| 38 | MaxSimultaneousTextures | 8 | =WIN |
| 39 | VertexProcessingCaps | 0x17b | today 0x13b; TWEENING (0x40) added: K-13 implements it; =WIN |
| 40 | MaxActiveLights | 8 | =WIN |
| 41 | MaxUserClipPlanes | 6 | OWN, CP-1a (d): the count section O's rules clip with; WARP 8 (6 on its software device) |
| 42 | MaxVertexBlendMatrices | 4 | today 0, 4 with VMMATE_D3D9_CAPS; K-8 to K-11 blend 4 matrices; =WIN |
| 43 | MaxVertexBlendMatrixIndex | 0 | =WIN; WARP's software device answers 255 |
| 44 | MaxPointSize | 511 | today 256; CP-1a (d): Apple's largest point primitive on every Apple GPU family, 511 (Metal Feature Set Tables); WARP 8192 |
| 45 | MaxPrimitiveCount | 0x7fffff | today 0xffffff; CP-1a (d), WARP's value, =WIN: Apple gives no limit for a draw's primitive count |
| 46 | MaxVertexIndex | 0xffffff | =WIN |
| 47 | MaxStreams | 0x10 | =WIN |
| 48 | MaxStreamStride | 0xffff | today 0x400; CP-1a (d): Apple sets no limit on a vertex buffer layout's stride (Metal Feature Set Tables, "Maximum size of buffer layout descriptor stride: No limit"), and `D3DVERTEXELEMENT9`'s Offset is a WORD (MS), so 65535 bounds every offset a declaration can name; WARP 255 |
| 49 | VertexShaderVersion | 0xfffe0300 | =WIN |
| 50 | MaxVertexShaderConst | 0x100 | =WIN; WARP's software device answers 8192 |
| 51 | PixelShaderVersion | 0xffff0300 | =WIN |
| 52 | PixelShader1xMaxValue | FLT_MAX | today 8; =WIN: MS "D3DCAPS9": "within the range that they report to, implementations must allow data to pass through pixel processing unmodified (unclamped)"; the device computes ps_1_x arithmetic in float32 and no rule of this specification clamps it (the section R the row named before is not part of this specification), so it reports float32's range; a rule that clamps ps_1_x arithmetic would set this row to its bound |
| 53 | DevCaps2 | 0x51 | STREAMOFFSET, CAN_STRETCHRECT_FROM_TEXTURES and VERTEXELEMENTSCANSHARESTREAMOFFSET, =WIN bits; not the patch and displacement-map bits (0x2e), CP-1a (c): no rule draws patches or displacement maps; WARP has them |
| 54 | MaxNpatchTessellationLevel | 0 | CP-1a (c): no rule draws N-patches; WARP 1 |
| 55 | Reserved5 | 0 | =WIN |
| 56 | MasterAdapterOrdinal | 0 | =WIN |
| 57 | AdapterOrdinalInGroup | 0 | =WIN |
| 58 | NumberOfAdaptersInGroup | 1 | =WIN |
| 59 | DeclTypes | 0x33f | today 0x322; every type but UDEC3 and DEC3N, which the fixed-function pipeline refuses (CP-2); WARP 0x3ff |
| 60 | NumSimultaneousRTs | 4 | =WIN |
| 61 | StretchRectFilterCaps | 0x3000300 | =WIN |
| 62 | VS20Caps.Caps | 1 | =WIN |
| 63 | VS20Caps.DynamicFlowControlDepth | 0x18 | =WIN |
| 64 | VS20Caps.NumTemps | 0x20 | =WIN |
| 65 | VS20Caps.StaticFlowControlDepth | 4 | =WIN |
| 66 | PS20Caps.Caps | 0x1f | =WIN |
| 67 | PS20Caps.DynamicFlowControlDepth | 0x18 | =WIN |
| 68 | PS20Caps.NumTemps | 0x20 | =WIN |
| 69 | PS20Caps.StaticFlowControlDepth | 4 | =WIN |
| 70 | PS20Caps.NumInstructionSlots | 0x200 | =WIN |
| 71 | VertexTextureFilterCaps | 0 | CP-1a (c): the device fetches textures in vertex shaders only under `VMMATE_D3D9_COMPAT` (new behaviour stays off by default), so without it it advertises no vertex texture filter; with the switch 0x3030300 (point and linear), =WIN |
| 72 | MaxVShaderInstructionsExecuted | 0xffffffff | today 0xffff; CP-1a (d), WARP's value, =WIN: Apple gives no limit on the instructions a shader runs |
| 73 | MaxPShaderInstructionsExecuted | 0xffffffff | today 0xffff; as MaxVShaderInstructionsExecuted, =WIN |
| 74 | MaxVertexShader30InstructionSlots | 0x8000 | =WIN |
| 75 | MaxPixelShader30InstructionSlots | 0x8000 | =WIN |

- CP-1a. How an OWN row is derived (added 13 Nov 2026 on the audit; each OWN row's basis names its case):
  (a) a bit or value equal to WARP's hardware device's is =WIN; (b) a capability WARP lacks is set only when a rule
  of this specification makes the device do what Microsoft's description of the bit says, or Apple's documentation
  shows that the platform does it, and the row names that rule or page; (c) a capability WARP has is cleared only when
  no rule makes the device do it, and the row says so; (d) a numeric limit is Apple's documented limit for the M1
  baseline (Apple "Metal Feature Set Tables", the edition of 23 Oct 2026, sha256 1ef9b5528c7d0080..., the Apple7
  column), a rule's count, or Microsoft's own bound for the field, and where none of them gives a number the row
  takes WARP's value. A derivation does not look at the value used before; where it gives another value, the row
  says "today" and the device changes its answer. Section T's `D3DCAPS8` (CP-5) follows these rows.
- CP-1b. Point size. The device clamps each point's size (`D3DRS_POINTSIZE`, or the vertex's `PSIZE` or the shader's
  `oPts`) to the range from `D3DRS_POINTSIZE_MIN` to the lower of `D3DRS_POINTSIZE_MAX` and the `MaxPointSize` it
  advertises in its switch state: 511 with `VMMATE_D3D9_CAPS=1` and 256 without (CP-1 row 44). `SetRenderState` of
  `D3DRS_POINTSIZE_MAX` above `MaxPointSize` returns `D3D_OK` and stores the value, and the draw clamps at
  `MaxPointSize`. A new device's `D3DRS_POINTSIZE_MAX` is its `MaxPointSize`: 511.0 (0x43FF8000) with the switch and
  256.0 (0x43800000) without, and `Reset` restores it; `D3DRS_POINTSIZE` and `D3DRS_POINTSIZE_MIN` start at 1.0 on
  the Direct3D 9 face. The Direct3D 8 face takes only `D3DRS_POINTSIZE_MAX`'s default from this rule (through F8-8);
  its `D3DRS_POINTSIZE_MIN` starts at 0.0, F8-8's exception from Microsoft's Direct3D 8 text, and `D3DCAPS8`'s
  `MaxPointSize` comes from the same row (CP-5). [MS "D3DRENDERSTATETYPE" (the MicrosoftDocs win32 source, sha256
  7f194a76b4fd2e0b...): POINTSIZE_MAX is "the maximum size to which point sprites will be clamped. The value must be
  less than or equal to the MaxPointSize member of D3DCAPS9 ... The default value is 64."; MS "D3DCAPS9":
  MaxPointSize is the "Maximum size of a point primitive". OWN: the stored value above the cap; the clamp, as CP-1
  says a value the device advertises is one it implements. WIN for the defaults: WP-29 (6) (e), run 21 (43378575736;
  WIN-declprobe-r21a-x64-x86_64, -x64-i686 and -arm64-i686, the three complete records, with the same lines):
  `POINTSIZE` and `POINTSIZE_MIN` 1.0, and `POINTSIZE_MAX` 8192.0 (0x46000000), WARP's own `MaxPointSize`, not
  Microsoft's 64; this follows the runtime and changes the answer written before (64.0). A single device does not
  tell a default that follows the cap from a constant 8192: OWN that it follows the cap, since Microsoft requires
  `POINTSIZE_MAX` to be at most `MaxPointSize`. That `Reset` restores it: NEEDS-SOURCE, retained]
- CP-2. `DeclTypes` names every declaration type both pipelines fetch: `UBYTE4`, `UBYTE4N`,
  `SHORT2N`, `SHORT4N`, `USHORT2N`, `USHORT4N`, `FLOAT16_2`, `FLOAT16_4` (0x33f). `UDEC3`
  and `DEC3N` stay unadvertised: the fixed-function pipeline refuses them, while a vertex shader that uses them
  anyway gets them unpacked (OWN). [MS "D3DDTCAPS"; WARP advertises all ten (0x3ff)]
- CP-3. Vertex blending: `MaxVertexBlendMatrices` 4 (K-8 to K-11), `MaxVertexBlendMatrixIndex` 0, so an
  application that reads the caps uses no indexed blending on this device; K-12 still serves one that does. [WIN:
  WARP's hardware device, 4 and 0]
- CP-4. The switch. `VMMATE_D3D9_CAPS=1` gives this section's caps; without it the device answers today's caps
  (the "today" values in CP-1's table, the others unchanged), and the Direct3D 8 face answers today's CP-5. The
  switch's other effects (ATI1N and ATI2N as formats) are section O's. The lead's plan makes the section's caps the
  default when the unit merges, with an A/B of both answers in acceptance.
- CP-5. Direct3D 8. `D3DCAPS8` is the first 53 dwords of CP-1's caps (up to `PixelShader1xMaxValue`, D3DCAPS8's
  `MaxPixelShaderValue`), changed as WARP's Direct3D 8 answer differs from its Direct3D 9 one: `Caps2` without
  CANAUTOGENMIPMAP and CANSHARERESOURCE (0xc0000000) and with CANRENDERWINDOWED (0x80000); `Caps3` without
  COPY_TO_VIDMEM and COPY_TO_SYSTEMMEM (0x300); `DevCaps` with TEXTURENONLOCALVIDMEM (0x1000); `PrimitiveMiscCaps`
  without the bits from INDEPENDENTWRITEMASKS up (0x2fc000); `RasterCaps` without SCISSORTEST, SLOPESCALEDEPTHBIAS,
  DEPTHBIAS and MULTISAMPLE_TOGGLE (0xf000000); `SrcBlendCaps` and `DestBlendCaps` without BLENDFACTOR, SRCCOLOR2 and
  INVSRCCOLOR2 (0xe000); `LineCaps` without ANTIALIAS (0x20); `StencilCaps` without TWOSIDED (0x100);
  `VertexProcessingCaps` without TEXGEN_SPHEREMAP (0x100); `VertexShaderVersion` at most 1.1 and `PixelShaderVersion`
  at most 1.4; `PresentationIntervals` as Direct3D 9's (0x8000000f). [WIN: runs 9 and 11, WIN-caps8probe-*-i686
  against WIN-capsprobe-*-i686, both runners, the same differences; MS DirectX 8.1 "D3DCAPS8". Today's answer copies
  the 53 dwords, clamps the versions and answers IMMEDIATE and ONE alone. The clamp, in both switch states:
  `VertexShaderVersion` is the lower of CP-1's value and 0xFFFE0101 (1.1) and `PixelShaderVersion` the lower of
  CP-1's value and 0xFFFF0104 (1.4), so a device whose Direct3D 9 caps say 3.0 answers 1.1 and 1.4, as WARP's
  Direct3D 8 answer does (0xfffe0101 and 0xffff0104 beside 3.0 in its Direct3D 9 caps; WIN, the same records).
  Today's switch-off answer gives the same two values: 0xfffe0101 and 0xffff0104, with `PresentationIntervals`
  0x80000001 (IMMEDIATE and ONE alone), for x86-64 on the ARM64EC build and for x86 under WoW64 alike (TODAY:
  caps8probe on the reference engine ref1 r51 with main 8f86878cc's DLLs,
  `VMMATE_D3D9_CAPS` unset, 13 Nov 2026; it confirms the
  retained clamp for this device). On Windows a 64-bit process gets no `IDirect3D8` (run 9). Whether Windows'
  d3d8.dll or WARP's driver makes these changes the records cannot tell; NEEDS-SOURCE, retained: as written, for this
  device too]
- CP-T. Tests: CP-1 for every field with the switch on and off (P and today); CP-1's software-vertex-processing
  device; CP-2 and CP-3 as part of CP-1; CP-4 per switch state; CP-5 per changed field and the 53-dword prefix.
  CP-1b: a point drawn with `D3DRS_POINTSIZE` 1000 is clamped at 256 without the switch and 511 with it, and a new
  device's `D3DRS_POINTSIZE_MAX` reads 256.0 and 511.0 (fails on the old 256.0 with the switch).

## Q. FVF codes and vertex declarations (added 12 Nov 2026)

These rules replace the earlier port's statements in `crates/vmmate-d3d9/src/fvf.rs`: `from_fvf` and `fvf_stride`
(the declaration of an FVF code; `from_fvf` followed another implementation's conversion and is redacted,
with the unit test of its blend declarations), `to_fvf` (the FVF of a declaration) and
`parse_decl` with `DeclError` (what `CreateVertexDeclaration` accepts). Microsoft's pages, by title, all
"(Direct3D 9)": "D3DFVF", "D3DFVF_TEXCOORDSIZEN", "Fixed Function FVF Codes", "Mapping FVF Codes to a Direct3D 9
Declaration", "Mapping between a Direct3D Declaration and FVF Codes", "D3DDECLTYPE", "D3DDECLUSAGE",
"D3DDECLMETHOD", "D3DVERTEXELEMENT9" and "D3DDECL_END", and the `IDirect3DDevice9` pages of `SetFVF`, `GetFVF`,
`CreateVertexDeclaration`, `SetVertexDeclaration` and `GetVertexDeclaration`. Where Microsoft is silent, the rule
is NEEDS-SOURCE and keeps today's answer, which was read from the current code's results, not from its text. WP-29
(3) (capsprobe, run 9) records FV-2 and part of FV-3 for 27 codes; WP-29 (4) (declprobe, runs 14 and 15:
GitHub Actions runs 43310492888 and 43317390128 of 12 Nov 2026, on the runner images and WARP builds named at the top
of this file; `d3d9.dll` 10.0.26100.33648 for x86-64 and 10.0.26100.33296 for x86 on the x64 runner, 10.0.26100.9549
for both on the Arm64 runner) records the rest of FV-3 and FV-3a, FV-4, FV-5 and FV-6. Run 15 repeats run 14's cases
and adds ten; on each run the four records (x64 and Arm64 runner, x86-64 and x86 build) give the same lines apart
from pointer values, and run 14's lines equal run 15's for the cases both hold. Run 18 ran WP-29 (5).
WP-29 (6) holds the cases still open.

- FV-1. The bits of an FVF code. Position (`D3DFVF_POSITION_MASK` 0x400E): `XYZ` 0x002, `XYZRHW` 0x004, `XYZB1` to
  `XYZB5` 0x006, 0x008, 0x00A, 0x00C, 0x00E, `XYZW` 0x4002. `NORMAL` 0x010, `PSIZE` 0x020, `DIFFUSE` 0x040,
  `SPECULAR` 0x080. The texture coordinate count is bits 8-11 (`TEXCOUNT_MASK` 0x0F00, `TEXCOUNT_SHIFT` 8).
  `LASTBETA_UBYTE4` 0x1000, `LASTBETA_D3DCOLOR` 0x8000. Set n's size is the two bits at 16 + 2n: 0 two floats, 1
  three, 2 four, 3 one. Reserved: `RESERVED0` 0x0001 and `RESERVED2` 0x6000, whose 0x4000 bit is part of `XYZW`.
  [MS "D3DFVF", "D3DFVF_TEXCOORDSIZEN" and the d3d9types.h values]
- FV-2. The declaration an FVF code stands for (what `GetVertexDeclaration` returns after `SetFVF`, and what both
  pipelines read): stream 0, method `DEFAULT`, each element at the offset where the previous one ends, in this
  order:
  1. Position: `XYZ` `FLOAT3` `POSITION` 0; `XYZRHW` `FLOAT4` `POSITIONT` 0; `XYZW` `FLOAT4` `POSITION` 0; `XYZBn`
     `FLOAT3` `POSITION` 0 followed by the betas of FV-2a.
     A code with no position bits (position field 0 and the 0x4000 bit clear) has no position element: the first
     element present starts at offset 0. With the 0x4000 bit set and a position field other than `XYZW` (0x4002),
     FV-3 item 1 applies. [MS "Mapping FVF Codes to a Direct3D 9 Declaration" maps each element from its own flag;
     WIN that the declaration exists: WP-29 (4), runs 14 and 15, `DIFFUSE` (0x040: `D3DCOLOR` `COLOR` 0 at 0) and
     `NORMAL | TEX1` (0x110: `FLOAT3` `NORMAL` 0 at 0, `FLOAT2` `TEXCOORD` 0 at 12), each with `SetFVF` `D3D_OK` and
     `GetFVF` the code]
  2. `NORMAL`: `FLOAT3` `NORMAL` 0.
  3. `PSIZE`: `FLOAT1` `PSIZE` 0.
  4. `DIFFUSE`: `D3DCOLOR` `COLOR` 0.
  5. `SPECULAR`: `D3DCOLOR` `COLOR` 1.
  6. One element per texture coordinate set n = 0 to count - 1: `FLOATm` `TEXCOORD` n, m from FV-1's size bits.

  The stride is the sum of the sizes (`FLOATm` 4m bytes, `D3DCOLOR` and `UBYTE4` 4 bytes). [MS "Mapping FVF Codes to
  a Direct3D 9 Declaration" (each element); the order: MS "Fixed Function FVF Codes" ("position, vertex blending
  weights, normal, colors, and the number and format of texture coordinates", and its two `BLENDVERTEX` samples); WIN
  for the order, `PSIZE` after the position and before `DIFFUSE`, and the offsets: WP-29 (3), run 9, 27 codes on four
  records; `PSIZE` after `NORMAL` (0x0032: `NORMAL` at 12, `PSIZE` at 24): WP-29 (5), run 18, four records; it
  confirms the answer retained before]
- FV-2a. The betas of `XYZBn`. Without a `LASTBETA` flag: n = 1 to 4, `FLOATn` `BLENDWEIGHT` 0; n = 5, `FLOAT4`
  `BLENDWEIGHT` 0 and `FLOAT1` `BLENDINDICES` 0. With `LASTBETA_UBYTE4` (`LASTBETA_D3DCOLOR`): `FLOAT(n-1)`
  `BLENDWEIGHT` 0, then `UBYTE4` (`D3DCOLOR`) `BLENDINDICES` 0; for n = 1 there is no `BLENDWEIGHT` element. [MS
  "Mapping FVF Codes to a Direct3D 9 Declaration"; WIN that n = 1 has no weight element and for `XYZB4` and `XYZB5`
  with each flag (WP-29 (3), run 9)] One exception, where Microsoft's table gives `FLOAT1` and `D3DCOLOR`: `XYZB2 |
  LASTBETA_D3DCOLOR` (0x8008) is a `D3DCOLOR` `BLENDWEIGHT` 0 at offset 12 and a `UBYTE4` `BLENDINDICES` 0 at 16
  (stride 20). [WIN: WP-29 (4), runs 14 and 15; it confirms the answer retained before] Both flags at once
  (`LASTBETA_UBYTE4 | LASTBETA_D3DCOLOR`, 0x9000) with `XYZBn` give the `UBYTE4` form, as `LASTBETA_UBYTE4` alone
  does: `XYZB1` (0x9006) a `UBYTE4` `BLENDINDICES` 0 at 12; `XYZB2` (0x9008) `FLOAT1` `BLENDWEIGHT` 0 at 12 and
  `UBYTE4` `BLENDINDICES` 0 at 16; `XYZB4` (0x900C) `FLOAT3` `BLENDWEIGHT` 0 at 12 and `UBYTE4` `BLENDINDICES` 0 at
  24; `XYZB5` (0x900E) `FLOAT4` `BLENDWEIGHT` 0 at 12 and `UBYTE4` `BLENDINDICES` 0 at 28; each with `SetFVF`
  `D3D_OK` and `GetFVF` the code. [Microsoft's table names one flag at a time and says nothing of both; WIN: WP-29
  (4), runs 14 and 15; it confirms the answer retained before] `XYZB3` with both flags (0x900A) gives `FLOAT2`
  `BLENDWEIGHT` 0 at 12 and `UBYTE4` `BLENDINDICES` 0 at 20, with `SetFVF` `D3D_OK` and `GetFVF` the code. [WIN:
  WP-29 (5), run 18; it confirms the answer retained before]
- FV-2b. A `LASTBETA` flag without an `XYZBn` position is ignored and FV-2 applies to the rest. [WIN for `XYZ |
  LASTBETA_UBYTE4` (WP-29 (3), run 9) and for `XYZW | LASTBETA_UBYTE4` (0x5002: one `FLOAT4` `POSITION` 0 at 0; WP-29
  (4), runs 14 and 15)]
- FV-3. Codes Microsoft does not allow. Microsoft says `XYZRHW` "cannot be used with" `NORMAL` (MS "D3DFVF"; "Fixed
  Function FVF Codes": "The reciprocal homogeneous W (RHW) and vertex normal fields are mutually exclusive") and
  calls `RESERVED0` and `RESERVED2` reserved (FV-1), and names no result. For every code below `SetFVF` returns
  `D3D_OK` and `GetFVF` returns the code (FV-6). [WIN: WP-29 (3), run 9, and WP-29 (4), runs 14 and 15, on four
  records each]
  1. A position field with the 0x4000 bit and a value other than 0x002 (0x4000 itself, and 0x4004 to 0x400E) makes no
     position element and no betas; the code's other fields still make their elements by FV-2, the first at offset 0.
     So 0x4000, 0x4004 and 0x400E alone give a declaration with no elements (`GetDeclaration` counts 1, the end
     marker; stride 0, so a draw fetches nothing), and 0x4040 (0x4000 with `DIFFUSE`) gives one `D3DCOLOR` `COLOR` 0
     at offset 0. [WIN: WP-29 (4), runs 14 and 15; 0x4040 changes the answer retained before, which gave it no
     elements] Other fields behave the same: 0x4014 (0x4004 with `NORMAL`) gives one `FLOAT3` `NORMAL` 0 at 0, and
     0x410E (0x400E with one texture set) one `FLOAT2` `TEXCOORD` 0 at 0. [WIN: WP-29 (5), run 18; it confirms the
     answer retained before]
  2. The 0x2000 bit (`RESERVED2` without its 0x4000 bit) adds a `FLOAT1` `FOG` 0 element: `XYZ | 0x2000` (0x2002)
     gives `FLOAT3` `POSITION` 0 at 0 and `FLOAT1` `FOG` 0 at 12 (stride 16). [WIN: WP-29 (4), runs 14 and 15; this
     changes the answer retained before, which ignored the bit] Among the other elements it comes after the colours
     and before the texture sets: 0x21F2 (`XYZ`, `NORMAL`, `PSIZE`, `DIFFUSE`, `SPECULAR`, one texture set and the
     bit) gives the position at 0, `NORMAL` 0 at 12, `PSIZE` 0 at 24, `COLOR` 0 at 28, `COLOR` 1 at 32, `FOG` 0 at 36
     and `FLOAT2` `TEXCOORD` 0 at 40 (stride 48); 0x2008 (`XYZB2` and the bit) gives the position, `FLOAT2`
     `BLENDWEIGHT` 0 at 12 and `FOG` 0 at 20; 0x6002 (`XYZW` and the bit) gives `FLOAT4` `POSITION` 0 at 0 and `FOG`
     0 at 16. [WIN: WP-29 (5), run 18, four records; this changes the answer retained before, which put `FOG`
     directly after the betas, before `NORMAL`; 0x2008 and 0x6002 confirm it]
  3. `XYZRHW` with `NORMAL` gives both elements. [WIN: run 9]
  4. A texture count above 8 gives that many sets (9 to 15), the sets beyond eight two floats each, as they have no
     size bits: count 9 with `XYZ` (0x0902) gives nine `FLOAT2` sets at offsets 12 to 76, count 15 gives fifteen at
     12 to 124 (which changes the earlier port's eight). [WIN: run 9 for count 15, WP-29 (4), runs 14 and 15 for
     count 9]
  5. `RESERVED0` (0x0001) is ignored: 0x0003 gives `XYZ`'s declaration. The size bits of sets beyond the count are
     ignored: `XYZ | 0x80000000` gives `XYZ`'s declaration, and `XYZ | TEX1 | TEXCOORDSIZE3(1)` (0x40102) one
     `FLOAT2` `TEXCOORD` 0 at 12. [WIN: run 9, and WP-29 (4), runs 14 and 15]
- FV-3a. `SetFVF(0)` returns `D3D_OK`; `GetFVF` then returns 0, and `GetVertexDeclaration` returns a declaration with
  no elements (`GetDeclaration` counts 1, the end marker alone), so a draw fetches nothing. [WIN: WP-29 (4), runs 14
  and 15, `SetFVF(0)` after `SetFVF(XYZ | DIFFUSE)`; this changes the answer retained before, which left the
  declaration and `GetFVF` as they were] Whether that declaration is a new object at each call is not specified.
  `GetFVF` on a new device returns 0, and `GetVertexDeclaration` returns `D3D_OK` with a null declaration.
  `SetVertexDeclaration(NULL)` after `SetFVF(XYZ)` returns `D3D_OK`; `GetFVF` then returns 0 and
  `GetVertexDeclaration` a null declaration. [WIN: WP-29 (5), run 18 (`NEWDEV`, `DECLNULL`); it confirms the `GetFVF`
  answers retained before, and states the declaration] While a state block records, `SetFVF(0)` returns `D3D_OK` and
  records nothing: a block recorded around `SetFVF(0)` alone (`BeginStateBlock` and `EndStateBlock` `D3D_OK`),
  applied (`D3D_OK`) after `SetFVF(XYZ)`, leaves `GetFVF` at 0x002. [WIN: WP-29 (4), run 15, four records; it
  confirms the answer retained before] The apply leaves the current declaration as it was too: `GetVertexDeclaration`
  then returns `XYZ`'s declaration (`GetDeclaration` counts 2). [WIN: WP-29 (5), run 18; it confirms the answer
  retained before]
- FV-4. The FVF of a declaration (`GetFVF` after `SetVertexDeclaration`). Microsoft's table maps `FLOAT3` `POSITION`
  0 to `XYZ`, `FLOAT4` `POSITIONT` 0 to `XYZRHW`, `FLOATn` `BLENDWEIGHT` 0 to `XYZBn`, `UBYTE4` `BLENDINDICES` 0 to
  `XYZB`(weights + 1), `FLOAT3` `NORMAL` 0, `FLOAT1` `PSIZE` 0, `D3DCOLOR` `COLOR` 0 and 1 to `NORMAL`, `PSIZE`,
  `DIFFUSE` and `SPECULAR`, `FLOATm` `TEXCOORD` n to `TEXCOORDSIZEm(n)`, and `POSITION` 1 and `NORMAL` 1 to "N/A".
  [MS "Mapping between a Direct3D Declaration and FVF Codes"] The runtime's answers follow; the probe called
  `SetFVF(XYZ)` before each `SetVertexDeclaration`, which returned `D3D_OK` for every declaration. All elements below
  are on stream 0 with method `DEFAULT`, the first at offset 0 and each where the previous one ends unless the item
  says otherwise. [WIN: WP-29 (4), runs 14 and 15, four records each, unless the item says otherwise]
  1. Microsoft's table, the codes OR'd, with the count of texture sets: `FLOAT3` `POSITION` 0 and `FLOAT3` `NORMAL` 0
     give 0x012; the position, `FLOAT1` `PSIZE` 0 and `D3DCOLOR` `COLOR` 0 and 1 give 0x0E2; the position and two
     `FLOAT2` sets 0x202; the position, a `FLOAT1` set 0 and a `FLOAT4` set 1 give 0xB0202; `FLOAT4` `POSITIONT` 0
     and `FLOAT3` `NORMAL` 0 give 0x014 (FV-3's code, both fields).
  2. The betas: the position and `FLOAT2` `BLENDWEIGHT` 0 give `XYZB2` (0x008); the position, `FLOAT1` `BLENDWEIGHT`
     0 and `UBYTE4` `BLENDINDICES` 0 give `XYZB2 | LASTBETA_UBYTE4` (0x1008); the position, `FLOAT1` `BLENDWEIGHT` 0
     and `D3DCOLOR` `BLENDINDICES` 0 give `XYZB2 | LASTBETA_D3DCOLOR` (0x8008); the position and `UBYTE4`
     `BLENDINDICES` 0 alone give `XYZB1 | LASTBETA_UBYTE4` (0x1006). So a `BLENDINDICES` element counts as one more
     beta and sets the `LASTBETA` flag of its type. [WIN; this changes the answer retained before, which gave 0 for
     any declaration with a `BLENDWEIGHT` or `BLENDINDICES` element] The position with `FLOAT1`, `FLOAT3` or `FLOAT4`
     `BLENDWEIGHT` 0 alone gives `XYZB1` (0x006), `XYZB3` (0x00A) or `XYZB4` (0x00C); with `FLOAT4` weights and
     `UBYTE4` `BLENDINDICES` 0 at 28, `XYZB5 | LASTBETA_UBYTE4` (0x100E). FV-2a's exception declaration (`D3DCOLOR`
     `BLENDWEIGHT` 0 at 12, `UBYTE4` `BLENDINDICES` 0 at 16) gives 0, although `SetFVF(0x8008)` makes that
     declaration. [WIN: WP-29 (5), run 18; it confirms the answers retained before] Betas beside an `XYZRHW` position
     (`FLOAT4` `POSITIONT` 0 with a `BLENDWEIGHT` or `BLENDINDICES` element) give 0. Microsoft's table maps the betas
     to `XYZBn`, which is itself a position value, and `XYZRHW` is another value of the same position field (MS
     "D3DFVF": `XYZRHW`, `XYZB1` to `XYZB5` and `XYZW` share `D3DFVF_POSITION_MASK`), so no FVF code holds both, and
     the betas are not left out as item 4's "N/A" elements are. [WIN: WP-29 (6), run 21 (43378575736;
     WIN-declprobe-r21a-x64-x86_64, -x64-i686 and -arm64-i686, the three complete records, with the same lines):
     `FLOAT4` `POSITIONT` 0 with `FLOAT1` `BLENDWEIGHT` 0, with `UBYTE4` `BLENDINDICES` 0, and with both, each
     created and set with `D3D_OK` and `GetFVF` 0; it confirms the answer retained before]
  3. The order of the elements in the array is not compared: the position, `D3DCOLOR` `COLOR` 0 at 12 and `FLOAT3`
     `NORMAL` 0 at 16 give 0x052. Each element must start where the previous one in the array ends: the position and
     `FLOAT3` `NORMAL` 0 at 16 (a gap of 4 bytes) give 0, and the position, `D3DCOLOR` `COLOR` 0 at 16 and `FLOAT1`
     `PSIZE` 0 at 12 (each at FV-2's offset, but listed out of offset order) give 0. [WIN; 0x052 changes the answer
     retained before, which required FV-2's order] The position second (`FLOAT3` `NORMAL` 0 at 0, the position at 12)
     gives 0x012, and texture sets out of index order (`FLOAT2` set 1 at 12, `FLOAT2` set 0 at 20) give 0x202. [WIN:
     WP-29 (5), run 18; it confirms the answer retained before]
  4. An element Microsoft's table marks "N/A", or a texture set after a missing one, is left out and the rest is
     answered: the position and `FLOAT3` `POSITION` 1 at 12 give 0x002; the position and `FLOAT3` `NORMAL` 1 at 12
     give 0x002; the position and a `FLOAT2` `TEXCOORD` 1 at 12, without a set 0, give 0x002 (no texture sets). [WIN;
     this changes the answer retained before, which gave 0] The probe's `SetFVF(XYZ)` before each declaration means
     these three lines alone do not tell the declaration's `XYZ` from a `GetFVF` left as it was; the declarations of
     item 5 answer 0 after the same `SetFVF(XYZ)`, so `GetFVF` is not left as it was there. After `SetFVF(XYZRHW)`
     the three give 0x002 as well, so 0x002 is the declaration's own answer. [WIN: WP-29 (5), run 18]
  5. The answer is 0 when there is no position element (`FLOAT3` `NORMAL` 0 alone; `D3DCOLOR` `COLOR` 0 alone); when
     the position is `FLOAT4` `POSITION` 0, which is not in Microsoft's table (`XYZW`'s own declaration); when the
     only position element is on stream 1, or on stream 15; when the texture sets are 0 to 8 (nine `FLOAT2` sets
     after the position, FV-3's declaration of count 9: a set of index 8 has no `TEXCOORDSIZEm(n)` bits, and the
     whole answer is 0, unlike item 4's set 1 without a set 0); and for 64 `FLOAT1` elements whose first is
     `POSITION` 0 (FV-5 item 2's 64 elements). [WIN, the nine sets in run 15 only; it confirms the answer retained
     before] A `FLOAT3` `NORMAL` 0 on stream 1 beside a stream-0 position gives 0. [WIN: WP-29 (5), run 18; it
     confirms the answer retained before] An element of a usage outside the table at 12 beside a position does not
     give 0: `GetFVF` counts it as texture set 0 of its size in dwords, so `D3DCOLOR` `COLOR` 2 and `FLOAT1` `FOG` 0
     give `XYZ | TEX1 | TEXCOORDSIZE1(0)` (0x30102) and `FLOAT3` `TANGENT` 0 gives `XYZ | TEX1 | TEXCOORDSIZE3(0)`
     (0x10102). [WIN: WP-29 (5), run 18, four records; this changes the answer retained before, which gave 0] Two of
     them count as consecutive sets in array order: `FLOAT1` `FOG` 0 at 12 and `FLOAT3` `TANGENT` 0 at 16 give `XYZ |
     TEX2 | TEXCOORDSIZE1(0) | TEXCOORDSIZE3(1)` (0x70202). Before a `TEXCOORD` element that takes the same set the
     answer is 0: `D3DCOLOR` `COLOR` 2 at 12 and `FLOAT2` `TEXCOORD` 0 at 16 give 0. [WIN: WP-29 (6), run 21
     (43378575736; WIN-declprobe-r21a-x64-x86_64, -x64-i686 and -arm64-i686, the three complete records, with the
     same lines); the pair confirms the answer retained before, and the case before `TEXCOORD` 0 changes it, which
     counted the `COLOR` element as the next set] After a texture set such an element takes the next set: `FLOAT2`
     `TEXCOORD` 0 at 12 and then `D3DCOLOR` `COLOR` 2, or `FLOAT1` `FOG` 0, at 20 give `XYZ | TEX2 |
     TEXCOORDSIZE1(1)` (0x000C0202). Three and four of them take consecutive sets: `FOG` 0, `TANGENT` 0 and `COLOR` 2
     give 0x00370302 (sizes 1, 3 and 1), and with `FLOAT3` `BINORMAL` 0 after them 0x00770402 (sizes 1, 3, 1 and 3).
     [WIN: WP-29 (7), run 23 (43392361532 and 43393925806; WIN-declprobe-r23a-arm64-* and -r23b-x64-*, four records
     with the same lines); the element after a texture set changes the answer retained before (0), and three or more
     confirm it] So: in array order, an element of a usage outside the table takes the set after the last set taken
     so far (set 0 when none is), with its type's size in floats (`D3DCOLOR` one); a `TEXCOORD` element takes its own
     index; and when two elements take the same set the answer is 0, as for `COLOR` 2 followed by `TEXCOORD` 0. Not
     recorded: such an element after a set of higher index than the sets before it (for example `TEXCOORD` 1 alone,
     then `COLOR` 2). [NEEDS-SOURCE, retained: as written, the set after the highest set taken so far]
  6. An element whose method is not `DEFAULT` gives 0. [OWN: no such declaration is made to ask, as
     `CreateVertexDeclaration` refuses every one recorded (FV-5 item 1; WP-29 (5), run 18)]
- FV-5. `CreateVertexDeclaration` reads the elements up to `D3DDECL_END()` (stream 0xFF, offset 0, type `UNUSED`,
  method, usage and usage index 0) and makes a declaration of the elements before it. [MS "D3DVERTEXELEMENT9",
  "D3DDECL_END"] Microsoft names `D3DERR_INVALIDCALL` as the failure (MS `CreateVertexDeclaration`), and "Mapping FVF
  Codes to a Direct3D 9 Declaration" lists rules without a return code: offsets "DWORD aligned", elements "sorted by
  offset", no more than 64 elements, `UsageIndex` "in the range [0-15]", each (Usage, Usage Index) pair "listed only
  once". This rule follows the runtime where the two differ (the HRESULT, and elements not sorted by offset). [WIN:
  WP-29 (4), runs 14 and 15, four records each; run 14 held the cases of items 1 and 2 except the stream 0xFF
  elements, the `CROSSUV` case and the combinations, which run 15 added]
  1. Every refusal returns `E_FAIL` (0x80004005), never `D3DERR_INVALIDCALL`, and makes no declaration. Refused: a
     type above `UNUSED` (18); an element of type `UNUSED` other than the end; an offset that is not a multiple of 4
     (2); a stream of 16 or more (16); 65 elements before the end (the end in the 66th place); a (usage, usage index)
     pair listed twice (`FLOAT3` `POSITION` 0 at 0 and at 12); a usage index of 16 (`TEXCOORD` 16); a method above
     `LOOKUPPRESAMPLED` (7); a usage above `SAMPLE` (14); `CROSSUV` on a `FLOAT3` `NORMAL` 0 at 12 after a position
     (an input type Microsoft's "D3DDECLMETHOD" page allows for `CROSSUV`); the other methods with the inputs that
     page allows, each after a position: `UV` with type `UNUSED` on `TEXCOORD` 0 at offset 0, `PARTIALU` on a
     `FLOAT3` `TANGENT` 0 at 12, `LOOKUP` on a `FLOAT2` `SAMPLE` 0 at 12 and `LOOKUPPRESAMPLED` with type `UNUSED` on
     `SAMPLE` 0 at offset 0, and `CROSSUV` with type `UNUSED` on `NORMAL` 0 at offset 0; a `FLOAT1` `SAMPLE` 0
     element with method `DEFAULT` at 12; and an element of stream 0xFF that is not `D3DDECL_END()` (type `FLOAT3` at
     offset 0; type `UNUSED` at offset 4; type `UNUSED` at offset 0 with a method, usage or usage index of 1), placed
     after a position and followed by a `NORMAL` element and the end, so it neither ends the array nor counts as an
     element. Two refused fields at once, in one element or in two, give `E_FAIL` as well (stream 16 at offset 2;
     stream 16 with type `UNUSED`; type 18, then an element at offset 6; offset 2, then type 18; offset 2 in the
     first of 66 elements with no end), so the order of the checks is not visible. [WIN; this changes the answer
     retained before for the type above 17, the stream of 16 or more and 65 elements (`D3DERR_INVALIDCALL` before),
     for the repeated pair, the usage index 16, the method 7 and the usage 14 (accepted before) and for the stream
     0xFF elements (which ended the array whatever their fields before); run 18 (WP-29 (5)) added the other methods,
     `SAMPLE` with `DEFAULT` and the stream 0xFF elements with a method, usage or usage index of 1, which changes the
     answers retained before (the methods accepted; those elements ending the array)]
  2. Accepted (`D3D_OK`, and `SetVertexDeclaration` `D3D_OK`): 64 elements before the end (`FLOAT1` at offsets 0 to
     252, usages `POSITION` to `NORMAL`, usage indices 0 to 15), offsets out of order, a gap between offsets, a
     position on stream 15 or on stream 1, `POSITION` 1 and `NORMAL` 1 beside a position, and each declaration of
     FV-4. [WIN; it confirms the answer retained before]
  3. A null array, and a null `ppDecl`, end the calling process on Windows with an access violation (exit code
     0xC0000005 in the probe's child process). Ours returns `D3DERR_INVALIDCALL` for both and makes no declaration.
     [WIN for Windows: WP-29 (5), run 18, four records; OWN for ours, as retained before for the null array: a crash
     is not an answer the device copies] Every method other than `DEFAULT` is refused with `E_FAIL`, whatever its
     input type and usage. [WIN for the pairs of item 1, so the refusal follows the method and not `CROSSUV`'s type,
     and for `CROSSUV` at 12 after a position with type `D3DCOLOR`, `FLOAT4`, `SHORT4` and `UBYTE4` on `NORMAL` 0,
     `FLOAT3` on `NORMAL` 1 and `FLOAT3` on `TANGENT` 0, each `E_FAIL` (WP-29 (6), run 21 (43378575736;
     WIN-declprobe-r21a-x64-x86_64, -x64-i686 and -arm64-i686, the three complete records, with the same lines));
     NEEDS-SOURCE, retained for the other methods' types and usages: refused]
- FV-6. `SetFVF` with a non-zero code makes FV-2's (or FV-3's) declaration current, and `GetFVF` returns the code as
  given, also for FV-3's codes. `SetVertexDeclaration` makes the declaration current, and `GetFVF` then returns FV-4
  of its elements. [MS `SetFVF`, `GetFVF`, `SetVertexDeclaration` (no rule beyond the call's purpose); WIN: WP-29
  (3), run 9, and WP-29 (4), runs 14 and 15]
- FV-T. Tests, each answer as WP-29 records it: FV-2 for every position kind, each `XYZBn` with and without each
  `LASTBETA` flag, every component bit, eight texture sets of each size, the stride, and the position-less codes
  0x040 and 0x110; FV-2a's 0x8008 exception and the four codes with both flags (0x9006, 0x9008, 0x900C, 0x900E),
  element by element with their offsets; FV-2b with `XYZ` and with `XYZW` (0x5002); FV-3 case by case: 0x4000, 0x4004
  and 0x400E with no elements, 0x4040 with one `COLOR` 0 at 0 (fails on the old answer, no elements), 0x2002 with
  `FOG` 0 at 12 (fails on the old answer, which ignored the bit), 0x0003, `XYZ | 0x80000000`, 0x40102, 0x0902's nine
  sets, count 15 and `XYZRHW | NORMAL`, each with `SetFVF` `D3D_OK` and `GetFVF` the code; FV-3a: `SetFVF(0)` after
  0x042 gives `GetFVF` 0 and a declaration with no elements (fails on the old answer, which changed nothing), and the
  recorded `SetFVF(0)` block applied after `SetFVF(XYZ)` leaves `GetFVF` 0x002; FV-4 for each declaration of items 1
  to 5 with its recorded answer (0x012, 0x0E2, 0x202, 0xB0202, 0x014; 0x008, 0x1008, 0x8008 and 0x1006, which fail on
  the old 0; 0x052, which fails on the old 0; 0 for the gap and for the offsets out of order; 0x002 for `POSITION` 1,
  `NORMAL` 1 and set 1 without set 0, each set after `SetFVF` of a code other than `XYZ`, which fail on the old 0; 0
  for item 5's cases), and each retained case with its retained answer; FV-5 for each refused case of item 1 with
  `E_FAIL` (the cases item 1 names as changed fail on the old answer), each accepted case of item 2, and item 3's
  null array and null `ppDecl` (`D3DERR_INVALIDCALL`); run 18's answers that changed: 0x21F2's `FOG` at 36 before the
  texture set, `COLOR` 2 and `FOG` 0 giving 0x30102 and `TANGENT` 0 giving 0x10102 (FV-4 item 5), and every
  non-`DEFAULT` method, `SAMPLE` with `DEFAULT` and the stream 0xFF elements with a method, usage or index of 1
  refused with `E_FAIL` (FV-5 item 1), each failing on the old answer; run 21's: `FOG` 0 and `TANGENT` 0 giving
  0x70202, `COLOR` 2 beside `TEXCOORD` 0 giving 0, betas beside `POSITIONT` giving 0 and the six `CROSSUV` cases
  refused; run 23's: `TEXCOORD` 0 then `COLOR` 2 or `FOG` 0 giving 0x000C0202, three and four outside-table elements
  giving 0x00370302 and 0x00770402; FV-6.

## T. The Direct3D 8 face (added 12 Nov 2026)

The Direct3D 8 face wraps the device's Direct3D 9 objects in the Direct3D 8 interfaces (vmmate-d3d
`src/d3d9/d3d8.rs`) and takes what differs between the two APIs from vmmate-d3d9's `d3d8.rs`. Sections D
(vertex declaration registers), I (stage-state numbering and the z-bias) and P (CP-5, the caps) cover parts of it
already; this section covers the rest that had no rule, for the code as it stands in the unit. Sources: Microsoft's
DirectX 8.1 documentation ("MS8"), Windows records where a run has them, and OWN where the choice is ours. WP-20
(lifetimes, `LockRect`, `CopyRects`, the control word and D8-3) ran in run 19 (43355707536).

- F8-1. The x87 control word. [MS8 "IDirect3D8::CreateDevice": `D3DCREATE_FPU_PRESERVE` "indicates that the
  application needs either double precision floating-point unit (FPU) or FPU exceptions enabled. Direct3D sets the
  FPU state each time it is called"; MS "D3DCREATE" (Direct3D 9, the same flag): without it "Direct3D defaults to
  single-precision round-to-nearest mode", and "portions of Direct3D assume floating-point unit exceptions are
  masked"] So without the flag the calling thread's x87 control word becomes 0x7F: precision control 00 (24-bit),
  rounding control 00 (nearest) and the six exception masks set; with the flag Direct3D leaves the word as the
  application set it. The word is loaded at `CreateDevice` and at `Reset`, and no other call loads it: with 0x27F
  loaded before each call, the word reads 0x7F after `CreateDevice` and after `Reset` and stays 0x27F after
  `SetRenderState`, `Clear`, `GetBackBuffer`, `Present` and the device's release; with the flag it stays 0x27F after
  all of them. The masks are all six bits. [WIN: WP-20 step 9, d8lifeprobe run 19 (43355707536;
  WIN-d8lifeprobe-r19-x64-i686 and -arm64-i686, the same lines on both runners); the load at `Reset` changes the
  answer retained before, which loaded it at creation only] Whether `CreateDevice` and `Reset` also clear pending
  exceptions is not recorded. [NEEDS-SOURCE, retained: they clear them] A 64-bit process: Windows gives it no
  `IDirect3D8` (WIN: CP-5, run 9, caps8probe on x86_64), so there is no Windows answer to follow; our x86-64 face
  leaves the x87 control word alone [OWN: in a 64-bit Windows process floating-point arithmetic runs in SSE
  registers, so the x87 word does not set the precision applications compute in].
- F8-2. Reference counts of the Direct3D 8 objects. [MS8 "IUnknown::AddRef", "IUnknown::Release": each returns the
  new reference count, and the object is destroyed when its count reaches 0. MS8 `IDirect3DDevice8::GetBackBuffer`,
  `GetRenderTarget` and `GetDepthStencilSurface` (Microsoft's Windows CE .NET 4.2 reference for Direct3D 8), and the
  `GetBackBuffer`, `GetSurfaceLevel`, `GetCubeMapSurface` and `GetVolumeLevel` pages: "Calling this method will
  increase the internal reference count on the IDirect3DSurface8 interface. Failure to call IUnknown::Release when
  finished using this IDirect3DSurface8 interface results in a memory leak."] What the counts are, per WP-20 step, on
  the HAL device (WARP), a count read as `AddRef` followed by `Release`. [WIN: WP-20 steps 1 to 5, d8lifeprobe run 19
  (43355707536; WIN-d8lifeprobe-r19-x64-i686 and -arm64-i686, the same lines on both runners), unless an item says
  otherwise]
  1. An object made by a `Create*` call (step 1: a texture, cube texture, volume texture, vertex buffer, index
     buffer, image surface, render target and depth stencil surface) starts at a count of 1; `AddRef` and `Release`
     count on the object itself, and its count reaching 0 frees it. While its count is above 0 it holds one reference
     on the device: the device's count rises by one with each object made (1 to 9 for the eight) and falls by one as
     each is released to 0. [WIN; it confirms the answer retained before, and the device's reference is new to this
     rule]
  2. A level from `GetSurfaceLevel`, `GetCubeMapSurface` or `GetVolumeLevel` (step 2) counts on its texture: the Get
     raises the texture's count by one, the level's `AddRef` and `Release` change and return the texture's count, and
     the texture and its levels are freed together when that count reaches 0. So a level the application holds keeps
     its texture alive after the texture's own last `Release` (which returns 1 while the level is held), and the
     level's `GetContainer` returns the same texture and raises the same count. The texture holds one reference on
     the device, as item 1's objects do, and its levels add none. [WIN; it confirms the answer retained before]
  3. A surface from the device's `GetBackBuffer`, `GetRenderTarget` or `GetDepthStencilSurface` (steps 1 and 4) has a
     count of its own, 1 at the first Get, and while that count is above 0 the device's count is one higher (a back
     buffer and a depth stencil surface held together raise it by two; `GetRenderTarget` returns the back buffer and
     raises its count, not the device's again). Its `Release` to 0 returns 0 and does not free it: a later Get
     returns the same surface. [WIN; it confirms the answer retained before] `Reset` while the application holds a
     back buffer fails with `D3DERR_DEVICELOST` (0x88760868) and frees nothing; once it is released, `Reset` returns
     `D3D_OK` and `GetBackBuffer` then gives a back buffer with a count of 1. [WIN; this changes the answer retained
     before, in which `Reset` freed the held surface] On Windows the device's count stays one higher after the failed
     `Reset` for the rest of its life (step 4: the back buffer released to 0 leaves the device at 2, and the device's
     own last `Release` returns 1). Ours does not copy that: the failed `Reset` adds no reference, so the device's
     last `Release` returns 0 and frees it. [OWN: no object holds that reference, and an application cannot release
     it; WIN records it in steps 3 and 4]
  4. An additional swap chain holds one reference on the device, and a back buffer from its `GetBackBuffer` (step 3)
     has a count of its own and, while that count is above 0, raises the device's count by one, as item 3's surfaces
     do (the device at 2 with the swap chain, 3 with its back buffer). The swap chain's own last `Release` returns 0
     while the application holds that back buffer, and the device's count falls by one; the back buffer still answers
     (`GetDesc` `D3D_OK`). [WIN; it confirms the answer retained before] `Reset` while that back buffer is held fails
     with `D3DERR_DEVICELOST`, as in item 3, with the same extra reference on Windows and none in ours. [WIN, OWN as
     item 3; this changes the answer retained before, in which `Reset` did not free it]
  5. The device's own last `Release` while the application holds an object it made returns the references its objects
     hold (step 5: 1 with one texture held) and does not free the device: the object's `GetDevice` returns the same
     device, raising its count, and the device lives while the object holds it. [WIN; it settles the answer not
     specified before]
- F8-3. `LockRect` of a standalone surface or a cube face: a rectangle with a negative left or top, an empty one
  (left >= right or top >= bottom) or one past the surface's width or height gives `D3DERR_INVALIDCALL`, and every
  failed lock sets the application's `D3DLOCKED_RECT` to zero (pitch and pointer). A 2D texture level's `LockRect` is
  section L's. A second `LockRect` while the surface is locked is refused the same way, with the result set to zero.
  [MS8 "IDirect3DSurface8::LockRect": a NULL rectangle locks the whole surface; WIN for an image surface: WP-20 step
  6, d8lifeprobe run 19 (43355707536; WIN-d8lifeprobe-r19-x64-i686 and -arm64-i686, the same lines on both runners):
  rectangles past the edge (60, 60, 70, 70 on 64 x 64), inverted (10, 10, 5, 5), empty (0, 0, 0, 0) and with a left
  of -1 each give `D3DERR_INVALIDCALL` with pitch 0 and a NULL pointer; it confirms the answer retained before, and
  adds the second lock. A cube face is not recorded: NEEDS-SOURCE, retained: as an image surface] On the Direct3D 8
  face a 2D texture level's `LockRect` does not check the rectangle: past the edge, inverted, empty and negative
  rectangles give `D3D_OK` with the pointer at top x pitch + left from the level's start (60, 60 gives +15600 with
  pitch 256; -1, 0 gives -4), and a second `LockRect` while it is locked gives `D3DERR_INVALIDCALL` and leaves the
  application's `D3DLOCKED_RECT` as it was. [WIN: WP-20 step 6, run 19, a managed 64 x 64 `A8R8G8B8` texture's level
  0] The unlock uploads only the part inside the level (LK-4). This replaces section L's rectangle checks for the
  Direct3D 8 face's texture levels; the Direct3D 9 face keeps section L.
- F8-4. `CopyRects` copies between surfaces of any pool without scaling. The source and the destination must differ
  and have the same format; a NULL rectangle array copies the whole surface, to (0, 0) whether or not a point array
  is given; a count of 0 with a rectangle array copies nothing and gives `D3D_OK`; a NULL point array puts each
  rectangle at its source position; each rectangle must lie inside both surfaces. An empty rectangle (`left` equal to
  `right` or `top` equal to `bottom`) and an inverted one (`right` below `left` or `bottom` below `top`) give
  `D3DERR_INVALIDCALL` and copy nothing. [WIN: WP-20 step 7, d8lifeprobe run 19 (43355707536;
  WIN-d8lifeprobe-r19-x64-i686 and -arm64-i686, the same lines on both runners), two 64 x 64 `X8R8G8B8` system-memory
  surfaces with the point (8, 8): the empty {4, 4, 4, 8} and the inverted {8, 0, 4, 4} are refused, NULL rectangles
  with a count of 0 copy the whole surface to (0, 0), and a count of 0 with a rectangle copies nothing; the empty
  rectangle and the count of 0 with an array change the answers retained before (`D3D_OK`, and a whole-surface copy)]
  Otherwise the call gives `D3DERR_INVALIDCALL`. Depth stencil surfaces are refused. How a copy runs (on the GPU
  between GPU surfaces, else through locks) is OWN. [MS8 "IDirect3DDevice8::CopyRects": "must point to a different
  surface", "Specifying NULL for this parameter causes the entire surface to be copied", NULL points give "the same
  offset", no "stretch, color key, alpha blend, format conversion, or clipping", "will fail unless all the source
  rectangles and their corresponding destination rectangles are completely contained", "The format of the two
  surfaces must match", "cannot be applied to ... depth stencil formats". The return codes of the other refusals:
  NEEDS-SOURCE, retained]
- F8-4a. Block formats: DXT1 to DXT5, and ATI1N and ATI2N while `VMMATE_D3D9_CAPS=1` offers them (AT-2). `CopyRects`
  between two surfaces of one block format copies the 4 x 4 blocks each rectangle covers, in the block layout the
  memory holds (8 bytes per block for DXT1 and ATI1N, 16 for DXT2 to DXT5 and ATI2N; ATI1N and ATI2N are BC4 and BC5,
  AT-1), on every pool and copy path, the CPU copy included. AT-2's per-texel pitch is what `LockRect` reports to the
  application, not the layout a copy uses. A rectangle whose left or top is not a multiple of 4, a destination point
  whose x or y is not, a rectangle whose right or bottom is neither a multiple of 4 nor the source's edge, or one
  whose copy ends neither on the grid nor at the destination's edge gives `D3DERR_INVALIDCALL` and copies nothing;
  F8-4's other checks come first. [OWN: Microsoft's page gives no rule for block formats. `CopyRects` copies exactly
  the rectangle to the point, with no "format conversion, or clipping" (MS8 "IDirect3DDevice8::CopyRects"), and in a
  block format only whole blocks move without conversion, so an off-grid rectangle or point has no exact copy:
  copying the containing blocks writes texels outside the destination rectangle, drops part of the rectangle or
  shifts the copy. The grid is LK-1's. WIN for DXT1: WP-20 step 11, run 21 (43379436954;
  WIN-d8lifeprobe-r21b-x64-i686 and -arm64-i686, the same lines): on 16 x 16 surfaces (pitch 32, one row of blocks)
  {4, 4, 8, 8} to (8, 8) copies block (1, 1) to (2, 2), {12, 12, 16, 16} to (0, 0) block (3, 3) to (0, 0), and {0, 0,
  8, 4} to (4, 8) two blocks, each `D3D_OK`; {2, 2, 6, 6} to (8, 8), {4, 4, 8, 8} to (6, 6) and {4, 4, 7, 7} to (8,
  8) give `D3DERR_INVALIDCALL` and copy nothing; it confirms the rule. DXT2 to DXT5, ATI1N and ATI2N: NEEDS-SOURCE,
  retained as DXT1]
- F8-5. `SetViewport` with a NULL pointer, or with a region past render target 0 (X + Width above its width or Y
  + Height above its height, an overflow counting as past), gives `D3DERR_INVALIDCALL` and changes nothing;
  Direct3D 9 would clip it instead. [MS8 "IDirect3DDevice8::SetViewport": D3DERR_INVALIDCALL "if pViewport describes
  a region that cannot exist within the render target surface"]
- F8-6. Presentation parameters (`CreateDevice`, `Reset`, `CreateAdditionalSwapChain`). A swap effect
  other than 1 to 4 (`DISCARD`, `FLIP`, `COPY`, `COPY_VSYNC`), more than 3 back buffers, or more than
  1 with `COPY` or `COPY_VSYNC`, gives `D3DERR_INVALIDCALL`; a count of 0 means 1.
  `FullScreen_PresentationInterval` must be `DEFAULT`, `ONE`, `TWO`, `THREE` (4), `FOUR` (8)
  or `IMMEDIATE`, else `D3DERR_INVALIDCALL`, windowed too. Direct3D 9 gets `COPY` for `COPY_VSYNC`,
  and the swap chain answers `COPY_VSYNC` back to the application. Full screen presents at the given interval. A
  windowed swap chain presents at `ONE` with `COPY_VSYNC` and at `IMMEDIATE` otherwise, whatever the
  interval field says; with `VMMATE_D3D8_VSYNC=1` every windowed swap chain presents at `ONE`. [MS8
  "D3DPRESENT_PARAMETERS": "any D3DSWAPEFFECT_COPY swap effect requires that there be exactly one back buffer", "For
  a windowed swap chain, this value must be D3DPRESENT_INTERVAL_DEFAULT (0)"; MS8 "D3DSWAPEFFECT": COPY_VSYNC exists
  for synchronised windowed copies. The 3-buffer limit, the count of 0 and accepting a non-default windowed interval:
  NEEDS-SOURCE, retained. The windowed pacing is OWN: Direct3D 8 has no windowed interval, and a game's own frame
  timer paces it]
- F8-7. OWN candidates: `X8R8G8B8` → itself or `A8R8G8B8`, `R5G6B5` → itself,
  `X1R5G5B5` → itself or `A1R5G5B5`. Otherwise `D3DERR_NOTAVAILABLE`. Direct3D 9's
  `CheckDeviceType` still decides whether a candidate is available. The archived Microsoft
  [CheckDeviceType](https://learn.microsoft.com/en-us/previous-versions/windows/embedded/ms889263(v=msdn.10))
  remarks describe the direction of alpha substitution on CE, not a desktop probe.
- F8-8. A new device's render states are Direct3D 9's defaults except `D3DRS_POINTSIZE_MIN`, which is 0.0. [MS8
  "D3DRENDERSTATETYPE": POINTSIZE_MIN "The default value is 0.0f". The other defaults are not compared: NEEDS-SOURCE,
  retained] The four Direct3D 8 states that Direct3D 9 does not have start at Microsoft's defaults:
  `D3DRS_LINEPATTERN` (10) 0 (both words 0), `D3DRS_EDGEANTIALIAS` (40) FALSE, `D3DRS_PATCHSEGMENTS` (164) 1.0f
  (0x3F800000). [MS8 "D3DRENDERSTATETYPE": LINEPATTERN "The default values are 0 for wRepeatPattern, and 0 for
  wLinePattern", EDGEANTIALIAS "The default value is FALSE", PATCHSEGMENTS "The default value is 1.0f"]
  `D3DRS_ZVISIBLE` (30) is "Not supported" [MS8]; it reads 0 after creation. [WIN for the four: WP-20 step 8,
  d8lifeprobe run 19 (43355707536; WIN-d8lifeprobe-r19-x64-i686 and -arm64-i686, the same lines on both runners)]
  After `Reset` (`D3D_OK`) the four read these values again, also when each was set to 7 before the `Reset`. [WIN:
  step 8; the record does not read the states between the Set and the `Reset`, so it shows the Get after `Reset`, not
  whether the Set took. This changes the answer retained before, which left them as they were]
- F8-9. `D3DRS_ZBIAS` is section I's: ZB-1 to ZB-3, with ZB-2's scale: DEPTHBIAS is `-n * 2^-15`, toward the viewer
  (ZB-2, an OWN value derived from Microsoft's text; WP-25 run 14 showed that WARP draws no z-bias, so the oracle
  cannot measure it; ZB-T2 tests it on the Mac GPU).
- F8-10. OWN numbering: set bits 31 and 0 and place the slot in bits 1–30. FVF bit zero is reserved;
  high bits can describe texture dimensions. The high tag keeps small odd layouts such as `3` usable.
  `SetVertexShader` selects a shader only for a tagged word naming a live vertex slot on that device.
  Other values, including zero, take the fixed-function path (stream zero) directly and in state blocks.
  The numbering is an integration choice, not a Windows claim.
  [Microsoft SetVertexShader](https://learn.microsoft.com/en-us/previous-versions/ms889728(v=msdn.10));
  Source: the SDK.
- F8-T. Tests: F8-1 on the 32-bit build with and without the flag; F8-2 per lifetime kind (counts after each
  `AddRef`, `Release`, `Reset` and device release); F8-3 per refused rectangle and the cleared result; F8-4 per
  refusal and per copy path, with the empty rectangle refused and a count of 0 with an array copying nothing; F8-4a
  for DXT1, DXT5 and, with the switch, ATI1N and ATI2N: WP-20 step 11's rectangles on the grid copied block for
  block, and each off-grid case refused; F8-2's failed `Reset` with a held back buffer (`D3DERR_DEVICELOST`, and the
  device's last `Release` 0 afterwards); F8-1's load at `Reset`; F8-5; F8-6 per field and switch state; F8-7 per
  format pair; F8-8; F8-10 at the boundary.
