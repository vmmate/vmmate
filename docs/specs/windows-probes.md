# Windows probes for the NEEDS-SOURCE rules (route 1)

Written on 11 Nov 2026 by the specification author. For the probe runner, which builds and runs them on hosted
Windows runners (real-Windows oracle, 11 Nov 2026).

Each probe below is a standalone test program description: what to set up, which API calls to make, and
what to record. The probes are black-box: they call the public Windows API and print what it answers. They
say nothing about how Wine or our code behaves, and the probe runner needs no other file to build them. The
recorded output goes to the lead, who brings it to the specification author; it never goes to an
implementing lane directly. The author turns each result into a rule with the tag WIN (runner image, OS
build and `d3d9.dll` version named) and removes the NEEDS-SOURCE mark.

Priority: WP-1 and WP-2 ran in runs 3 and 4 (11 Nov 2026); their results are in d3d9-tables.md
(FS-2 to FS-5, A.2, A.3, SB-3a). The order for the next run, sized for the Arm64 job's 25-minute limit, is
the section "Next run" at the end of this file.

## 0. Common frame for every Direct3D probe

- A console program for x86-64 Windows (also build it for x86 if the runner offers 32-bit: record both;
  Direct3D 9 games are mostly 32-bit). C or Rust, no other dependency than the Windows SDK headers
  (`d3d9.h`, `d3d8.h` for WP-12).
- Output: one UTF-8 text file per probe, named `<probe>-<arch>.txt`, and the same text on standard output.
  Header lines start with `#`: the probe id and its version, the date, the Windows version and build
  (`RtlGetVersion`), the file version of `d3d9.dll` (and `d3d8.dll` for WP-12) from `GetFileVersionInfoW`,
  `IDirect3D9::GetAdapterCount`, and for adapter 0 the `D3DADAPTER_IDENTIFIER9` fields Driver, Description,
  VendorId, DeviceId, SubSysId, Revision and DriverVersion, the current display mode
  (`GetAdapterDisplayMode`), and whether the process has an interactive desktop
  (`GetUserObjectInformationW(GetProcessWindowStation(), UOI_FLAGS)` has `WSF_VISIBLE`). Every following
  line is `<case> <key>=<value>`, keys and values without spaces; HRESULTs as 8 hex digits; DWORDs as 8 hex
  digits; floats with 9 significant digits.
- Device: one top-level window of 640 x 480 (class registered by the probe, `DefWindowProcW`), shown. Create
  the device on adapter 0 with `D3DDEVTYPE_HAL` and `D3DCREATE_HARDWARE_VERTEXPROCESSING`; if that fails,
  with `D3DCREATE_SOFTWARE_VERTEXPROCESSING`; record which (key `device`) or, if both fail, the two
  HRESULTs and `device=none` and end the probe. Windowed, `D3DSWAPEFFECT_DISCARD`, back buffer 640 x 480
  `D3DFMT_X8R8G8B8` (or the display format), `EnableAutoDepthStencil` with `D3DFMT_D24S8` unless the probe
  says otherwise. Never `D3DCREATE_PUREDEVICE` (its Get calls fail by design).
- A probe never stops at the first failure: it records the HRESULT of every call it makes and goes on with
  the next case.
- Exit status 0 when the output file was written, 1 otherwise.

## WP-1. Fullscreen device-window style (FS-2; first)

Settles: [d3d9-tables.md](d3d9-tables.md) FS-2 (which style bits Direct3D 9 changes on the device window,
when it restores them, the z-order, and what `D3DCREATE_NOWINDOWCHANGES` changes).

**Ran** in runs 3 and 4: FS-2 is written from it (d3d9-tables.md FS-2 to FS-5). WP-23 covers what stayed
open.

Windows (each created fresh for each case, top-level, at (50, 50), 640 x 480):

| Id | Style (bits OR-ed) | Extended style (bits OR-ed) |
|---|---|---|
| W1 | `WS_OVERLAPPEDWINDOW`, `WS_VISIBLE` | `WS_EX_WINDOWEDGE`, `WS_EX_CLIENTEDGE`, `WS_EX_APPWINDOW` |
| W2 | `WS_POPUP`, `WS_CAPTION`, `WS_THICKFRAME`, `WS_VISIBLE` | same as W1 |
| W3 | `WS_POPUP`, `WS_VISIBLE` | 0 |
| W4 | `WS_OVERLAPPEDWINDOW` (not visible) | `WS_EX_TOPMOST` |

Variants: `IDirect3D9::CreateDevice` with behaviour flags 0 or `D3DCREATE_NOWINDOWCHANGES`, and
`IDirect3D9Ex::CreateDeviceEx` with the same two (a `D3DDISPLAYMODEEX` equal to the current display mode).
The device window and the focus window are the same window. Fullscreen parameters: `Windowed = FALSE`,
back buffer width, height, format and refresh rate equal to the current display mode,
`D3DSWAPEFFECT_DISCARD`, one back buffer.

Steps, recording after each the window's state (below):

1. S0: after creating the window.
2. S1: after `CreateDevice(Ex)` fullscreen (record its HRESULT; if it fails, record S0 again as S1 and stop
   the case).
3. S2: after `Reset(Ex)` to windowed (`Windowed = TRUE`, 640 x 480).
4. S3: after `Reset(Ex)` back to fullscreen.
5. S4: the app changes the style while fullscreen: `SetWindowLongW(GWL_STYLE, WS_OVERLAPPEDWINDOW |
   WS_VISIBLE)` and `SetWindowLongW(GWL_EXSTYLE, WS_EX_APPWINDOW)`; record; then `Reset(Ex)` to windowed;
   record as S5.
6. S6: `Reset(Ex)` fullscreen again, then release the device (reference count to 0); record.
7. S7: create a fullscreen device again on the same window and destroy the window without releasing the
   device first; record the HRESULT of the next `Present` and of `Release` (no window state).

Window state to record at each step: `GetWindowLongW(GWL_STYLE)`, `GetWindowLongW(GWL_EXSTYLE)`,
`GetWindowRect` (four numbers), `IsWindowVisible`, `IsIconic`, `IsZoomed`, whether `WS_EX_TOPMOST` is set,
and the window's position in the z-order relative to a second, plain visible top-level window the probe
creates before the device (key `above_other=0|1`, from walking `GetWindow(GW_HWNDNEXT)` from `GetTopWindow(NULL)`).

On a runner without an interactive desktop the fullscreen calls may fail: record that and the header
line, and the lead decides whether another runner is needed.

## WP-2. State block membership of every render state, texture stage state and sampler state (A.2, A.3; first)

Settles: [d3d9-tables.md](d3d9-tables.md) A.3 (the nine disputed render states and `D3DTSS_CONSTANT`:
first) and confirms the P and V columns of table A.2, SB-2 and SB-3 for every row.

**Ran** in runs 3 and 4, on stage 0 and sampler 0: A.3 is settled, A.2 confirmed, SB-3a written
(d3d9-tables.md). WP-23 covers the other stages and samplers.

For each state S below, each block type T in `D3DSBT_ALL` (1), `D3DSBT_PIXELSTATE` (2),
`D3DSBT_VERTEXSTATE` (3), on a freshly created device:

1. D = the current value (Get call). A = D xor 1 and B = D xor 2 for integer states; for float states
   (`FOGSTART`, `FOGEND`, `FOGDENSITY`, `POINTSIZE`, `POINTSIZE_MIN`, `POINTSIZE_MAX`, `POINTSCALE_A/B/C`,
   `TWEENFACTOR`, `DEPTHBIAS`, `SLOPESCALEDEPTHBIAS`, `MINTESSELLATIONLEVEL`, `MAXTESSELLATIONLEVEL`,
   `ADAPTIVETESS_X/Y/Z/W`, `BUMPENVMAT00` to `11`, `BUMPENVLSCALE`, `BUMPENVLOFFSET`, `MIPMAPLODBIAS`) the bit
   patterns of 0.25f and 0.75f.
2. Set S = A; check the Get returns A (else record `stored=0` and skip the case).
3. `CreateStateBlock(T)`.
4. Set S = B.
5. `Apply` the block.
6. Get S: record `in` if it is A, `out` if it is B, else the value.
7. Second check of the same membership through Capture: set S = B, `Capture`, set S = A, `Apply`, Get:
   record `cap_in` if B, `cap_out` if A.

States:

- Render states, the nine of A.3 first: `D3DRS_SHADEMODE` (9), `FOGENABLE` (28), `SPECULARENABLE` (29),
  `LOCALVIEWER` (142), `NORMALIZENORMALS` (143), `DIFFUSEMATERIALSOURCE` (145), `SPECULARMATERIALSOURCE`
  (146), `AMBIENTMATERIALSOURCE` (147), `EMISSIVEMATERIALSOURCE` (148). Then every other value of
  Microsoft's `D3DRENDERSTATETYPE` enumeration (the 103 values of table A.2) in numeric order.
- Texture stage states: `D3DTSS_CONSTANT` (32) first, then every value of `D3DTEXTURESTAGESTATETYPE` (1 to
  11, 22 to 24, 26 to 28, 32), on stages 0 and 7.
- Sampler states: every value of `D3DSAMPLERSTATETYPE` (1 to 13) on samplers 0, 15, `D3DVERTEXTEXTURESAMPLER0`
  (257) and `D3DVERTEXTEXTURESAMPLER3` (260); `D3DDMAPSAMPLER` (256) belongs to WP-4.

Line format: `rs.<n> T=<1|2|3> apply=<in|out|value> capture=<cap_in|cap_out|value>`, likewise `tss.<stage>.<n>`
and `samp.<sampler>.<n>`.

## WP-3. Other block types (SB-1)

`CreateStateBlock` with type 0, 4, 5, 0x7FFFFFFF and 0xFFFFFFFF, the out pointer preset to 0x1: record the
HRESULT and the out pointer's value afterwards (0, 0x1 unchanged, or other). If a block was returned:
release it.

## WP-4. The displacement map sampler (SB-6)

Record `D3DCAPS9.DevCaps2` bits `D3DDEVCAPS2_DMAPNPATCH` and `D3DDEVCAPS2_PRESAMPLEDDMAPNPATCH`. Then, as
WP-2 steps 1 to 7, for `SetSamplerState(256, s)` for every sampler state s, and for `SetTexture(256, t)` with
a 4 x 4 `D3DFMT_L8` texture created with `D3DUSAGE_DMAP` in `D3DPOOL_MANAGED` (A = that texture, B =
NULL; record the creation HRESULT; skip the texture case if it fails). Record every Set HRESULT.

