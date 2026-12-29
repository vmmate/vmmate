# Windows probes for sections N and O (route 1)

Written on 12 Nov 2026 by the specification author. A companion to [windows-probes.md](windows-probes.md), kept
in a file of its own so that two authors never edit one file; its section 0 (the common frame: output form,
header lines, the device) applies here. WP-40 to WP-44 settle [d3d9-tables-n.md](d3d9-tables-n.md) and are run by
one probe, `probes/no/nprobe.c` (parts A to E); WP-45 to WP-49 settle [d3d9-tables-o.md](d3d9-tables-o.md) and are
run by `probes/no/oprobe.c`. Nobody dispatches a run from here: the lead gives the go through the oracle lane.

Smoke tests (decided 12 Nov 2026). A probe may be started on an engine or under another implementation only to see that
its harness ends: its output goes to a file that is not opened, only the exit status and the last line (`tail -n 1`,
which must be the done line) are checked, and the file is deleted. Nothing such a run prints is a source, and no case
is removed, reordered or weakened because of one.

Common to WP-40 to WP-44. The device is HAL with `D3DCREATE_SOFTWARE_VERTEXPROCESSING` (WARP on the hosted runners),
built for x86-64 and x86. "kind" is `9` (an object of `Direct3DCreate9` and its `CreateDevice`), `9ex`
(`Direct3DCreate9Ex` and `CreateDeviceEx`) or `9exc` (`Direct3DCreate9Ex` and `CreateDevice`). Windowed parameters are
640 x 480, `D3DFMT_X8R8G8B8`, one back buffer, `D3DSWAPEFFECT_DISCARD`, no automatic depth stencil, interval DEFAULT,
unless the step says otherwise. Every line is `<part><step> <case> key=value ...`; HRESULTs and DWORDs as 8 hex
digits; a call that was not made prints `na`.

How nprobe runs, and what frames its output. The probe runs itself as a child, and every case passes one gate that
numbers the cases. A case's line grows key by key as its calls return. When the child crashes, or hangs (30 s in which
no line is started or finished, so a case that prints several lines, A1 export, D1 and D3, has 30 s per line), the
parent prints the line as far as it got, followed by `crashed code=<hex> at=<module>+<offset> thread=<main|other>` or
by `hung`, puts the desktop display mode back (`ChangeDisplaySettingsW(NULL, 0)`) and starts a child at the next case.
So the keys before `crashed` or `hung` are answers, and the first key that is missing names the call that died. Cases
marked "own child" run alone in a child. When no device can be made, a line ends with `device=none create=<hr>` in
place of its keys. Lines that start with `#` are comments and can stand between case lines; the steps name theirs, and
the parent's are `# nprobe <hung|ended> outside a case code=<hex>; case <n> skipped` (a child died between two cases,
after a line `# nprobe outside a case: crashed code=...` if it crashed; the next case is not run), `# nprobe child
ended with code=<hex> before case <n>` (a child died while leaving for an own-child case, which then runs) and `#
nprobe stopped: too many restarts` (64 dead children). Standard output is unbuffered and is the only output (the
runner redirects it to `nprobe-<arch>.txt`); the last line is `# nprobe done`. The header, one item per line: `#
nprobe 1`; `# arch=<x86_64|x86> date=<UTC time>`; `# windows version=<major>.<minor> build=<n>` (`RtlGetVersion`); `#
d3d9.dll version=<a>.<b>.<c>.<d> path=<path>` (the file version and the loaded module's full path); `# adapters
count=<n>`; two `# adapter0` lines (the HRESULT of `GetAdapterIdentifier` with Driver and Description in quotes, then
VendorId, DeviceId, SubSysId, Revision and DriverVersion); `# mode hr=<hr> <w>x<h> refresh=<n> format=<n>`
(`GetAdapterDisplayMode`, the desktop mode); `# session WSF_VISIBLE=<0|1|na>`; `# foreground SetForegroundWindow=<0|1>
fg_is_window=<0|1> attach=<0|1|na> input=<0|1|na>` (what `SetForegroundWindow` on the probe's first window returned,
and whether `GetForegroundWindow` then returns that window; when it does not, the probe calls `SetForegroundWindow`
again with its input attached to the foreground window's thread by `AttachThreadInput`, `attach` being what that call
returned, and then once more between the press and the release of a synthetic F24 key sent with `SendInput`, `input`
being 1 when both inputs were sent and the call returned nonzero; `na` when a try was not needed). Every child, not
only the first, makes that first window (640 x 480 at (40, 40), visible) and takes the foreground for it in this way
when it starts; only the first child prints the header.