## WP-5. World matrices in blocks (SB-7)

For n in 0, 1, 2, 100 and 255, and T in 1, 2, 3: `SetTransform(D3DTS_WORLDMATRIX(n), A)` with A a matrix whose
16 entries are distinct (entry `i` = `n + i / 16`), `CreateStateBlock(T)`, set B (A plus 1 everywhere), `Apply`,
`GetTransform`: record `in` (A), `out` (B) or the 16 values. Same for `D3DTS_VIEW`, `D3DTS_PROJECTION` and
`D3DTS_TEXTURE0` to `7`.

## WP-6. Get calls while recording (SB-13)

Set `D3DRS_ZENABLE` = 0, transform `D3DTS_VIEW` = identity, texture 0 = NULL, viewport (0, 0, 640, 480, 0, 1),
light 0 undefined. `BeginStateBlock`. Then set each to a new value (ZENABLE 1; a view matrix with 2 on the
diagonal; a 4 x 4 texture; viewport (10, 10, 100, 100, 0, 1); `SetLight(0, a point light)` and
`LightEnable(0, TRUE)`) and record, after each Set, what the matching Get returns (the new or the old
value; for the light, `GetLight`'s HRESULT and type and `GetLightEnable`'s answer). `EndStateBlock`; record
the Gets again; `Apply` the block; record them again.

## WP-7. Side effects during a recording (SB-14)

Three cases, each on a fresh device with a known state before `BeginStateBlock`:

1. `MultiplyTransform(D3DTS_WORLD, M)` with M = translation (1, 2, 3), world = identity before.
2. `SetRenderTarget(0, rt)` with a 320 x 240 render target, viewport (0, 0, 640, 480) before.
3. `DrawPrimitiveUP` of one triangle (FVF `D3DFVF_XYZRHW | D3DFVF_DIFFUSE`) between `BeginScene` and
   `EndScene`, with stream 0 = a vertex buffer, offset 16, stride 20 before.

For each: record the Get of the affected state (world; viewport; `GetStreamSource(0)` buffer pointer equal
to the earlier one or not, offset, stride) right after the call, after `EndStateBlock`, then reset the state
to the value from before the case, `Apply` the block, and record it again (whether the block recorded it).

## WP-8. Stream offsets and Capture (SB-15)

Vertex buffers V1 and V2 of 256 bytes. `SetStreamSource(0, V1, 16, 32)`; `CreateStateBlock(D3DSBT_ALL)` =
block X; `SetStreamSource(0, V1, 64, 32)`; `X->Capture()`; `SetStreamSource(0, V2, 0, 16)`; `X->Apply()`;
record `GetStreamSource(0)` (which buffer, offset, stride). Repeat with a block made by `BeginStateBlock`,
`SetStreamSource(0, V1, 16, 32)`, `EndStateBlock` instead of `CreateStateBlock`. Repeat both with
`D3DSBT_VERTEXSTATE`.

## WP-9. A captured NULL declaration (SB-16)

On a fresh device (no declaration, no FVF set): `CreateStateBlock(T)` for T = 1 and 3; create a declaration
D (position float3); `SetVertexDeclaration(D)`; `Apply`; record whether `GetVertexDeclaration` returns D or
NULL, and `GetFVF`. Then with a recorded block: `BeginStateBlock`, `SetVertexDeclaration(NULL)`,
`EndStateBlock`, `SetVertexDeclaration(D)`, `Apply`, record the same. Then the same two with `SetFVF(0)` in
place of the NULL declaration.

## WP-10. Begin and End errors (SB-17)

1. `BeginStateBlock` twice: both HRESULTs. Then `EndStateBlock(&b)`: HRESULT, b. Then `EndStateBlock(&b)`
   again: HRESULT, b (preset to 0x1).
2. `EndStateBlock(&b)` without recording: HRESULT, b (preset 0x1).
3. `BeginStateBlock`, `SetRenderState(ZENABLE, 1)`, `EndStateBlock(NULL)`: HRESULT; then record whether the
   device still records: `BeginStateBlock`'s HRESULT now, and whether a `Capture` on an unrelated block
   answers D3DERR_INVALIDCALL (SB-10: it does while recording).

## WP-11. Texture coordinate transforms (TT-6 to TT-8)

Render target: 64 x 64 `D3DFMT_A32B32G32R32F` if `CheckDeviceFormat` allows it as a render target, else
`A16B16G16R16F`, else `A8R8G8B8` (record which; with A8R8G8B8 all values below stay within 0 to 1). No depth
buffer, lighting off, culling off, world, view and projection identity.

Geometry: a quad of two triangles covering the target with untransformed positions (`D3DFVF_XYZ`, z = 0.5)
and one texture coordinate set of n elements (n = 1, 2, 3, 4: `D3DFVF_TEXCOORDSIZE1..4(0)`), every vertex
with the same coordinate: the first n of (0.25, 0.5, 0.125, 0.75).

Part A, what reaches the pixel shader (TT-6, TT-7): pixel shader ps_2_0 `dcl t0` `mov oC0, t0` (all four
components of the interpolated coordinate as the colour). For each n, each flags value f of
`D3DTSS_TEXTURETRANSFORMFLAGS` in 0, 1, 2, 3, 4, 5, 256, 257, 258, 259, 260 and 261, and each matrix M of:
identity; translation (row 3 = 0.1, 0.2, 0.3, 0.4); a projective matrix (column 3 = 0.5, 0.25, 0.125,
0.0625, diagonal 1); and the four selector matrices E0 to E3 (Ek: every column of row k is 1, all other
entries 0, so every output element equals input element k): draw, read the centre pixel back
(`GetRenderTargetData` into a system-memory surface, `LockRect`), record the four values. Also record
whether the draw call's HRESULT was D3D_OK.

Part B, what the fixed-function pixel stage samples (TT-3, TT-8): no pixel shader; texture stage 0
`COLOROP = SELECTARG1`, `COLORARG1 = D3DTA_TEXTURE`, point filtering, clamp addressing; a 256 x 256
`A8R8G8B8` texture whose texel (x, y) has red x, green y, blue 0, alpha 255. Same n, f and M as part A;
record the centre pixel's red and green (the sampled u and v, times 255).

Part C: parts A and B with a pre-transformed quad (`D3DFVF_XYZRHW`) for f = 2 and 258 with the translation
matrix (TT-4 says the transform does not apply).

## WP-12. Direct3D 8 input registers above 16 (D8-2)

`Direct3DCreate8`, device as in section 0 (Direct3D 8 parameters). For each register r in 0 to 20, 31 and
32: declaration `D3DVSD_STREAM(0)`, `D3DVSD_REG(r, D3DVSDT_FLOAT3)`, `D3DVSD_END()`. `CreateVertexShader`
with a NULL function (fixed function) and with a vs_1_1 function that only does `mov oPos, v0`: record the
HRESULT and whether a handle was returned. Also record `D3DCAPS8.MaxStreams` and `VertexShaderVersion`.

## WP-13. CheckDeviceMultiSampleType edges (MS-6, MS-7)

`IDirect3D9::CheckDeviceMultiSampleType(0, HAL, f, w, t, &q)` with q preset to 0xDEADBEEF, for: f in 0
(UNKNOWN), 1, 1000, 0xFFFFFFFF, X8R8G8B8, A8R8G8B8, R5G6B5, D24S8, D16_LOCKABLE, DXT1, INTZ, NULL (the FOURCC
values as defined by their vendors), each with w = TRUE and FALSE and t in 0 to 17 and 0xFFFFFFFF. Record the
HRESULT and q. Also with the out pointer NULL for t = 0 and t = 4 (HRESULT only). Note: which counts a format
supports is the runner's adapter's answer, not our rule (MS-3 is ours); the probe settles only the
UNKNOWN/garbage-format answers and what is written to q on failure.

## WP-14. Quality with D3DMULTISAMPLE_NONE (MS-9)

With type `D3DMULTISAMPLE_NONE` and quality q in 0, 1, 7 and 0xFFFFFFFF: `CreateRenderTarget(64, 64,
X8R8G8B8, NONE, q, FALSE, ...)`, `CreateDepthStencilSurface(64, 64, D24S8, NONE, q, FALSE, ...)`,
`CreateAdditionalSwapChain` (windowed, DISCARD) and `Reset` of the device with that pair: record each
HRESULT. Then, for a type t that WP-13 found supported on this adapter with L levels, the same calls with
quality L - 1 and L.

## WP-15. Multisampled swap chains with other swap effects (MS-10)

For a type t that WP-13 found supported for X8R8G8B8 (and for `NONMASKABLE`): `CreateAdditionalSwapChain`,
`Reset` and a fresh `CreateDevice`, windowed, with swap effect `FLIP` (2), `COPY` (3) and, on
`IDirect3D9Ex` with `CreateDeviceEx`/`ResetEx`, `FLIPEX` (5) and `OVERLAY` (4): record the HRESULTs.

## WP-16. Lockable multisampled back buffer (MS-11)

Same as WP-15 with swap effect `DISCARD` and `Flags = D3DPRESENTFLAG_LOCKABLE_BACKBUFFER`: record the
HRESULTs; if one succeeds, record `GetBackBuffer` + `LockRect`'s HRESULT.

## WP-17. RESZ and depth texture formats (MS-12 confirmation, MS-14)

`CheckDeviceFormat(0, HAL, X8R8G8B8, D3DUSAGE_RENDERTARGET, D3DRTYPE_SURFACE, RESZ)` and
`CheckDeviceFormat(0, HAL, X8R8G8B8, D3DUSAGE_DEPTHSTENCIL, D3DRTYPE_TEXTURE, f)` for f in INTZ, DF16, DF24,
D24S8, D24X8, D16: record the HRESULTs. If RESZ is answered D3D_OK: for each f that is also D3D_OK, render a
quad at depth 0.25 into a 4x multisampled D24S8 depth surface, bind a texture of format f at sampler 0, set
`D3DRS_POINTSIZE` to `0x7FA05000`, then sample the texture's centre in a ps_2_0 shader and record the value
(expected about 0.25 when the resolve happened). Before each resolve, clear the texture to depth 1.0 (or
fill it by a draw), make the dummy draw the AMD paper asks for, and record the value read.

Step 2 (MS-14), same setup: (a) a texture of another size (half the depth buffer's width and height);
(b) a `DF16` texture with a `D24S8` depth buffer, and a `D24S8` texture with a `D16` depth buffer; (c) an
`A8R8G8B8` texture (not a depth format) at sampler 0; (d) no texture at sampler 0. For each, record
`SetRenderState`'s HRESULT, `GetRenderState(D3DRS_POINTSIZE)`, the value read from the texture's centre
before and after (unchanged or the resolved depth), and whether later draws still work.

A runner without a vendor GPU will most likely answer RESZ as not available; then MS-12 rests on the AMD
paper alone and MS-14 needs a runner with an AMD or NVIDIA GPU, or a board test.

## WP-18. Fixed-function stages that read a texture that is not bound (own-pending, ff/mod.rs)

Settles: d3d9-tables.md section F, row "fixed-function choices". Render target 64 x 64 `A8R8G8B8`, a
pre-transformed quad (`D3DFVF_XYZRHW | D3DFVF_DIFFUSE | D3DFVF_SPECULAR`) covering it with diffuse
0x80402010 and specular 0x10204080, lighting off, `D3DRS_TEXTUREFACTOR` 0x20406080, no pixel shader.

1. Texture stage 0 with no texture bound (`SetTexture(0, NULL)`) and stage 1 disabled. For each colour op of
   `D3DTEXTUREOP` (1 to 26) and each argument layout: (arg1 = `D3DTA_TEXTURE`, arg2 = `D3DTA_DIFFUSE`),
   (arg1 = `D3DTA_DIFFUSE`, arg2 = `D3DTA_TEXTURE`), and for the three-argument ops (`MULTIPLYADD`,
   `LERP`) arg0 = `D3DTA_TEXTURE` with arg1 = `DIFFUSE` and arg2 = `TFACTOR`: the alpha op set to
   `SELECTARG1` of `D3DTA_DIFFUSE`. Draw, read the centre pixel, record it. Then the same with the colour op
   `SELECTARG1(DIFFUSE)` and the alpha op and arguments varied the same way.
2. The same with a 1 x 1 texture of colour 0xFFFFFFFF bound at stage 1 only, stage 0 as in step 1 and
   stage 1 `SELECTARG1(CURRENT)` (does stage 0's missing texture change what stage 1 sees).
3. Stage 0 `SELECTARG1(DIFFUSE)`, stage 1 reading `D3DTA_TEXTURE` with no texture at stage 1, stage 2
   disabled: record the pixel.
4. `D3DTOP_PREMODULATE` (17) at stage 0 with a texture of 0x80808080 at stages 0 and 1 and stage 1
   `MODULATE(TEXTURE, CURRENT)`: record the pixel.
5. A sampling pixel shader (ps_2_0 `texld r0, t0, s0`, `mov oC0, r0`) with no texture at sampler 0:
   record the pixel (the value an unbound sampler returns).

Probe (added 12 Nov 2026): `probes/ff/ffprobe.c` part A runs steps 1 to 5 as above, x86-64 and x86. It adds a
fourth argument layout without `D3DTA_TEXTURE` (arg1 `DIFFUSE`, arg2 `TFACTOR`, arg0 `SPECULAR`), which shows the
operations that read the stage's texture without naming it, and records `ValidateDevice`. Step 3 sweeps every
operation at stage 1. Step 4 has six variants (A4a to A4f), and step 5 adds ps_1_1 `tex t0` and a bound
white texture as a control. Since ffprobe 2, step A6 repeats step 3 with stage 0 selecting
`TFACTOR`, so that CURRENT and DIFFUSE differ at stage 1. Run it as it is on WARP and record the whole output. Build A's records:
`probes/ff/records/A-ffprobe*.txt`.

ffprobe 3 (12 Nov 2026) prints without a buffer and isolates a case that crashes or hangs the process: it runs
itself as a child, and after a crash it prints "<case> crashed code=<exception> at=<module>+<offset>" (or
"<case> hung") and reruns a child from the next case, which first prints "# ffprobe restarted at case <n>".
The record then reaches its done line, and a crashed case is that case's answer ("WARP: crashes" when the
header says WARP). ffprobe 2 on Windows (run 43207152186) died with an access violation, and its record ends
inside the line of A6 alpha L4 op=7. That line is not the crash: the probe's output was buffered, and the cut
lies at byte 49152 (12 x 4096) of it, so the crash came after that case and ffprobe 3's run names it. Under
Wine, the first case after a hang (but not after a crash) read back the clear colour; read it as unreliable.

First Windows record of ffprobe 3 (run 43214490985, x86-64 and x86, x64 runner complete; the Arm64 runner's
records agree where they finished, and its rerun is run 8): section K of d3d9-tables.md uses it, copied to
`probes/ff/records/WIN-ffprobe3-x64-*.txt`. Every `ProcessVertices` call of part B crashed inside `d3d9.dll`
(access violation at the same offset in each architecture); everything else completed (K-15).

Run 43218687753 (run 8, probes at 31a8fcd4, all 16 records complete) repeats the x64 records unchanged. On
the Arm64 runner ffprobe 3 gives the x64 answers for every case it answered, in x86-64 and x86: three draws
hung there and were killed after 60 s with no answer (A2 stage=0 color L2 op=9, A3 stage=1 color L4 op=16, A6
stage=1 alpha L2 op=17; x64 answers them), and the `ProcessVertices` crash lies at another offset of the
emulated `d3d9.dll`. No label of section K changes.

## WP-19. Vertex blending (own-pending, ff/mod.rs)

Settles the blending formula of the same section F row. Device with `D3DCREATE_SOFTWARE_VERTEXPROCESSING`
(or `MIXED` with software processing on), so that `IDirect3DDevice9::ProcessVertices` returns the
fixed-function pipeline's output directly. Record `D3DCAPS9.MaxVertexBlendMatrices` and
`MaxVertexBlendMatrixIndex` of both the hardware and the software device.

Source vertices: FVF `D3DFVF_XYZB3 | D3DFVF_NORMAL` (and `XYZB1`, `XYZB2` for fewer weights), positions
(1, 2, 3), (-1, 0.5, 2), normals (0, 0, 1), (0.6, 0.8, 0), weights (0.5, 0.25, 0.125), (1, 0, 0), (0, 0, 0),
(0.7, 0.7, 0.7). World matrices `D3DTS_WORLDMATRIX(0..3)`: translations (1, 0, 0), (0, 2, 0), (0, 0, 3)
and (4, 4, 4), the third also scaled by (2, 1, 0.5); view identity; projection identity; viewport
(0, 0, 100, 100, 0, 1). Lighting on with one directional light (direction (0, 0, -1), diffuse white),
material diffuse white, so the output diffuse colour shows the transformed normal.

For `D3DRS_VERTEXBLEND` = `D3DVBF_DISABLE`, `1WEIGHTS`, `2WEIGHTS`, `3WEIGHTS`, `0WEIGHTS` and
`D3DVBF_TWEENING` (with `D3DRS_TWEENFACTOR` 0.25 and a second position stream for tweening), and with
`D3DRS_INDEXEDVERTEXBLENDENABLE` TRUE and FALSE (FVF with `D3DFVF_LASTBETA_UBYTE4` and indices 3, 2, 1, 0
for the indexed case): `ProcessVertices` into an `XYZRHW | DIFFUSE` buffer; record each output vertex's
x, y, z, rhw and diffuse, and the HRESULT.

Probe (added 12 Nov 2026): `probes/ff/ffprobe.c` parts B and C, run with part A. It differs from the text
above in these ways. The projection scales x and y by 1/8 and z by 1/16 and adds 0.5 to z, so that every vertex lands on a
100 x 100 float target. Besides `ProcessVertices`, the draw path is read: each vertex is drawn as a point, with
camera-space position and then camera-space normal generated into coordinate set 0 and written out by a ps_2_0
shader. Matrix set P repeats every case with `_34` = 0.25 in `WORLDMATRIX(1)`, which shows whether the blended
position is divided by its w. Tweening uses a declaration with `POSITION1` and `NORMAL1`. Part C draws
pre-transformed points with rhw 1, 2, 0.5, 0 and -1, and a triangle whose third rhw is 1, 4, 0 or -1, and reads
the coordinate at pixel (30, 30).

Step B2 (added 12 Nov 2026 after the K.2 statement review; ffprobe 4, in the next run with resprobe 3), on the
software device, read through the draw path as part B does: (1) `XYZB1` and `XYZB2` vertices under `2WEIGHTS` and
`3WEIGHTS`, and an `XYZ | NORMAL` vertex under `2WEIGHTS` (K-8a); (2) part B's cases with a view matrix that rotates
by 90 degrees about z and translates by (1, 2, 3) (K-10a); (3) the camera-space normal cases with `D3DRS_LIGHTING`
`FALSE`, with `NORMALIZENORMALS` `TRUE` and `FALSE` (K-10b); (4) `WORLDMATRIX(1)` with a zero column (determinant 0)
under `1WEIGHTS` (K-10c); (5) indexing on with `D3DVBF_DISABLE` and `0WEIGHTS`, indices 3, 2, 1, 0 (K-12a); (6)
indexing on with indices 200, 2, 1, 0 and `WORLDMATRIX(200)` never set (K-12b); (7) tweening with `D3DRS_TWEENFACTOR`
-0.5 and 1.5 (K-13a), and with declarations lacking `POSITION1`, and lacking `NORMAL1` (K-13b); (8) `D3DVBF_DISABLE`
and `0WEIGHTS` with `WORLDMATRIX(0)` given `_34` = 0.25, lighting on and off (K-10d), and with a singular
`WORLDMATRIX(0)` (zero first column, `_34` = 0.25), lighting on (K-10e); (9) indexing on with indices 1, 2, 3, 0 and
`WORLDMATRIX(1)`'s `_34` = 0.25 (i0 non-affine) under `1WEIGHTS` to `3WEIGHTS`, and with indices 3, 2, 1, 0 and only
`WORLDMATRIX(0)` given `_34` = 0.25 under `1WEIGHTS` and `3WEIGHTS` (K-12c: w = 1, the w of matrix i0, or the w of
matrix 0). Record each draw's HRESULT and the read-back position and normal. Probe: `probes/ff/ffprobe4.c` (12 Nov
2026), ffprobe 3's machinery without part A, part C and `ProcessVertices`; set (2) also repeats with
`WORLDMATRIX(1)`'s `_34` = 0.25, set (3) adds lighting on with `NORMALIZENORMALS` `TRUE` as the comparison, set (6)
also runs under `2WEIGHTS`, and set (1) and the cases of (4) to (7) use part B's vertices.