What each part needs from the runner. Parts A, B, D and E need only a desktop session in which a window and a HAL
device can be made. Part C needs exclusive fullscreen (runs 3 and 4 had it on both hosted runners) and, for its
mode lines, a display that lists a second mode; step 6 also needs the right to change the foreground window, which
the Arm64 runner did not grant in run 3; step 11 needs two listed sizes besides the desktop's and a session in which
`ChangeDisplaySettingsW` changes the mode; steps 9 and 10 need nothing more than step 2. Every part C line prints
the foreground window and the display mode, so a runner that cannot do a step shows it in the record; the rules that
step would settle then stay NEEDS-SOURCE with their answers retained (they are named at each step). Before its first
case of part C every child takes the foreground for the probe's first window again in the same way and prints `# C
foreground arr=<arr> sfw=<0|1> attach=<0|1|na> input=<0|1|na> fg_is_window=<0|1>` (`sfw` is the first call's
return). When `fg_is_window` is 0, steps 6, 14, 15 and 17 print `# C<n> skipped no-foreground arr=<arr>` once per
arrangement in place of their lines, each single case that needs the foreground prints `# C<n> skipped no-foreground
arr=<arr> at=<label>` in place of its lines (WP-42's Foreground paragraph lists them), and each 9ex arrangement starts
with `# C arr=<arr> no-foreground: the fullscreen lines of steps 2 to 6, 10, 12, 13 and 16 are not answers`: in runs
10 and 13 the Arm64 runner granted no foreground, and every 9ex fullscreen line there answered `08760877` with the
mode never taken; in run 17 it granted none either.

## WP-40. Exports, Ex interfaces, presentation parameters (NX, NQ, NP, NS-1, NS-3, NL-5 (a), NL-6)

Part A. No fullscreen, no focus change. In parts A, B, D and E every device is windowed, on a window of its own (640 x
480, shown, procedure `DefWindowProcW`), and one device is alive at a time. Where a step says the device is replaced,
it is released, its window destroyed, and a new device of the kind made on a new window before the next case; this
prints nothing.

1. Exports (NX-3, NX-4, NX-5). Walk the export directory of the loaded d3d9.dll and print one line per entry of the
   export address table that is not empty (an RVA of 0 is skipped), in table order, which is ascending ordinal: `A1
   export ord=<decimal> name=<name or ->` (one case; `# A1 export: no export directory` when there is none). Then,
   last in part A and each in its own child because neither function is documented, run twice (a second child
   suffixed `-b`, so a return that moves with the process is seen next to `base`): `A1 shim present=<0|1>
   argbytes=<n|na> ret0=<hex> ret1=<hex> ret2=<hex> base=<hex>` for `Direct3D9EnableMaximizedWindowedModeShim`
   (found with `GetProcAddress` by name; called with 0, 1 and 2) and `A1 ord16 present=<0|1> named=<0|1>
   argbytes=<n|na> ret0=<hex> ret1=<hex> ret2=<hex> base=<hex>` for ordinal 16 (`GetProcAddress` by ordinal;
   `named`: the export name table has a name for it; called with 0, 1 and 2); `base` is the low 32 bits of the
   d3d9.dll module base. A function that is not present prints `na` for `argbytes` and each `ret`. In the x86
   build every call goes through a thunk that pushes
   eight words (seven zeros, then the argument, so that the argument is the first on the stack), calls, reads the
   stack pointer before and after and restores it: `argbytes` is the number of bytes the callee removed in the call
   with argument 0 (4 for one `stdcall` argument, 0 for `cdecl`). In the x86-64 build the function is called with one
   argument and `argbytes=na`. A `ret` is the low 32 bits of the returned value. Neither function has a defined return
   value: in Windows run 17 the Arm64 records show d3d9.dll addresses (`base` + 0x1090, `base` + 0x1120) and values
   that change from run to run, so the `ret` keys only record what the return register held and settle neither NX-3
   nor NX-4; `argbytes`, and that the call returns, are the answers (amended 13 Nov 2026).
2. 9On12 (NX-1, NX-1b, NX-2). `Direct3DCreate9On12Ex` and `Direct3DCreate9On12` are found with `GetProcAddress` and
   called with `D3D_SDK_VERSION`; the out pointer is preset to NULL. In this order: `A2 on12ex present=<0|1>`; `A2
   on12 present=<0|1>`; `A2 on12ex n=0 hr=<hr> obj=<0|1> qi_ex=<hr|na>` for a NULL list with zero entries (`obj`: the
   out pointer is not NULL afterwards; `qi_ex`: `QueryInterface` for `IID_IDirect3D9Ex` on the returned object, `na`
   without one); `A2 on12ex n=1 enable=0 hr=<hr> obj=<0|1> entry_changed=<0|1> qi_ex=<hr|na>` for one zeroed entry
   (`entry_changed`: its bytes are not all zero afterwards; `qi_ex` as on the `n=0` line); `A2 on12ex out=null
   hr=<hr>` for a NULL list, zero entries and a NULL out
   pointer (own child); `A2 on12 n=0 obj=<0|1> qi_ex=<hr|na>`. A function that is not present prints `hr=na`, `obj=0`
   and `na` for the line's last key. No case sets `Enable9On12` TRUE (NX-1a is our own).
3. Devices. `A3 device kind=<kind> hr=<hr>` for the three kinds: the HRESULT of `CreateDevice` or `CreateDeviceEx`.
   When the Direct3D object itself cannot be made, a comment says so once per child (`# Direct3DCreate9 returned
   NULL`, `# Direct3DCreate9Ex hr=<hr>`) and `hr` is 80004005 or that HRESULT. Each later step names the kinds it
   uses.
4. Ex interface ids (NQ-1, NQ-2, the "Words" paragraph). For each kind and each object among the Direct3D object
   (`d3d`), the device (`dev`), the implicit swap chain (`sc`, from `GetSwapChain(0)`) and an additional swap chain
   (`sc2`, common parameters): `A4 qi kind=<kind> obj=<obj> iid=ex hr=<hr> ptr=<0|1> ref_before=<n> ref_after=<n>`.
   The Ex ids are `IID_IDirect3D9Ex`, `IID_IDirect3DDevice9Ex` and `IID_IDirect3DSwapChain9Ex`. The out pointer is
   preset to 0xdeadbeef, and `ptr` says whether it is not NULL after the call: with a failing `hr`, `ptr=0` means the
   call stored NULL and `ptr=1` that it left the preset value; with `S_OK`, `ptr=1` is the interface. The two counts
   are the reference count of the object asked, each read as `AddRef` then `Release` (the value `Release` returns):
   before the call, and after it while the returned interface, if there is one, is still held (so an interface that
   shares the object's count shows as one more). The probe holds one reference of its own on the object at both
   readings. An object the probe could not get prints `na` for the four keys. Then `A4 qi-null kind=<kind> obj=<obj>
   hr=<hr>` with a NULL out pointer (own child each).
5. Swap effect and count (NP-1 to NP-3, NP-5). For kinds 9 and 9ex, with a 4 x 4 texture bound at stage 0 before
   every case (managed for kind 9, default pool for kind 9ex, which keeps its resources across `Reset`), and a
   control line `A5 bound-before kind=<kind> bound=<0|1>` that reads the binding once per kind before any `Reset`
   (it reads 1): `Reset` with every pair of `SwapEffect` in 0, 1, 2, 3, 4, 5, 6, 0xFFFFFFFF (the outer loop) and
   `BackBufferCount` in 0, 1, 2, 3, 4, 30, 31: `A5 reset kind=<kind> se=<hex> count=<n> hr=<hr> count_after=<n>
   w_after=<n> fmt_after=<n> tcl=<hr> bound=<0|1> recover=<hr>`, where `se` has 8 hex digits, `count_after`, `w_after`
   and `fmt_after` are `BackBufferCount`, `BackBufferWidth` and `BackBufferFormat` of the caller's structure after the
   call, in decimal (22 is `X8R8G8B8`), `tcl` is `TestCooperativeLevel` right after, `bound` whether `GetTexture(0)`
   still returns the texture, and `recover` a following `Reset` with the common parameters. The device is replaced
   after a `recover` that failed, and after a `Reset` that succeeded with swap effect 4 or 5, so that no later case
   uses a window another presentation model has presented to. Then, for the same kind, `CreateDevice` (or
   `CreateDeviceEx`) on a new window for the pairs (0, 1), (4, 1), (5, 1), (6, 1), (1, 4), (1, 31) and (3, 2): `A5
   create kind=<kind> se=<hex> count=<n> hr=<hr> count_after=<n>`. Then (NP-5a), for the same kind, `CreateDevice` (or
   `CreateDeviceEx`) on a new window with the common parameters except `BackBufferWidth` 0, `BackBufferHeight` 0,
   `BackBufferFormat` `D3DFMT_UNKNOWN` (0) and `BackBufferCount` 0, once with swap effect `DISCARD` (1) and once with
   swap effect 0: `A5 create-fill kind=<kind> se=<hex> hr=<hr> w_after=<n> h_after=<n> fmt_after=<n> count_after=<n>`,
   where the four `_after` keys are read from the caller's structure after the call, in decimal. The window is the
   usual 640 x 480 one, so a width that was filled in is its client area's. Then `A5 reset-fill kind=<kind>
   se=<hex> hr=<hr> w_after=<n> h_after=<n> fmt_after=<n> count_after=<n>`: a `Reset` on that kind's device with
   `BackBufferWidth` 0, `BackBufferHeight` 0, `BackBufferFormat` `D3DFMT_UNKNOWN` and `BackBufferCount` 0, with
   swap effect 0 then 1, the four `_after` keys read from the caller's structure after the call (NP-5).
6. Interval (NP-4), kinds 9 and 9ex. `A6 caps kind=<kind> intervals=<hex>` (`D3DCAPS9::PresentationIntervals` of the
   device), then `Reset` windowed with `PresentationInterval` in 0, 1, 2, 3, 4, 5, 8, 16, 0x80000000, 0x80000001,
   0xFFFFFFFF: `A6 reset kind=<kind> interval=<hex> hr=<hr> tcl=<hr> recover=<hr>` (`interval` has 8 hex digits; the
   device is replaced after a `recover` that failed).
7. Additional swap chain on a windowed device (NP-6, NS-1, NS-3), kinds 9 and 9ex: `A7 asc kind=<kind> case=<case>
   hr=<hr> w_after=<n> h_after=<n> fmt_after=<n> count_after=<n> nsc=<n>`. The four `_after` keys are the caller's
   structure after the call, in decimal; `nsc` is `GetNumberOfSwapChains` after the call, while the chain lives (it is
   released after the line). `hDeviceWindow` is the device's own window. Cases, in this order: `plain` (the common
   parameters), `zero` (sizes 0, `D3DFMT_UNKNOWN`, count 0), `se0` and `se6` (swap effect 0 and 6), `count4`,
   `count31`, `copy2` (`COPY` with 2), `interval3` and `interval2` (`PresentationInterval` 3 and 2), `null` (a NULL
   parameter pointer; own child; the `_after` keys print `na`), and last `fullscreen` (`Windowed` FALSE, the desktop
   mode's size and format; the line ends with `mode=<w>x<h>`, the current display mode read after the call). After
   `fullscreen` the device is replaced and the desktop mode is put back if it changed. On kind 9 two more follow,
   with the same keys: `A7 asc kind=9 case=zero-se0` (zero sizes, `D3DFMT_UNKNOWN`, count 0, swap effect 0) and
   `A7 asc kind=9 case=zero-count4` (zero sizes, `D3DFMT_UNKNOWN`, count 4, swap effect `DISCARD`), so a failing
   additional swap chain has a zero member (NS-3).
8. States of a windowed device (NL-5 (a), NL-6). Kind 9: `A8 tcl kind=9 hr=<hr>`; then `SendMessageW(window,
   WM_ACTIVATEAPP, FALSE, 0)` to the device window and `A8 deact kind=9 tcl=<hr> present=<hr>` (after the line the
   message is sent with TRUE and the device is replaced). Kind 9ex: `A8 cds kind=9ex
   arg=<null|dev|other|minimized|invalid> hr=<hr>`, where `dev` is the device window, `other` the probe's first window
   (visible), `minimized` the device window after `ShowWindow(SW_MINIMIZE)` (restored afterwards) and `invalid` the
   value 0x12345678.

## WP-41. Reset and what makes it fail (NR-1, NR-3 to NR-7, NR-9)

Part B. Windowed, no focus change.

1. Held objects (NR-3, NR-5). For kinds 9 and 9ex and each object below: `B1 held kind=<kind> obj=<obj> create=<hr>
   reset=<hr> tcl=<hr> present=<hr> reset2=<hr> tcl2=<hr>`: the object is created and held (`create`; when that fails
   the rest runs with nothing held), `Reset` is called with the parameters the device was created with, then
   `TestCooperativeLevel` and `Present`, then the object is released and `Reset` and `TestCooperativeLevel` are called
   again. Every case has a new device. Objects, in this order:
   `tex-default`, `tex-managed`, `tex-sysmem` (64 x 64 `X8R8G8B8`, one level), `cube-default` (edge 64, `X8R8G8B8`),
   `volume-default` (16 x 16 x 4, `A8R8G8B8`), `vb-default` (1024 bytes), `ib-default` (1024 bytes, 16-bit),
   `vb-managed`, `rt` (`CreateRenderTarget`, 64 x 64 `X8R8G8B8`), `ds` (`CreateDepthStencilSurface`, 64 x 64 `D24S8`),
   `plain-default`, `plain-sysmem`, `plain-scratch` (`CreateOffscreenPlainSurface`, 64 x 64 `X8R8G8B8`), `asc` (an
   additional swap chain, common parameters), `backbuffer` (`GetBackBuffer(0, 0)`), `autods` (the automatic depth
   stencil, from `GetDepthStencilSurface`, of a device created and reset with `EnableAutoDepthStencil` and `D24S8`),
   `sb` (`CreateStateBlock(D3DSBT_ALL)`), `query` (`D3DQUERYTYPE_EVENT`), `vs` (a `vs_1_1` shader that moves the
   position) and `decl` (one FLOAT3 position). After a kind's objects: `B1 null kind=<kind> reset=<hr> tcl=<hr>` for
   `Reset(NULL)` on a new device (own child). For kind 9, before that: `B1 held-asc kind=9 obj=tex-default
   create=<hr> reset=<hr> tcl=<hr> asc=<hr>` (NS-4): `tex-default` is held, `Reset` is refused and
   `TestCooperativeLevel` called as above, then `CreateAdditionalSwapChain` with the common parameters on the device
   that is now not reset (`asc`); the object is released after the line.
2. Released but bound (NR-1 step 5, NR-4), kind 9, a new device per case: `B2 bound obj=<obj> release=<n> reset=<hr>
   tcl=<hr>` for `tex-default` at stage 0, `vb-default` as stream 0, `ib-default`, `rt` as render target 0 and `ds` as
   depth stencil (step 1's objects), each bound and then released by the application (`release` is the value `Release`
   returned, in decimal; `na` when the object could not be created). Then, each on a new device,
   `B2 sbheld reset=<hr> tcl=<hr>
   reset_after=<hr> sb_ref=<n> res_ref=<n>` and `B2 sbfirst` (the same keys): a default-pool texture is bound,
   `CreateStateBlock(D3DSBT_ALL)` is called, the texture is unbound and released (`res_ref` is the value its
   `Release` returned, in decimal); for `sbheld` the state block is released after the first `Reset`, for
   `sbfirst` before it (`sb_ref` is its `Release` value); then a second `Reset` (`reset_after`).
   Then (NR-5a) `B2 heldrt reset=<hr>
   tcl=<hr> rt0=<hr> ds=<hr> reset_after=<hr> rt0_after=<hr>`, on a new device created with `EnableAutoDepthStencil`
   and `D24S8`: a render target (`CreateRenderTarget`, 64 x 64 `X8R8G8B8`) is set as render target 0 and kept by the
   application; `Reset` with the parameters the device was created with (`reset`), `TestCooperativeLevel` (`tcl`),
   then the HRESULTs of `GetRenderTarget(0)` (`rt0`) and `GetDepthStencilSurface` (`ds`), whose surfaces are
   released at once; then, without a `SetRenderTarget` call, the application releases its render target, and `Reset`
   (`reset_after`) and `GetRenderTarget(0)` (`rt0_after`) are called again. `# B2 heldrt: the render target is not
   set, create=<hr> set=<hr|na>` precedes the line when the target could not be created or set.
3. After a successful Direct3D 9 `Reset` (NR-6), on a new device. Before it: `D3DRS_ZFUNC` = 8, sampler 0
   `D3DSAMP_MAGFILTER` = 2, `D3DTS_WORLD` with `_11` = 2, the viewport (10, 20, 100, 50, 0.25, 0.75), the scissor
   rectangle (1, 2, 3, 4), a managed texture at stage 0, FVF 0x142, and a `vs_1_1` shader bound. After it: `B3 after
   kind=9 hr=<hr> zfunc=<n> magfilter=<n> world11=<float> vp=<x>,<y>,<w>,<h>,<minz>,<maxz> scissor=<l>,<t>,<r>,<b>
   tex0=<0|1> fvf=<hex> vs=<0|1> rt0_is_bb=<0|1> rt1=<hr> ds=<hr> sc_same=<0|1>`. `zfunc` and `magfilter` are decimal,
   the floats have up to 9 significant digits, `fvf` has 8 hex digits; `tex0` and `vs` say whether `GetTexture(0)` and
   `GetVertexShader` return an object (any object); `rt0_is_bb` whether `GetRenderTarget(0)` returns the pointer
   `GetBackBuffer(0, 0)` returns; `rt1` and `ds` are the HRESULTs of `GetRenderTarget(1)` and
   `GetDepthStencilSurface`; `sc_same` compares the pointer `GetSwapChain(0)` returns after the call with the one it
   returned before (whose reference is released before the `Reset`). A value whose Get call fails prints as 0. The new
   back buffer is 320 x 240.
4. After a Direct3D 9Ex `Reset` and `ResetEx` (NR-7), each on a new device: step 3's setup with a live default-pool
   texture (64 x 64, held, not bound) and, when the caps allow two targets (`NumSimultaneousRTs` of 2 or more), a 640
   x 480 render target set at index 1 before the states are set: `B4 after kind=9ex call=<reset|resetex>
   rt1_set=<hr|na> hr=<hr> ...` with step 3's keys after `hr`. `rt1_set` is the HRESULT of `SetRenderTarget(1)`, and
   `na` when the caps allow one target or the target could not be created. `ResetEx` is called with a NULL display
   mode.
5. Recordings (NR-9), kinds 9 and 9ex, a new device per case: `B5 rec kind=<kind> case=refused reset=<hr> end=<hr>`
   (`BeginStateBlock`, `Reset` with swap effect 0, `EndStateBlock`) and `B5 rec kind=<kind> case=good reset=<hr>
   end=<hr>` (the same with the common parameters). Then `B5 rec kind=9 case=lost tcl=<hr> reset=<hr> end=<hr>`
   (NR-1c (b)): a fullscreen kind 9 device at the desktop's size on a popup window of that size, made lost by
   `SendMessageW(window, WM_ACTIVATEAPP, FALSE, 0)` (`tcl` after it), then `BeginStateBlock`, `Reset` with the same
   fullscreen parameters and `EndStateBlock`; `device=none create=<hr>` in place of the keys when the device cannot be
   made.

## WP-42. Fullscreen, the focus window and lost devices (NL-2 to NL-5, NL-7, NF-1 to NF-4, NR-2, NR-8, NS-2, NS-4)

Part C. An arrangement is `<kind>/<same|split>/<flags>`: kind 9 or 9ex; `same` when the device window is the focus
window and `split` when the focus window is a second top-level window of the probe; flags 0 or `nwc`
(`D3DCREATE_NOWINDOWCHANGES`). Run `9/same/0`, `9/split/0`, `9ex/same/0`, `9ex/split/0`, `9/same/nwc` and
`9ex/same/nwc`. Each arrangement has new windows, `WS_OVERLAPPEDWINDOW` and shown: the device window (640 x 480 at
(80, 80)) and, for `split`, the focus window (320 x 240 at (760, 80), created second). At its end the display mode is
put back if it is not the desktop's, and the windows are destroyed. A third window, the probe's first (see the frame
paragraph), is the `other` of `cds_other`. The probe always passes a non-NULL focus window to `CreateDevice` or
`CreateDeviceEx` (`hFocusWindow`): the device window in a `same` arrangement, the second window in a `split` one; a
NULL `hFocusWindow` (NF-1) is not probed.

Messages. Both windows have procedures of the probe, which pass every message to `DefWindowProcW` and record those
below 0x0400 except 0x000D, 0x000E, 0x0020, 0x0084 and 0x0200 to 0x020E, from just before step 1's call on. They are
printed as `C<step> msg arr=<arr> win=<focus|dev> id=<hex4> wp=<hex> lp=<hex>`, in arrival order; in a `same`
arrangement the one window is `focus`; `wp` and `lp` have at least 8 hex digits (up to 16 in the x86-64 build). The
procedures only fill a ring, so nothing is printed from inside a call. After each call returns, the probe dispatches
what is in the thread's message queue (`PeekMessageW` until it is empty), prints the ring and then the call's line; it
then makes the state line's calls, dispatches and prints the ring again, and then prints the state line. So the `msg`
lines directly before a call's line arrived during that call or were in the queue after it, and those directly before
a state line arrived during `TestCooperativeLevel`, `Present` and `CheckDeviceState` or were in the queue after them;
before a state line that has no call line (steps 4, 6 and 11) they also include what arrived during the step's
`SendMessageW` or its seconds of dispatching. Where a step says that the probe does something without lines, the
procedures record nothing while it does it. A `msg` line carries the step number of the line it precedes. At most
400 `msg` lines are printed per step (per run of lines with one step number: step 5 cuts step 4 in two); when more
arrived, the run ends with `C<step> msg-dropped n=<count>`.

Modes. The fullscreen mode is 800 x 600 if `EnumAdapterModes` lists it for `X8R8G8B8`, else the first listed size that
differs from the desktop's, else the desktop's: `C0 mode desktop=<w>x<h> fullscreen=<w>x<h>`. The fullscreen
parameters are that size, `X8R8G8B8`, one back buffer, `DISCARD` and the device window. Kind 9 calls `CreateDevice`
and `Reset` with `FullScreen_RefreshRateInHz` 0. Kind 9ex calls `CreateDeviceEx` and, for every reset of this part but
step 17's `reset` pass, `ResetEx` (never `Reset`), with NULL for windowed and for fullscreen a `D3DDISPLAYMODEEX`: the
first mode of that size that `EnumAdapterModesEx` lists for `X8R8G8B8` and progressive scanning (when it lists none:
the size, the refresh rate of the `EnumAdapterModes` entry, progressive); `FullScreen_RefreshRateInHz` is that mode's
refresh rate. Step 10's second case and step 11 use a second size, T: the first size `EnumAdapterModes` lists for
`X8R8G8B8` that is neither the desktop's nor the fullscreen size (kind 9ex finds its `D3DDISPLAYMODEEX` for T in the
same way).

After each call named below the probe prints the call's line and one state line: `C<step> state arr=<arr> at=<label>
tcl=<hr> present=<hr> cds_null=<hr|na> cds_dev=<hr|na> cds_other=<hr|na> proc_focus=<app|other> proc_dev=<app|other>
fg=<focus|dev|other|none> active=<focus|dev|other|none> iconic=<0|1> visible=<0|1> rect=<l>,<t>,<r>,<b> mode=<w>x<h>
above=<focus|dev|other|none> topmost=<0|1> aapp=<na|<0|1>/<focus|dev|other|none>/<0|1>>` (`tcl` and `present`:
`TestCooperativeLevel` and `Present` with four NULLs; `proc_*`: whether `GetWindowLongPtrW(GWLP_WNDPROC)` still
returns the probe's procedure; `fg`: `GetForegroundWindow`, where `focus` also stands for the one window of a `same`
arrangement, `other` for any other window (the helper's, the probe's first, another program's) and `none` for NULL;
`active`: `GetActiveWindow` on the probe's thread, named in the same way (NL-2a); `iconic`, `visible` and `rect`
(`GetWindowRect`): the device window; `mode`: the current display mode, from `EnumDisplaySettingsW`; the `cds` keys
are `CheckDeviceState` with NULL, the device window and the third window, 9ex only; `above`: `GetWindow(GW_HWNDPREV)`
of the device window, the window just above it in z-order, named as for `fg`; `topmost`: whether the device window has
`WS_EX_TOPMOST`; `aapp`: the last `WM_ACTIVATEAPP` the focus window's procedure received since the case began or since
its previous state line, leaving out what arrived while the probe worked without lines, as its `wParam`,
`GetActiveWindow` at that moment and whether the device window was then minimized, or `na` when none arrived; these
three were added 13 Nov 2026 for NL-3 (1), its z-order and activation). Step 6's `away` and `away-noreset` state lines
end with `waited=<ms> activateapp=<0|1>` after `aapp` (see there). Without a device (step 1 failed) the later calls
are not made: their `hr`, `tcl` and `present` print `na` and the window keys are still printed. Each call with its
state line is one case, and so is each state line that has no call line. Besides `S_OK` (0), `present` and the `cds`
keys carry `08760877` (`S_PRESENT_MODE_CHANGED`, after a display mode change) and `08760878` (`S_PRESENT_OCCLUDED`,
while the device window is occluded or minimized).

1. `C1 create arr=<arr> hr=<hr>`: `CreateDevice` or `CreateDeviceEx` fullscreen (label `created`). Settles NF-1, NF-2,
   NF-3 and NF-4 through the message lines and `proc_focus`, `fg`. Step 14 makes the same call with another window in
   the foreground.
2. `C2 reset arr=<arr> to=<windowed|fullscreen> hr=<hr>`: `Reset` (`ResetEx` for 9ex) to windowed with the common
   parameters (label `windowed`), then to fullscreen again (label `fullscreen2`), then from fullscreen to fullscreen
   (label `fullscreen3`). The two `to=fullscreen` lines differ only by their state lines' labels. Then `C2
   reset-refused arr=<arr> se=0 hr=<hr>`, a `Reset` (`ResetEx`) to fullscreen size F with swap effect 0, refused for
   its parameters (label `refused`: whether a refusal on a fullscreen device ends the watch, NR-1c (a)), and `C2 reset
   arr=<arr> to=fullscreen hr=<hr>` with good parameters (label `refused-reset`). The `msg` lines before the
   `to=windowed` line in the `same` arrangements are what the application's procedure received during that call
   (NF-3b). For kind 9ex, after `at=windowed`: `C2 mode-changed arr=<arr> p1=<hr> p2=<hr> reset=<hr>` and a state line
   `at=windowed2` (NL-5a) — two more `Present` on the still-windowed device (`p1`, `p2`) and a `ResetEx` that stays
   windowed (`reset`), to show what ends the `S_PRESENT_MODE_CHANGED` answer.
3. `C3 asc arr=<arr> hr=<hr>`: `CreateAdditionalSwapChain` with the common windowed parameters while fullscreen
   (NS-2); label `asc`. A chain that was created is released before the state line's calls.
4. Messages alone. Each activation `SendMessageW` is bracketed by `# C4 send arr=<arr> msg=001c wp=<0|1> ret=<n>`
   (`wp` the message's `wParam`, `ret` what `SendMessageW` returned), so a message that was sent but recorded nowhere
   can be told from one not sent. `SendMessageW(focus, WM_ACTIVATEAPP, FALSE, 0)` (a state line only, label
   `sim-away`); the same message again with no window change between, `C4 state arr=<arr> at=sim-away-again
   iconic_before=<0|1>` followed by the state keys (`iconic_before`: `IsIconic` of the device window just before the
   message, NL-2a; added 13 Nov 2026 because in run 17 the x64 system restored the window between the two FALSE
   messages of `sim-away2`); then the device window is restored with `ShowWindow(SW_SHOWNOACTIVATE)` and
   `WM_ACTIVATEAPP` FALSE is sent again (a state line only, label `sim-away2`: whether a window just restored is
   minimized again, NL-2a); step 5's line (`C5 asc-lost`, now on the lost device); `C4 reset-refused arr=<arr> se=0
   hr=<hr>` as in step 2, on the lost device (label `sim-away-refused`; 88760868 or 8876086c shows where the lost
   check stands among the parameter checks, NR-1c (c)); `C4 reset-away arr=<arr> hr=<hr>` for a `Reset` with the same
   fullscreen parameters (label `sim-away-reset`); `SendMessageW(focus, WM_ACTIVATEAPP, TRUE, 0)` (a state line only,
   label `sim-back`); `C4 reset-back arr=<arr> hr=<hr>` (label `sim-back-reset`). Then the coming-back case of NL-3,
   on a new fullscreen device and windows of its own, made without lines (`# C4 arr=<arr> device create=<hr>` when
   that fails), so that no earlier `ResetEx` and no minimized window carries over (amended 13 Nov 2026: in run 17 the
   9ex/same/0 cases began minimized and not occluded): `C4 state arr=<arr> at=sim-away-noreset` (`WM_ACTIVATEAPP`
   FALSE), `C4 state arr=<arr> at=sim-back-noreset` (`WM_ACTIVATEAPP` TRUE with no call between), then `C4
   reset-noreset arr=<arr> hr=<hr>` and a state line `at=sim-back-noreset-reset`; the `sim-back-noreset` state line
   shows what a lost Direct3D 9 device becomes when the message comes back before any `Reset` (NL-3). Without the
   foreground `sim-back`, `reset-back`, `sim-back-noreset` and `reset-noreset` each print `# C4 skipped no-foreground
   arr=<arr> at=<label>` in place of their lines (the label of their state lines: `sim-back`, `sim-back-reset`,
   `sim-back-noreset`, `sim-back-noreset-reset`), and after the skipped `reset-noreset` the probe makes a new
   fullscreen device and windows, without lines. In the `same` and `nwc` arrangements, then, on the device put back to
   fullscreen without lines (made again, with `# C4 arr=<arr> device made again create=<hr>`, when that `Reset`
   fails): `C4 state arr=<arr> at=sim-away-nested displaychange=<0|1> nested_seen=<0|1|na>` followed by the state keys
   (NF-3a). The probe sends `WM_ACTIVATEAPP` FALSE (with its `# C4 send` line) and, while the application's procedure
   handles the first `WM_DISPLAYCHANGE` that reaches either window, sends FALSE again from inside it; then it
   dispatches until no message has reached its windows for 200 ms (3 seconds at most). `displaychange` says whether
   that message came, `nested_seen` whether the procedure received the second FALSE (`na` without a
   `WM_DISPLAYCHANGE`). Before the next case the probe sends TRUE and resets to fullscreen, without lines. If the
   state lines show that Windows reacts to the bare message, this step settles NL-2 to NL-5, NR-2 and NF-3 for it; if
   Windows does not react, only step 6 can.
5. `C5 asc-lost arr=<arr> hr=<hr>`: `CreateAdditionalSwapChain` after step 4's `sim-away2` and before its
   `reset-away`, so the device is lost (not merely not-reset) when the call is made (NS-4); label `asc-lost`.
6. A real focus change. The probe starts itself as a helper process that shows a topmost window (`WS_EX_TOPMOST`,
   `WS_POPUP`, 320 x 200 at (0, 0)), calls `SetForegroundWindow` on it and signals an event; the probe dispatches
   messages until the event (3 seconds at most; `# C6 helper arr=<arr> started=<0|1> signalled=0` when it does not
   come) and then for one second, then until no message has reached its windows for 200 ms (3 seconds at most) as step
   15 does (a state line only, label `away`, ending with step 15's `waited=<ms> activateapp=<0|1>`, here counted from
   the end of that second; amended 13 Nov 2026: without the wait the x86-64 process showed no 9ex reaction in runs 10,
   13 and 17), calls `Reset` with the same parameters (`C6 reset-away arr=<arr> hr=<hr>`, label `away-reset`; NR-2,
   NR-8), lets the helper exit and waits for that, calls `SetForegroundWindow(focus)`, dispatches for one second (a
   state line only, label `back`), and calls `Reset` (`C6 reset-back arr=<arr> hr=<hr>`, label `back-reset`). When
   `fg` at `away` is not `other`, the runner did not grant the change and the step settles nothing: NL-2 (trigger,
   mode, minimizing), NL-3 and NR-8 stay retained. Then the coming-back case of NL-3 for the real change, on a new
   fullscreen device and windows of its own, as in step 4: the helper takes the foreground and the probe waits as at
   `away` (label `away-noreset`, with the same two keys), `SetForegroundWindow(focus)` brings it back with no `Reset`
   between (label `back-noreset`), then `C6 reset-noreset arr=<arr> hr=<hr>` and a state line `at=back-noreset-reset`.
   Then a TRUE that arrives while another window is the foreground window (NL-3, NF-1; added 13 Nov 2026, since on run
   17's Arm64 runner a bare TRUE changed nothing): on the device put back to fullscreen without lines, the helper
   takes the foreground and the probe waits as at `away` (a state line only, label `away-sent`, without the two keys);
   `SendMessageW(focus, WM_ACTIVATEAPP, TRUE, 0)` while the helper's window is still the foreground window, with `# C6
   send arr=<arr> msg=001c wp=1 ret=<n>`, and a state line, label `back-sent-nofg`; then, without lines, the helper
   exits and `SetForegroundWindow(focus)` is called. A resumed child that enters at `back-sent-nofg` prints `# C6
   arr=<arr> not continued in a resumed child`. Without the foreground (see What each part needs) the step prints `#
   C6 skipped no-foreground arr=<arr>` in place of its lines.
7. The `nwc` arrangements run steps 1, 2, 4, 6 and 8 (NL-7).
8. `C8 released arr=<arr> proc_focus=<app|app2|other> proc_dev=<app|app2|other> fg=<...> iconic=<0|1> rect=<...>
   mode=<w>x<h>` after the device's last `Release` while fullscreen, in every arrangement and last in it except for
   steps 13 to 16, after steps 9 to 12 where they run (`# C8 arr=<arr> the last Release returned <n>` follows when
   that was not 0). The line has no `active` key. In `9/same/0` and `9ex/same/0` it follows step 9, whose `released`
   case has already released the device: the line is then printed from that state with no call of its own, and `app2`
   is step 9's second procedure, which is still on the window. In the `split` arrangements the probe first does,
   without lines, what steps 10 and 11 left to do (see there), so that the device is fullscreen when it is released.
9. A second procedure of the application (NF-5a), arrangements `9/same/0` and `9ex/same/0`, after step 6. It starts
   from a fullscreen device: when step 6's last `Reset` failed, the probe first resets to fullscreen, without lines,
   and when that fails too it makes the device again (`# C9 arr=<arr> device made again create=<hr>`). The probe puts
   a second procedure of its own on the focus window with `SetWindowLongPtrW(GWLP_WNDPROC)`; it counts `WM_APP + 1`
   and passes every message on with `CallWindowProcW` to the value `SetWindowLongPtrW` returned. Four cases of one
   line each: `C9 subclass arr=<arr> at=<label> hr=<hr|na> top=<app2|app|other> seen2=<n> seen1=<n>`. `top` is what
   `GetWindowLongPtrW(GWLP_WNDPROC)` returns now: the second procedure, the first, or anything else. The probe then
   calls `SendMessageW(focus, WM_APP + 1, 0, 0)` once, and `seen2` and `seen1` say how many times the second and the
   first procedure received that one message. Labels: `installed` (right after the procedure is put on; `hr=na`),
   `windowed` (after `Reset`, `ResetEx` for 9ex, to windowed; `hr` is that call's), `fullscreen` (after the reset
   back to fullscreen; `hr` is that call's) and `released` (after the device's last `Release`; `hr=na`; `# C9
   arr=<arr> the last Release returned <n>` follows when that was not 0). The `msg` lines before a line arrived
   during that label's call; `WM_APP + 1` itself is not recorded. There are no state lines. When the arrangement
   ends the probe puts back the value `SetWindowLongPtrW` returned, before the window is destroyed. The `msg` lines
   of this step are recorded by the application's first procedure; the second only counts `WM_APP + 1` and forwards
   every message to the first with `CallWindowProcW`, so `GWLP_WNDPROC` changes but the recording does not.
10. A deactivation that arrives during `Reset` (NR-1a, NR-1b, NR-8), arrangements `9/split/0` and `9ex/split/0`,
    after step 6. The probe's procedures have a one-shot trigger: while it is armed, the first message that the
    procedure of the device window or of the focus window receives (any message, also one the ring leaves out) makes
    it call `SendMessageW(focus, WM_ACTIVATEAPP, FALSE, 0)` once, from inside that message and before the message
    goes on to `DefWindowProcW`; the nested message and what follows are recorded as usual. Five cases, each a call
    line and a state line: `C10 in-reset arr=<arr> from=<ok|notreset|lost|ok-to-windowed|ok-late|ok-to-windowed-late>
    hr=<hr> trigger=<0|1> trig_win=<focus|dev|na> trig_msg=<hex4|na> mode_now=<w>x<h>`, where `hr` is the armed
    call's, `trigger` says whether the trigger fired, and `trig_win` and `trig_msg` name the window and the message it
    fired in; `mode_now` is the display mode read as soon as the call returns, before the probe dispatches what waits
    in the queue (added 13 Nov 2026). (a) `from=ok` (label `in-reset-ok`): the device is reset to windowed, without
    lines, and the trigger is armed just before a `Reset` (`ResetEx` for 9ex) to fullscreen and disarmed when it
    returns. (b) `from=notreset` for kind 9 (label `in-reset-notreset`), printed as `from=lost` for kind 9ex (label
    `in-reset-lost`): from a fullscreen device the probe sends `WM_ACTIVATEAPP` FALSE and then TRUE to the focus
    window, without lines; a state line `at=pre-notreset` then shows the device's state before the call; then it arms
    the trigger and calls `Reset` with fullscreen parameters of size T when there is one (see Modes), else of the
    fullscreen size; this case's line has `size=<w>x<h>`, the size asked for, before `hr`. (c) `from=ok-to-windowed`
    (label `in-reset-ok-to-windowed`; added 12 Nov 2026 for NR-1b): from a fullscreen, operational device the trigger
    is armed just before a `Reset` (`ResetEx` for 9ex) to windowed parameters and disarmed when it returns; after the
    state line a second `Reset` to windowed is made: `C10 in-reset-again arr=<arr> hr=<hr>`. The state line's `tcl`
    and this `hr` say whether the device was left lost and whether a `Reset` still brings it back. (d) `from=ok-late`
    (label `in-reset-ok-late`) and (e) `from=ok-to-windowed-late` (label `in-reset-ok-to-windowed-late`, with its
    `in-reset-again` line) repeat (a) and (c), but the trigger fires at the first message that arrives after the first
    `WM_DISPLAYCHANGE` either procedure receives during the call, not at the first message (NR-1a, NR-1b: a
    deactivation later in the call; added 13 Nov 2026); without a `WM_DISPLAYCHANGE`, or with no message after it,
    `trigger=0`. Case (a) starts from a fullscreen device as step 9 does. Before each case after (a), and after (e)
    before the next step's first case, the probe sends `WM_ACTIVATEAPP` TRUE to the focus window and resets to
    fullscreen, without lines (`# C<step> arr=<arr> device made again create=<hr>`, with the number of the step that
    is starting, when that `Reset` fails and the device is made again); a child without the foreground makes a new
    fullscreen device and windows instead, and case (b), whose TRUE before the call needs the foreground, prints `#
    C10 skipped no-foreground arr=<arr> at=<in-reset-notreset|in-reset-lost>`. When `trigger=0` no message arrived
    during the call and the case settles nothing.
11. A temporary mode before fullscreen (NL-2b), arrangement `9/split/0` only, after step 10. It needs two listed sizes
    that differ from the desktop's: F, the fullscreen size of C0, and T (see Modes). When there is no T, or F is the
    desktop's size, the step prints `C11 tempmode arr=<arr> skipped sizes=<n>` (the number of listed sizes that differ
    from the desktop's; the probe keeps at most 64) and nothing else. Otherwise five cases. The device is reset to
    windowed, without lines, and `ChangeDisplaySettingsW` is called with T (`dmPelsWidth`, `dmPelsHeight`) and
    `CDS_FULLSCREEN`: `C11 tempmode arr=<arr> set=<w>x<h> cds=<n>` (`cds`: the value it returned, in decimal; 0 is
    `DISP_CHANGE_SUCCESSFUL`), with no state line. `C11 reset arr=<arr> to=fullscreen hr=<hr>`: `Reset` to fullscreen
    F (label `temp-fullscreen`). `SendMessageW(focus, WM_ACTIVATEAPP, FALSE, 0)` (a state line only, label
    `temp-away`; as in step 4, it answers only if Windows reacts to the bare message). Then `WM_ACTIVATEAPP` TRUE and
    a `Reset` to fullscreen, without lines, and `C11 reset arr=<arr> to=windowed hr=<hr>`: `Reset` to windowed (label
    `temp-windowed`). The `mode` key of the three state lines is the answer. Then `C11 released arr=<arr> ret=<n>`
    followed by step 8's keys: the device is reset to fullscreen F without lines and released while the mode from
    before fullscreen is still T; `ret` is what that last `Release` returned and `mode` the mode after it. Then,
    without lines, the probe calls `ChangeDisplaySettingsW(NULL, 0)` and makes a new fullscreen device with step 1's
    call for step 8 (`# C11 arr=<arr> device made again create=<hr>` when that fails). When a case of this step dies,
    the next child does not continue the step (`# C11 arr=<arr> not continued in a resumed child`): the temporary mode
    is gone.

Resuming. When a case of an arrangement crashes or hangs, the next child makes the arrangement's windows again and,
unless it starts at step 1, a fullscreen device with step 1's call, and prints `# C resume arr=<arr> step=<n>
create=<hr>`; the messages of that are not printed. The lines after such a comment therefore start from a newly
created fullscreen device, not from the state the earlier steps left, and must be read as such. In step 9 such a
child also puts the second procedure on again, after the device is made (`# C9 arr=<arr> the second procedure is put
on again in a resumed child`). If that child dies
while it makes the device again, the rest of the arrangement prints only `# C arr=<arr> skipped: a resumed child died
making its device again`.
12. The display mode argument of `ResetEx` and `CreateDeviceEx` (NR-7a; added 12 Nov 2026), arrangement
    `9ex/split/0` only, after step 10, without message lines. Six cases: `C12 modearg arr=<arr>
    call=<resetex|createdeviceex> case=<full-null|full-othersize|win-mode> hr=<hr> tcl=<hr> display=<w>x<h>` (`tcl`
    only for `resetex`). `full-null` passes fullscreen parameters of the fullscreen size and a NULL mode;
    `full-othersize` the same parameters and the `D3DDISPLAYMODEEX` of size T (see Modes; the line is `skipped
    sizes=<n>` when there is no T); `win-mode` the common windowed parameters and the mode of the fullscreen size.
    For `resetex` the call is made on the arrangement's fullscreen, operational device, and `tcl` is
    `TestCooperativeLevel` after it. For `createdeviceex` the arrangement's device is released first, the call makes
    a device on the same windows, that device is released, and the arrangement's device is made again (`# C12
    arr=<arr> device made again create=<hr>` when that fails). `display` is the display's size
    (`EnumDisplaySettingsW` with `ENUM_CURRENT_SETTINGS`) right after the call, before anything is released.
13. A lost device whose focus window is destroyed (NL-3a), and an armed `Reset` from an operational fullscreen
    device (NF-4a, NR-1a (2); both added 12 Nov 2026). Arrangements `9/split/0` and
    `9ex/split/0`, each on a device and windows of its own, made after step 8. Case (a): `C13 state
    arr=<arr> at=before`; the armed `Reset` of step 10 case (b) to size T, made at once, so that the state line
    before it shows an operational device: `C13 in-reset arr=<arr> from=ok size=<w>x<h> hr=<hr> trigger=<0|1>
    trig_win=<focus|dev|na> trig_msg=<hex4|na> mode_now=<w>x<h>` (`mode_now` as in step 10, so that a mode set without
    a mode message can be told from a missed one; added 13 Nov 2026) and a state line, label `in-reset-fs`, with the
    message lines of the call. For kind 9ex without the foreground `# C13 arr=<arr> no-foreground: the window keys of
    in-reset-fs are not answers` precedes the case (run 17: x64 left the window restored, Arm64 minimized). Case (b),
    on a new fullscreen device: `SendMessageW(focus, WM_ACTIVATEAPP, FALSE, 0)` and a state line, label `away`;
    `DestroyWindow(focus)` and a state line, label `destroyed`; `C13 reset arr=<arr> n=1 to=fullscreen hr=<hr>` and a
    state line (label `destroyed-fs1`); the same call again, `n=2` (label `destroyed-fs2`); `C13 reset arr=<arr> n=3
    to=windowed hr=<hr>` and a state line (label `destroyed-win`). In the state lines of this case `proc_focus` is
    `na` after the destruction; `cds_null` and `cds_other` are called as in the other steps (amended 13 Nov 2026; they
    printed `na` there before, so NL-5 (c) had no line). A device that cannot be created prints `# C13 arr=<arr>
    device create=<hr>`; a resumed child that enters mid-sequence prints `# C13 arr=<arr> not continued in a resumed
    child` and runs no more of the step.
14. Creation, and the `Reset` from windowed to fullscreen, while another window is the foreground window (NF-2), in
    every arrangement except the `nwc` ones, after step 13 where it runs, on windows of their own. Step 6's helper
    takes the foreground: `C14 state arr=<arr> at=before-create` (no device yet, so `tcl`, `present` and the `cds`
    keys are `na`), then `C14 create arr=<arr> hr=<hr>`, step 1's call, and a state line (label `created-away`). Then,
    without lines, the helper exits, `SetForegroundWindow(focus)` is called, the device is reset to windowed and a new
    helper takes the foreground: `C14 state arr=<arr> at=before-fullscreen`, then `C14 reset arr=<arr> to=fullscreen
    hr=<hr>` and a state line (label `fullscreen-away`); the helper exits after the step. A Direct3D 9 `Reset` from
    fullscreen to fullscreen while another window is the foreground window and the device is still operational cannot
    be made: a window of any other thread that takes the foreground sends `WM_ACTIVATEAPP` FALSE to the focus window's
    thread (its `lParam` is a thread), so the device is lost before the call. A resumed child that enters after the
    first case prints `# C14 arr=<arr> not continued in a resumed child` for each remaining case.
15. The real focus change three times (step 6's rules for 9ex, NL-2 and NR-8; in run 10 the x86-64 and i686 processes
    on the x64 runner disagreed at `C6 state at=away`), arrangements `9ex/same/0`, `9ex/split/0` and `9ex/same/nwc`,
    last: `C15 away arr=<arr> n=<1|2|3> waited=<ms> activateapp=<0|1>` followed by the state keys, each on a new
    fullscreen device and windows of its own. The helper takes the foreground and the probe dispatches until no
    message has reached its windows for 200 ms (3 seconds at most; `waited` is that time in milliseconds, in
    decimal); `activateapp` says whether the application's procedure received a `WM_ACTIVATEAPP` in that time. The
    helper then exits, without lines. Three equal lines in a process say the answer is the build's, lines that differ
    say it is timing. `# C15 arr=<arr> device create=<hr>` when a device cannot be made.
16. A device window that another thread made and serves (NL-2c; added 13 Nov 2026), arrangements `9/split/0` and
    `9ex/split/0`, last in them, without message lines. The probe's thread makes a new focus window as the arrangement
    does; a second thread makes the device window (as the arrangement's) and dispatches its messages until it is told
    to end; the probe's thread makes a fullscreen device on them with step 1's call (`# C16 arr=<arr> device
    create=<hr> thread=<0|1> window=<0|1>` when that fails) and prints `C16 state arr=<arr> at=created` followed by
    the state keys. Then `SendMessageW(focus, WM_ACTIVATEAPP, FALSE, 0)`, dispatching until no message has reached the
    windows for 200 ms (3 seconds at most), and a state line, label `away`; the same with TRUE, label `back`; then
    `C16 released arr=<arr> ret=<n> thread=<ended|timeout>`: `ret` is what the device's last `Release` returned and
    `thread` whether the second thread ended within 5 seconds of being told to (`WM_QUIT`). A resumed child that
    enters after `created` prints `# C16 arr=<arr> not continued in a resumed child` for each remaining case.
17. A plain `Reset` on a Direct3D 9Ex device (NL-2's `Reset` paragraph, which names this step as planned; added 13 Nov
    2026), arrangements `9ex/same/0`, `9ex/split/0` and `9ex/same/nwc`, last in them, with message lines. Two passes,
    `reset` and then `resetex`, each on a new fullscreen device and windows of its own made with step 1's call (`# C17
    arr=<arr> call=<reset|resetex> device create=<hr>` when that fails). In each pass: `C17 reset arr=<arr> call=<c>
    to=windowed hr=<hr> mode_now=<w>x<h>` and a state line (label `<c>-windowed`); `C17 reset arr=<arr> call=<c>
    to=fullscreen hr=<hr> mode_now=<w>x<h>` and a state line (label `<c>-fullscreen`); `SendMessageW(focus,
    WM_ACTIVATEAPP, FALSE, 0)`, `# C17 send arr=<arr> msg=001c wp=0 ret=<n>`, dispatching until no message has reached
    the windows for 200 ms (3 seconds at most), and a state line, label `<c>-away`; then the fullscreen call again
    from that state, the same call line, and a state line (label `<c>-away-reset`). `call=reset` calls
    `IDirect3DDevice9::Reset` with the parameters alone (for fullscreen those of Modes, with
    `FullScreen_RefreshRateInHz` from the `D3DDISPLAYMODEEX`); `call=resetex` calls `ResetEx` as the other steps do.
    `mode_now` is the display mode as soon as the call returns, as in step 13. The two passes, compared line by line
    with `call=` and the label's prefix masked, answer whether the two calls take one path (NL-2, NL-3, NL-5, NR-1a).
    The step needs the foreground (see Foreground). A resumed child that enters after a pass's first case prints `#
    C17 arr=<arr> not continued in a resumed child` for each remaining case of that pass.

Foreground (added 13 Nov 2026; the Arm64 runner granted none in runs 3, 10, 13 and 17). These cases depend on the
probe's window being the foreground window and print `# C<n> skipped no-foreground` lines without it: steps 6, 14 and
15 whole, which need the foreground to change hands, and step 17 whole, whose answers are all 9ex fullscreen lines;
step 4's `sim-back`, `reset-back`, `sim-back-noreset` and `reset-noreset`, step 10's case (b) and step 16's `back`,
because a bare TRUE acts only with the foreground (run 17: on x64 it restored the window and brought the device back;
on Arm64 it changed nothing in any arrangement). Where a step sends TRUE and resets to fullscreen without lines to put
the device back before its next case, a child without the foreground makes a new fullscreen device and windows
instead. The kind 9ex fullscreen keys (`present`, the `cds` keys, `mode`, `display`) depend on it in every step that
has them, and the arrangement's comment says so; step 13 adds one for the window keys of `in-reset-fs`. The other
cases do not depend on it, and run 17 shows this: for kind 9 the Arm64 and x64 records give the same `hr`, `tcl`,
`present`, `mode` and procedure keys in steps 1 to 5 and 8 to 13 (step 10's case (b) aside) and in every FALSE case,
and differ only in `fg` and, in steps 8, 10 and 11, in the window keys of a window that a TRUE without the foreground
had left minimized. The new device made in place of that TRUE starts step 10's cases from a restored window; step 11
answers with its `mode` keys and step 8 with `proc_focus`, `proc_dev` and `mode`, which agreed, while their window
keys after `temp-away` are not answers without the foreground, since step 11's own TRUE without lines does not restore
the window there.

## WP-43. The device cursor (NC-1 to NC-4)

Part D. Kind 9, windowed. `cur` is `GetCursor()` printed as `null`, `same` (the handle read at the step's baseline,
which each step names) or `new`.

1. `D1 show n=<1|2> ret=<0|1> cur=<...>`: `ShowCursor(TRUE)` twice on a new device (NC-1); the baseline is read after
   the device is created and before the first call. One case, two lines.
2. `D2 props case=<case> size=<w>x<h> hot=<x>,<y> hr=<hr>` (NC-2), on offscreen plain system-memory surfaces unless
   said, in this order: `argb32` (32 x 32 `A8R8G8B8`, hot spot (0, 0)), `argb16x64`, `xrgb32`, `argb48x32`,
   `argb32x48`, `modew` (as wide as the display mode if that is a power of two, 32 high; else skipped with `hr=na`),
   `modeh` (the same for the height), `over` (the next power of two above the mode in both directions), `null` (a NULL
   surface; own child; `size=0x0`), `hot31`, `hot32` and `hot1000` (argb32 with hot spots (31, 31), (32, 32), (1000,
   1000)), `texlevel` (level 0 of a managed 32 x 32 texture), `rt` (a 32 x 32 `A8R8G8B8` render target) and `rtms`
   (the same with 2 samples, or 4 when `CheckDeviceMultiSampleType` does not offer 2 for `A8R8G8B8`, else `hr=na`),
   then `rttex` (level 0 of a 32 x 32 `A8R8G8B8` texture with `D3DUSAGE_RENDERTARGET` in `D3DPOOL_DEFAULT`), then
   `modew-fs` and `modeh-fs`: `modew` and `modeh` again, hot spot (0, 0), each on a fullscreen kind 9 device of its
   own (a popup window of the mode's size) in the first listed `X8R8G8B8` mode whose width (`modew-fs`) or height
   (`modeh-fs`) is a power of two, such as 1280 x 1024 for `modeh-fs`; their lines end with `mode=<w>x<h>`, that mode.
   With no such mode the line is `size=0x0 hot=0,0 hr=na mode=na`; `# D2 fullscreen <w>x<h> create=<hr>` precedes the
   line, which then has `hr=na`, when the device cannot be made. `size` is printed for skipped cases too; a surface
   that could not be created gives `hr=na` (after `# surface <w>x<h> format=<n> create=<hr>` for a plain surface). The
   `argb32` line alone ends with `mode=<w>x<h>`, the current display mode. `argb32` to `over` run on step 1's device,
   `null` on one of its own, and `hot31` to `rttex` on a third, on which no image was set before.
3. On a new device, after a 32 x 32 `A8R8G8B8` image is set (`# SetCursorProperties 32x32 hr=<hr>` if that fails) and
   the baseline is read: `D3 show arg=<1|1|0|0> ret=<0|1> cur=<...>` for `ShowCursor` TRUE, TRUE, FALSE, FALSE. Then
   `ShowCursor(TRUE)`, a new baseline, and a failing `SetCursorProperties` (`xrgb32`): `D3 failed-props hr=<hr>
   cur=<...>` (NC-3, NC-4), where `same` therefore means that the failing call left the current cursor as it found it.
   One case, five lines.
4. `D4 reset shown=<0|1> hr=<hr> show_ret=<0|1> cur=<...> show2_ret=<0|1> base=<set|null>` (NC-4), `shown=1` then
   `shown=0`, each on a
   new device: the image is set; for `shown=1` `ShowCursor(TRUE)` is called, for `shown=0` `ShowCursor` is not called
   at all, so the cursor is hidden as on a new device and not through `ShowCursor(FALSE)`; the baseline is read;
   `Reset` with the common parameters (`hr`); `ShowCursor(TRUE)` (`show_ret`); `cur`; `ShowCursor(TRUE)` again
   (`show2_ret`); `base` says whether the baseline cursor was a handle (`set`) or NULL, so that `cur=same` can be
   read.
   Then two lines with the same keys, each with `shown=1` on a new device: `D4 reset-failed shown=1` (kind 9, a
   64 x 64 `D3DPOOL_DEFAULT` texture held across the call, so the `Reset` fails: what a refused `Reset` does to the
   cursor) and `D4 reset-9ex shown=1` (kind 9ex, nothing held).

## WP-44. The back buffer after Present, and Reset to a multisampled back buffer (NM-1, NM-2)

Part E. Kind 9, windowed, `DISCARD`. For `ms` = 0, 2 and 4, two cases each. When `CheckDeviceMultiSampleType` does not
offer the type for `X8R8G8B8` (windowed), the two cases call nothing and print comments in place of their lines, `# E1
reset ms=<n> not offered check=<hr>` and `# E1 discard ms=<n> not offered check=<hr>`, so a record always shows
whether a type was probed. Otherwise: `E1 reset ms=<n> hr=<hr> lockable=<hr>` (`Reset` to that type with quality 0,
then the same with `D3DPRESENTFLAG_LOCKABLE_BACKBUFFER`, then back to the common parameters, which is not printed),
and `E1 discard ms=<n> present=<hr> before=<hex> after=<hex>`: after a `Reset` to the type (when it fails the three
keys print `na`) the back buffer is cleared to 0xFF336699, its centre pixel (320, 240) read (through `StretchRect` to
a plain 640 x 480 render target when multisampled, then `GetRenderTargetData` into a system-memory surface), `Present`
called, and the pixel read again from the back buffer `GetBackBuffer(0, 0)` then returns; a read that fails prints
`na`. The contents after `Present` are undefined (NM-1), so the `after` value is recorded for information and settles
no rule; the `reset` line settles MS-11's case for NM-2 where the runner's adapter offers a type.

## Common frame for WP-45 to WP-49 (section O)

One probe, `probes/no/oprobe.c`, answers all five packages; it follows section 0 of windows-probes.md and the
pattern of `probes/ff/ffprobe4.c`. Build: `x86_64-w64-mingw32-gcc -Wall -O1 -static -o oprobe64.exe oprobe.c
-ld3d9 -ldxguid -lgdi32 -luser32 -lversion` and the same with `i686-w64-mingw32-gcc` (`oprobe32.exe`); both
compile without a warning. Run both, on the x64 and the Arm64 runner, and record the whole output. No argument,
no input file, no network.

The device is a HAL device with software vertex processing, windowed, 64 x 64, back buffer `X8R8G8B8` with two
back buffers, no automatic depth buffer; on a runner without a GPU it is WARP. After the last step the probe
releases it and repeats seven steps on a Direct3D 9Ex device made the same way with
`IDirect3D9Ex::CreateDeviceEx`; those lines carry an X before the tag (`XC5`). Section O says for every
NEEDS-SOURCE rule whether a WIN+WARP record is enough (the runtime answers) or whether WARP's answer settles the
rule only where it agrees (the driver answers).

Output. The first lines are `# oprobe 1 os=<major>.<minor>.<build>.<revision> process=<64|32>-bit`, `#
d3d9.dll=<file version> path=<path> product=<product version> final=<path>` (`path` is the module's name as the
process loaded it, `final` the file it is, from `GetFinalPathNameByHandle`, or `?`), `# adapter driver="..."
description="..." vendor=<hex> device=<hex> version=<a.b.c.d>` and `# adapters=<n> mode=<w>x<h> format=<name>
DevCaps2=<hex> Caps2=<hex> TextureCaps=<hex> MaxUserClipPlanes=<n> MaxTextureWidth=<n>`. Every other line starts
with its tag: F1 to F4 are WP-45 steps 1 to 4, C1 to C8 WP-46 steps 1 to 8, L1 to L9 WP-47 steps 1 to 9, S1 to S4
WP-48 steps 1 to 4, and P1 to P3 WP-49 steps 1 to 3. A line that starts with `#` is a comment (column headings).
Every HRESULT is 8 hexadecimal digits (`00000000` = `D3D_OK`, `8876086c` = `D3DERR_INVALIDCALL`, `8876086a` =
`D3DERR_NOTAVAILABLE`, `0876086f` = `D3DOK_NOAUTOGEN`, `80004001` = `E_NOTIMPL`, `8876086b` = `D3DERR_INVALIDDEVICE`,
`80070057` = `E_INVALIDARG`). Formats are printed by their
`D3DFMT_` names without the prefix; `XXXX` is the FOURCC 'XXXX' and `200` the value 200, neither a format. Pools are
`default`, `managed`, `systemmem`, `scratch`, `pool4` (the value 4) and `poolbig` (0x7FFFFFFF); `default-dynamic` is
the default pool with `D3DUSAGE_DYNAMIC`. Kinds are `tex`, `cube`, `vol`, `off` (offscreen plain surface), `rt`,
`ds`, `vb`, `ib`. `none` or `-` in place of a value means the object the case needs was not created. The last three
lines are `# oprobe time total=<ms> children=<n> startup=<ms> steps: <step>=<ms> ...` (the run's wall time, the
number of children, their time from start to their first case, and each step's time, a step being the tag up to its
first space, `XC5` apart from `C5`), `# oprobe time slowest: <tag> <ms>; ...` (the ten slowest cases) and `# oprobe
done`. A killed case counts with the time it ran.

Crashes and hangs. The probe runs itself as a child. The child writes its lines into memory it shares with the
parent, and the parent copies them to stdout, whole lines while the child runs and the rest when it has ended, so a
crash or a kill loses no output and a line is cut only where the child stopped writing it. A cut line is ended
before the next line, and no empty line is added. A case that crashes prints `<tag> crashed code=<hex>
at=<module>+<offset>`. A child that has not ended 40 s after it started (the time limit is the child's, not the
case's) is killed and the line is `<tag> hung (killed after 40 s; the case ran <ms> ms; last call: <name>)`:
`ran` is the time since the case began, so a case that ran a few seconds was cut by the child's limit, not stalled,
and `last call` names the last of the calls the probe announces (`CheckDeviceFormat`, the `Create*` calls,
`LockRect` of the fill and pitch helpers, `DrawPrimitiveUP`, `GetRenderTargetData`, `StretchRect`,
`UpdateTexture`, `EvictManagedResources`, `Clear` in WP-49 step 3), `-` if the case has announced none. The
next child prints `# oprobe restarted at case <n>` and goes on with the case after it; after 24 restarts the
probe stops with `# oprobe stopped after 24 restarts`. The cases that pass NULL where Microsoft documents a
pointer (L2 `case=null-phdc`, P2 `plane=NULL`) and a clip plane index past the device's limit (P2) are cases of
their own for that reason, and their tag is the start of their line, so that a crash reads as the line it replaces
(`P2 set index=0 plane=NULL crashed code=<hex> at=<module>+<offset>`). A record without `# oprobe done` is
interrupted and is run again, never read as a result.

Run time. The `# oprobe time` values are milliseconds of `GetTickCount`. By those lines Windows run 17 (probe at
367bc269, children writing through the parent) took 0.4 s (x86-64) and 0.7 s (i686) on x64 and 1.0 s and 1.8 s on
Arm64, with four children each (restarts at cases 63, 227 and 228); the slowest case is F3's first draw
(`fmt=X8R8G8B8`, up to 0.5 s), and the children's start costs 0.1 to 0.7 s. So run 13's 696 s on Arm64 went to the
pipe writes the parent now batches, not to the work. The revision of 13 Nov 2026 (after run 17) adds about 2,500
`CheckDeviceFormat` calls (seven more F2 columns, the F2 `more-formats` lines, the device types of F1 and F4), about
110 small resources (L4 `BINARYBUFFER` and `wide fmt=A1`, C8 `memory-guard`, L2 `dc-out-more`, the L9 cases, S4
`new-source`, `level1-only`, `app-memory`) and about 40 draws; at run 17's rates that is well under a second on x64
and a few seconds on Arm64. Expect under 10 s per architecture on either runner, plus at most 40 s for each child a
case kills, far inside the limit of 900 s. A record of a probe built before 13 Nov 2026 has none of the lines and
keys that revision adds (they are named in the steps below). The S4 `many-rects` cases added after Windows run 20
make 14 cases (seven per device), about 3,100 `AddDirtyRect` calls and 28 draws, each read back whole: a few
milliseconds on x64 at run 20's rates and well under a second on Arm64, the 1,024-rectangle case included, so far
inside a child's 40 s.

## WP-45. Formats, sampled channels and format conversion (OF-, OS-5)

Settles OF-1, OF-1a, OF-2a, OF-3's note, OF-4, OF-7, OF-9 and OS-5; records OF-8, OF-10 and OF-11 if the device
offers the formats (WARP does not: those three wait for a GPU record). The argument checks of step 1 and step 4
are the runtime's; which formats are offered (step 2) and what is sampled (step 3) are the driver's.

1. `IDirect3D9::CheckDeviceFormat` with adapters 0 and 1, device types 0 to 5 and the adapter formats `UNKNOWN`,
   `X8R8G8B8`, `A8R8G8B8`, `R5G6B5`, `DXT1` and `D24S8` (adapter 1: the first two), for a texture in `A8R8G8B8` and
   in the FOURCC 'XXXX'; then resource types 0 to 8 on the HAL device with `X8R8G8B8`; then, on adapter 0 with
   device types 0 to 5, the adapter formats `A2R10G10B10`, `X1R5G5B5`, `A1R5G5B5` and 200 (no format). Lines: `F1
   adapter=<n> devtype=<n> af=<format> usage=0 rtype=3 fmt=A8R8G8B8 hr=<hr> fmt=XXXX hr=<hr>` (the first and the
   third group) and `F1 adapter=0 devtype=1 af=X8R8G8B8 usage=0 rtype=<n> fmt=A8R8G8B8 hr=<hr>`; then, a case of its
   own (13 Nov 2026), adapter 0 with the device types 6, 7, 0x7FFFFFFF and 0x80000000, which are no member of
   `D3DDEVTYPE`, and the adapter formats `UNKNOWN` and `X8R8G8B8`, in the first line's form with the device type in
   decimal (`devtype=2147483647`, `devtype=2147483648`). (OF-1, OF-1a) 2.
   `CheckDeviceFormat` (adapter 0, HAL, adapter format `X8R8G8B8`) for every format of the probe's table (68 values:
   the colour, bump, luminance, depth, float and FOURCC members of `D3DFORMAT`, without the buffer formats; the
   FOURCCs `ATI1`, `ATI2`, `INTZ`, `DF16`, `DF24`, `RESZ`, `NULL`, and the two values that are no format), on the
   resource types 1 (surface), 3 (texture), 4 (volume texture) and 5 (cube texture), with 18 usages: the twelve of
   the first revision, then `DMAP` (0x4000), `SOFTWAREPROCESSING` (0x10), `QUERY_LEGACYBUMPMAP` (0x8000),
   `QUERY_WRAPANDMIP` (0x200000), the undefined bit 0x04000000 and `RENDERTARGET` + 0x04000000; after them (13
   Nov 2026) seven more: `RENDERTARGET` with each of `AUTOGENMIPMAP`, `QUERY_SRGBREAD`, `QUERY_VERTEXTEXTURE` and
   `QUERY_FILTER`, and the undefined bits 0x4, 0x400000 and 0x80000000. Lines: `# F2 columns: ...` (the 18 usages
   in order), `# F2 more columns: ...` (the seven) and `F2 fmt=<format> rtype=<n> hr=<18 values separated by
   commas> more=<7 values>`; then
   four lines for `NULL` with render-target usage and one more bit, `F2 fmt=NULL rtype=1 usage=<hex> hr=<hr>`; then,
   a case of its own, the same 18 and 7 usages on resource type 2 (volume) for every format: `F2 fmt=<format> rtype=2
   hr=<18 values> more=<7 values>`; then, a case of its own (13 Nov 2026), the same 25 usages for `UNKNOWN` and the
   five values the table leaves out, `VERTEXDATA` (100), `INDEX16` (101), `INDEX32` (102), `BINARYBUFFER` (199) and
   `A2B10G10R10_XR_BIAS` (119), on the resource types 1, 3, 5, 4 and 2: `F2 fmt=<name> rtype=<n> hr=<18 values>
   more=<7 values>` (WP-46 step 3 asks these with usage 0 only). (table O-1 and OF-2 to OF-8 as WARP offers them;
   OF-2a, also on `SURFACE` and `VOLUME`; OF-3's
   `AUTOGENMIPMAP` on a surface; OF-4: 0x04000001 on the formats the device offers, and the undefined bits of `more`;
   OF-2b (4a) and LIC-O-6: the `more` columns and the `more-formats` lines) 3. What the fixed-function
   pipeline reads from a texture: for each of 17 formats a managed 4 x 4 texture filled with one texel value, drawn
   with `D3DTOP_SELECTARG1` of the texture for colour and alpha onto a 64 x 64 `A8R8G8B8` render target cleared to
   0x12345678, point filtering; the centre pixel is read with `GetRenderTargetData`. Line: `F3 fmt=<format>
   check=<hr> create=<hr> lock=<hr> draw=<hr> px=<A8R8G8B8 pixel> texel=<16 hex digits> pitch=<n>` (the line ends
   after the first failure): `texel` is the level's first 8 bytes, lowest address first, through a read-only lock
   taken after the fill, and `pitch` that lock's pitch (`texel=lock:<hr>` if it fails). Until 13 Nov 2026 the buffer
   that holds `texel` and `pitch` had 24 bytes, room for the 16 digits and ` pitch=` only, so every earlier record
   that has the key prints it without a value (the key first appears in run 17, whose four records end all 13 lines
   that reach the lock in `pitch=`; the records of runs 10, 12 and 13 have no `texel` or `pitch`): no F3 pitch has
   been recorded, those lines answer nothing about the pitch, and no rule cites one. The buffer
   now has 40 bytes. Every texel of the level is
   filled, except for `ATI1` and `ATI2`, whose 4 x 4 level is one block (until this revision only the first 8 bytes
   were written for the 8-byte texels of `G32R32F`). The texel bytes, lowest address first: `X8R8G8B8` 60 40 20 00;
   `R5G6B5` 00 F8; `A8` 80; `L8` 80; `A8L8` 40 80; `A4L4` 84; `L16` 00 80; `G16R16` 00 40 00 80; `R16F` 00 34
   (0.25); `G16R16F` 00 34 00 38 (0.25, 0.5); `R32F` 0.25; `G32R32F` 0.25, 0.5; `V8U8` 40 20; `X8L8V8U8` 40 20 FF
   00; `Q8W8V8U8` 20 40 60 7F; `ATI1` one block with both end points 0x80; `ATI2` a block whose first half has end
   points 0x40 and whose second half 0xC0. For `INTZ`, `DF16` and `DF24`: a 64 x 64 depth texture is set as the
   depth buffer, cleared to 0.5, then sampled the same way: `F3 fmt=<format> check-ds-tex=<hr> create=<hr>
   setds=<hr> clear=<hr> draw=<hr> px=<pixel>`. (OF-7, OF-9; OF-8, OF-10, OF-11 where offered) 4.
   `IDirect3D9::CheckDeviceFormatConversion` with adapters 0 and 1 for 26 pairs: seven with source = target (`L8`,
   `DXT1`, `YUY2`, `D24S8`, 200, 'XXXX', `UNKNOWN`), `X8R8G8B8` to itself, and 18 mixed pairs with back-buffer
   formats, `L8`, FOURCC, depth, float, `NULL` and `UNKNOWN` on either side; then one pair with device types 3, 0,
   2, 4 and 5. Lines: `F4 adapter=<n> src=<format> dst=<format> hr=<hr>` and `F4 adapter=0 devtype=<n> src=X8R8G8B8
   dst=A8R8G8B8 hr=<hr>`; then, a case of its own (13 Nov 2026), that pair with the device types 6, 7, 0x7FFFFFFF and
   0x80000000, in the second line's form with the device type in decimal. (OS-5)

## WP-46. Creating resources: sizes, usages, pools, block formats, Direct3D 9Ex (OC-)

Settles OC-1, OC-3, OC-4, OC-4a, OC-5, OC-5a, OC-6, OC-7, OC-8 and OC-9; records OC-4b, OC-4c and OC-5b as WARP
answers them. The checks are the runtime's for the managed, system-memory and scratch pools; in the default pool the
driver's format list takes part. Steps 2, 5, 7 and 8 run again on the Direct3D 9Ex device (X lines), and step 6 only
there. Unless a step says otherwise a creation line is `<tag> kind=<kind> pool=<pool> usage=<hex> fmt=<format>
size=<w>x<h>x<d> levels=<n> hr=<hr>`; height and depth are printed for every kind and used where the kind has them,
and buffers are 256 bytes.

1. Pool values and zero sizes: for a texture, cube texture, volume texture and offscreen plain surface in
   `A8R8G8B8`: pool 4 and pool 0x7FFFFFFF at 16 x 16 (x 4), then in each of the four pools (the offscreen surface
   without the managed pool) a width of 0, a height of 0 (not the cube) and, for the volume, a depth of 0; a render
   target and a `D24S8` depth buffer with width 0. Lines `C1 ...` as above. (OC-1) 2. Usages: 31 creations of 16 x
   16 (x 4) textures, cube textures and volume textures with `WRITEONLY`, `AUTOGENMIPMAP` (Levels 0, 1 and 2; the
   four pools; cube and volume; with `DEPTHSTENCIL` on `D24S8`), `DYNAMIC` (the four pools; volume; with
   `RENDERTARGET` and with `DEPTHSTENCIL`), `RENDERTARGET` and `DEPTHSTENCIL` outside the default pool, both
   together, and on a volume. Lines `C2 ...` and `XC2 ...`. (OC-2, OC-3) 3. Formats against pools: for 25 formats
   one line with `CheckDeviceFormat`'s answer for a surface and for a texture beside the creation of a 16 x 16
   offscreen plain surface (default, system memory, scratch) and texture (four pools), and a scratch cube texture
   (edge 16) and volume texture (16 x 16 x 4): `C3 fmt=<format> check-surface=<hr> check-texture=<hr> off:
   default=<hr> systemmem=<hr> scratch=<hr> tex: default=<hr> managed=<hr> systemmem=<hr> scratch=<hr>
   cube-scratch=<hr> vol-scratch=<hr>`. Then six creation lines: a render target in `D24S8`, in `L8` and in `NULL`,
   a depth buffer in `A8R8G8B8`, and a render-target texture and cube texture in `NULL`. Then, a case of its own,
   the same line for the five `D3DFORMAT` members the 25 leave out, `VERTEXDATA` (100), `INDEX16` (101), `INDEX32`
   (102), `BINARYBUFFER` (199) and `A2B10G10R10_XR_BIAS` (119), followed by ` pitch: off-scratch=<entry>
   tex-scratch=<entry>`, an entry of WP-47 step 4 for the 16 x 16 scratch surface and texture. (OC-4, OC-4a, OC-4b)
   4. Block formats: for `DXT1` to `DXT5`, `YUY2`, `UYVY`, `ATI1` and `ATI2`, every width and height from 1 to 8,
   one level, as a texture and a cube texture (edge 1 to 8) in the four pools and an offscreen plain surface in
   three. Lines: `C4 fmt=<format> kind=<tex|off> pool=<pool> grid=<8 rows of 8 letters separated by />`, where a row
   is one height (1 first), a column one width (1 first), and the letter is C (created), I (`D3DERR_INVALIDCALL`), N
   (`D3DERR_NOTAVAILABLE`) or ? (another HRESULT); for a cube `grid=<8 letters>`, edge 1 first. Then `C4
   fmt=<format> check-volumetexture=<hr>` and, for the volume sizes 1 x 1 x 1, 2 x 3 x 5, 4 x 4 x 3, 8 x 8 x 8, 4 x
   8 x 7 and 24 x 8 x 8, `C4 fmt=<format> kind=vol size=<w>x<h>x<d> default=<hr> managed=<hr> systemmem=<hr>
   scratch=<hr>`. (OC-5, OC-5a; OC-5b and section L's AT-3, AT-3a for the two ATI formats) 5. Depth formats as plain
   textures: for `X8R8G8B8`, `D24S8`, `D16`, `D16_LOCKABLE`, `D32` and `D24X8`, and (added 12 Nov 2026 for OC-4c)
   `INTZ`, `DF16` and `DF24`: `C5 fmt=<format> check-texture=<hr> check-ds-texture=<hr> check-cube=<hr>
   check-surface=<hr>`; for the texture, cube texture and volume texture in each pool `C5 fmt=<format> kind=<kind>
   pool=<pool> hr=<6 values>`, the six usages being 0, `RENDERTARGET`, `DEPTHSTENCIL`, `DYNAMIC`, `DYNAMIC` +
   `RENDERTARGET`, `DYNAMIC` + `DEPTHSTENCIL` (the comment line `# C5 columns` names them); and `C5 fmt=<format>
   off: default=<hr> managed=<hr> systemmem=<hr> scratch=<hr> rt=<hr> ds=<hr>` for the offscreen plain surface in
   the four pools, a render target and a depth buffer. The same as `XC5`. (OC-6, OC-6a, OC-4c) 6. Direct3D 9Ex only:
   `CreateRenderTargetEx` (`X8R8G8B8`), `CreateDepthStencilSurfaceEx` (`D24S8`) and `CreateOffscreenPlainSurfaceEx`
   (`X8R8G8B8`, default pool), 16 x 16, with `Usage` 0, `RENDERTARGET`, `DEPTHSTENCIL`, `DYNAMIC`, `WRITEONLY`,
   `AUTOGENMIPMAP`, 0x800 and the bits the header does not define 0x4, 0x400000, 0x4000000 and 0x80000000. Line:
   `XC6 usage=<hex> rt-ex=<hr> ds-ex=<hr> off-ex=<hr>`, followed for each surface that was created by
   `rt-desc-usage=<hex>`, `ds-desc-usage=<hex>`, `off-desc-usage=<hex>` (the `Usage` of `GetDesc`). Which call inside
   the runtime or the driver refuses is not printed: the debug runtime's output does not reach the record, and no call
   the probe can make separates the runtime's refusal from WARP's, so OC-7 stays with a GPU record. (OC-7) 7. Buffers:
   a vertex buffer and an index buffer in the pools 0 to 4 with the usages 0, `DYNAMIC`,
   `WRITEONLY`, both, `RENDERTARGET` and `DEPTHSTENCIL`: `C7 kind=<vb|ib> pool=<pool> hr=<6 values>`, and the same
   as `XC7`. (OC-8) 8. `pSharedHandle` pointing at a NULL handle, for each of the eight kinds: textures, cube
   textures and volume textures in the pools 0 to 4 with Levels 1, 0 and 2; offscreen surfaces and buffers in the
   pools 0 to 4; a render target and a depth buffer, in `X8R8G8B8` (`D24S8` for the depth buffer), 16 x 16 (x 4).
   Line: `C8 kind=<kind> pool=<pool> levels=<n> hr=<hr> handle=<set|null> fmt=<format> size=16x16x4` (whether the
   handle was written; `fmt=-` for a vertex buffer and `INDEX16` for an index buffer, which are 256 bytes), then `C8
   kind=tex pool=default width=0 hr=<hr> fmt=X8R8G8B8 size=0x16x1`. Then, one case per kind, the same creations with
   `*pSharedHandle` holding the address of a 64 KiB block filled with 0xA5: `C8 memory kind=<kind> pool=<pool>
   levels=<n> hr=<hr> handle=<kept|changed|null> fmt=<format> size=16x16x4 out=<untouched|set|null>
   block=<untouched|changed>` (`out` and `block` added 13 Nov 2026): the creation's out pointer starts as 0x5A5A5A5A,
   and `out` says whether the call left it so, wrote another non-NULL value or wrote NULL; `block` whether any of the
   65,536 bytes is no longer 0xA5 after the call. Then, one case per kind (13 Nov 2026), Levels 1 in the default and
   the system-memory pool (the render target and the depth buffer in the default pool only), with every page of the
   block under `PAGE_GUARD` during the call and a vectored exception handler that notes the first read and the first
   write of any of them: `C8 memory-guard kind=<kind> pool=<pool> levels=1 hr=<hr> handle=<kept|changed|null>
   fmt=<format> size=16x16x4 touched=<none|read|write|read+write> out=<untouched|set|null> block=<untouched|changed>`
   (`touched` counts only accesses that raise the guard-page exception in the process; `block` shows a write either
   way). The same as `XC8`. On Direct3D 9Ex
   only, one case per kind: a default-pool resource is created with `*pSharedHandle` = NULL and, if a handle came
   back, opened by a second creation that passes it, with the same description, then (not for the buffers) 8 x 8 x 2
   and in `A8R8G8B8` (`D16` for the depth buffer): `XC8 open kind=<kind> first=<hr> handle=<set|null> same=<hr>
   size-8x8x2=<hr> fmt-<format>=<hr> fmt=<format> size=16x16x4`. (OC-9, OC-9a)

## WP-47. Unlock, GetDC, dirty regions and memory layout (OL-, OM-)

Settles OL-1, OL-2, OL-3 (the multisampled clause), OL-3a, OL-4, OL-5, OL-5a, OM-1, OM-2, OM-2a, OM-3, OM-4, OM-5 (a
fresh level), OM-6 and OM-6b. In the managed, system-memory and scratch pools every answer is the runtime's; the
default-pool lines are recorded and settle a rule only where WARP agrees. Step 7 runs on both devices; steps 8 and 9
were added on 12 Nov 2026.

1. Unlock of a level that is not locked, and a second lock: on each object the sequence unlock, lock, lock, unlock,
   unlock, unlock, whole level, flags 0. Objects, for the pools managed, system memory, scratch, default with
   `DYNAMIC` and default: level 0 and level 1 of a 16 x 16 texture through `IDirect3DTexture9`, level 0 through its
   surface, face +Y of a cube texture through `IDirect3DCubeTexture9` and through its surface, level 0 of an 8 x 8 x
   4 volume texture through `IDirect3DVolumeTexture9` and through `IDirect3DVolume9`, and an offscreen plain surface
   (not managed, not dynamic); then a lockable render target, a render target, a `D16_LOCKABLE` and a `D24S8` depth
   buffer and back buffer 0. Line: `L1
   obj=<tex-level|tex-level1|cube-face|volume-level|off|rt-lockable|rt|ds-D16_LOCKABLE|ds-D24S8|backbuffer>
   pool=<pool> via=<texture|surface|cube|volumetexture|volume> unlock=<hr> lock=<hr> lock=<hr> unlock=<hr>
   unlock=<hr> unlock=<hr>`. The first `unlock` is OL-1's answer; the second `lock` is the double lock, which the
   section does not specify. (OL-1) 2. `IDirect3DSurface9::GetDC`. - Formats: for 28 formats, 16 x 16, on an
   offscreen plain surface in system memory, the default pool and scratch, and on level 0 of a managed, a
   system-memory and a scratch texture: `L2 fmt=<format>
   off-systemmem=getdc:<hr>,dc:<set|null|untouched>[,release:<hr>] off-default=... off-scratch=... tex-managed=...
   tex-systemmem=... tex-scratch=...`. `untouched` means `*phdc` still holds the value the probe put there;
   `release` is `ReleaseDC` after a success. (OL-2, OL-3a) - Refusals, one line each, `L2 case=<name> getdc=<hr>
   dc=<set|null|untouched>[ release=<hr>]`: `locked` (the surface is locked), `second-getdc` (a context is out;
   followed by `L2 case=second-getdc first-release=<hr>`), `other-level-locked` and `other-level-has-dc` (level 0 of
   a managed two-level texture while level 1 is locked, and level 1 while level 0's context is out),
   `other-face-locked` (face +X of a managed cube while -X is locked), `default-tex-level`,
   `default-dynamic-tex-level`, `rt-texture-level`, `rt-not-lockable`, `rt-lockable`, `rt-2-samples`, `rt-4-samples`
   (multisampled render targets), `ds-D24S8`, `ds-D16_LOCKABLE` and `backbuffer`. A case of its own: `L2
   case=null-phdc getdc=<hr>`, or, where the call crashes, `L2 case=null-phdc crashed code=<hex>
   at=<module>+<offset>`. (OL-3) - While a context is out, on a system-memory, a default-pool and a scratch
   offscreen surface, level 0 of a managed and of a system-memory two-level texture, and face +X of a managed cube:
   `L2 case=dc-out obj=<name> getdc=<hr> lock=<hr> unlock=<hr> unlock=<hr> [other-via=surface other-lock=<hr>
   other-unlock=<hr> other-lock=<hr> other-unlock=<hr> other-unlock=<hr>] gdi=<ok|failed> release=<hr> release=<hr>
   lock=<hr> px11=<pixel> unlock=<hr>`: `LockRect` and two `UnlockRect` on the surface; then, through the
   `IDirect3DSurface9` of level 1 or face -X, `LockRect`, `UnlockRect`, `LockRect` again while the context is still
   out, and two `UnlockRect`; then GDI's `SetPixel(1, 1, RGB(0x10, 0x20, 0x30))` on the context (`ok` = the context
   still draws), `ReleaseDC` twice, and a lock that reads pixel (1, 1). Then, a case of its own (13 Nov 2026), with
   the context out on level 0 of a managed and of a system-memory two-level texture and on face +X of a managed cube:
   `L2 case=dc-out-more obj=<tex-managed|tex-systemmem|cube-managed> via=<surface|texture|cube> getdc=<hr>
   other-lock=<hr> other-unlock=<hr> other-lock=<hr> other-unlock=<hr> other-unlock=<hr> first-lock=<hr>
   first-unlock=<hr> first-lock-via-surface=<hr> first-unlock-via-surface=<hr> gdi=<ok|failed> release=<hr>`: level 1
   or face -X is locked, unlocked, locked and unlocked twice, through its `IDirect3DSurface9` (`via=surface`) or
   through the texture's or cube texture's own `LockRect` and `UnlockRect` (`via=texture`, `via=cube`); then the
   surface that holds the context is locked (whole, flags 0) through the same interface and unlocked, and with
   `via=texture` or `via=cube` locked and unlocked once more through its `IDirect3DSurface9`; then `SetPixel` as above
   and one `ReleaseDC`. An unlock of the first surface is printed only after its lock succeeded, and the line ends
   after a failing `getdc`. (OL-4, OL-6) - `ReleaseDC`: `L2
   case=releasedc other-surface=<hr> null-handle=<hr> screen-handle=<hr> own=<hr> own-again=<hr> never-out=<hr>`
   (the handle on another surface, a NULL handle, the screen's context, the right one, the right one again, and a
   surface that never had a context) and `L2 case=releasedc-levels other-level=<hr> own=<hr>`. (OL-6) 3. Dirty
   regions. Comment lines `# L3 tex columns` and `# L3 vol columns` list the regions. For a 16 x 8 texture with two
   levels in the five pools of step 1: `L3 kind=tex pool=<pool> hr=<17 values>` for NULL and 16 rectangles (inside,
   level 1's size, the last texel, empty, inverted, negative edges, past the right and the bottom edge, wholly
   outside), followed by ` locked: inside=<hr> past=<hr>` taken while level 0 is locked. For an 8 x 8 x 4 volume
   texture: `L3 kind=vol pool=<pool> hr=<10 values>` for NULL and 9 boxes (the last, added in this revision, has the
   left edge -1, printed as 4294967295 because `D3DBOX` holds unsigned values). For a cube texture of edge 16, one
   case per pool and face value 0, 1, 5, 6, 7 and 0x7FFFFFFF: `L3 kind=cube pool=<pool> face=<n> null=<hr>
   rect(0,0,16,16)=<hr> rect(0,0,17,16)=<hr> rect(4,4,4,8)=<hr> rect(-1,0,4,4)=<hr>`. (OL-5, OL-5a) 4. Pitch. For
   each of the 68 formats of WP-45 step 2, on a texture in the managed, system-memory and scratch pools and an
   offscreen plain surface in system memory and scratch, the pitch of a whole-level read-only lock at the widths 1,
   2, 3, 4, 5, 8, 12, 13 and 16, height 4: `L4 fmt=<format> kind=<tex|off> pool=<pool> pitch=<9 entries>`; an entry
   is the pitch in bytes, or the letter of step 4 of WP-46 where the creation failed, or `lock:<hr>`. Volumes (5 x 3
   x 2 in `R5G6B5`, `L8`, `R8G8B8`, `A8R8G8B8`; 8 x 8 x 4 in `DXT1`, `DXT5`) in the three pools: `L4 kind=vol
   fmt=<format> pool=<pool> size=<w>x<h>x<d> lock=<hr> rowpitch=<n> slicepitch=<n>`. Then four cases of their own: `L4
   fmt=BINARYBUFFER kind=<tex|off> pool=<pool> pitch=<9 entries>` (the value 199 in the kinds, pools and widths of the
   table's formats) and `L4 wide fmt=A1 kind=<tex|off> pool=scratch widths=17,32,33,64,2048 pitch=<5 entries>` (`A1`,
   the value 118, height 4), both added 13 Nov 2026;
   `L4 fmt=D15S1 kind=off pool=default check=<hr> pitch=<9 entries>` (an offscreen plain surface in the default
   pool, `check` being `CheckDeviceFormat` for a surface; the scratch pool refuses `D15S1`, so this line, where the
   device offers the format, answers table O-2's last row), and for the managed, system-memory and scratch pools `L4
   fmt=DXT1 kind=tex pool=<pool> size=52x4 levels=3 level=2 pitch=<entry>`, the pitch of level 2, which is 13 x 1
   (OM-1's "DXT1 13 wide"). (OM-1, OM-1a) 5. Layout. In the managed, system-memory and scratch pools and in the
   default
   pool with `DYNAMIC`, every level is locked read-only, one at a time. Textures (8 x 8 `A8R8G8B8` with 4 levels; 4
   x 4 `L8` with 3; and with all levels 16 x 4 `R5G6B5`, 5 x 3 `R8G8B8`, 16 x 16 `DXT1`, 8 x 8 `DXT5`, 64 x 64
   `A8R8G8B8`): `L5 pool=<pool> kind=tex fmt=<format> size=<w>x<h> levels=<n> l<i>=off:<bytes>,pitch:<n>,first:<up
   to 4 bytes in hex> ... stable=<0|1>`, where `off` is the level's pointer minus level 0's (2147483647 if the two
   are more than 1 GiB apart), `first` the first bytes of the level, never written before, and `stable=1` says a
   second round of locks returned the same pointers. Cube textures (edge 4 `L8` with 3 levels, edge 8 `A8R8G8B8`
   with 4, edge 8 `DXT1` with all), one line per face: `L5 pool=<pool> kind=cube fmt=<format> edge=<n> levels=<n>
   face=<0..5> l<i>=off:<bytes>,pitch:<n> ... stable=<0|1>`, offsets from level 0 of face 0. Volume textures (4 x 4
   x 4 `L8` with 3 levels, 8 x 8 x 2 `A8R8G8B8` with all): `L5 pool=<pool> kind=vol fmt=<format> size=<w>x<h>x<d>
   levels=<n> l<i>=off:<bytes>,rowpitch:<n>,slicepitch:<n>,first:<byte> ... stable=<0|1>`. On the cube and volume
   lines `stable` covers that face's or that volume's levels. (OM-2, OM-2a, OM-3, OM-5's fresh level) 6. Filling
   level 1 through level 0, on a managed and a system-memory 8 x 8 `A8R8G8B8` texture with 4 levels. The probe first
   locks levels 0 and 1 on their own and prints `L6 pool=<pool> l1-l0=<bytes> pitch0=<n> pitch1=<n>`. If level 1
   does not start at level 0's pointer + 8 x pitch0, the line ends with `level 1 does not follow level 0: nothing
   written` (OM-2 and OM-4 are then answered "no" and the probe has written no memory it was not handed). Otherwise
   it fills level 0 red and the other levels blue through their own locks (managed: `own-locks: sample-l0=<pixel>
   sample-l1=<pixel>`, the centre pixel of a 64 x 64 quad drawn with `D3DSAMP_MAXMIPLEVEL` 0 and 1 and a point mip
   filter), locks level 0 whole, writes 16 green texels (0xff00ff00) at offset 8 x pitch0 and unlocks:
   `through-whole-lock: l1-reads=<first texel of a read-only lock of level 1>` and, managed, `sample-l1=<pixel>`;
   then the same with white through a lock of the rectangle (0, 0, 1, 1): `through-rect-lock: l1-reads=<texel>
   sample-l1=<pixel> sample-l0=<pixel>`. (OM-4) 7. Application memory, on both devices (`L7` and `XL7`). A 64 KiB
   block filled with 0xA5 is passed as `*pSharedHandle` to `CreateTexture` (system memory, one level; kind `tex`),
   `CreateOffscreenPlainSurface` (`off`) and, on Direct3D 9Ex, `CreateOffscreenPlainSurfaceEx` (`off-ex`), for 5 x 4
   `R5G6B5`, 16 x 16 `X8R8G8B8`, 3 x 3 `L8`, 5 x 4 `R8G8B8` and 8 x 8 `DXT1`. Line: `L7 kind=<kind> fmt=<format>
   size=<w>x<h> create=<hr> handle=<kept|changed|null>` and, if created, `memory-after-create=<untouched|written>
   lock=<hr> pitch=<n> bits=<app+<offset>|own> first=<byte> app-sees-lock-write=<0|1> lock-sees-app-write=<0|1>
   rect(1,1)=<app+<offset>|own+<offset>|lock:<hr>> after-release: byte0=<hex> byte1=<hex> byte4095=<hex>`: whether
   the first 4096 bytes are still 0xA5 after the creation; the pitch and where `pBits` points (`app+0` = the
   application's block); whether a byte written through the lock shows in the block and a byte written to the block
   outside a lock shows in the next lock; the offset of a lock of the rectangle (1, 1, 2, 2); and three bytes of the
   block after the last release. Then `L7 kind=tex fmt=X8R8G8B8 size=16x16 levels=<0|2> create=<hr>`. The 5 x 4
   `R5G6B5` pitch (10 or 12) answers OM-6b. (OM-6, OM-6b; OC-9's application-memory clauses) 8. A managed level's
   pointer at later locks (added 12 Nov 2026 for OM-2a). Managed textures: 8 x 8 `A8R8G8B8` with 4 levels, 256 x 256
   `A8R8G8B8` and 64 x 64 `DXT1` with all levels, 256 x 256 `L8` and 1024 x 1024 `A8R8G8B8` with one. Every level is
   locked whole with flags 0, its first 4 bytes are written (0x40 + the level) and it is unlocked. Three rounds
   follow: after two draws that sample the texture (step 6's quad, with `D3DSAMP_MAXMIPLEVEL` 0 and the last level),
   after two more such draws, and after `IDirect3DDevice9::EvictManagedResources`. In each round every level is
   locked again (flags 0; read-only in the second round), and the probe counts the levels that locked, those whose
   pointer equals the first lock's and those whose first bytes are the ones written: `L8 fmt=<format> size=<n>
   levels=<asked> count=<levels> after-draw: locked=<n> same-pointer=<n> same-bytes=<n> after-second-draw:
   locked=<n> same-pointer=<n> same-bytes=<n> after-evict: locked=<n> same-pointer=<n> same-bytes=<n>`. The probe
   compares the earlier pointers and never reads or writes through one. A `same-pointer` below `locked` anywhere
   settles OM-2a (3) as written; if they are equal everywhere the lead decides (OM-2a). (12 Nov 2026: Windows run 13
   has them equal everywhere, in all four records, and we decided: OM-2a (3) is "does not move". The step
   stays, as the check of that rule on later runs and on a GPU.) (OM-2a; `same-bytes` is OM-5's) 9. Other levels
   through a locked level's pointer (added 12 Nov 2026 for OM-2b; records of a probe built before 13 Nov 2026 have
   no `L9` line). A managed and a system-memory 8 x 8 `A8R8G8B8` texture with 4 levels. Every level is filled
   through its own lock with a colour of its own (0x40404040 + 0x10101010 x the level); the managed texture is then
   drawn twice (step 6's quad, with `D3DSAMP_MAXMIPLEVEL` 0 and 3), `EvictManagedResources` is called, and the texture
   is drawn once more with `D3DSAMP_MAXMIPLEVEL` 2, so that level 2 is on the device again before level 1 is locked
   (added 13 Nov 2026: before it, the draw after the write was the first after the eviction and reloaded the whole
   managed copy whichever answer holds). Each level
   is then locked read-only on its own; unless levels 1, 2 and 3 lie 256, 320 and 336 bytes after level 0, the line
   is `L9 pool=<pool> layout=<off1>,<off2>,<off3> differs: nothing read or written` and the probe reads and writes
   no memory it was not handed (likewise `moved` in place of a part whose lock returns another pointer, and
   `lock=<hr>` where the lock fails). Otherwise one line per pool: `L9 pool=<pool> ro-l0: l1=<hex8> l2=<hex8>
   l3=<hex8> through-l1: l0=<hex8> l2=<hex8> l3=<hex8> l2-after-write: own-lock=<hex8> sample-l2=<hex8>
   pre-sample-l2=<hex8>`. `ro-l0`:
   level 0 is locked whole with `D3DLOCK_READONLY` and the first texel at the offsets of levels 1, 2 and 3 (256,
   320, 336) is read. `through-l1`: level 1 is locked whole with flags 0 and the first texel at the offsets of level
   0 (-256), level 2 (+64) and level 3 (+80) is read. `l2-after-write`: under the same lock of level 1, 16 bytes of
   0xFF are written at level 2's offset; after the unlock level 2's own read-only lock gives `own-lock` and, for the
   managed texture, a draw with `D3DSAMP_MAXMIPLEVEL` 2 gives `sample-l2` (`na` for system memory); `pre-sample-l2` is
   the draw after the eviction (`na` for system memory). The offsets are
   the ones step 5 printed for the same texture, inside the block Windows showed there. Then two cases of their own
   (13 Nov 2026), each on a new managed texture made, filled and drawn as above: `L9 pool=managed case=l0-through-l1`
   and `case=l2-through-rect-l1`. After `EvictManagedResources` the level the case writes is drawn
   (`D3DSAMP_MAXMIPLEVEL` 0 or 2), the levels are locked read-only for the layout check above (`layout differs:
   nothing written` otherwise), and level 1 is locked with flags 0, whole in the first case and the rectangle (0, 0,
   1, 1) in the second. Only where that lock returns level 1's address, 256 bytes of 0xEE are written at level 0's
   offset (-256, all of level 0) or 16 bytes of 0xFF at level 2's (+64, all of level 2); after the unlock the written
   level's own read-only lock and a draw give `own-lock` and `sample`, both for the texel the draw's centre pixel
   samples ((4, 4) of level 0, (1, 1) of level 2). Line: `L9 pool=managed case=<case> pre-sample-l<n>=<hex8>
   lock=<00000000|moved|hr> own-lock=<hex8> sample-l<n>=<hex8>`. (OM-2b)

## WP-48. StretchRect and UpdateTexture (OS-)

Settles OS-1, OS-2 and OS-3 and records OS-1a's cases, OS-4 and OL-5b. The runtime checks the pools, kinds and
rectangles; the copy is the driver's.

1. Kinds. All surfaces are 32 x 32 in the default pool, `X8R8G8B8` or `D24S8` (the back buffers 64 x 64): T a
   texture level, RT a render target, RTT a level of a render-target texture, OP an offscreen plain surface, DS
   a depth buffer, DT a level of a depth texture, BB a back buffer (0 as source, 1 as destination), CRT a face
   of a render-target cube texture. The comment line `# S1 DevCaps2=<hex> (CAN_STRETCHRECT_FROM_TEXTURES=<0|1>)`
   comes first. For the four modes `copy` (no rectangles, `D3DTEXF_NONE`), `copy-part` ((0, 0, 16, 16) to (16,
   16, 32, 32)), `stretch` ((0, 0, 16, 16) to the whole destination, `POINT`) and `stretch-linear`: `S1
   mode=<mode> src=<kind> dst: T=<hr> RT=<hr> RTT=<hr> OP=<hr> DS=<hr> DT=<hr> BB=<hr> CRT=<hr>`, 32 lines;
   source and destination are always two objects. Then OS-1a's cases: `S1 same-surface kind=RT copy-apart=<hr>
   stretch-apart=<hr> whole=<hr>` and `S1 same-surface kind=OP copy-apart=<hr> whole=<hr>`; `S1 in-scene
   RT-RT=<hr> DS-DS=<hr>` (between `BeginScene` and `EndScene`); `S1 depth whole=<hr> part=<hr> stretch=<hr>
   to-64x64=<hr> to-D16=<hr> to-RT=<hr> from-RT=<hr>`; `S1 compressed fmt=DXT1 OP-OP-copy=<hr> OP-OP-part=<hr>
   OP-OP-stretch=<hr> OP-RT-copy=<hr> OP-RT-stretch=<hr> RT-OP-copy=<hr>`; for nine format pairs `S1 formats
   src=<OP|RT>:<format> dst=RT:<format> copy=<hr> stretch=<hr>`; and `S1 pools OP-systemmem-to-RT=<hr>
   RT-to-OP-systemmem=<hr> OP-systemmem-to-OP=<hr> OP-scratch-to-RT=<hr> T-managed-to-RT=<hr>
   RT-to-T-managed=<hr>`. (OS-1, OS-1a)
2. Filter and rectangles, on two render targets and two offscreen plain surfaces of 32 x 32: `S2 filter=<0..9>
   RT-RT-copy=<hr> RT-RT-stretch=<hr> OP-OP-copy=<hr> OP-RT-stretch=<hr>`; for twelve rectangles (inside, empty,
   inverted in x and in y, past the right and the bottom edge, outside, and four with negative edges) `S2
   rect=<name> (<l>,<t>,<r>,<b>) RT-RT-src=<hr> RT-RT-dst=<hr> RT-RT-both=<hr> OP-OP-src=<hr> OP-OP-dst=<hr>
   OP-RT-src=<hr>`, the other rectangle being (0, 0, 16, 16); and, with a source that is red in its left half
   and blue in its right and a destination filled green, the copy of (-8, 0, 8, 16) to (0, 0, 16, 16): `S2
   negative-left pixels: hr=<hr> x0=<pixel> x7=<pixel> x8=<pixel> x15=<pixel> x16=<pixel>` (row 4 of the
   destination). (OS-2)
3. Multisampling, for 2, 4 and 8 samples: `S3 samples=<n> check-X8R8G8B8=<hr> levels=<n> check-D24S8=<hr>`
   (`CheckDeviceMultiSampleType`); with a multisampled 32 x 32 render target cleared red in its left half and green
   in its right half (two rectangles of `Clear`, as in OS-T3) as the source, `S3 samples=<n> source: ms (red|green)
   to RT-copy=<hr>,px:<pixel>,seam:<pixel>,<pixel> RT-part=<hr> RT-half-size-none=<hr>,px:<pixel>,seam:<pixel>,<pixel>
   RT-half-size-linear=<hr>,px:<pixel>,seam:<pixel>,<pixel> RT-R5G6B5=<hr> RTT=<hr> OP=<hr> ms=<hr> ms-part=<hr>
   ms-stretch=<hr> RT-25-none=<hr>,px:<pixel>,seam:<pixel>,<pixel> RT-25-linear=<hr>,px:<pixel>,seam:<pixel>,<pixel>`
   (on row e/2 of the e x e destination, filled blue before the call: `px` the centre, `seam` the pixels at x = e/2 -
   1 and x = e/2, the two sides of the seam, e/2 rounded down; on the 25 x 25 destination, added 13 Nov 2026 with
   `D3DTEXF_NONE` and `D3DTEXF_LINEAR`, the seam at source x = 16 falls inside pixel 12, which covers source x = 15.36
   to 16.64, so that pixel can show whether the samples are resolved before or after the scaling); as the destination,
   `S3 samples=<n>
   destination: ms from RT-copy=<hr> RT-stretch=<hr> OP-copy=<hr> back-to-RT=<hr>`; and for depth buffers `S3
   samples=<n> depth: DS-DS=<hr> ms-to-DS=<hr> DS-to-ms=<hr> ms-to-ms=<hr>`. Without a multisampled render
   target the source line is `S3 samples=<n> no multisampled render target`. (OS-3)
4. `UpdateTexture`, on both devices: the 16 pool pairs of 8 x 8 `A8R8G8B8` textures, `S4 src=<pool> dst:
   default=<hr> managed=<hr> systemmem=<hr> scratch=<hr>`; and what is copied: `S4 dirty: red-locked update=<hr>
   px=<pixel> clean update=<hr> px=<pixel> blue-locked-no-dirty-update update=<hr> px=<pixel>
   adddirty(0,0,4,4)=<hr> update=<hr> px-inside=<pixel> px-outside=<pixel> adddirty(null)=<hr> update=<hr>
   px=<pixel>`: the system-memory source is filled red through a lock and copied; copied again unchanged; filled
   blue under `D3DLOCK_NO_DIRTY_UPDATE` and copied; then a quarter is marked dirty and copied, and the whole.
   Each pixel is sampled from the destination. Then, a case of its own on both devices, three lines, each with a
   new system-memory source and default-pool destination, filled red through a lock and copied first (`red-locked
   update=<hr>`), then filled blue under `D3DLOCK_NO_DIRTY_UPDATE`: `S4 two-levels: red-locked update=<hr>
   adddirty(0,0,4,4)=<hr> update=<hr> l0-inside=<pixel> l0-outside=<pixel> l1-inside=<pixel> l1-outside=<pixel>`
   (two levels; the pixels of a quad that samples level 0, then level 1 with `D3DSAMP_MAXMIPLEVEL` 1, at (12, 12)
   inside the dirty quarter and (52, 52) outside it); `S4 rect-lock: red-locked update=<hr> lock(4,4,8,8)=<hr>
   update=<hr> inside=<pixel> outside=<pixel>` (green written through a lock of that rectangle, flags 0; inside at
   (52, 52), outside at (12, 12)); `S4 two-rects: red-locked update=<hr> adddirty(0,0,4,4)=<hr>
   adddirty(4,4,8,8)=<hr> update=<hr> first=<pixel> second=<pixel> between=<pixel>,<pixel>` (at (12, 12), (52, 52),
   (52, 12) and (12, 52): the last two lie in neither rectangle but in the rectangle around both). `-` after the label
   means a texture was not created. Then three cases of their own (13 Nov 2026, for OL-5b (a) to (c)): `S4 new-source:
   other-red update=<hr> px=<pixel> first-lock-blue-no-dirty-update update=<hr> px=<pixel>` (the destination first
   gets red from another source; then a new system-memory source, whose only lock writes blue under
   `D3DLOCK_NO_DIRTY_UPDATE`, is copied to it); two lines `S4 level1-only lock=<whole|(2,2,4,4)>: red-locked
   update=<hr> lock-l1=<hr> update=<hr> l0-inside=<pixel> l0-outside=<pixel> l1-inside=<pixel> l1-outside=<pixel>`
   (two levels, both filled red and copied, then both blue under `D3DLOCK_NO_DIRTY_UPDATE`; then level 1 alone is
   locked with flags 0, whole or the rectangle (2, 2, 4, 4) of level 1, nothing is written, and the texture is copied;
   the pixels of a quad that samples level 0, then level 1, inside at (52, 52) and outside at (12, 12)), these two on
   both devices (`XS4` on Direct3D 9Ex); and on Direct3D 9Ex only `XS4 app-memory: create=<hr> red-locked update=<hr>
   px=<pixel> app-write-blue
   update=<hr> px=<pixel> adddirty(null)=<hr> update=<hr> px=<pixel>`: a 16 x 16 `X8R8G8B8` system-memory texture made
   on a 64 KiB block of the probe's (`*pSharedHandle` = its address), filled red through a lock and copied; then, only
   where a read-only lock shows the level at the block's start with pitch 64, blue is written into the block without a
   lock and the texture is copied, then `AddDirtyRect(NULL)` and copied again (otherwise the line ends `level not at
   the block's start with pitch 64: nothing written`; after a failing `create` it ends there). Then, a case of its
   own for each n in 1, 32, 64, 65, 128, 256 and 1024 (13 Nov 2026, for OL-5b's bound on dirty rectangles), on both
   devices (`XS4` on Direct3D 9Ex): a 64 x 64 `A8R8G8B8` system-memory source and default-pool destination, the
   source filled red through a lock and copied, then filled blue under `D3DLOCK_NO_DIRTY_UPDATE`; n single-texel
   rectangles (2i, 2j, 2i + 1, 2j + 1), with i = k mod 32 and j = k div 32 for k = 0 to n - 1, are added with
   `AddDirtyRect` one at a time (nothing is allocated per rectangle), and the texture is copied; the destination is
   drawn 1:1 onto the 64 x 64 render target with point filtering and read whole, then copied a second time and read
   again. Line: `S4 many-rects n=<n>: red-locked update=<hr> adddirty-first-fail=<none|index:hr> update=<hr>
   inside-blue=<count>/<n> between-blue=<count>/<texels> outside-box-blue=<count>/<texels> second-update=<hr>
   changed-after-second=<count>` (`inside`: the n rectangles; `between`: the other texels of the rectangles'
   bounding box; `outside-box`: the texels beyond it; `changed-after-second`: the pixels that differ between the two
   reads; `read=<hr>` in place of what follows where a read fails, `-` after the label where a texture was not
   created). `between-blue` 0 for every n means Windows merges no rectangles; a count that jumps at some n names its
   bound, and `outside-box-blue` shows whether it then merges to the bounding box or to the whole level. (OS-4;
   OL-5b is OWN and is only recorded)

## WP-49. Priorities, clip planes, depth buffers and Clear (OP-, OD-)

Settles OP-1a, OP-1b, OP-2, OD-2 (the depth texels outside the render target), OD-2a and OD-3. Priorities, clip
planes on a software vertex processing device and `Clear`'s flag checks are the runtime's; what `Clear` and a
draw write into a depth buffer is the driver's. Step 1 runs on both devices.

1. `SetPriority` and `GetPriority`: `P1 obj=<tex|cube|vol|vb|ib|tex-level-of-priority-3|off|rt|ds|backbuffer>
   pool=<pool> get=<n> set(5)=<n> get=<n> set(4294967295)=<n> get=<n>` (each value is what the call returned),
   for a texture, cube texture, volume texture, vertex buffer and index buffer in the five pools of WP-47 step
   1, an offscreen plain surface in three, a render target, a depth buffer and back buffer 0. For the level: the
   texture's priority is set to 3 first, the line above is taken on its level 0 surface, and `P1 obj=tex
   pool=<pool> set(3)=<n> level-set get=<n>` prints the texture's priority afterwards. The same as `XP1`. (OP-1,
   OP-1a, OP-1b)
2. Clip planes. `P2 MaxUserClipPlanes=<n>` (the device's caps). Then, one case per index in the order 0 to 7,
   the limit - 1, the limit, the limit + 1, 31, 32 and 0xFFFFFFFF (values that repeat are left out): `P2
   index=<n> set(<k>,0,0,100)=<hr> then get: <index>=<hr>,<a>,<d> ...`: plane (k, 0, 0, 100) with k = 1 for the
   first index, 2 for the second and so on is set at the index, and then every index used so far is read back,
   printing `GetClipPlane`'s HRESULT and the plane's first and last coefficient (-1 if the call wrote nothing).
   The record therefore shows which plane each index past the limit reads and writes. Then `P2 get
   index=<40|2147483647> hr=<hr> plane=<a>,<b>,<c>,<d>`, `P2 set index=0 plane=NULL hr=<hr>` and `P2 get index=0
   plane=NULL hr=<hr>`, the last two each a case of its own, which prints `P2 set index=0 plane=NULL crashed
   code=<hex> at=<module>+<offset>` (and `get`) where the call crashes. The step runs last on the first device. (OP-2)
3. Depth buffers and `Clear`.
   - For `D16_LOCKABLE` and `D32F_LOCKABLE`: `P3 fmt=<format> check=<hr> match=<hr> created=<0|1>`
     (`CheckDeviceFormat` as a depth surface, `CheckDepthStencilMatch`, and whether a 4 x 4 depth buffer was
     created). The buffer's 16 texels are preset to bytes of 0x11 through a lock, and each following line ends
     with `pitch=<n> texels=<4 rows of 4 values, rows separated by />` read through a lock (4 hex digits for
     `D16_LOCKABLE`, the float's 8 hex digits for `D32F_LOCKABLE`), or `lock=<hr>`: `P3 fmt=<format> rt=1x1
     ds=4x4 preset=11.. setds=<hr> clear(z=0.5)=<hr>` (a 1 x 1 render target); `... rt=1x1 ds=4x4
     draw(z=0.25)=<hr>` (a quad over the target at z = 0.25 with depth writes and `D3DCMP_ALWAYS`); `... rt=4x4
     ds=4x4 clear(z=<0.5|0.3|0.1|1|0>)=<hr>` (a 4 x 4 render target; 0.3 and 0.1 show the rounding); after a new
     preset `... clear(rect 1,1,3,3 z=0.5)=<hr>`; and after another `... viewport(0,0,2,2)=<hr>
     clear(z=0.5)=<hr>`. (OD-1, OD-2, OD-3)
   - `Clear`'s flags, with no depth buffer (`ds=none`) and with a 64 x 64 depth buffer in `D16`, `D24X8`, `D32`,
     `D16_LOCKABLE`, `D32F_LOCKABLE`, `D15S1`, `D24S8`, `D24X4S4` and `D24FS8` behind the 64 x 64 render target:
     `P3 clear ds=<format> lock=<hr> unlock=<hr>` (a lock of the depth buffer; OD-3's last sentence), `P3 clear
     ds=<format> setds=<hr>; ...`, and `P3 clear ds=<format> <flags>=<hr>,<pixel> ...` for the flag values 0, 1,
     2, 4, 6, 3, 5, 7, 8 and 9 (1 = `D3DCLEAR_TARGET`, 2 = `D3DCLEAR_ZBUFFER`, 4 = `D3DCLEAR_STENCIL`): before
     each call the target is cleared to 0x101010, the call clears with colour 0xa0b0c0 and z = 0.5, and the pixel
     printed is the target's centre read back after the call (`GetRenderTargetData` into an `A8R8G8B8` surface,
     alpha masked), so `00101010` means the call cleared no colour and `00a0b0c0` that it did; if the read-back
     fails its HRESULT stands in place of the pixel, `<flags>=<hr>,read:<hr>`. (Until this revision the read-back
     asked for `X8R8G8B8` from the `A8R8G8B8` target, failed, and printed `00adbeef` on every line.) For
     `D16_LOCKABLE` and `D32F_LOCKABLE` the depth buffer is also cleared to 1.0 before each call, and `,z=<texel>`
     follows the pixel: the centre texel through a read-only lock (4 or 8 hex digits; `z=lock:<hr>` if it fails),
     so that ZBUFFER's effect shows. `none` after the tag means the device
     does not create that depth buffer. (OD-2a)
   - A depth buffer smaller than the render target: `P3 rt=64x64 ds=32x32 setds=<hr> clear=<hr> draw=<hr>` (not
     specified in OD-1; recorded).

## Size and cost

nprobe makes about 275 `Reset` calls in part A (each case's and its `recover`), about 105 in part B, 147 in part C (13
in `9/same/nwc`, 20 in `9ex/same/nwc`, 17 in `9/same/0`, 24 in `9ex/same/0`, 33 in `9/split/0` and 40 in
`9ex/split/0`, counting those made without lines) and 4 in part D, where each can switch the display mode, and step 11
switches it twice more with `ChangeDisplaySettingsW`; about 166 devices (part B's step 1 alone makes 42), and 33 child
processes when no case dies (22 own-child cases and the 11 runs between them) plus 29 helper processes. With the
foreground, part C dispatches messages for 4 seconds per arrangement by design in step 6 and 2 more in step 14, and
waits up to 3 more for each helper. Windows run 13 (before step 13, the `noreset` cases and the other cases added on
13 Nov 2026) took 37 and 42 seconds on the x64 runner and 590 and 543 seconds on the Arm64 runner (x86-64, i686),
where WARP runs under emulation and a `Reset` or a device costs about 15 times as much; that runner granted no
foreground, so step 6's `Reset` calls ran on a lost device. The cases added since make about 70 more `Reset` calls,
devices and child processes there, and the only waits that could be cut are those of steps 6, 14 and 15, which a
runner without the foreground now skips; every other fixed wait is a settle after a focus change whose state line
depends on its length. Expect about 70 seconds on x64 and 700 to 800 seconds on Arm64, or up to about 950 if the Arm64
runner grants the foreground once `AttachThreadInput` or `SendInput` is tried. A case that hangs adds 30 seconds. Step
17 (added 13 Nov 2026) adds 18 `Reset` calls and 6 fullscreen devices, each a mode switch, and six dispatches of at
least 200 ms: about 5 to 10 seconds per architecture on x64, and under a second on an Arm64 runner without the
foreground, which skips it (about 75 to 150 seconds there if it grants the foreground). Limit: 1200 seconds per
architecture (`NPROBE_LIMIT` in `probes/no/run.sh`; 600 until this revision, which is expected to exceed that on
Arm64). Libraries d3d9, gdi32, user32, version. With oprobe (see its entry) the two probes took about 45 runner
minutes in run 13, most of them on Arm64; this revision adds about 6 to 14.

oprobe (WP-45 to WP-49) creates small resources only and changes no display mode: Windows run 13 took 48 seconds on
x64 and 696 seconds on Arm64, where its children were cut at 40 seconds each, and run 17, with the children writing
through the parent, 0.4 to 0.7 seconds on x64 and 1.0 to 1.8 seconds on Arm64 by its own clock; expect under 10
seconds per architecture after the revision of 13 Nov 2026 (see the common frame's run time).
Limit: 900 seconds per architecture; libraries d3d9, dxguid, gdi32, user32, version.