Sets (10) to (12) (added 12 Nov 2026, same run): (10) indexing on with `XYZB4 | LASTBETA_D3DCOLOR | NORMAL` and
with a declaration whose `BLENDINDICES` is `D3DDECLTYPE_D3DCOLOR`, the index DWORD 0x00030201, under `1WEIGHTS`
and `3WEIGHTS` (K-12d: i0 = 1 if the lowest byte comes first, 3 in RGBA order, 0 if the highest byte does);
(11) `DrawIndexedPrimitive` of points from index buffers in the system-memory and the default pool, beside vertex
buffers in each pool, `INDEX16` and `INDEX32`, indices {1, 0}, from start index 0 and 1, and again from 0 after the
indices are rewritten to {0, 1} without a new `SetIndices` (K-14a; lines `B2-11` with both create HRESULTs, each
draw's HRESULT and the camera-space position the point lands with); (12) fog, section M, in an `A8R8G8B8` target
with the diffuse colour green and `FOGCOLOR` red, so a drawn pixel's green is f (lines `FOG s<step> ... px=`):
step 1 vertex fog `LINEAR`, `EXP` and `EXP2` with range off and on, f outside 0 to 1, a `VIEW` translation and
fog off (FG-2, FG-3, FG-6a); step 2 `FOGVERTEXMODE` `NONE` with specular alpha 0.25 (FG-6b); step 3 pre-transformed
vertices with specular alpha 0.25 under each vertex mode and range (FG-6c); step 4 table fog under a perspective
and an identity projection, untransformed and pre-transformed (FG-7a, FG-7b); step 5 `LINEAR` with start = end
(FG-3a); step 6 both modes set (FG-5); step 7 vs_1_1 with and without `oFog`, the fixed-function pixel stage and
a ps_2_0 that outputs `v1` (FG-6d, FG-6e, FG-9); step 8 ps_2_0 after a vs_1_1 and ps_3_0 after a vs_3_0 (FG-6d,
FG-8); step 9 a diffuse alpha of 0.5 with fog colour alpha 0 and 1 (FG-4). The header line prints `RasterCaps`,
`PrimitiveMiscCaps` and each shader's create HRESULT.

## WP-20. Direct3D 8 object lifetimes and LockRect answers (own-pending, vmmate-d3d d3d8.rs)

Settles: section F, row "D3D8 wrapper lifetimes". A Direct3D 8 device as in WP-12. The value of
`AddRef()` and `Release()` is the new reference count; record it after every step below, for every object
the step names, as `<object>=<count>` (count read as `AddRef()` followed by `Release()`).

1. Device: right after creation; after `GetBackBuffer(0, BACKBUFFER_TYPE_MONO, &bb)`; after
   `GetDepthStencilSurface`; after `GetRenderTarget`; after creating a texture, a cube texture, a volume
   texture, a vertex buffer, an index buffer, an image surface, a render target and a depth stencil surface;
   after releasing each.
2. Texture with 3 levels: after `GetSurfaceLevel(1, &s)` the counts of the texture, the surface and the
   device; release the texture while holding s: the counts, then `s->GetDesc`'s HRESULT and
   `s->GetContainer(IID_IDirect3DTexture8, &c)`'s HRESULT and whether c equals the texture; release s.
   Same for a cube texture's `GetCubeMapSurface` and a volume texture's `GetVolumeLevel`.
3. Swap chain: `CreateAdditionalSwapChain`, `GetBackBuffer` from it, release the swap chain while holding
   the back buffer: counts, then the back buffer's `GetDesc` HRESULT; then release it.
4. `Reset` while the application still holds the back buffer from step 1: the HRESULT; then release the
   back buffer and `Reset` again: the HRESULT; the device count.
5. Release the device while holding a texture: the device's final `Release()` value, then the texture's
   `GetDevice` HRESULT and the device count it returns (if any).
6. `LockRect` on a 64 x 64 `A8R8G8B8` managed texture level 0 and on an image surface, with the
   `D3DLOCKED_RECT` preset to (Pitch 0x55555555, pBits 0x66666666), for the rectangles NULL, (0, 0, 64, 64),
   (60, 60, 70, 70), (10, 10, 5, 5), (0, 0, 0, 0), (-1, 0, 4, 4), and a second `LockRect` while locked:
   record the HRESULT and the Pitch and pBits (as "preset" when unchanged, else whether pBits points
   inside the first lock's memory and the offset).
7. CopyRects between two 64x64 X8R8G8B8 system-memory surfaces: an empty source rectangle (left == right, inside
   both), an inverted one (right < left), a NULL rectangle array with the point array {(8, 8)}, and a count of 0
   with the rectangle array {(0, 0, 4, 4)} and the point array {(8, 8)}: each HRESULT, and for the copies, where
   a marked source pixel lands (F8-4).
8. Render states 10, 30, 40 and 164 right after CreateDevice (GetRenderState's value); then set each to 7,
   Reset with the same parameters, and read them again (F8-8).
9. The x87 control word (F8-1), x86 only: load 0x27F (fnclex, fldcw), then `CreateDevice`, and read the word
   (fnstcw); then the same before and after `SetRenderState`, `Clear`, `GetBackBuffer`, `Present`, `Reset` and the
   device's last `Release`; once without and once with `D3DCREATE_FPU_PRESERVE`.
10. A declaration that binds one register twice (D8-3): `CreateVertexShader` with no function and the declaration
   (a) register 0 and register 5 (`D3DCOLOR`) on stream 0, as a control; (b) register 0 twice on stream 0 (offsets 0
   and 12, the first covering the target and the second off it), then register 5; (c) register 0 and register 5 on
   stream 0 (red) and register 5 again on stream 1 (green). Record each HRESULT and, for the accepted ones, draw one
   triangle with lighting off and read the centre pixel (blue clear colour: neither; red: the first binding; green:
   the second).
11. CopyRects between two 16 x 16 DXT1 image surfaces (F8-4a), the source's blocks numbered 1 to 16 in their first
   byte and the destination cleared: rectangle {4, 4, 8, 8} to (8, 8); {2, 2, 6, 6} to (8, 8); {4, 4, 8, 8} to (6,
   6); {12, 12, 16, 16} to (0, 0); {4, 4, 7, 7} to (8, 8); {0, 0, 8, 4} to (4, 8). Record the HRESULT and the
   destination's blocks (lines `L11 <case> hr= pitch= map=`, the first byte of each block, row by row). Added 13 Nov
   2026 for the run after run 19. Run 21 (43379436954) ran it on both runners.

Probe (13 Nov 2026): `probes/ff/d8lifeprobe.c`, x86 only (a 64-bit process gets no `IDirect3D8`), sha256 75e8c9df72eb7b86...
Each step runs in a child process of the probe, so a crash on a freed object ends only that step (lines `L<step>
...` and `CHILD step=<n> exit=<code>`, 20 s per step); steps 1 to 10 above, in order. Built with Ubuntu's mingw-w64
13, `-O1 -Wall -static`, no warnings.

Run 19 (43355707536, 13 Nov 2026; d8lifeprobe from 6a72ce1b on x86 on both runners; records
WIN-d8lifeprobe-r19-x64-i686 and -arm64-i686, the same lines apart from the run time) ran
steps 1 to 10, each child with exit code 0. It settled F8-1's loads (at CreateDevice and Reset), F8-2,
F8-3 for an image surface and a texture level, F8-4's empty rectangle and count of 0, F8-8 and D8-3 (refused). Still
open: whether CreateDevice and Reset clear pending exceptions (F8-1), and a cube face's LockRect (F8-3).

## WP-21. State block references and the application's reference count (SB-18)

Settles: section F, row SB-18. A Direct3D 9 device (HAL, windowed, as in section 0). Create a 64 x 64
`A8R8G8B8` texture, a 256-byte vertex buffer, a 256-byte 16-bit index buffer, a vertex declaration (one
FLOAT3 position) and a vertex shader (`vs_2_0` that writes the position). Bind them: `SetTexture(0, ...)`,
`SetStreamSource(0, ..., 0, 12)`, `SetIndices`, `SetVertexDeclaration`, `SetVertexShader`. Record each
object's count (`AddRef()` followed by `Release()`) after each step:

1. after binding;
2. after `CreateStateBlock(D3DSBT_ALL)`;
3. after unbinding everything (Set with NULL), while the block exists;
4. after the block's `Apply`;
5. after unbinding again, then after the block's final `Release`;
6. steps 2 to 5 again with a recorded block (`BeginStateBlock`, the five Set calls, `EndStateBlock`) in
   place of `CreateStateBlock`.

## WP-22. Failed Set calls while a state block records (SB-19)

Settles: section F, row SB-19. A Direct3D 9 device as in WP-21, with a vertex shader bound so that
constants exist. Before each case, set the named state to value A. Then `BeginStateBlock`, the failing call
(record its HRESULT), `EndStateBlock`, set the state to value B, the block's `Apply`, and record whether
the state reads back A, B or something else (with the Get call's HRESULT):

1. light 1 defined (directional, diffuse (1, 0, 0, 1)) as A; failing call `SetLight(1, NULL)`; B: diffuse
   (0, 1, 0, 1).
2. `SetStreamSourceFreq(0, ...)`: A = 1, failing call with frequency 0; B = 2.
3. vertex shader constants 250 to 255 = A (all components 1.0); failing call
   `SetVertexShaderConstantF(250, v, 10)` with v all 2.0; B: all 3.0; read constants 250 to 255.
4. `SetTexture(300, tex)` (stage out of range): HRESULT only, then `Apply` on a device whose stage 0
   texture changed after the recording: whether stage 0 is touched.

## WP-23. Follow-ups to runs 3 and 4 (FS-3, FS-5, FS-2e, SB-3a, SB-D, SB-D2; fourth in the next run)

Settles: [d3d9-tables.md](d3d9-tables.md) FS-3 (z-order), FS-5 (other style bits, hidden windows, the
rectangle), SB-3a (`DMAPOFFSET` on samplers 1 to 15 and 256 to 260) and SB-D (`D3DTSS_CONSTANT` on stages 1
to 7). Additions to the existing window-style and state-block probes; the device is created as now.

1. Header: the file version of `d3d9.dll` (`GetFileVersionInfoW`), as section 0 asks.
2. Z-order (FS-3): W1's sequence of FS-4, for a `Direct3DCreate9` and a `Direct3DCreate9Ex` device,
   (a) as in run 3; (b) after `SetForegroundWindow` on the window, retried until `GetForegroundWindow`
   returns it or 5 seconds pass; (c) with another window of the probe made the foreground window before
   `CreateDevice`, so that the device window is not in the foreground. After every step record whether
   the window is the foreground window and whether `WS_EX_TOPMOST` is set.
3. Other bits (FS-5 item 1): W3, `WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_CLIPCHILDREN | WS_HSCROLL |
   WS_VSCROLL` with `WS_EX_DLGMODALFRAME | WS_EX_ACCEPTFILES | WS_EX_CONTROLPARENT | WS_EX_APPWINDOW`;
   W4, `WS_POPUP | WS_VISIBLE | WS_DLGFRAME` (half of `WS_CAPTION`) with `WS_EX_LAYERED | WS_EX_STATICEDGE`
   (`SetLayeredWindowAttributes` with alpha 255 first). Steps 1, 2 and 7 of FS-4: style and extended
   style after each.
4. Hidden window (FS-5 item 2): W1 without `WS_VISIBLE`, never shown: style, extended style and
   `IsWindowVisible` after steps 1, 2 and 7 of FS-4.
5. Rectangle (FS-5 item 3): W1 with a fullscreen back buffer of 800 x 600 (or the smallest other mode
   `EnumAdapterModes` lists; record it): the window rectangle and the display mode after steps 1, 2 and 7.
6. State blocks (SB-3a, SB-D): WP-2's lines for `D3DTSS_CONSTANT` on stages 1 to 7, and for
   `D3DSAMP_DMAPOFFSET` on samplers 1, 15, `D3DDMAPSAMPLER` (256) and `D3DVERTEXTEXTURESAMPLER0` to `3`
   (257 to 260), with the Set HRESULT of each.
7. Fullscreen from fullscreen (FS-2e): W1 with a `Direct3DCreate9` and a `Direct3DCreate9Ex` device, each
   with behaviour flags 0. (a) CreateDevice fullscreen; `Reset` to fullscreen with the same parameters;
   `Reset` to fullscreen with another back buffer size from `EnumAdapterModes` (record it); `Reset` to
   windowed. (b) As (a), but after the first fullscreen `Reset` the probe calls `SetWindowLongW(GWL_STYLE,
   current | WS_CAPTION | WS_THICKFRAME)` and `SetWindowLongW(GWL_EXSTYLE, current | WS_EX_WINDOWEDGE)`. After
   every step record the style, the extended style and the window rectangle, and the HRESULT of each call.
8. Recorded blocks and `D3DTSS_CONSTANT` (SB-D2): set `D3DTSS_CONSTANT` to 0x11111111 on stages 0 and 7;
   `BeginStateBlock`; set it to 0x22222222 on both; `EndStateBlock`; set 0x33333333 on both; `Apply`; record
   the Get of both stages. Then set 0x44444444, `Capture`, set 0x55555555, `Apply` and record again. Record
   every HRESULT, and the value Get returns between `BeginStateBlock` and `EndStateBlock`.

## WP-24. DXGI fullscreen window style (DX-5; first in the next run)

Settles: [d3d9-tables.md](d3d9-tables.md) DX-5 (what DXGI does to the swap chain's window on going
fullscreen, on going windowed and on the release). The same shape as WP-1. Section 0's frame applies with a
Direct3D 11 device instead of Direct3D 9: `D3D11CreateDevice` with `D3D_DRIVER_TYPE_HARDWARE`, else
`D3D_DRIVER_TYPE_WARP` (key `device=hw|warp`), and the header adds the file version of `dxgi.dll`.

Windows (each created fresh for each case, top-level unless said otherwise, at (50, 50), 640 x 480): W1 to
W4 of WP-1, and W5, a `WS_CHILD | WS_VISIBLE` window of 320 x 240 at (10, 10) inside a W1 (the swap chain on
the child). Before the device the probe creates a second plain visible top-level window for `above_other`.

Variants for each window: the swap chain from `IDXGIFactory1::CreateSwapChain` with `Windowed` TRUE, the
window's client size, `DXGI_FORMAT_R8G8B8A8_UNORM`, and
(a) `DXGI_SWAP_EFFECT_DISCARD`, one buffer, flags 0;
(b) as (a) with `DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH`;
(c) `DXGI_SWAP_EFFECT_FLIP_DISCARD`, two buffers, flags 0 (`ResizeBuffers` after each switch, as Microsoft
asks for the flip model);
(d) as (a) after `MakeWindowAssociation(window, DXGI_MWA_NO_WINDOW_CHANGES)`.
Before step 2 the probe calls `SetForegroundWindow` on the window (its top-level parent for W5), retried
until `GetForegroundWindow` returns it or 5 seconds pass, and records whether it succeeded.

Steps, recording the window state (below) after each:

1. S0: after creating the swap chain.
2. S1: `SetFullscreenState(TRUE, NULL)` (record the HRESULT; if it fails, record S0 again as S1, retry once
   after the foreground step, and stop the case if it fails again).
3. S2: `SetFullscreenState(FALSE, NULL)`.
4. S3: `SetFullscreenState(TRUE, NULL)` again.
5. S4: the application changes the style while fullscreen: `SetWindowLongW(GWL_STYLE, WS_OVERLAPPEDWINDOW |
   WS_VISIBLE)` (for W5: `WS_CHILD | WS_VISIBLE | WS_BORDER`) and `SetWindowLongW(GWL_EXSTYLE,
   WS_EX_APPWINDOW)`; record; then `SetFullscreenState(FALSE, NULL)`; record as S5.
6. S6: `SetFullscreenState(TRUE, NULL)`, then release the swap chain while fullscreen (against DX-4's advice,
   to see what Windows does; run it last in the case and record a crash as `S6 crashed` from the probe's own
   exception handler); record.
7. S7: a new windowed swap chain on the same window, `ResizeTarget` with 800 x 600 and
   `DXGI_FORMAT_UNKNOWN`; record; then `SetFullscreenState(TRUE, NULL)` and `ResizeTarget` with the smallest
   other mode `IDXGIOutput::GetDisplayModeList` lists; record; then `SetFullscreenState(FALSE, NULL)` and
   release; record.

Window state at each step: `GetWindowLongW(GWL_STYLE)` and `(GWL_EXSTYLE)`, `GetWindowRect`, `IsWindowVisible`,
`IsIconic`, `IsZoomed`, whether `WS_EX_TOPMOST` is set, `above_other` (as in WP-1), whether the window is the
foreground window, `GetFullscreenState`'s answer, and the current display mode (`EnumDisplaySettingsW` with
`ENUM_CURRENT_SETTINGS`: width, height, frequency).

On a runner without an interactive desktop, or where every `SetFullscreenState(TRUE)` returns
`DXGI_ERROR_NOT_CURRENTLY_AVAILABLE`, record that and the header lines; the lead decides whether another
runner is needed. The 32-bit build runs the same cases.

## WP-25. The D3D8 and D3D7 z-bias in depth units (ZB-2; third in the next run)

Probes (12 Nov 2026): `probes/ff/zbprobe8.c` (steps 1 to 4, the sign case and the out-of-range Sets on a Direct3D
8 device; lines `ZB ...`; x86 only, since a 64-bit process gets no `IDirect3D8`) and
`probes/ff/d7probe.c` (the Direct3D 7 z-bias on a 64 x 64 target with a 16-bit z-buffer, lines `ZB7 ...`, and
the stage-0 filter and address Sets and Gets, lines `TS7 ...`). zbprobe8 also Sets ZBIAS to 0xFFFFFFFF. J1 and
the rest of J2 below are in neither probe yet.

Settles: [d3d9-tables.md](d3d9-tables.md) ZB-2, how far one unit of `D3DRS_ZBIAS` (D3D8) or
`D3DRENDERSTATE_ZBIAS` (D3D7) moves a polygon's depth, expressed in the units of D3D9's `D3DRS_DEPTHBIAS`.
Section 0's frame, with a Direct3D 8 device (`Direct3DCreate8`, `D3DDEVTYPE_HAL` on WARP, else
`D3DDEVTYPE_REF`; record which) and the file version of `d3d8.dll` in the header.

Setup: a windowed device of 256 x 256, back buffer `D3DFMT_X8R8G8B8`, `D3DPRESENTFLAG_LOCKABLE_BACKBUFFER`,
depth formats in turn `D3DFMT_D24S8` and `D3DFMT_D16` (skip one that `CheckDepthStencilMatch` refuses and
record that). Lighting off, culling off, an orthographic projection (identity world, view and projection),
`D3DFVF_XYZRHW | D3DFVF_DIFFUSE` quads covering the whole target, so that a quad's depth is exactly its z.

For each depth format, each reference depth `z0` in 0.25, 0.5 and 0.75, and each `n` in 1, 2, 4, 8 and 16:

1. Clear colour to black and depth to 1.0. `D3DRS_ZFUNC` = `D3DCMP_LESS`, z-writes on, `D3DRS_ZBIAS` 0:
   draw a red quad at `z0`.
2. Set `D3DRS_ZBIAS` to `n` and draw a green quad at `z0 + d`.
3. Read the centre pixel (`LockRect` on the back buffer, or `CopyRects` into an image surface): green means
   the biased quad passed.
4. Find by bisection (24 steps, `d` between 0 and 0.01) the largest `d` at which the green quad still passes;
   record it as `offset(n, z0, format)`, and `GetRenderState(D3DRS_ZBIAS)` after step 2.

Also record, once per format with `n` = 16, the same bisection with the red quad drawn with `ZBIAS` 16 and
the green with 0 (the sign of the bias), and the HRESULT of `SetRenderState(D3DRS_ZBIAS, 17)` and the value
`GetRenderState` returns after it.

If `ddraw.dll` gives a Direct3D 7 device on the runner (`IDirect3D7::CreateDevice` with
`IID_IDirect3DTnLHalDevice`, then `IID_IDirect3DHALDevice`; record which, or that none exists), repeat steps 1
to 4 with `D3DRENDERSTATE_ZBIAS` on a 256 x 256 render target with a 16-bit z-buffer, for `z0` = 0.5 and `n`
in 1, 8 and 16. On that device also set, on stage 0, `D3DTSS_MAGFILTER` to each `D3DTFG_` value (1 to 5),
`D3DTSS_MINFILTER` to each `D3DTFN_` value (1 to 3), `D3DTSS_MIPFILTER` to each `D3DTFP_` value (1 to 3) and
`D3DTSS_ADDRESS` to `D3DTADDRESS_CLAMP`, and record each Set's HRESULT and the `GetTextureStageState` answer
(for `ADDRESS` also those of `ADDRESSU` and `ADDRESSV`): TS-2 and TS-5.

Steps J1 and J2 (added 12 Nov 2026; d3d9-tables.md section J), on the same Direct3D 7 device:

- J1. On the fresh device, `GetRenderState` of each state LR-1 lists and of ZBIAS, and
  `GetTextureStageState` of stage 0's ADDRESS, ADDRESSU, ADDRESSV, BORDERCOLOR, MAGFILTER, MINFILTER,
  MIPFILTER, MIPMAPLODBIAS and MAXANISOTROPY: record each HRESULT and value. Then for each state LR-1 lists,
  `SetRenderState` with TEXTUREMAG 2, TEXTUREMIN 6, the three address states `D3DTADDRESS_CLAMP`,
  BORDERCOLOR 0x00ff0000, MIPMAPLODBIAS 0xbf800000, ANISOTROPY 4, TEXTUREHANDLE 0 and 1 for every other one:
  record the Set's HRESULT, then the HRESULT and value of its `GetRenderState` and the stage 0 Gets above.
  Also record the Get of stage 0's MAXMIPLEVEL on the fresh device (LR-7).
- J2. Set stage 0's MAGFILTER to `D3DTFG_FLATCUBIC` and ZBIAS to 3. For each type `D3DSBT_ALL`,
  `D3DSBT_PIXELSTATE` and `D3DSBT_VERTEXSTATE`: `CreateStateBlock`, set MAGFILTER `D3DTFG_POINT` and ZBIAS
  7, `ApplyStateBlock`, record both Gets, `DeleteStateBlock`, and set FLATCUBIC and 3 again. Then
  `BeginStateBlock`, set MAGFILTER `D3DTFG_LINEAR` and ZBIAS 9, record both Gets; `EndStateBlock`, record
  both Gets; `ApplyStateBlock`, record both Gets. Then, with a created `D3DSBT_ALL` block b: `BeginStateBlock`
  twice, `ApplyStateBlock(b)`, `CaptureStateBlock(b)`, `EndStateBlock` twice, and `ApplyStateBlock(0)`:
  record each HRESULT, and both Gets after the first `EndStateBlock` and again after `ApplyStateBlock(b)`
  (LR-13, LR-13a). Last, `DeleteStateBlock(b)`, `BeginStateBlock`, `ApplyStateBlock(0)`, `CaptureStateBlock(0)`,
  `ApplyStateBlock(b)`, `CaptureStateBlock(b)` and `EndStateBlock`: record each HRESULT, which shows whether the
  recording or the handle is checked first (LR-13a, LR-T22).
- J3 (added 12 Nov 2026, LR-13b). With a created `D3DSBT_ALL` block b and stage 0's MAGFILTER at
  `D3DTFG_FLATCUBIC`: `BeginStateBlock`, `CreateStateBlock(D3DSBT_ALL)`, `DeleteStateBlock(b)`,
  `DeleteStateBlock(0)`, set MAGFILTER `D3DTFG_POINT`, `EndStateBlock` as r, then `ApplyStateBlock(b)` and the
  MAGFILTER Get, `ApplyStateBlock(r)` and the Get, `DeleteStateBlock(r)` and `DeleteStateBlock(b)`: record
  each HRESULT, the handle the inner `CreateStateBlock` returns, and whether `ApplyStateBlock` of that handle
  after `EndStateBlock` succeeds.

- J4 (added 13 Nov 2026, TS-2). Set stage 0's ADDRESSU and ADDRESSV to `D3DTADDRESS_WRAP` and ADDRESS to
  `D3DTADDRESS_CLAMP`, then ADDRESSU to `D3DTADDRESS_MIRROR`: record the Gets of ADDRESS, ADDRESSU and ADDRESSV
  after each Set. Then ADDRESS to `D3DTADDRESS_BORDER`, then ADDRESSV to `D3DTADDRESS_MIRROR`, the same Gets.

Run 14 (43310492888, 12 Nov 2026; records `WIN-d7probe-r14-*-i686`, x86 on both runners, the same lines on both)
ran the `TS7` and `ZB7` lines above and J3 and the LR-10 part of J2 again (equal to run 9's lines): it settled TS-2's
and TS-5's Gets and ZB-3 on Direct3D 7, and showed that WARP's Direct3D 7 device draws no z-bias (ZB-2).

Probe for J3 and the LR-10 part of J2 (12 Nov 2026): `probes/ff/d7probe.c` (lines `J j10 ...` and `J j3 ...`): Set
stage 0's MAGFILTER and ZBIAS, then a Get of both straight after a Set inside `BeginStateBlock` and `EndStateBlock`,
after `EndStateBlock` and after `ApplyStateBlock` (LR-10), then J3's sequence. It runs with resprobe 3; the rest
of J1 and J2 stays with WP-25's probe.

Output lines: `<format> z0=<z0> n=<n> offset=<d> get=<value>`, plus the sign and the out-of-range lines;
for J1 `j1 <state number> set=<hr> get=<hr>,<value> stage0=<values>`, for J2 `j2 <type or phase>
magfilter=<value> zbias=<value>`, for J3 `j3 <call> hr=<hr> [handle=<h>] [magfilter=<value>]`.

## WP-26. Transforms in state blocks (SB-7, SB-7a; second in the next run)

Run `probes/sbtt/sbprobe.c` (d3d9-tables.md SB-7a lists its cases) as it is, x86-64 and x86, on WARP. It
covers WP-5's matrices and adds `Capture`, recorded blocks, two recordings in a row, `MultiplyTransform`
while recording, and software and hardware vertex processing. Record the whole output. It needs no
rendering and takes about a second.

## WP-27. `D3DTTFF_PROJECTED` across vertex and pixel modes (TT-10 to TT-12; third in the next run)

Run `probes/sbtt/ttprobe.c` (d3d9-tables.md C.2 lists its combinations) as it is, x86-64 and x86, on WARP.
Record the whole output; its first line names the render-target format it used. About 1,280 quads with
one-pixel readbacks. Since 12 Nov 2026 the probe is ttprobe 3 (its first line says so): part 3 adds 120
quads with a coordinate set the vertex does not supply and with generated camera-space positions, which
settle TT-12f and TT-12g (build A's record: probes/sbtt/records/A-ttprobe3-part3.txt); parts 1 and 2
are unchanged.

## WP-28. Lock regions, ATI1N and ATI2N pitch, and DirectDraw cube face sets (section L)

Settles the rules of d3d9-tables.md section L (lock regions, ATI1N/ATI2N pitch, DirectDraw cube face sets;
written from build A's records). Run `probes/ff/resprobe.c` as it is, x86-64 and x86, and record the whole
output. Nothing is drawn, but resprobe creates a HAL device, which is WARP on a runner without a GPU. The
managed, system-memory and scratch pools and `ddraw.dll`'s surfaces are answered by Windows itself (WIN+WARP is
enough); default-pool locks and the formats a driver offers are WARP's answers there, and need a GPU record
(section L says which rule needs which). Build A's records: `probes/ff/records/A-resprobe*.txt`.

1. `LockRect` with no rectangle and with ten rectangles: inside, the whole level, past the edge, wholly
   outside, inverted, empty, a negative left edge, and, for DXT1, a start off the block grid, an end off the
   grid, and an aligned one. These run on `A8R8G8B8` and `DXT1` textures and surfaces in the managed,
   system-memory, scratch and default pools (dynamic textures where the pool needs it), and on a DXT1 level of
   2 x 2. Record the HRESULT, the pitch and the offset from the pointer of the whole-level lock.
2. `LockBox` on managed, system-memory and (since resprobe 2) scratch volume textures (16 x 16 x 16), with six
   boxes. Record the same values.
3. `ATI1N` and `ATI2N` (and DXT1 for comparison): `CheckDeviceFormat`, then a 128 x 128 scratch surface and
   a managed texture. Record the whole-level pitch and the offsets of rectangles at (60, 60), (64, 64), (4, 4)
   and (1, 1). WARP does not offer ATI1N or ATI2N, and Windows then refuses the scratch surface as well, so
   the pitch with the formats offered needs a GPU whose driver offers them.
4. `IDirectDraw7::CreateSurface` of a cube map with all faces, with +X only, -Z only, +X -X +Z and -Y +Y, with
   `DDSCAPS2_CUBEMAP` and no face, with a face and no `DDSCAPS2_CUBEMAP`, and with all faces at 64 x 32. Each
   runs in system and in video memory. Record the HRESULT, the root's `dwCaps2`, the `dwCaps2` of every
   surface `EnumAttachedSurfaces` reports, and `GetAttachedSurface`'s HRESULT for each of the six faces.

5. (resprobe 3, added 12 Nov 2026 for the clean lane's open cases; NEEDS-SOURCE in section L) `LockBox` on a
   DXT1 volume (16 x 16 x 4) in the managed, system-memory and scratch pools, with an aligned box, a box whose
   start is off the grid, and one whose end is off it (LK-3a); creating an ATI1N and an ATI2N volume texture in
   the scratch and managed pools (AT-3a); a 32-bit cube map request without `DDSCAPS_TEXTURE` (CU-2a); and,
   on a Direct3D 7 device, `IDirect3DDevice7::Load` from all faces to +X -X +Z, from +X -X +Z to all faces and
   from -Y +Y to +X, recording the HRESULT and which destination faces changed (CU-5).
   Also: a mipmapped cube map (all faces, and +X -X +Z; 3 levels) in system and video memory, with
   `GetAttachedSurface` for each face bit from the root and from a level-1 surface, recording the HRESULT and
   the found surface's `dwCaps2` and width (CU-2b); and, x86-64, the Direct3D 7 device's
   `dpcTriCaps.dwTextureCaps`, or the HRESULT if no device is created (CU-4a).
   Probes (12 Nov 2026): `probes/ff/resprobe3.c` (LK-3a with DXT1 and DXT5, AT-3a in the scratch, managed and
   system-memory pools, CU-2a and CU-2b in both memories) and `probes/ff/d7probe.c` (CU-4a, from
   `IDirect3D7::EnumDevices` and from the first device `CreateDevice` makes among T&L HAL, HAL and RGB; CU-5; and
   section J's LR-10 and LR-13b cases, WP-25). d7probe is a probe of its own because `d3d.h` and `d3d9.h` cannot
   be included together.

First Windows record (resprobe 1, run 43207152186, x86-64 and x86 on the x64 and Arm64 runners; copied to
`probes/ff/records/WIN-resprobe-*.txt`): it settled LK-2, LK-3, AT-3, CU-2, CU-3 and the new CU-4, and changed
AT-3 and CU-2 from build A's answers. Still open: LK-2a (default pool) and AT-2 (ATI1N and ATI2N offered),
both on a GPU; resprobe 2's scratch volume on the next oracle run.

resprobe 2 (runs 43214490985 and 43218687753): the scratch volume answers as the managed and system-memory
ones (LK-3, record lines `L A8R8G8B8 scratch volume ...`), and run 8's Arm64 records equal the x64 ones line for
line in x86-64 and x86, as do sbprobe's and ttprobe's.

## WP-29. Device caps and the declaration an FVF makes (sections P and Q)

Settles: section P's reference values (the caps a Windows device reports, beside what our executor supports) and
section Q's FVF rules. On the plain runner and on WARP, x86-64 and x86: (1) `D3DCAPS9` from
`IDirect3D9::GetDeviceCaps` for `D3DDEVTYPE_HAL` and `REF`, and from a HAL device created with software vertex
processing, as eight DWORDs per line with their DWORD offset (`CAPS9 <device> <offset>:`); (2) `D3DCAPS8` from
`IDirect3D8::GetDeviceCaps` for the HAL, the same way (`CAPS8 hal <offset>:`); (3) for 27 FVF codes (every
position kind, `XYZB1` to `XYZB5` with and without each `LASTBETA` flag, texture coordinate sizes, and invalid
codes), `SetFVF`'s HRESULT, `GetFVF`, and the elements of the declaration `GetVertexDeclaration` returns (stream,
offset, type, method, usage, usage index). Probes: `probes/ff/capsprobe.c` (1, 3) and `probes/ff/caps8probe.c` (2,
which loads d3d8.dll at run time), 12 Nov 2026. (4) For the rest of section Q (FV-2a, FV-2b, FV-3, FV-3a, FV-4, FV-5,
FV-6), on a HAL device created with software vertex processing: eight more FVF codes as in (3); `SetFVF(0)` after
a valid code (`FVF0`: its HRESULT, `GetFVF` and the declaration's element count); and 30 element arrays, each
with `CreateVertexDeclaration`'s HRESULT and, when it makes a declaration, `SetVertexDeclaration`'s HRESULT, then
`GetFVF` and the element count (`DECL <case>`). Probe: `probes/ff/declprobe.c`, 12 Nov 2026, for the run after.
(4) ran in runs 14 (43310492888) and 15 (43317390128, with ten more cases) of 12 Nov 2026, complete on both runners
and both architectures (records `WIN-declprobe-r14-*` and `WIN-declprobe-r15-*`; the four records of each run agree).
(5) For the cases section Q still names as not recorded, on the same device (declprobe round 4): (a) right after
`CreateDevice`, `GetFVF` and whether `GetVertexDeclaration` returns a declaration (`NEWDEV`), and `GetFVF` after
`SetFVF(XYZ)` then `SetVertexDeclaration(NULL)` (`DECLNULL`) (FV-3a); (b) the FVF codes 0x0032 (`PSIZE` beside
`NORMAL`, FV-2), 0x900A (`XYZB3` with both flags, FV-2a), 0x4014 and 0x410E (FV-3 item 1), 0x2008, 0x21F2 and 0x6002
(the `FOG` element's place, FV-3 item 2), as in (3); (c) after the recorded `SetFVF(0)` block's apply, the current
declaration's element count as well (FV-3a); (d) element arrays, each as in (4) and with the elements of the
declaration it makes: position1, normal1 and tex_gap after `SetFVF(XYZRHW)` (FV-4 item 4); `FLOAT1`, `FLOAT3` and
`FLOAT4` weights alone, `FLOAT4` weights with `UBYTE4` indices, and FV-2a's exception declaration (`D3DCOLOR` weight,
`UBYTE4` indices) (FV-4 item 2); the position second, and texture sets 1 then 0 (item 3); a `NORMAL` on stream 1
beside a stream-0 position, and `COLOR` 2, `TANGENT` 0 and `FOG` 0 beside a position (item 5); the methods with the
input types Microsoft's "D3DDECLMETHOD" page allows: `UV` with type `UNUSED` at stream 0, offset 0, on `TEXCOORD` 0,
`PARTIALU` on a `FLOAT3` `TANGENT`, `LOOKUP` on a `FLOAT2` `SAMPLE`, `LOOKUPPRESAMPLED` with type `UNUSED` on
`SAMPLE`, and `CROSSUV` with type `UNUSED` on `NORMAL` (a type the page does not allow for `CROSSUV`; FV-4 item 6,
FV-5 item 3); `SAMPLE` with method `DEFAULT`; stream 0xFF at offset 0 with type `UNUSED` and a method, usage or usage
index of 1, each after a position and before a `NORMAL` element and the end (FV-5 item 3); (e) a null array and a
null `ppDecl`, each in a child process of the probe, so that a crash is printed instead of ending the probe (FV-5
item 3). Probe: `probes/ff/declprobe.c` round 4 (13 Nov 2026; lines `NEWDEV`, `DECLNULL`, `DECL2 <case> prior=<FVF>
...` with the elements, `FVF0 recording decl=`, and `CHILD null_array` / `CHILD null_out` from child processes, each
followed by the child's exit code; under a second per architecture, as rounds 1 to 3). (6) After run 18, in declprobe
round 5 with the same lines: (a) `FLOAT4` `POSITIONT` 0 with `FLOAT1` `BLENDWEIGHT` 0, with `UBYTE4` `BLENDINDICES`
0, and with both (FV-4 item 2); (b) `CROSSUV` with type `D3DCOLOR`, `FLOAT4`, `SHORT4` and `UBYTE4` on `NORMAL` 0,
`FLOAT3` on `NORMAL` 1 and `FLOAT3` on `TANGENT` 0, each at 12 after a position (FV-5 item 3); (c) the Direct3D 8
declaration that binds one register twice (D8-3) is WP-20 step 10, in d8lifeprobe; (d) after a position, `D3DCOLOR`
`COLOR` 2 then a `FLOAT2` `TEXCOORD` 0, and `FLOAT1` `FOG` 0 then `FLOAT3` `TANGENT` 0 (FV-4 item 5); (e) on the new
device, `GetRenderState` of `D3DRS_POINTSIZE`, `POINTSIZE_MIN` and `POINTSIZE_MAX` and the caps' `MaxPointSize`
(CP-1b; line `RSDEF`). Probe: declprobe round 5 (13 Nov 2026). Run 18
(43345953811) ran round 4 of (5) on both runners and both architectures: four identical records, and every case of
(5) answered. Run 21 (43378575736) ran round 5 of (6): the three complete records answer every
case (the Arm64 x86-64 one was cut at its 60 s limit; run 22 reruns it). (7) After run 21, declprobe
round 6 with the same lines: `FLOAT2` `TEXCOORD` 0 then `D3DCOLOR` `COLOR` 2, and then `FLOAT1` `FOG` 0 (an
element outside the FVF table after a texture set); `FOG` 0, `TANGENT` 0 and `COLOR` 2, and those three with
`BINORMAL` 0 (three
and four such elements), each after a position (FV-4 item 5).

## WP-F1. Font metrics (FONT-N1 to FONT-N8; after v1)

Not needed for v1 (the helper of [font-metrics-helper.md](font-metrics-helper.md) answers these), but it is
the Windows oracle for the golden-corpus rewrite. Build our probe `tests/engine/fontenum.c` for Windows and
run its `dump` mode twice: once over the runner's own fonts, and once after adding the synthetic fonts of
test FT-N4 ([controller-font-index.md](controller-font-index.md) section 7.2) with
`AddFontResourceExW(path, FR_PRIVATE, NULL)`, recording only the synthetic families. Record the font files'
sha256 with the dump.

## The registry scan needs no Windows probe

[registry-text-scan.md](registry-text-scan.md) concerns the text files of a Wine prefix, a format Windows
never reads; its rules are observed on Wine's own loader (sections 2 and 4) or are our policy.

## Next run

Order for the next Windows probe run (11 Nov 2026). New probes go into a set of their own, so that the clean set
keeps its timing. The Arm64 job used 18 of its 25 minutes in run 3 with every set and 6 in run 4 with the
clean set. To fit whatever the new set costs, each probe runs as its own process with a 2-minute limit
and writes its own output file, and the job starts no new probe after minute 20, so a cut-off loses only
the probes at the end of this list:

Reordered 11 Nov 2026 by our decision: the Direct3D 8 face moves into a DLL of its own under the
LGPL, so WP-20 and a further Direct3D 8 probe are no longer needed for the release, and the
probes that the publication of vmmate_d3d.dll and vmmate-d3d9 waits for come first. Because WP-18 and
WP-19 are slow and now run early, a cut-off at minute 20 loses the cheap state-block probes at the end.

1. WP-24 (DX-5, DXGI fullscreen window style): the rewrite of com/fullscreen.rs waits for it. One Direct3D
   11 device per case on WARP, no drawing; about the cost of WP-1.
1a. WP-26 and WP-27 (SB-7a and TT-12; added 12 Nov 2026 after acceptance B): they settle the two
   behaviours on which the rewritten Direct3D unit failed the board. Until they run, the rules keep
   build A's answers. WP-26 is cheap; WP-27 draws. WP-27's ttprobe 3 also settles TT-12f and TT-12g.
2. WP-18 and WP-19 (the fixed-function choices of vmmate-d3d9 `ff/`: stages without a texture, vertex
   blending): they draw and read pixels back on WARP.
2a. WP-28 (section L: lock regions, ATI1N/ATI2N pitch, DirectDraw cube face sets): first run done (43207152186);
   rerun resprobe 2 with ffprobe 3. Next: step 5 (resprobe 3 and d7probe: LK-3a, AT-3a, CU-2a, CU-2b, CU-4a, CU-5,
   and section J's LR-10 and LR-13b) with WP-19 step B2 (ffprobe 4: K-8a, K-10a to K-10e, K-12a to K-12d, K-13a,
   K-13b, K-14a, and section M's fog in set (12)) and WP-29 (capsprobe and caps8probe: sections P and Q); the five
   probes are written. WP-20 (Direct3D 8 lifetimes and LockRect) and WP-25's ZB-2 go in the run after, once their
   probe is written, with WP-29 (4) (declprobe, section Q; written). LK-2a and AT-2 need a GPU runner, which is
   not planned before RC1; both
   ship on build A's answers, retained.
2b. Run 9 (43265482832, 12 Nov 2026) ran step 5 with ffprobe 4 and WP-29: every record complete except caps8probe on
   x86-64, where a 64-bit process gets no `IDirect3D8` (a fact; the probe now prints which step failed and its done
   line). The second run takes ffprobe 4 set (12) again for its new `vs11_fogf` cases (run 9's vs_1_1 `oFog` shader
   was refused), declprobe (WP-29 (4)), caps8probe on x86 only, and the probes still to write. Set (12) gained, for
   the clean lane's questions of 12 Nov: step 7 with fog off and the shaders vs11_d1rgb (`oD1` without .w), vs11_nod1
   (no `oD1`) and vs30_nofog (vs_3_0 without a fog output) beside the fixed-function pixel stage and ps_2_0; step 10,
   the fixed-function vertex pipeline with ps_2_0 reading v1 with fog off, vertex fog and table fog; step 11, mode
   values of 4 (FG-1); and step 7's vs20_fogif, a vs_2_0 shader that writes `oFog` only inside `if b0`, with b0 FALSE
   and TRUE (FG-6e). Set (11) gained a `MANAGED` vertex buffer and an overrun draw, start 1 and two points from a
   two-index buffer (K-14a). Set (10) gained the D3DCOLOR declaration with indexing off (K-12d).
2c. Run 11 (43286699204, 12 Nov 2026; probes from cdcdaa7d; records WIN-ffprobe4-r11-* and WIN-caps8probe-r11-*-i686)
   ran ffprobe 4 on both runners and both architectures and caps8probe on x86. It settled FG-1, FG-6d (oFog, vs_3_0),
   FG-6e (the oD1 cases, static "writes `oFog`"), FG-9 and K-14a's managed vertex buffer; K-14a's overrun showed
   Windows reading past the buffer, so that answer is OWN. The next run takes ffprobe 4 from the base head after this
   one: set (10)'s D3DCOLOR declaration with indexing off (K-12d), and in set (12) step 7 vs11_d1rgb2 (`oD1`.xyz from
   a constant whose alpha no draw wrote before) and vs20_fogif2 (the branch writes `oFog` = 0.6 and a blue `oD0`, so
   the pixel shows whether it ran) and vs20_d1if (its only `oD1` write inside `if b0`) for FG-6e. It also takes
   declprobe (WP-29 (4)) with four codes that carry both `LASTBETA` flags (FV-2a) and four position-less codes (FV-2,
   FV-3), and WP-25's zbprobe8 (x86 only) and d7probe (x86 only; a 64-bit process gets no Direct3D 7). Round 3 of the
   clean lane's questions (12 Nov 2026) adds the corners of FG-6e to set (12) step 7: vs11_d1rgb and vs11_d1rgb2 with
   ps20_v1 and fog off (the pixel's alpha is `v1`.w), vs11_d1two (a full `oD1` write, then one under .xyz),
   vs20_d1mif (a .xyz write inside `if b0` after a full one) and vs2x_d1pred0 and vs2x_d1pred1 (predicated .xyz
   writes, on a device with `D3DVS20CAPS_PREDICATION`); and to declprobe: `SetFVF(0)` while a state block records
   (FV-3a), tex_sets9 and normal_method_crossuv (FV-4), two stream 0xFF elements that are not `D3DDECL_END()` and
   five orders of refusal (FV-5). For the run after run 14, set (12) step 7 adds FG-6e's matrix instructions:
   vs11_d1m33 (a full `oD1` write, then m3x3 under .xyz), vs11_m33only, vs11_m32only and vs11_m43only, each drawn as
   the corner cases above. For the run after run 16, the same loop adds vs20_crs_d1 (crs writing `oD1.xyz`, which
   Microsoft forbids) with its `CreateVertexShader` answer on a "# FOG shaders6=" line, and (13 Nov 2026, FG-6e)
   vs2x_setp and vs2x_predtmp (a setp alone, and a predicated write of a temporary register, to tell why run 15
   refused the predicated shaders; "# FOG shaders7=") and a vs20_fogif2 draw with b0 FALSE straight after one with
   b0 TRUE (lines `vs20_fogif2 b0=1 first` and `vs20_fogif2 b0=0 after-b0=1`: f = 0.6 if WARP keeps the previous
   draw's `oFog`). The "# FOG shaders4=" to "shaders7=" lines now print also after a restart, so the Arm64
   records carry them.
2d. Run 18 (43345953811, 13 Nov 2026; probes from d8ec1405; records WIN-declprobe-r18-*, WIN-ffprobe4-r18-* and
   WIN-d7probe-r18-x64-i686) ran declprobe round 4 (WP-29 (5)) and ffprobe 4
   on both runners and both architectures, and d7probe on x86 on the x64 runner (one record). The four declprobe
   records are identical; the Arm64 ffprobe 4 records restart at cases 124, 248 and 351 and lose those cases' lines,
   and their other lines equal the x64 records'. It settled WP-29 (5) (section Q but for WP-29 (6)), TS-2's last Get
   (WP-25 step J4), FG-6e's crs naming oD1 (refused) and the vs20_fogif2 order case (WARP keeps the previous draw's
   f); the predicated shaders stay open, as setp alone and a predicated write of a temporary register are refused
   too. A later run takes ffprobe 4 with vs2x_plain (the vs_2_x version token without setp, "# FOG shaders8=")
   beside WP-29 (6) and WP-20.
2e. Run 21 (43378575736 and 43379436954, 13 Nov 2026; probes from 7fc29b0e; records WIN-ffprobe4-r21a-*,
   WIN-declprobe-r21a-* and WIN-d8lifeprobe-r21b-*) ran ffprobe 4 and
   declprobe round 5 on both runners and both architectures and d8lifeprobe on x86. The declprobe record of the Arm64
   runner's x86-64 build was cut at its 60 s limit and run 22 reruns it; the other three are complete and agree, so
   no rule rests on the cut one. It settled FV-4 items 2 and 5 (in part), FV-5 item 3, CP-1b's defaults, F8-4a for
   DXT1 and FG-6e's version token (vs2x_plain accepted); d8lifeprobe's steps 1 to 10 repeat run 19's lines.
   For the next run (13 Nov 2026), ffprobe 4 compiles predicated vertex shaders with Microsoft's D3DCompile from the
   runner's d3dcompiler_47.dll (vs_2_a and vs_3_0, an "if" marked [predicate] or [flatten], and a select) and prints
   the compiler's setp tokens, its disassembly and CreateVertexShader's answer ("# FOG hlsl" lines), beside the
   hand-encoded vs2x_setp, so the record tells a WARP refusal of setp from a wrong encoding (FG-6e); declprobe takes
   round 6 (WP-29 (7)).
2f. Run 23 (43392361532 and 43393925806, 13 Nov 2026; probes from 8bdc2876; records WIN-ffprobe4-r23a-*,
   WIN-declprobe-r23a-arm64-* and WIN-declprobe-r23b-x64-*) ran ffprobe 4
   with the D3DCompile cases and declprobe round 6 on both runners and both architectures, all eight records
   complete; run 22 (c0070157) had rerun round 5 on the Arm64 runner, equal to run 21's complete records. Run 23
   settled WP-29 (7) (FV-4 item 5). Microsoft's compiler emitted no setp for the predicated shaders, so FG-6e's
   predicated lanes stay open: a later probe needs another source of a setp token stream. Apart from lines lost or
   repeated around the Arm64 ffprobe 4 restarts, every other line equals run 21's.
3. WP-25 (ZB-2, the z-bias unit; probes zbprobe8.c on x86 and d7probe.c, 12 Nov 2026): the last open rule of
   vmmate-d3d9's `tss8.rs`. One Direct3D 8 device,
   quads and one-pixel readbacks; on its Direct3D 7 device, also steps J1 and J2 (d3d9-tables.md section J).
4. WP-23: the open points of the rules written from runs 3 and 4 (z-order, other style bits, the
   rectangle, the other stages and samplers, FS-2e, SB-D2).
5. WP-21 and WP-22 (SB-18, SB-19): the Direct3D lane's retained answers.
6. WP-4 and WP-5 (SB-6, SB-7): the same set-create-apply pattern as WP-2, so they are cheap.
7. WP-6 to WP-10 (SB-13 to SB-17, recording).
8. WP-3 (SB-1, other block types).
9. WP-11 (texture transforms; draws on WARP).
10. WP-12 (D8-2; `d3d8.dll` ships with Windows).
11. WP-20 (Direct3D 8 lifetimes and `LockRect`; no rendering): ran in run 19 (13 Nov 2026). Its
    probe, d8lifeprobe (13 Nov 2026), also records F8-1's control word and D8-3, and section T needs
    F8-1 and F8-2 recorded, so it can run in the next run beside run 18's probes.

Not on these runners: WP-13 to WP-17 (multisampling and RESZ). WARP answers them for itself (types 2, 4
and 8 each have quality 1; INTZ, DF16, DF24 and RESZ are not available, run 4), so they wait for a runner with a vendor GPU
or for the board (route 2). WP-F1's second part (the synthetic fonts) waits until after v1.
