# Behaviour specification: Direct3D 9 tables, section O (resources, formats and locks)

Section O of [d3d9-tables.md](d3d9-tables.md), kept in a file of its own so that two authors never edit one file.
Specification, written on 12 Nov 2026 by an author who did not write the implementation.
A tag at each rule names its source.
This file describes behaviour only. It contains no code from Wine, vkd3d, DXVK or the modules it replaces.
The source tags (MS, AMD, OWN, NEEDS-SOURCE, WIN, BOARD, TODAY) are those of d3d9-tables.md's "Source tags" table.

## O. Resources, formats and locks (added 12 Nov 2026)

These rules replace the statements in the two Direct3D 9 crates that named another implementation, or its conformance
tests, as their source for resource, format and lock behaviour. In
`crates/vmmate-d3d/src/d3d9/com.rs`: `app_memory`, `check_device_format`, `stretch_rect`, `set_priority`,
`do_unlock`, `pool_of` and `dirty_rect_ok`. In `d3d9/compat_tests.rs`: the test
`system_memory_on_app_memory_follows_the_switch`. In `d3d9/core.rs`: `chain_of`, `release_cpu`, `depth_written` and
`clear`. In `crates/vmmate-d3d9/src/cpustore.rs`: the module doc and the test `faces_are_aligned`. In `format.rs`:
`one_filled`, `pitch`, `view_swizzle`, `info_ext` and `replicates`. In `resource.rs`: the module doc,
`check_device_format_ext`, `check_create_ext`, `check_format_conversion`, `clip_plane_slot`, `check_stretch`,
`dc_format`, `unlock_unlocked` and the tests `surface_blocks_creation`, `volume_blocks_creation`,
`d3d9ex_resource_access`, `shared_handles`, `stretch_rules`, `getdc_formats`, `update_texture_pools` and
`ati_formats_with_caps`. In `crates/vmmate-d3d9/tests/device.rs`: the test `depth_buffer_larger_than_render_target`.
That is 36 items, 8 of tier 1 (the code followed the other implementation's own choice and is rewritten from this
section) and 28 of tier 2 (a fact about Windows that is restated here with a source of its own; the code stays). The
item list below maps each to its rules.

Sources. Microsoft's pages on learn.microsoft.com, each cited by its title with the sentence quoted. Microsoft's
header values (`d3d9types.h`, `d3d9.h`; through the `windows` crate). AMD's "Advanced DX9 Capabilities for ATI
Radeon Cards" (sha256 `18bae7ec19e9226384c9616d64edfbc3981dcfbed5496e04752b95eec2970134`, the copy sections E and L
cite). AMD's Compressonator documentation on compressonator.readthedocs.io (the pages "Command Line Options" and
"Texture Compression and Decompression", read 13 Nov 2026) for OF-10. Windows' records of resprobe 1 and 2
(`probes/ff/records/WIN-resprobe-*.txt`, oracle runs 43207152186, 43214490985 and 43218687753) for the pitches OM-1
names, and the oracle's run 4 record of our `d3d9caps` probe for
the ATI1N and ATI2N volume answer. Windows' records of oprobe from the oracle's run 10
(`probes/no/records/WIN-oprobe-x64-x86_64.txt` and `WIN-oprobe-x64-i686.txt`, "the x64 records": complete, and
identical but for header lines and the offsets of three crash lines; the two Arm64 records are cut at the time limit
and agree with them line for line as far as they go), judged against every rule of this section on 12 Nov 2026: a
rule they settle cites the step and one line, which stands for both x64 records. (Added 13 Nov 2026.) Windows runs
12 and 13 add Arm64 records that are complete in the header's sense (the last line is the done line),
`WIN-oprobe-r12-arm64-<arch>.txt` (the probe built at be80f671, as in run 10) and `WIN-oprobe-r13-arm64-<arch>.txt`
(built at 52810c95), beside run 13's x64 records `WIN-oprobe-r13-x64-<arch>.txt`, which equal run 10's line for line
but for the header and the lines of steps C5, XC5 and L8 that 52810c95 added. Every line of run 13's Arm64 records
is a line of the x64 record of the same architecture, or the start of one where a case was cut: 16 cases in each
Arm64 record ran past the probe's 40 seconds (`... hung (killed after 40 s)`) and the probe went on with the next
case (`# oprobe restarted at case <n>`), so a case cut on Arm64 answers nothing there; the three crash lines are
those of the x64 records at other offsets. No answer differs between the runners. Run 12's Arm64 records (15 and 13
cases cut, x86_64 and i686) agree the same way, except step P2's lines after a restart, where the new process had
not set the earlier planes (`P2 index=7 set(8,0,0,100)=00000000 then get: 0=00000000,0,0 ...`, arm64 i686): a probe
effect, not an answer. So a rule's x64 line stands for the Arm64 records as well where they have it. Windows runs 17
and 20 add complete records from both runners, judged on 13 Nov 2026: `WIN-oprobe-r17a-x64-<arch>.txt` and
`WIN-oprobe-r17b-arm64-<arch>.txt` (the probes at 367bc269, oracle runs 43342723845 and 43344687698), and
`WIN-oprobe-r20a-x64-<arch>.txt` and `WIN-oprobe-r20b-arm64-<arch>.txt` (the probes at 41503f4f, oracle runs
43375252387 and 43375334183). With handles and pointers masked, the four records of each run are the same line for
line but for the header, the timing lines and the offsets of the three crash lines after which the probe restarts
(cases 74, 245 and 246 in run 20); every line of run 17's records is a line of run 20's or its start, but for those
lines and run 17's one managed `L9` line, whose case run 20's probe changed. A rule cites a run's two record names,
which stand for its four records. Windows run 24 (`WIN-oprobe-r24a-x64-<arch>.txt` and
`WIN-oprobe-r24b-arm64-<arch>.txt`, the probes at 75024222, oracle runs 43404362119 and 43407477332; judged on 13
Nov 2026) repeats run 20 line for line, masked, and adds the 14 `S4 many-rects` and `XS4 many-rects` lines; its
restarts fall at cases 74, 252 and 253 because of them. Nothing else: where none of these answers, the rule is
NEEDS-SOURCE, states the answer the current build gives as "retained", and names the step of WP-45 to WP-49
([windows-probes-no.md](windows-probes-no.md)) that settles it with `probes/no/oprobe.c`.

Who answers. oprobe creates a HAL device with software vertex processing; on the oracle's runners, which have no GPU,
that device is Microsoft's software driver WARP (section L, "Who answers"). The Direct3D 9 runtime alone decides: the
argument checks of `CheckDeviceFormat` and `CheckDeviceFormatConversion`; the pool, usage and size checks of the
`Create*` methods; everything about memory in the managed, system-memory and scratch pools (pitch, level layout, lock,
unlock, dirty regions, `GetDC` on such a surface, application memory on Direct3D 9Ex); priorities; the pool checks of
`UpdateTexture`; the surface-kind checks of `StretchRect`, which the runtime makes from the driver's
`D3DDEVCAPS2_CAN_STRETCHRECT_FROM_TEXTURES` bit (the probe prints it); and user clip planes on a software vertex
processing device. For these a WIN+WARP record settles the rule, even against the retained answer (decided 12 Nov 2026,
as for section L). The driver decides: which formats `CheckDeviceFormat` offers and what a shader reads from them;
default-pool memory; what `Clear` and `StretchRect` write. There a WARP record settles a rule only where it agrees
with the retained answer; otherwise the rule keeps the retained answer, states WARP's, and waits for a GPU record.
Each NEEDS-SOURCE rule says which label is enough.

Three switches appear in the rules. They are ours, and Windows has none of them: `VMMATE_D3D9_CAPS` (ATI1N and ATI2N
offered, section L), `VMMATE_D3D9_MSAA` (multisampling and the depth-texture formats, section E) and
`VMMATE_D3D9_COMPAT` (the answers OF-6, OF-7 and OM-6 name). "Without the switch" is the default.

### O.0 The items and their rules

| # | Tier | File | Item | Rules |
|---|---|---|---|---|
| 1 | 2 | vmmate-d3d `d3d9/com.rs` | `app_memory` | OM-6, OM-6a, OM-6b |
| 2 | 2 | `d3d9/com.rs` | `check_device_format` | OF-1, OF-1a |
| 3 | 2 | `d3d9/com.rs` | `stretch_rect` | OS-2, OS-3 |
| 4 | 2 | `d3d9/com.rs` | `set_priority` | OP-1, OP-1b |
| 5 | 2 | `d3d9/com.rs` | `do_unlock` | OL-4 |
| 6 | 2 | `d3d9/com.rs` | `pool_of` | OP-1a, OP-1b |
| 7 | 2 | `d3d9/com.rs` | `dirty_rect_ok` | OL-5, OL-5a |
| 8 | 2 | `d3d9/compat_tests.rs` | `system_memory_on_app_memory_follows_the_switch` | OM-6, OM-6a (test OM-T6) |
| 9 | 2 | `d3d9/core.rs` | `chain_of` | OM-4 |
| 10 | 1 | `d3d9/core.rs` | `release_cpu` | OM-5 |
| 11 | 2 | `d3d9/core.rs` | `depth_written` | OD-3 |
| 12 | 2 | `d3d9/core.rs` | `clear` | OD-2, OD-2a |
| 13 | 2 | vmmate-d3d9 `cpustore.rs` | module doc | OM-2 |
| 14 | 2 | `cpustore.rs` | `faces_are_aligned` | OM-3 |
| 15 | 2 | `format.rs` | `one_filled` | OF-9 |
| 16 | 2 | `format.rs` | `pitch` | OM-1, OM-1a |
| 17 | 1 | `format.rs` | `view_swizzle` | OF-10 (with section L's AT-2) |
| 18 | 1 | `format.rs` | `info_ext` | OF-3, OF-5, OF-7, OF-8 |
| 19 | 1 | `format.rs` | `replicates` | OF-11 |
| 20 | 1 | `resource.rs` | module doc | OC-1 to OC-9 and OL-1 as a whole; lock regions stay section L's LK-1 to LK-4 |
| 21 | 1 | `resource.rs` | `check_device_format_ext` | OF-2 to OF-8, OF-12 |
| 22 | 1 | `resource.rs` | `check_create_ext` | OC-1 to OC-6 |
| 23 | 2 | `resource.rs` | `check_format_conversion` | OS-5 |
| 24 | 2 | `resource.rs` | `clip_plane_slot` | OP-2 |
| 25 | 2 | `resource.rs` | `check_stretch` | OS-1 |
| 26 | 2 | `resource.rs` | `dc_format` | OL-2 |
| 27 | 2 | `resource.rs` | `unlock_unlocked` | OL-1 |
| 28 | 2 | `resource.rs` | test `surface_blocks_creation` | OC-4, OC-5 (ATI1N and ATI2N: section L's AT-3) |
| 29 | 2 | `resource.rs` | test `volume_blocks_creation` | OC-5a (ATI volumes: section L's AT-3a) |
| 30 | 1 | `resource.rs` | test `d3d9ex_resource_access` | OC-6, OC-6a, OC-7, OC-8 |
| 31 | 2 | `resource.rs` | test `shared_handles` | OC-9 |
| 32 | 2 | `resource.rs` | test `stretch_rules` | OS-1 (test OS-T1) |
| 33 | 2 | `resource.rs` | test `getdc_formats` | OL-2 (test OL-T2) |
| 34 | 2 | `resource.rs` | test `update_texture_pools` | OS-4 |
| 35 | 2 | `resource.rs` | test `ati_formats_with_caps` | OF-8, OC-5b (with section L's AT-2, AT-3, AT-3a) |
| 36 | 2 | vmmate-d3d9 `tests/device.rs` | test `depth_buffer_larger_than_render_target` | OD-1 |

Section L already covers lock regions (LK-1 to LK-4), the ATI1N and ATI2N pitch and their creation without the switch
(AT-1 to AT-4, AT-3a) and DirectDraw cube maps (CU-). Section E covers multisampling and RESZ (MS-1 to MS-14). Section
O refers to those rules by id and repeats none of them.

HRESULT values: `D3D_OK` 0x00000000, `D3DOK_NOAUTOGEN` 0x0876086F, `D3DERR_INVALIDCALL` 0x8876086C,
`D3DERR_NOTAVAILABLE` 0x8876086A, `E_NOTIMPL` 0x80004001 (Microsoft's headers).

### O.1 Formats and `CheckDeviceFormat`

- OF-1. Arguments. `IDirect3D9::CheckDeviceFormat` returns `D3DERR_INVALIDCALL` when `Adapter` is 1 or more (we have
  one adapter). [MS "IDirect3D9::CheckDeviceFormat (d3d9.h)": "This method returns D3DERR_INVALIDCALL when this
  value equals or exceeds the number of display adapters in the system"] It returns `D3DERR_INVALIDCALL` when
  `AdapterFormat` is `D3DFMT_UNKNOWN` (0) and the device type is `HAL`, `REF` or `SW`, whatever the usage, resource
  type and format, a FOURCC the device does not know included; no other rule of this subsection is reached.
  [WIN+WARP, Windows run 10, step F1: `F1 adapter=0 devtype=1 af=UNKNOWN usage=0 rtype=3 fmt=A8R8G8B8 hr=8876086c
  fmt=XXXX hr=8876086c`, the same for device types 2 and 3; Microsoft's page calls AdapterFormat "the format of the
  display mode into which the adapter will be placed" and does not say it] With `D3DDEVTYPE_NULLREF` (4) the adapter
  format is not looked at, `D3DFMT_UNKNOWN` included (OF-1a). (Amended 12 Nov 2026 from Windows run 10: the text
  that stood here said "whatever the device type", which the retained build answered; the record replaces it for
  `NULLREF`: `F1 adapter=0 devtype=4 af=UNKNOWN usage=0 rtype=3 fmt=A8R8G8B8 hr=00000000 fmt=XXXX hr=8876086a`.)
- OF-1a. The other arguments (amended 12 Nov 2026 from Windows run 10: the text that stood here retained that the
  device type, an adapter format other than `D3DFMT_UNKNOWN` and an out-of-range `RType` are not looked at; Windows
  looks at all three, and the record replaces the retained answers). `DeviceType`: Microsoft says
  `D3DERR_INVALIDCALL` is returned "if DeviceType is unsupported" (MS "IDirect3D9::CheckDeviceFormat (d3d9.h)"). The
  values 0 and 5, which are no member of `D3DDEVTYPE`, give `D3DERR_INVALIDCALL` for every request. So do the values
  6 and up, `D3DDEVTYPE_FORCE_DWORD` (0x7FFFFFFF) among them: a value that is no device type is unsupported. [MS
  "IDirect3D9::CheckDeviceFormat (d3d9.h)": "D3DERR_INVALIDCALL is returned if Adapter equals or exceeds the number
  of display adapters in the system, or if DeviceType is unsupported"; MS "D3DDEVTYPE enumeration (D3D9Types.h)"
  defines 1 to 4 and says of `D3DDEVTYPE_FORCE_DWORD` "This value is not used"; WIN+WARP for the two non-members the
  record holds, Windows runs 10 and 13, step F1: `F1 adapter=0 devtype=5 af=X8R8G8B8 usage=0 rtype=3 fmt=A8R8G8B8
  hr=8876086c fmt=XXXX hr=8876086c`, the same with every adapter format and for 0. Windows run 20
  (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and WIN-oprobe-r20b-arm64-<arch>.txt, two oracle
  runs), step F1, records them: `F1 adapter=0 devtype=6 af=X8R8G8B8 usage=0 rtype=3 fmt=A8R8G8B8 hr=8876086c
  fmt=XXXX hr=8876086c`, the same for 7, 2147483647 (0x7FFFFFFF) and 2147483648 (0x80000000) and with adapter format
  `UNKNOWN` (amended 13 Nov 2026 from Windows run 20: the text that stood here said that the values 6 and up are not
  recorded)] Order. Where two checks give the same value the order is not visible. The record holds these orders: an
  `Adapter` of 1 or more, a device type that is no member, and `D3DFMT_UNKNOWN` on `HAL`, `REF` and `SW` are
  `D3DERR_INVALIDCALL` whatever else the call holds; `D3DFMT_UNKNOWN` comes before `SW`'s `D3DERR_NOTAVAILABLE`;
  `NULLREF` skips the adapter-format check but not the adapter check. [WIN+WARP, step F1: `F1 adapter=0 devtype=3
  af=UNKNOWN usage=0 rtype=3 fmt=A8R8G8B8 hr=8876086c fmt=XXXX hr=8876086c` and `F1 adapter=1 devtype=4 af=X8R8G8B8
  usage=0 rtype=3 fmt=A8R8G8B8 hr=8876086c fmt=XXXX hr=8876086c`] The pairs whose values differ and that the record
  does not hold are not specified: `SW`, and an adapter format that `HAL` and `REF` answer with
  `D3DERR_NOTAVAILABLE`, each together with an `RType` outside 1 to 5 or with a request of OF-2b; and `NULLREF` with
  an `RType` outside 1 to 5. [NEEDS-SOURCE. retained: none, because the kept build checks neither the device type,
  nor an adapter format other than `D3DFMT_UNKNOWN`, nor the resource type. Windows run 17
  (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two oracle
  runs), step F1, adds one datum: an adapter format that is no format (200) is `D3DERR_NOTAVAILABLE` on `HAL` and
  `REF`, the value `SW` gives anyway (`F1 adapter=0 devtype=3 af=200 usage=0 rtype=3 fmt=A8R8G8B8 hr=8876086a
  fmt=XXXX hr=8876086a`), so that order is not visible; `NULLREF` does not look at it (`F1 adapter=0 devtype=4
  af=200 usage=0 rtype=3 fmt=A8R8G8B8 hr=00000000 fmt=XXXX hr=8876086a`). A later run of WP-45 step 1 with those
  pairs decides the rest; WIN+WARP is enough] (Amended 13 Nov 2026, LIC-O-8: the text that stood here named 0 and 5
  only and said nothing of the order.) `REF` (2) answers as `HAL` (1) does: recorded for a texture in `A8R8G8B8` and
  for an unknown FOURCC with the six adapter formats, taken for every request. `SW` (3) gives `D3DERR_NOTAVAILABLE`
  for both recorded formats with every adapter format but `D3DFMT_UNKNOWN` (OF-1), and is taken to give it for every
  request. `NULLREF` (4) does not look at the adapter format: the recorded requests, a texture with usage 0, give
  `D3D_OK` for `A8R8G8B8` and `D3DERR_NOTAVAILABLE` for an unknown FOURCC with all six adapter formats; what else a
  `NULLREF` device offers is not recorded and not specified. [WIN+WARP, Windows run 10, step F1: `F1 adapter=0
  devtype=0 af=X8R8G8B8 usage=0 rtype=3 fmt=A8R8G8B8 hr=8876086c fmt=XXXX hr=8876086c` (the same for 5), `F1
  adapter=0 devtype=3 af=X8R8G8B8 usage=0 rtype=3 fmt=A8R8G8B8 hr=8876086a fmt=XXXX hr=8876086a`, `F1 adapter=0
  devtype=4 af=DXT1 usage=0 rtype=3 fmt=A8R8G8B8 hr=00000000 fmt=XXXX hr=8876086a`; the six lines of device type 2
  equal those of device type 1] `AdapterFormat` on `HAL` and `REF`: the four display formats, `X8R8G8B8`, `R5G6B5`,
  `X1R5G5B5` and `A2R10G10B10`, answer alike, by OF-2 to OF-12; every other value gives `D3DERR_NOTAVAILABLE`,
  recorded for `A8R8G8B8`, `A1R5G5B5`, `DXT1`, `D24S8` and 200 with a texture in `A8R8G8B8` and with an unknown
  FOURCC, and taken for every request. (Amended 13 Nov 2026 from Windows run 17: the text that stood here retained
  that an adapter format the record did not hold is answered as `X8R8G8B8`; the record replaces it for `A1R5G5B5`
  and 200, and Microsoft's display-format table for every value it does not list as a display format, such as
  `X4R4G4B4`, which no record holds.) [MS "D3DFORMAT (D3D9Types.h)", BackBuffer or Display Formats: "These formats
  are the only valid formats for a back buffer or a display.", whose Display column says "yes" for `X8R8G8B8`,
  `X1R5G5B5` and `R5G6B5`, "yes (full-screen mode only)" for `A2R10G10B10`, and nothing for `A8R8G8B8` and
  `A1R5G5B5`, and listing no other format; WIN+WARP, Windows run 10, step F1: `F1 adapter=0 devtype=1 af=DXT1
  usage=0 rtype=3 fmt=A8R8G8B8 hr=8876086a fmt=XXXX hr=8876086a`, the same line for `af=D24S8` and `af=A8R8G8B8`,
  against `F1 adapter=0 devtype=1 af=R5G6B5 usage=0 rtype=3 fmt=A8R8G8B8 hr=00000000 fmt=XXXX hr=8876086a`; and
  Windows run 17, step F1: `F1 adapter=0 devtype=1 af=A2R10G10B10 usage=0 rtype=3 fmt=A8R8G8B8 hr=00000000 fmt=XXXX
  hr=8876086a`, the same for `af=X1R5G5B5`, against `F1 adapter=0 devtype=1 af=A1R5G5B5 usage=0 rtype=3 fmt=A8R8G8B8
  hr=8876086a fmt=XXXX hr=8876086a` and the same for `af=200`, and the same four lines on device type 2] `RType`: 1
  (`SURFACE`), 2 (`VOLUME`), 3 (`TEXTURE`), 4 (`VOLUMETEXTURE`) and 5 (`CUBETEXTURE`) are answered by OF-2 to OF-12;
  any other value gives `D3DERR_INVALIDCALL`: recorded for 0, 6, 7 and 8 with `A8R8G8B8`, taken for every other
  value and for every format. [WIN+WARP, step F1: `F1 adapter=0 devtype=1 af=X8R8G8B8 usage=0 rtype=0 fmt=A8R8G8B8
  hr=8876086c`, the same for 6, 7 and 8]
- OF-2. The answers. After OF-1 and OF-1a the answer is `D3D_OK`, `D3DOK_NOAUTOGEN` or `D3DERR_NOTAVAILABLE`, or
  `D3DERR_INVALIDCALL` for the requests of OF-2b (amended 12 Nov 2026 from Windows run 10: the text that stood here
  knew no `D3DERR_INVALIDCALL` after OF-1). [MS, same page: "D3DERR_NOTAVAILABLE is returned if the format is not
  acceptable to the device for this usage"; "this method can return D3DOK_NOAUTOGEN (a valid success code) if the
  only thing that fails is the mipmap generation"] The checks, in order: (0) OF-2b; (1) `RESZ` is answered by OF-5
  and `NULL` by OF-4, and nothing below applies to them; (2) a format the device does not offer (OF-3, OF-5, OF-7,
  OF-8) gives `D3DERR_NOTAVAILABLE`; (3) every usage bit that table O-1 names must be available for the format and
  the resource type, else `D3DERR_NOTAVAILABLE`; (4) OF-12; (5) with `D3DUSAGE_AUTOGENMIPMAP` (0x400), table O-1's
  last column decides between `D3D_OK`, `D3DOK_NOAUTOGEN` and `D3DERR_NOTAVAILABLE`. A request that fails (2) to (4)
  is `D3DERR_NOTAVAILABLE` even with `D3DUSAGE_AUTOGENMIPMAP`, because `D3DOK_NOAUTOGEN` is for the case where "the
  only thing that fails is the mipmap generation". [MS for that; the order of (2) to (4) is not visible to a caller,
  each of those failures being the same value; that (0) comes first is OF-2b's record]
- OF-2a. Usage bits no rule names: `D3DUSAGE_DYNAMIC` (0x200) outside the autogeneration column, `D3DUSAGE_DMAP`
  (0x4000), `D3DUSAGE_SOFTWAREPROCESSING` (0x10), `D3DUSAGE_QUERY_LEGACYBUMPMAP` (0x8000), `D3DUSAGE_QUERY_FILTER`
  (0x20000), `D3DUSAGE_QUERY_POSTPIXELSHADER_BLENDING` (0x80000), `D3DUSAGE_QUERY_WRAPANDMIP` (0x200000) and every
  bit Microsoft's headers do not define. On `TEXTURE`, `CUBETEXTURE`, `VOLUMETEXTURE` and `VOLUME` they do not
  change the answer: the device filters, blends, wraps and mipmaps every format it offers. Exceptions:
  `D3DUSAGE_DMAP` is OF-2b (5b)'s `D3DERR_INVALIDCALL` on every type but `TEXTURE`; 0x04000000 and every other bit
  Microsoft's headers do not define are OF-2b (5a)'s on every type (amended 13 Nov 2026 from Windows run 20); on
  `SURFACE` every named bit of this rule asked without `D3DUSAGE_RENDERTARGET` is OF-2b (3)'s or (3a)'s. (Amended 13
  Nov 2026 from Windows run 17: the text that stood here retained that `DMAP`, the bits without a name and the bits
  not in run 10's record change nothing on any type; the record replaces that for `DMAP`, for 0x04000000 and for
  `SURFACE`.) [WIN+WARP, Windows run 17 (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and
  WIN-oprobe-r17b-arm64-<arch>.txt, two oracle runs), step F2, whose 18 columns add `DMAP`, `SOFTWAREPROCESSING`,
  `QUERY_LEGACYBUMPMAP`, `QUERY_WRAPANDMIP`, 0x04000000 and `RENDERTARGET` + 0x04000000 to run 10's twelve: on the
  272 lines of the four types other than `SURFACE` the `DYNAMIC`, `QUERY_FILTER`, `QUERY_POSTPIXELSHADER_BLENDING`,
  `SOFTWAREPROCESSING` and `QUERY_WRAPANDMIP` columns equal usage 0, for example `F2 fmt=A8R8G8B8 rtype=3
  hr=00000000,00000000,8876086c,00000000,00000000,00000000,00000000,00000000,00000000,00000000,8876086c,00000000,...`,
  whose six further values are `00000000,00000000,8876086a,00000000,8876086c,8876086c`; for `DMAP`, the thirteenth
  value is `8876086c` on every line of the four types other than `TEXTURE`, the values that are no format included
  (`F2 fmt=200 rtype=2 hr=8876086a,8876086c,8876086c,8876086c,...`, thirteenth value `8876086c`), and the device's
  answer on `TEXTURE` (`F2 fmt=200 rtype=3 hr=8876086a,...`, thirteenth value `8876086a`). WARP agrees with the
  retained answer where this rule keeps it] `D3DUSAGE_QUERY_LEGACYBUMPMAP` (0x8000) on the four types other than
  `SURFACE` does not change the answer. [NEEDS-SOURCE. retained. WARP answers `D3D_OK` only for `V8U8`, `Q8W8V8U8`,
  `V16U16` and `Q16W16V16U16` and `D3DERR_NOTAVAILABLE` for the 29 other formats it offers (the fifteenth value,
  `8876086a` in the `A8R8G8B8` line above, against `F2 fmt=V8U8 rtype=3 ...,00000000,00000000,8876086c,8876086c`); a
  per-format answer is the driver's, so a GPU record decides] A bit Microsoft's headers do not define gives
  `D3DERR_INVALIDCALL` on every resource type for every format, as 0x04000000 does (OF-2b (5a)). (Amended 13 Nov
  2026 from Windows run 20: the text that stood here retained that such a bit, other than 0x04000000, does not
  change the answer.) [WIN+WARP, Windows run 20 (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and
  WIN-oprobe-r20b-arm64-<arch>.txt, two oracle runs), step F2, whose seven `more` columns end with 0x4, 0x400000 and
  0x80000000, each asked alone: the three values are `8876086c` on all 370 lines, the values that are no format
  included, for example `F2 fmt=A8R8G8B8 rtype=3 hr=00000000,00000000,8876086c,...
  more=00000000,00000000,00000000,00000000,8876086c,8876086c,8876086c`. Recorded for those three and 0x04000000;
  every other bit without a definition is taken with them] [OWN: these are device capabilities, which Microsoft
  leaves to the driver (MS "D3DUSAGE_QUERY": "Use CheckDeviceFormat to query hardware support for these usages").
  Microsoft's page expects `D3DUSAGE_QUERY_POSTPIXELSHADER_BLENDING` "to fail for all floating-point render targets"
  on the hardware of its time; our device blends them]
- OF-2b. Requests the runtime refuses (added 12 Nov 2026 from Windows run 10; case (5) added the same day from the
  same record). These requests give `D3DERR_INVALIDCALL` whether or not the device offers the format, and in (1) to
  (3) also for a value that is no format, so they are answered before the device's formats are looked at and before
  OF-4 and OF-5: (1) `D3DUSAGE_DEPTHSTENCIL` together with `D3DUSAGE_AUTOGENMIPMAP`, on every resource type; (2) on
  `VOLUMETEXTURE`: `D3DUSAGE_RENDERTARGET`, `D3DUSAGE_DEPTHSTENCIL` and `D3DUSAGE_AUTOGENMIPMAP`, the last also with
  `D3DUSAGE_DYNAMIC`; (2a) on `VOLUME`: the requests of (2), and `D3DUSAGE_QUERY_VERTEXTEXTURE` asked without
  `D3DUSAGE_RENDERTARGET`; (3) on `SURFACE`: `D3DUSAGE_AUTOGENMIPMAP`, `D3DUSAGE_DYNAMIC`,
  `D3DUSAGE_QUERY_SRGBREAD`, `D3DUSAGE_QUERY_SRGBWRITE`, `D3DUSAGE_QUERY_VERTEXTEXTURE`, `D3DUSAGE_QUERY_FILTER` and
  `D3DUSAGE_QUERY_POSTPIXELSHADER_BLENDING`, each asked without `D3DUSAGE_RENDERTARGET`; (3a) on `SURFACE`, likewise
  without `D3DUSAGE_RENDERTARGET`: `D3DUSAGE_DMAP`, `D3DUSAGE_SOFTWAREPROCESSING`, `D3DUSAGE_QUERY_LEGACYBUMPMAP`
  and `D3DUSAGE_QUERY_WRAPANDMIP`; (4) `D3DUSAGE_DEPTHSTENCIL`, on every resource type, with one of the 48 members
  of `D3DFORMAT` that step F2 asks and that are neither depth nor stencil formats: the 38 formats of table O-1's
  rows a to i and l (`YUY2`, `UYVY`), and the ten of OC-4a's twelve that are not depth or stencil formats (`L6V5U5`,
  `A2W10V10U10`, `CxV8U8`, `G8R8_G8B8`, `R8G8_B8G8`, `MULTI2_ARGB8`, `A1`, `X8L8V8U8`, `V16U16`, `Q16W16V16U16`),
  also where the device does not offer them (amended 13 Nov 2026, LIC-O-5: the text that stood here said "a member
  of `D3DFORMAT` that is neither a depth nor a stencil format", with a list of classes that left out `A1` and
  `MULTI2_ARGB8` and literally took in members the record does not hold) [WIN+WARP, Windows runs 10 and 13, step F2:
  the third value is `8876086c` on all four resource types for each of the 48, for example `F2 fmt=A1 rtype=3
  hr=8876086a,8876086a,8876086c,8876086a,8876086a,8876086a,8876086a,8876086a,8876086a,8876086a,8876086c,8876086a`,
  against `F2 fmt=D32_LOCKABLE rtype=3
  hr=8876086a,8876086a,8876086a,8876086a,8876086a,8876086a,8876086a,8876086a,8876086a,8876086a,8876086c,8876086a`
  and `F2 fmt=200 rtype=3
  hr=8876086a,8876086a,8876086a,8876086a,8876086a,8876086a,8876086a,8876086a,8876086a,8876086a,8876086c,8876086a`];
  (5) `D3DUSAGE_AUTOGENMIPMAP`, alone or with `D3DUSAGE_DYNAMIC`, with `D3DFMT_MULTI2_ARGB8` on `TEXTURE` and
  `CUBETEXTURE`; (5a) the bit 0x04000000, on every resource type, alone and with `D3DUSAGE_RENDERTARGET`, and every
  other bit Microsoft's headers do not define (OF-2a; recorded alone for 0x4, 0x400000 and 0x80000000; amended 13
  Nov 2026 from Windows run 20); (5b) `D3DUSAGE_DMAP` on `SURFACE`, `VOLUME`, `VOLUMETEXTURE` and `CUBETEXTURE`
  ("The resource will be a displacement map", MS "D3DUSAGE (D3d9types.h)"; the record accepts it on `TEXTURE` only);
  (5c) `D3DFMT_BINARYBUFFER` with every usage on every resource type but `SURFACE`, and on `SURFACE` with every
  usage but 0 (amended 13 Nov 2026 from Windows run 20: the text that stood here named `TEXTURE` with usage 0 only);
  (5d) `D3DFMT_UNKNOWN` with every usage on every resource type, usage 0 included (added 13 Nov 2026 from Windows
  run 20). (Added 13 Nov 2026 from Windows run 17.) [WIN+WARP, Windows run 17
  (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two oracle
  runs), step F2: the 68 `rtype=2` lines equal the `rtype=4` lines but in the eighth value, `8876086c` on all 68
  (for `A8R8G8B8`, `F2 fmt=A8R8G8B8 rtype=2
  hr=00000000,8876086c,8876086c,8876086c,00000000,00000000,00000000,8876086c,...` against `F2 fmt=A8R8G8B8 rtype=4
  hr=00000000,8876086c,8876086c,8876086c,00000000,00000000,00000000,00000000,...`, and `F2 fmt=200 rtype=2
  hr=8876086a,8876086c,8876086c,8876086c,8876086a,8876086a,8876086a,8876086c,...`); on `SURFACE` the values 4 to 18
  are `8876086c` on all 68 lines (`F2 fmt=XXXX rtype=1
  hr=8876086a,8876086a,8876086a,8876086c,8876086c,8876086c,...`); the seventeenth and eighteenth values are
  `8876086c` on all 340 lines; the thirteenth is `8876086c` on every line but those of `rtype=3`; step C3: `C3
  fmt=BINARYBUFFER check-surface=8876086a check-texture=8876086c`. Each refusal of (2a), (3a), (5a) and (5b) holds
  for the values that are no format, so the runtime makes it. (5c) is one line, and there a value that is no format
  gets `D3DERR_NOTAVAILABLE` (`C3 fmt=200 check-surface=8876086a check-texture=8876086a`), so the refusal is tied to
  `BINARYBUFFER`; it is taken as the runtime's from its value, `D3DERR_INVALIDCALL`, which OF-2 gives after OF-1
  only for OF-2b's requests] [For (5c) beyond usage 0 and for (5d), WIN+WARP, Windows run 20
  (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and WIN-oprobe-r20b-arm64-<arch>.txt, two oracle
  runs), step F2's case for the six values the table leaves out: `F2 fmt=BINARYBUFFER rtype=1
  hr=8876086a,8876086c,8876086c,...`, the first of its 25 values `D3DERR_NOTAVAILABLE` and the other 24 `8876086c`,
  and all 25 `8876086c` on the four other types; `F2 fmt=UNKNOWN rtype=3 hr=8876086c,8876086c,...`, all 25 values
  `8876086c` on all five types. A value that is no format gets `D3DERR_NOTAVAILABLE` there (`F2 fmt=200 rtype=3
  hr=8876086a,...`), so both refusals are tied to the value and are taken as the runtime's, as (5c) is above] With
  usage 0 on `SURFACE`, `BINARYBUFFER` gets `D3DERR_NOTAVAILABLE` (OF-3). (Amended 13 Nov 2026 from Windows run 20:
  the text that stood here retained `D3DERR_NOTAVAILABLE` for `BINARYBUFFER` on the other types and with other
  usages.) A depth or stencil member of `D3DFORMAT`, a FOURCC that is no member and a value that is no format are
  not refused by (4): they get the device's answer. [WIN+WARP, Windows run 10, step F2, whose twelve usage columns
  are 0, `RENDERTARGET`, `DEPTHSTENCIL`, `AUTOGENMIPMAP`, `DYNAMIC`, `QUERY_SRGBREAD`, `QUERY_SRGBWRITE`,
  `QUERY_VERTEXTEXTURE`, `QUERY_FILTER`, `QUERY_POSTPIXELSHADER_BLENDING`, `DEPTHSTENCIL` + `AUTOGENMIPMAP` and
  `AUTOGENMIPMAP` + `DYNAMIC`. Column 11 is `8876086c` on all 272 lines; on the 68 lines of `rtype=4` columns 2, 3,
  4 and 12 are; on the 68 lines of `rtype=1` columns 4 to 12 are: `F2 fmt=XXXX rtype=1
  hr=8876086a,8876086a,8876086a,8876086c,8876086c,8876086c,8876086c,8876086c,8876086c,8876086c,8876086c,8876086c`,
  `F2 fmt=XXXX rtype=4
  hr=8876086a,8876086c,8876086c,8876086c,8876086a,8876086a,8876086a,8876086a,8876086a,8876086a,8876086c,8876086c`;
  for (4), `F2 fmt=A8R8G8B8 rtype=3 hr=00000000,00000000,8876086c,...` and the same third column for all 48 members
  that are neither depth nor stencil formats; for (5), `F2 fmt=MULTI2_ARGB8 rtype=3
  hr=8876086a,8876086a,8876086c,8876086c,8876086a,8876086a,8876086a,8876086a,8876086a,8876086a,8876086c,8876086c`
  and the same for `rtype=5`: WARP does not offer the format (the first column), and it is the only one of the 68
  values whose fourth and twelfth columns are refused this way on these two types. The retained build answered
  `D3DERR_NOTAVAILABLE` in these cases, or `D3DOK_NOAUTOGEN` for (1) on a depth format; the record replaces it] With
  `D3DUSAGE_RENDERTARGET` added, the three bits of (3) the record pairs with it are not refused this way: `NULL` on
  `SURFACE` with `RENDERTARGET` and `DYNAMIC`, `QUERY_SRGBWRITE` or `QUERY_POSTPIXELSHADER_BLENDING` gives
  `D3DERR_NOTAVAILABLE` on a device that does not offer `NULL` (OF-4's lines). Which further combinations are
  refused is not recorded and not specified. `RENDERTARGET` together with `AUTOGENMIPMAP`, `QUERY_SRGBREAD` or
  `QUERY_FILTER` on `SURFACE` is answered as on `TEXTURE` (table O-1's notes; amended 13 Nov 2026, LIC-O-6). (3b)
  `RENDERTARGET` together with `QUERY_VERTEXTEXTURE` on `SURFACE` gives `D3DERR_INVALIDCALL` for every format, the
  values that are no format included. (Amended 13 Nov 2026 from Windows run 20: the text that stood here retained
  the `TEXTURE` answer for all four pairs.) [WIN+WARP, Windows run 20
  (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and WIN-oprobe-r20b-arm64-<arch>.txt, two oracle
  runs), step F2, whose seven `more` columns start with `RENDERTARGET` + `AUTOGENMIPMAP`, + `QUERY_SRGBREAD`, +
  `QUERY_VERTEXTEXTURE` and + `QUERY_FILTER`: on all 74 `rtype=1` lines (the 68 of the table and the six of the case
  of its own) the first, second and fourth values equal those of the same format's `rtype=3` line, and the third is
  `8876086c` on all 74, for example `F2 fmt=A8R8G8B8 rtype=1 hr=00000000,00000000,8876086c,...
  more=00000000,00000000,8876086c,00000000,...` against `F2 fmt=A8R8G8B8 rtype=3 hr=00000000,...
  more=00000000,00000000,00000000,00000000,...`. For the three pairs answered as on `TEXTURE`, WARP agrees with the
  retained answer, which is the `TEXTURE` answer; its values are table O-1's] `VOLUME` (2) answers as
  `VOLUMETEXTURE` but for the difference (2a) names. (Amended 13 Nov 2026 from Windows run 17: it was taken with
  `VOLUMETEXTURE`, recorded with usage 0 only.) [WIN+WARP, Windows run 17, step F2, the `rtype=2` lines quoted
  above, all 68 values] (4a) The buffer formats `D3DFMT_VERTEXDATA`, `D3DFMT_INDEX16` and `D3DFMT_INDEX32`, and
  `D3DFMT_A2B10G10R10_XR_BIAS`, with `D3DUSAGE_DEPTHSTENCIL` (added 13 Nov 2026, LIC-O-5). They are members of
  `D3DFORMAT` and neither depth nor stencil formats (MS "D3DFORMAT (D3D9Types.h)", Buffer Formats: "Depth, stencil,
  vertex, and index buffers each have unique formats"; `D3DFMT_VERTEXDATA`: "Describes a vertex buffer surface"),
  and (4) does not refuse them: on `TEXTURE`, `CUBETEXTURE` and `SURFACE` the answer is `D3DERR_NOTAVAILABLE`; on
  `VOLUMETEXTURE` it is (2)'s `D3DERR_INVALIDCALL`, and with `D3DUSAGE_AUTOGENMIPMAP` (1)'s. With every usage and on
  every type each of the four gets the answer of a value that is no format. `D3DFMT_UNKNOWN` is (5d)'s and
  `D3DFMT_BINARYBUFFER` (5c)'s. (Amended 13 Nov 2026 from Windows run 20: the text that stood here was NEEDS-SOURCE,
  retained `D3DERR_NOTAVAILABLE`, and named `UNKNOWN` and `BINARYBUFFER` with the four.) [WIN+WARP, Windows run 20
  (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and WIN-oprobe-r20b-arm64-<arch>.txt, two oracle
  runs), step F2's case for the six values: `F2 fmt=VERTEXDATA rtype=3 hr=8876086a,8876086a,8876086a,...`, whose 25
  values equal those of the `F2 fmt=200` line on each of the five types, the same for `INDEX16`, `INDEX32` and
  `A2B10G10R10_XR_BIAS`; the third value is `8876086a` on the types 1, 3 and 5 and `8876086c` on 4 and 2. WARP
  agrees with the retained `D3DERR_NOTAVAILABLE`]
- OF-3. The formats our device offers are table O-1's. Which formats a device offers is the driver's choice (MS
  "D3DFORMAT": "IHV-supplied formats will be supported by the individual IHVs on a card-by-card basis";
  `CheckDeviceFormat` asks whether a format is "acceptable to the device"). The set is our own, from what the
  executor can store, sample and render. [OWN] A value that is in no row (unknown FOURCCs, 0, and the `D3DFORMAT`
  members that table O-1 does not list, such as `D3DFMT_L6V5U5`, `D3DFMT_A2W10V10U10`, `D3DFMT_CxV8U8`,
  `D3DFMT_G8R8_G8B8`, `D3DFMT_R8G8_B8G8`, `D3DFMT_MULTI2_ARGB8`, `D3DFMT_A1`, `D3DFMT_D32_LOCKABLE`,
  `D3DFMT_S8_LOCKABLE`) gives `D3DERR_NOTAVAILABLE` for every usage and type that OF-2b does not refuse first; for
  `D3DFMT_MULTI2_ARGB8` OF-2b (5) refuses `AUTOGENMIPMAP` on `TEXTURE` and `CUBETEXTURE` as well.

Table O-1 (usage columns: "yes" means the bit is available, "-" that asking for it gives `D3DERR_NOTAVAILABLE`, or
`D3DERR_INVALIDCALL` where OF-2b refuses the request first (amended 12 Nov 2026 from Windows run 10); "types" are
the resource types on which the format is offered with no usage bit):

| Class | Formats | Types with usage 0 | `RENDERTARGET` (0x1) | `DEPTHSTENCIL` (0x2) | `QUERY_SRGBREAD` (0x10000), `QUERY_SRGBWRITE` (0x40000) | `AUTOGENMIPMAP` (0x400) |
|---|---|---|---|---|---|---|
| a. 8-bit colour, renderable | `A8R8G8B8`, `X8R8G8B8`, `A8B8G8R8` | all five | yes, not on volumes | - | yes | `D3D_OK` |
| b. wide colour, renderable | `A2B10G10R10`, `G16R16`, `A16B16G16R16`, `R16F`, `G16R16F`, `A16B16G16R16F` | all five | yes, not on volumes | - | - | `D3D_OK` |
| c. 32-bit float, renderable | `R32F`, `G32R32F`, `A32B32G32R32F` | all five | yes, not on volumes | - | - | `D3DOK_NOAUTOGEN` |
| d. display formats stored converted | `R5G6B5`, `X1R5G5B5`, `A1R5G5B5` | all five | yes, not on volumes | - | yes | `D3DOK_NOAUTOGEN` |
| e. `A2R10G10B10` | `A2R10G10B10` | all five | yes, not on volumes | - | - | `D3DOK_NOAUTOGEN` |
| f. sampled only, 8-bit unsigned | `X8B8G8R8`, `R8G8B8`, `A4R4G4B4`, `X4R4G4B4`, `R3G3B2`, `A8R3G3B2`, `A8`, `L8`, `A8L8`, `A4L4`, `P8`, `A8P8` | all five | - | - | yes | `D3DOK_NOAUTOGEN` |
| g. sampled only, other | `L16`, `V8U8` | all five | - | - | - | `D3DOK_NOAUTOGEN` |
| h. `Q8W8V8U8` | `Q8W8V8U8` | all five | - | - | - | `D3D_OK` |
| i. DXTn | `DXT1` to `DXT5` | all five | - | - | yes | `D3DOK_NOAUTOGEN` |
| j. depth | `D16`, `D32`, `D24X8`, `D24S8`, `D24FS8`, `D24X4S4`, `D15S1` | `SURFACE` only | - | yes on `SURFACE`, `TEXTURE` and `CUBETEXTURE` | - | `D3DERR_INVALIDCALL` with `DEPTHSTENCIL`, on `SURFACE` or on a volume type (OF-2b; amended 12 Nov 2026, run 10), else `D3DERR_NOTAVAILABLE` |
| k. lockable depth | `D16_LOCKABLE`, `D32F_LOCKABLE` | `SURFACE` only | - | yes on `SURFACE` only | - | `D3DERR_INVALIDCALL` with `DEPTHSTENCIL`, on `SURFACE` or on a volume type (OF-2b; amended 12 Nov 2026, run 10), else `D3DERR_NOTAVAILABLE` |
| l. known to the runtime only | `YUY2`, `UYVY`; `ATI1` and `ATI2` without `VMMATE_D3D9_CAPS` (AT-3) | none | - | - | - | - |

  Notes to the table. (Amended 12 Nov 2026 from Windows run 10: the notes that stood here gave `D3DERR_NOTAVAILABLE`
  for the volume cases and `D3DOK_NOAUTOGEN` for `AUTOGENMIPMAP` on a depth class; the values are OF-2b's.)
  `AUTOGENMIPMAP` on `VOLUME` or `VOLUMETEXTURE` gives `D3DERR_INVALIDCALL` for every class. [MS "D3DUSAGE":
  "Automatic generation of mipmaps is not supported for volume textures and depth stencil surfaces/textures", for
  the refusal; OF-2b for the value; for `VOLUME`, WIN+WARP, Windows run 17
  (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two oracle
  runs), step F2, `F2 fmt=A8R8G8B8 rtype=2 hr=00000000,8876086c,8876086c,8876086c,...`, the same three values on all
  68 `rtype=2` lines (amended 13 Nov 2026: `VOLUME` was taken with `VOLUMETEXTURE`)] Together with
  `D3DUSAGE_DYNAMIC` on `TEXTURE` or `CUBETEXTURE` it gives `D3DERR_NOTAVAILABLE` for every class. [OWN: our device
  generates no levels for dynamic textures. WARP answers the pair as `AUTOGENMIPMAP` alone, `F2 fmt=X8R8G8B8 rtype=3
  hr=00000000,00000000,8876086c,0876086f,00000000,00000000,00000000,00000000,00000000,00000000,8876086c,0876086f`
  (Windows run 10, step F2), so the refusal is our device's answer and not Windows'] `AUTOGENMIPMAP` together with
  `DEPTHSTENCIL` gives `D3DERR_INVALIDCALL` for every format and type, so a depth class never answers
  `D3DOK_NOAUTOGEN`. [OF-2b; Microsoft's sentence above says generation is not supported there] `RENDERTARGET` and
  `DEPTHSTENCIL` are never available on volumes and give `D3DERR_INVALIDCALL` there. [MS "D3DUSAGE", table "Usage
  and Resource Combinations": neither has a "yes" under volume texture create; OF-2b for the value] The sRGB column
  is the same for the read and the write bit, and does not ask whether the format is renderable. [OWN] On `SURFACE`
  a request with `AUTOGENMIPMAP` and without `RENDERTARGET` gives `D3DERR_INVALIDCALL` for every row (OF-2b (3));
  Microsoft's table marks the usage for textures and cube textures only. [WIN+WARP, Windows run 10, step F2: `F2
  fmt=A8R8G8B8 rtype=1
  hr=00000000,00000000,8876086c,8876086c,8876086c,8876086c,8876086c,8876086c,8876086c,8876086c,8876086c,8876086c`.
  The text that stood here retained the `TEXTURE` answer and called it a driver answer; the columns are the same for
  all 68 values of the step, those that are no format included, so the runtime answers, and the record replaces the
  retained answer] With `RENDERTARGET` as well (and without `DEPTHSTENCIL`, which OF-2b (1) refuses) the request is
  answered as on `TEXTURE`: `D3DERR_NOTAVAILABLE` for a row whose `RENDERTARGET` column is "-", otherwise the row's
  `AUTOGENMIPMAP` column (`D3D_OK` for rows a and b, `D3DOK_NOAUTOGEN` for rows c, d and e). (Amended 13 Nov 2026,
  LIC-O-6: the text that stood here said "for every row" without the condition, against OF-2b (3).) [WIN+WARP,
  Windows run 20 (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and WIN-oprobe-r20b-arm64-<arch>.txt,
  two oracle runs), step F2, where WARP agrees with the retained answer: the first `more` value, `RENDERTARGET` +
  `AUTOGENMIPMAP`, of each `rtype=1` line equals that of the same format's `rtype=3` line on all 74 lines of the
  step (the 68 of the table and the six of the case of its own), `F2 fmt=R5G6B5 rtype=1 hr=00000000,00000000,...
  more=0876086f,...` among them, so the runtime does not refuse the pair, the value is the driver's and table O-1
  stays ours. (Amended 13 Nov 2026 from Windows run 20: the text that stood here was NEEDS-SOURCE, retained, because
  runs 10, 13 and 17 do not ask the pair.)]
- OF-4. The `NULL` FOURCC (`MAKEFOURCC('N','U','L','L')`) is a render target without memory: `CheckDeviceFormat`
  with `D3DUSAGE_RENDERTARGET` and `D3DRTYPE_SURFACE` returns `D3D_OK`. [AMD, "Render Target Format: NULL": "Render
  targets created with this format will not have any memory allocated internally, but will satisfy validation
  requirements imposed by the DX9 runtime"; its detection call uses that usage and type] Other requests: `D3D_OK`
  when `Usage` has `D3DUSAGE_RENDERTARGET` and no bit other than it and `D3DUSAGE_QUERY_POSTPIXELSHADER_BLENDING`
  (0x80000), on any resource type; `D3DERR_NOTAVAILABLE` otherwise, in particular without `D3DUSAGE_RENDERTARGET`.
  [NEEDS-SOURCE: AMD's paper shows one call only. retained. A driver answer, and WARP is not expected to offer the
  format, so a GPU record decides; WP-45 step 2 records WARP's answer] Windows run 10: not answered, WARP does not
  offer the format (`F2 fmt=NULL rtype=1 hr=8876086a,8876086a,8876086a,8876086c,...`). The record does show two
  things. OF-2b's refusals come before this rule, so `RENDERTARGET` on `VOLUMETEXTURE` is `D3DERR_INVALIDCALL` for
  `NULL` too (amended 12 Nov 2026: "on any resource type" above does not hold for the volume types). And the bit
  0x04000000 turns the answer from `D3DERR_NOTAVAILABLE` into `D3DERR_INVALIDCALL` (`F2 fmt=NULL rtype=1
  usage=04000001 hr=8876086c` against `F2 fmt=NULL rtype=1 usage=00080001 hr=8876086a`). It is a refusal the runtime
  makes before it looks at the format, OF-2b (5a): Windows run 17
  (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two oracle
  runs), step F2, has `D3DERR_INVALIDCALL` for `RENDERTARGET` + 0x04000000 on all 340 lines, among them `F2
  fmt=A8R8G8B8 rtype=1 hr=00000000,00000000,...,8876086c`, where `RENDERTARGET` alone is `D3D_OK`. (Amended 13 Nov
  2026 from Windows run 17: the text that stood here retained `D3D_OK` with 0x04000000.)
- OF-5. With `VMMATE_D3D9_MSAA`: `INTZ`, `DF24` and `DF16` return `D3D_OK` exactly when `Usage` is
  `D3DUSAGE_DEPTHSTENCIL` alone and `RType` is `D3DRTYPE_TEXTURE`; every other usage (0, with an sRGB query) and
  every other type (surface, cube, volume) gives `D3DERR_NOTAVAILABLE`, except the requests OF-2b refuses first with
  `D3DERR_INVALIDCALL`, among them `DEPTHSTENCIL` with `AUTOGENMIPMAP`, `DEPTHSTENCIL` on a volume type, and on
  `SURFACE` the usages of OF-2b (3) (amended 12 Nov 2026 from Windows run 10: the text that stood here gave
  `D3DERR_NOTAVAILABLE` for them). [AMD, "Depth Texture Format: INTZ" and "Depth Texture Formats: DF16 and DF24":
  the detection calls use `D3DUSAGE_DEPTHSTENCIL` and `D3DRTYPE_TEXTURE`; OWN for refusing the rest] `RESZ` is
  MS-12's: `D3D_OK` exactly for `Usage` = `D3DUSAGE_RENDERTARGET` alone and `D3DRTYPE_SURFACE`. Without the switch
  all four are in no row of table O-1. Which of them multisample is MS-5's.
- OF-6. `D3DUSAGE_QUERY_VERTEXTEXTURE` (0x100000) asks whether a vertex shader can sample the format. [MS "Vertex
  Textures in vs_3_0 (DirectX HLSL)": "An application can query if a format is supported as a vertex texture by
  calling CheckDeviceFormat with D3DUSAGE_QUERY_VERTEXTEXTURE"] Without `VMMATE_D3D9_COMPAT` the bit is never
  available. With it, the bit is available for every format of classes a to i (and OF-7's and OF-8's rows) and never
  for a depth class. [OWN: a device capability; the executor's vertex stage samples every format its pixel stage
  does] On `SURFACE` the bit asked without `D3DUSAGE_RENDERTARGET` is OF-2b (3)'s `D3DERR_INVALIDCALL`, and on
  `VOLUME` OF-2b (2a)'s (amended 13 Nov 2026 from Windows run 17: the text that stood here named `SURFACE` only),
  with and without the switch (amended 12 Nov 2026 from Windows run 10: the text that stood here knew no such case).
- OF-7. `D3DFMT_X8L8V8U8` (62; MS "D3DFORMAT": "32-bit bump-map format with luminance using 8 bits for each
  channel"). With `VMMATE_D3D9_COMPAT` it is offered as a row of class g; without it, it is in no row. [OWN] A
  shader reads (U, V, L, 1) from it. U is in red and V in green, as in every bump format, and L in blue: "The red
  and green color data in the src register is interpreted as the perturbation data (du,dv). The blue color data in
  the src register is interpreted as the luminance data." [MS "texbeml - ps"; for the order of U and V also MS
  "Legacy Formats: Map Direct3D 9 Formats to Direct3D 10", whose rows map `D3DFMT_V8U8` to `DXGI_FORMAT_R8G8_SNORM`
  and `D3DFMT_Q8W8V8U8` to `DXGI_FORMAT_R8G8B8A8_SNORM`; its row for `D3DFMT_X8L8V8U8` is "Not available"] U and V
  are signed and L is unsigned: "The DU and DV components of a pixel are signed values that range from - 1.0 to
  +1.0. The luminance component, when used, is an unsigned integer value that ranges from 0 to 255." [MS "Bump Map
  Pixel Formats (Direct3D 9)"] U and V read as the value divided by 127, -128 and -127 both reading -1, and L reads
  as the value divided by 255, with all 8 bits. [OWN, from MS "Data Conversion Rules": "The most-negative value maps
  to -1.0f." and "Every other value is converted to a float (call it c), and then result = c * (1.0f / (2⁽ⁿ⁻¹⁾-1))."
  for SNORM, and "The starting n-bit value is converted to float (0.0f, 1.0f, 2.0f, etc.) and then divided by
  (2ⁿ-1)." for UNORM. WARP reads the two bump formats it offers so: WIN+WARP, Windows run 17
  (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two oracle
  runs), step F3, `F3 fmt=V8U8 ... px=ff8140ff texel=4020402040204020` (U 0x40 in red as 0x81, V 0x20 in green as
  0x40, blue and alpha 0xFF) and `F3 fmt=Q8W8V8U8 ... px=ff4081c1 texel=2040607f2040607f`] Alpha is 1: "The default
  value for formats that contain undefined channels (G16R16, A8, and so on) is 1." [MS "D3DFORMAT"; the X8 channel
  is undefined, and `X8L8V8U8` is a member of `D3DFORMAT`, so OF-9's sentence covers it] (Amended 13 Nov 2026: the
  text that stood here said that the device keeps the top 7 bits of L and was NEEDS-SOURCE, retained, as a whole; no
  source names 7 bits, and Microsoft names 8.) WARP does not offer the format (run 17: `F3 fmt=X8L8V8U8
  check=8876086a create=8876086c`). WP-45 step 3 on a GPU whose driver offers it checks the rule: its texel (U 0x40,
  V 0x20, L 0xFF) draws `px=ff8140ff`, which cannot tell L in blue from a default blue of 1, nor 8 bits of L from 7.
- OF-8. ATI1N and ATI2N with `VMMATE_D3D9_CAPS` (AT-2 gives the pitch; AT-3 and AT-3a the answers without the
  switch). `CheckDeviceFormat` returns `D3D_OK` on `SURFACE`, `TEXTURE` and `CUBETEXTURE` with usage 0 and with
  `D3DUSAGE_DYNAMIC`; `D3DOK_NOAUTOGEN` with `D3DUSAGE_AUTOGENMIPMAP` on those types; `D3DERR_NOTAVAILABLE` on
  `VOLUME` and `VOLUMETEXTURE`, and with `RENDERTARGET`, `DEPTHSTENCIL` or an sRGB query. On `SURFACE` the requests
  with `D3DUSAGE_DYNAMIC`, `D3DUSAGE_AUTOGENMIPMAP` or an sRGB query, and on `VOLUMETEXTURE` those with
  `RENDERTARGET`, `DEPTHSTENCIL` or `AUTOGENMIPMAP`, are OF-2b's `D3DERR_INVALIDCALL` instead (amended 12 Nov 2026
  from Windows run 10). With `VMMATE_D3D9_COMPAT` as well, the vertex-texture query is available (OF-6). [AMD,
  "Texture Formats: ATI2N and ATI1N", for the texture check with usage 0; NEEDS-SOURCE for the rest: AMD's paper
  checks `D3DRTYPE_TEXTURE` only. retained. A driver answer that WARP cannot give (it does not offer the formats:
  AT-3, and the run 4 record lines `check ati1 rtype=4 hr=0x8876086a` and `check ati2 rtype=4 hr=0x8876086a`); a GPU
  record decides, with AT-2]
- OF-9. Channels a format does not have. A shader that samples a texture reads 1 from every channel the format
  lacks. [MS "D3DFORMAT": "The default value for formats that contain undefined channels (G16R16, A8, and so on) is
  1. The only exception is the A8 format, which is initialized to 000 for the three color channels."] So `R16F` and
  `R32F` read (r, 1, 1, 1); `G16R16`, `G16R16F` and `G32R32F` read (r, g, 1, 1); `A8` reads (0, 0, 0, a); every
  format without alpha reads alpha 1. Luminance formats read the luminance in red, green and blue (`L8`, `L16`: (l,
  l, l, 1); `A8L8`, `A4L4`: (l, l, l, a)). [MS for the missing channels. For the luminance replication of `L8`,
  `L16` and `A8L8`: WIN+WARP, Windows run 10, step F3, where WARP agrees with the retained answer: `F3 fmt=L8
  check=00000000 create=00000000 lock=00000000 draw=00000000 px=ff808080`, the same pixel for `L16`, and `F3
  fmt=A8L8 check=00000000 create=00000000 lock=00000000 draw=00000000 px=80404040`; Microsoft's rows say only "8-bit
  luminance only". `A4L4` stays NEEDS-SOURCE, retained: WARP does not offer it (`F3 fmt=A4L4 check=8876086a
  create=8876086c`), and a GPU record decides. The same step agrees with Microsoft's sentence for `A8`, `R16F`,
  `R32F`, `G16R16` and `G16R16F`; and for `G32R32F` so does Windows run 17
  (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two oracle
  runs), whose step F3 fills every texel: `F3 fmt=G32R32F ... px=ff4080ff texel=0000803e0000003f` (amended 13 Nov
  2026: run 10's line was not used)]
- OF-10. What a shader reads from ATI2N and ATI1N (with `VMMATE_D3D9_CAPS`). AMD says "ATI2N is functionally
  equivalent to the BC5 format while ATI1N is functionally equivalent to the BC4 format" and says nothing about
  channel order or about the channels the formats lack. Microsoft names `FourCC="ATI2"` and `FourCC="ATI1"` the
  "Direct3D 9 equivalent format" of BC5 and BC4 [MS "Texture Block Compression in Direct3D 11", table "BC4 and BC5
  Formats"], reads a DDS file's "ATI2" as `DXGI_FORMAT_BC5_UNORM` [MS "Programming Guide for DDS"], and says that
  BC5 "stores 2 reference colors for each component (red_0, red_1, green_0, and green_1) and 16 3-bit color indices
  for each component (red a through red p and green a through green p)", red in the block's first 8 bytes and green
  in its second (the page's layout diagram) [MS "Block Compression (Direct3D 10)"]. Of the BC4 block (ATI1/3Dc+)
  AMD's tool documentation says: "Decoded values are associated with the red channel." [AMD, Compressonator
  documentation, "Texture Compression and Decompression"] No page says which half a Direct3D 9 driver samples as
  red, how "ATI2N_XY" differs beyond "The same as ATI2N but with the channels swizzled." [AMD, Compressonator
  documentation, "Command Line Options"], or what the missing channels read: Direct3D 9 reads 1 in the undefined
  channels of the formats it defines (OF-9, MS "D3DFORMAT"), and Direct3D 10 reads 0 in colour and 1 in alpha ("The
  default value for missing components in a texture resource type is zero for any component except the alpha
  component (A); the default value for the missing A is one." [MS "Texture Object"]). (1) Until 16 Nov 2026, the
  retained answers: ATI2N's red is the value of the block's second 8-byte half and its green the value of the first
  half, that is, BC5's two channels exchanged; blue and alpha are 1. ATI1N's red is the block's value; green and
  blue are 0; alpha is 1. (2) From 16 Nov 2026: ATI2N's red is the value of the block's first 8-byte half and its
  green the value of the second, as in BC5, which reverses (1)'s order; blue and alpha are 1. ATI1N's red is the
  block's value; green, blue and alpha are 1. [ATI1N's red: AMD and MS (BC4's red_0 and red_1). The rest of (2):
  OWN, from MS: ATI2 is BC5's Direct3D 9 equivalent and a DDS file's "ATI2" loads as BC5 with no swizzle noted, and
  the missing channels follow Direct3D 9's rule, the one OF-9 cites, applied to two FOURCCs the runtime does not
  define. NEEDS-SOURCE: a driver answer WARP cannot give (run 17: `F3 fmt=ATI1 check=8876086a create=8876086c` and
  `F3 fmt=ATI2 check=8876086a create=8876086c`). A record of WP-45 step 3 on a GPU whose driver offers the formats
  overrules (1) and (2) when it comes, before or after 16 Nov 2026, and its values apply from then on: its ATI2
  block (first half 0x40, second half 0xC0) draws `px=ffc040ff` under (1) and `px=ff40c0ff` under (2), its ATI1
  block (0x80) `px=ff800000` and `px=ff80ffff`] (Amended 13 Nov 2026: the text that stood here gave (1) alone,
  NEEDS-SOURCE, retained, and said that OF-9's sentence does not cover ATI1N because it is a driver format.) The
  switch changes what games render: on 16 Nov 2026 the x and y of every ATI2N normal map exchange, and a shader that
  reads more than red of an ATI1N texture reads 1 where it read 0. The ATI rows are offered only with
  `VMMATE_D3D9_CAPS=1`, and a title check on the Mac is a condition of that switch's default flip: a Direct3D 9
  title with ATI2N normal maps, rendered with (1)'s order and with (2)'s, each compared against a reference render.
  [OWN: our condition, 13 Nov 2026]
- OF-11. What a shader reads from the depth textures of OF-5. "Any fetches from this texture will return the depth
  values stored" (AMD, for INTZ and for DF16 and DF24), unfiltered and uncompared, 0 at the near plane and 1 at the
  far plane. [AMD] `INTZ` returns the depth in all four channels. `DF16` and `DF24` return it in red; their other
  channels are not specified, and a shader must read red only. [NEEDS-SOURCE for the channels: AMD's paper does not
  name them. retained. A driver answer WARP cannot give (it does not offer the formats, run 4); WP-45 step 3 draws
  them if offered, a GPU record decides] The stencil bits of `INTZ` are not readable: "the contents of the stencil
  buffer will not be available as texture data". [AMD]
- OF-12. Depth formats and resource types. The lockable depth formats (`D16_LOCKABLE`, `D32F_LOCKABLE`) are offered
  as surfaces only: on any other resource type they give `D3DERR_NOTAVAILABLE`, with or without
  `D3DUSAGE_DEPTHSTENCIL`. A depth format without `D3DUSAGE_DEPTHSTENCIL` is offered on `SURFACE` only: as a
  texture, cube texture or volume it gives `D3DERR_NOTAVAILABLE`. [OWN: the device does not sample these as ordinary
  textures; table O-1 rows j and k state the same] With `D3DUSAGE_DEPTHSTENCIL` on a volume type the answer is
  OF-2b's `D3DERR_INVALIDCALL` (amended 12 Nov 2026 from Windows run 10).

### O.2 Creating resources: pools, usages, sizes, Direct3D 9Ex

The rules apply to `CreateTexture`, `CreateCubeTexture`, `CreateVolumeTexture`, `CreateRenderTarget`,
`CreateDepthStencilSurface`, `CreateOffscreenPlainSurface` and their `Ex` forms. Every refusal of OC-1 to OC-8 is
`D3DERR_INVALIDCALL` and nothing is created, so the order in which OC-1 to OC-8 are tested is not visible to a
caller; OC-9 (`pSharedHandle`) says where it stands among them (amended 12 Nov 2026 from Windows run 10: the text
that stood here said that OC-9 is tested before all of them). [MS, each `Create*` page: "If the method fails, the
return value can be one of the following: D3DERR_INVALIDCALL, D3DERR_OUTOFVIDEOMEMORY, E_OUTOFMEMORY"; MS "D3DERR":
`D3DERR_INVALIDCALL` is "The method call is invalid"] "The bind usage" of a request is `D3DUSAGE_RENDERTARGET` for
`CreateRenderTarget(Ex)`, `D3DUSAGE_DEPTHSTENCIL` for `CreateDepthStencilSurface(Ex)`, and for the other methods the
`RENDERTARGET` and `DEPTHSTENCIL` bits of `Usage`.

- OC-1. A `Pool` value above `D3DPOOL_SCRATCH` (3) is refused. [MS "D3DPOOL enumeration": the members are 0 to 3;
  `D3DPOOL_FORCE_DWORD` "is not used"] A width, height or (volumes) depth of 0 is refused. [WIN+WARP, Windows run
  10, step C1: `C1 kind=tex pool=managed usage=00000000 fmt=A8R8G8B8 size=0x16x4 levels=1 hr=8876086c`, and the same
  value on all 32 zero-size lines, in the four pools and for the render target and the depth buffer; the `Create*`
  pages do not say] A format that is in no row of table O-1 for the switches in force (OF-3) is refused in the
  default, managed and system-memory pools (OC-4); what the scratch pool does with it is OC-4a's (amended 12 Nov
  2026 from Windows run 10: the text that stood here said "refused in every pool, scratch included").
- OC-2. The managed pool. `CreateOffscreenPlainSurface(Ex)` with `D3DPOOL_MANAGED` is refused. [MS
  "IDirect3DDevice9::CreateOffscreenPlainSurface": "D3DPOOL_MANAGED is not allowed when creating an offscreen plain
  surface"] On a Direct3D 9Ex device every creation with `D3DPOOL_MANAGED` is refused, textures, cube and volume
  textures and buffers alike. [MS "D3DPOOL enumeration": "D3DPOOL_MANAGED is valid with IDirect3DDevice9; however, it
  is not valid with IDirect3DDevice9Ex"; the HRESULT is the methods' `D3DERR_INVALIDCALL`]
- OC-3. Usages of textures (2D, cube, volume).
  - `D3DUSAGE_WRITEONLY` (0x8) is refused. [MS "D3DUSAGE", table "Usage and Resource Combinations": the row has "yes"
    under vertex and index buffer create only]
  - `D3DUSAGE_AUTOGENMIPMAP` is refused on a volume texture and in `D3DPOOL_SYSTEMMEM`. [MS "D3DUSAGE": "Automatic
    generation of mipmaps is not supported for volume textures and depth stencil surfaces/textures. This usage is
    not valid for a resource in system memory (D3DPOOL_SYSTEMMEM)"] It is refused with `Levels` above 1; `Levels` 0
    and 1 are accepted. [WIN+WARP, Windows run 10, step C2: `C2 kind=tex pool=managed usage=00000400 fmt=A8R8G8B8
    size=16x16x4 levels=2 hr=8876086c`, and `00000000` for `levels=0` and `levels=1`; Microsoft says only that "Only
    the top texture level is accessible to the application" (MS "Automatic Generation of Mipmaps (Direct3D 9)")]
    With a depth format and `D3DUSAGE_DEPTHSTENCIL` it is accepted, and the texture has no generated levels, as for
    a `D3DOK_NOAUTOGEN` format. [NEEDS-SOURCE: Microsoft's sentence above says "not supported" and its mipmap page
    says the usage "is only a hint" that "would not cause an error". retained. WP-46 step 2, a driver answer.
    Windows run 10: not answered. WARP creates no `D24S8` depth texture with or without the usage (`C2 kind=tex
    pool=default usage=00000002 fmt=D24S8 size=16x16x4 levels=1 hr=8876086c`), so its refusal of `usage=00000402`
    decides nothing, and a GPU record decides. `CheckDeviceFormat` refuses the same pair of usages for every format
    (OF-2b); a creation does not ask it that (OC-4)] In `D3DPOOL_SCRATCH` it is refused (amended 12 Nov 2026 from
    Windows run 10: the text that stood here said "it is accepted", which the retained build answered; the record
    replaces it and agrees with Microsoft's table). [WIN+WARP, step C2: `C2 kind=tex pool=scratch usage=00000400
    fmt=A8R8G8B8 size=16x16x4 levels=1 hr=8876086c`; MS "D3DPOOL enumeration"'s second table has no "yes" for
    scratch with `D3DUSAGE_AUTOGENMIPMAP`]
  - A volume texture with `D3DUSAGE_RENDERTARGET` or `D3DUSAGE_DEPTHSTENCIL` is refused. [MS "D3DUSAGE", same table:
    neither row has "yes" under volume texture create]
  - `D3DUSAGE_DYNAMIC` with `D3DPOOL_MANAGED` is refused. [MS "D3DUSAGE": "D3DUSAGE_DYNAMIC and D3DPOOL_MANAGED are
    incompatible and should not be used together"; "managed textures cannot use D3DUSAGE_DYNAMIC"] With
    `D3DPOOL_SCRATCH` it is refused. [MS "D3DPOOL enumeration", second table: scratch has no "yes" under
    `D3DUSAGE_DYNAMIC`; the HRESULT is `D3DERR_INVALIDCALL`: WIN+WARP, Windows run 10, step C2, `C2 kind=tex
    pool=scratch usage=00000200 fmt=A8R8G8B8 size=16x16x4 levels=1 hr=8876086c`, the same for the volume and the
    cube] With `D3DPOOL_DEFAULT` and `D3DPOOL_SYSTEMMEM` it is accepted. [MS, same table: both have "yes"]
  - A bind usage is accepted only in `D3DPOOL_DEFAULT`. [MS "D3DUSAGE": "D3DUSAGE_RENDERTARGET can only be used with
    D3DPOOL_DEFAULT", "D3DUSAGE_DEPTHSTENCIL can only be used with D3DPOOL_DEFAULT"; MS
    "IDirect3DDevice9::CreateRenderTarget": "Render-target surfaces are placed in the D3DPOOL_DEFAULT memory class"]
    A bind usage together with `D3DUSAGE_DYNAMIC` is refused. [For `D3DUSAGE_RENDERTARGET`: WIN+WARP, Windows run
    10, step C2, where WARP agrees with the retained answer: `C2 kind=tex pool=default usage=00000201 fmt=A8R8G8B8
    size=16x16x4 levels=1 hr=8876086c`, while `usage=00000001` and `usage=00000200` are each created; Microsoft does
    not state it. For `D3DUSAGE_DEPTHSTENCIL` it stays NEEDS-SOURCE, retained: WARP creates no depth texture at all,
    so run 10 does not answer it and a GPU record decides]
  - Both bind usages at once: refused, because no format of table O-1 has both. [OWN, from table O-1]
- OC-4. Formats and pools. In `D3DPOOL_DEFAULT`, `D3DPOOL_MANAGED` and `D3DPOOL_SYSTEMMEM` a creation succeeds only
  if `CheckDeviceFormat` (O.1) answers `D3D_OK` or `D3DOK_NOAUTOGEN` for the request's bind usage alone (no other
  usage bit), its resource type (`D3DRTYPE_TEXTURE`, `D3DRTYPE_CUBETEXTURE`, `D3DRTYPE_VOLUMETEXTURE`, or
  `D3DRTYPE_SURFACE` for the three surface methods) and its format. So a `YUY2` offscreen plain surface is refused
  in the default and system-memory pools, a `D24S8` render target is refused, an `A8R8G8B8` depth buffer is refused,
  and a `D24S8` offscreen plain surface is created (table O-1 row j offers it as a surface). [MS for the default
  pool: `CheckDeviceFormat` "Determines whether a surface format is available as a specified resource type ... on a
  device"; for the managed and system-memory pools, whose memory the device does not hold and of which Microsoft
  does not say that they follow the device's format list: WIN+WARP, Windows run 10, step C3, where every managed and
  system-memory creation of the 25 format lines follows the check printed beside it, for example `C3 fmt=YUY2
  check-surface=00000000 check-texture=8876086a off: default=00000000 systemmem=00000000 scratch=00000000 tex:
  default=8876086c managed=8876086c systemmem=8876086c scratch=00000000`. The examples of this rule are our device's
  (table O-1); WARP's list differs, as that line shows for a `YUY2` surface] OC-6 was the one exception and is
  withdrawn (amended 12 Nov 2026). In `D3DPOOL_SCRATCH` the device is not asked: every format of table O-1, row l
  included, is created (subject to OC-1, OC-3 and OC-5), except the depth formats of row j, which the scratch pool
  refuses (OC-4d; amended 12 Nov 2026 with Windows run 10), and except the formats whose scratch answer has its own
  rule: `NULL` (OC-4b), `INTZ`, `DF24` and `DF16` (OC-4c), and ATI1N and ATI2N (AT-3 without `VMMATE_D3D9_CAPS`,
  OC-5b with it). The `D3DFORMAT` members that table O-1 lacks are created there as well (OC-4a). [MS "D3DPOOL
  enumeration": scratch resources "are not bound by device size or format restrictions" and "can always be created,
  locked, and copied"]
- OC-4a. Scratch and the formats outside table O-1 (amended 12 Nov 2026 from Windows run 10: the text that stood
  here said that `D3DFORMAT` members that table O-1 lacks are refused in the scratch pool too, which the retained
  build answered with `D3DERR_INVALIDCALL`; the record replaces it and agrees with Microsoft's sentences). In
  `D3DPOOL_SCRATCH` a member of `D3DFORMAT` that table O-1 lacks is created as a texture and as an offscreen plain
  surface, whatever the device offers: recorded for `L6V5U5`, `A2W10V10U10`, `CxV8U8`, `G8R8_G8B8`, `R8G8_B8G8`,
  `MULTI2_ARGB8`, `A1`, `X8L8V8U8` (also without `VMMATE_D3D9_COMPAT`), `D32_LOCKABLE`, `S8_LOCKABLE`, `V16U16` and
  `Q16W16V16U16`. Their pitch is OM-1a's. [WIN+WARP, Windows run 10, step C3: `C3 fmt=L6V5U5 check-surface=8876086a
  check-texture=8876086a off: default=8876086c systemmem=8876086c scratch=00000000 tex: default=8876086c
  managed=8876086c systemmem=8876086c scratch=00000000`, the same line for the next nine, and `scratch=00000000`
  twice for the last two, which WARP offers, so that their own lines do not show that the device is not asked; the
  other ten do; MS "D3DFORMAT": "The set of formats understood by the Direct3D runtime is defined by D3DFORMAT", and
  MS "D3DPOOL enumeration": scratch resources "can always be created"] The depth members of table O-1's row j are
  the exception (OC-4d). A cube texture and a volume texture in one of the twelve formats are created in the scratch
  pool as well. [WIN+WARP, Windows run 17 (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and
  WIN-oprobe-r17b-arm64-<arch>.txt, two oracle runs), step C3: `cube-scratch=00000000 vol-scratch=00000000` for each
  of the twelve, for example `C3 fmt=L6V5U5 ... tex: ... scratch=00000000 cube-scratch=00000000
  vol-scratch=00000000`] Of the five members the step asks last, `D3DFMT_BINARYBUFFER` is created in the scratch
  pool as a texture, cube texture and volume texture, with OM-1a's pitch, and refused as an offscreen plain surface
  and in every other pool; `D3DFMT_VERTEXDATA`, `D3DFMT_INDEX16`, `D3DFMT_INDEX32` and `D3DFMT_A2B10G10R10_XR_BIAS`
  are refused in every pool, the scratch pool included. (Amended 13 Nov 2026 from Windows run 17: the text that
  stood here retained that the five are refused; the record replaces it for `BINARYBUFFER`.) [WIN+WARP, Windows run
  17, step C3: `C3 fmt=BINARYBUFFER check-surface=8876086a check-texture=8876086c off: default=8876086c
  systemmem=8876086c scratch=8876086c tex: default=8876086c managed=8876086c systemmem=8876086c scratch=00000000
  cube-scratch=00000000 vol-scratch=00000000 pitch: off-scratch=I tex-scratch=16`, and `8876086c` in every creation
  field of the other four, for example `C3 fmt=VERTEXDATA check-surface=8876086a check-texture=8876086a off:
  default=8876086c ... cube-scratch=8876086c vol-scratch=8876086c pitch: off-scratch=I tex-scratch=I`. Scratch
  memory is the runtime's] A FOURCC that is no member of `D3DFORMAT` and that the device does not offer, and a value
  that is no format, are refused in the scratch pool too. [WIN+WARP, step C3: `C3 fmt=XXXX check-surface=8876086a
  check-texture=8876086a off: default=8876086c systemmem=8876086c scratch=8876086c tex: default=8876086c
  managed=8876086c systemmem=8876086c scratch=8876086c`, the same line for `200`, `NULL`, `INTZ` and `RESZ`] For
  ATI1N and ATI2N that is AT-3.
- OC-4b. The `NULL` format (OF-4) is created only by `CreateRenderTarget(Ex)` and by `CreateTexture` with
  `D3DUSAGE_RENDERTARGET`; as a cube or volume texture, an offscreen plain surface, a depth buffer or a texture
  without that usage it is refused, in every pool. [AMD, "Render Target Format: NULL", for the render target;
  NEEDS-SOURCE for the texture and the refusals. retained. A driver answer; WP-46 step 3 records WARP's] `RESZ` is
  never created (MS-12). `INTZ`, `DF24` and `DF16` are OC-4c's (amended 12 Nov 2026, LIC-O-2: the sentence that
  stood here ended "every other request for them is refused", and OC-4c now says the same from the Windows record).
- OC-4c. `INTZ`, `DF24` and `DF16` (added 12 Nov 2026, LIC-O-2; rewritten the same day with Windows run 10, before
  it left this branch). Without `VMMATE_D3D9_MSAA` every request in these formats is refused in every pool (OC-1).
  With it exactly one request is created: `CreateTexture` with `D3DUSAGE_DEPTHSTENCIL` alone in `D3DPOOL_DEFAULT`.
  [AMD's creation calls, OF-5] Every other request is refused with `D3DERR_INVALIDCALL`: every other usage and every
  other pool of a texture, and every cube texture, volume texture, offscreen plain surface, render target and depth
  buffer. So the four cells the section O lane asked for are all refused: (1) a cube texture in system memory with
  usage 0, because system memory follows `CheckDeviceFormat` (OC-4), which refuses the three as a cube texture and
  with usage 0 (OF-5), and OC-6, the exception that would have created it, is withdrawn; (2) a cube texture, (3) a
  volume texture and (4) an offscreen plain surface in the scratch pool, because the scratch pool creates neither a
  non-lockable depth format (OC-4d) nor a FOURCC that is no member of `D3DFORMAT` and that the device does not offer
  (OC-4a); for a device that offers the three, see this rule's NEEDS-SOURCE below (ground reworded 12 Nov 2026, the
  answer is unchanged). [WIN+WARP, Windows run 10, docs/specs/probes/no/records/WIN-oprobe-x64-x86_64.txt and
  WIN-oprobe-x64-i686.txt, identical in both. For (1), step C5: `C5 fmt=D24S8 kind=cube pool=systemmem
  hr=8876086c,8876086c,8876086c,8876086c,8876086c,8876086c`, and the same six refusals for `kind=tex` and for `D16`,
  `D32` and `D24X8`. For (2) to (4), step C5: the `kind=cube pool=scratch` and `kind=vol pool=scratch` lines of the
  same four formats are six refusals each and their `off:` lines have `scratch=8876086c`; and step C3: `C3 fmt=INTZ
  check-surface=8876086a check-texture=8876086a off: default=8876086c systemmem=8876086c scratch=8876086c tex:
  default=8876086c managed=8876086c systemmem=8876086c scratch=8876086c`, the same line as for the FOURCC `XXXX`.
  The record is of a device that does not offer the three formats. Whether the scratch pool of a device that offers
  them takes them is not recorded: NEEDS-SOURCE, a GPU record (WP-46 step 5 prints every cell for the three
  formats); until then refused, which both recorded grounds give. This replaces the retained build's answer, which
  created all four] (12 Nov 2026, Windows run 13 (docs/specs/probes/no/records/WIN-oprobe-r13-<runner>-<arch>.txt,
  cited until 13 Nov 2026 as the raw records in the lead's drive): step C5 now asks the three formats. Every cell is
  refused, `C5 fmt=INTZ kind=tex pool=default hr=8876086c,8876086c,8876086c,8876086c,8876086c,8876086c` after `C5
  fmt=INTZ check-texture=8876086a check-ds-texture=8876086a check-cube=8876086a check-surface=8876086a`, and the
  same for `DF16` and `DF24` in both x64 records: the device of the record does not offer them, so the lines repeat
  step C3 and settle nothing for a device that does. Step XC5 asks the three formats of a Direct3D 9Ex device with
  the same answers, `XC5 fmt=INTZ check-texture=8876086a check-ds-texture=8876086a check-cube=8876086a
  check-surface=8876086a` and every `XC5` cell of `INTZ`, `DF16` and `DF24` refused, in both x64 records; the Arm64
  records lost these cases of steps C5 and XC5 to the time limit (added 13 Nov 2026).)
- OC-4d. The scratch pool and depth formats (added 12 Nov 2026 from Windows run 10; it corrects the last sentences
  of OC-4 and of OC-6). In `D3DPOOL_SCRATCH` a format of table O-1's row j (`D16`, `D32`, `D24X8`, `D24S8`,
  `D24FS8`, `D24X4S4`, `D15S1`) is refused as a texture, a cube texture, a volume texture and an offscreen plain
  surface, with every usage, although Microsoft says of scratch resources that they "can always be created". A
  format of row k (`D16_LOCKABLE`, `D32F_LOCKABLE`) is created there in all four kinds with usage 0. [WIN+WARP,
  Windows run 10, the same two records, steps C3 and C5: scratch is `8876086c` in every `kind=tex`, `kind=cube`,
  `kind=vol` and `off:` cell of `D24S8`, `D16`, `D32` and `D24X8`, and in the `off:` and `tex:` cells of `C3
  fmt=D15S1`; and `C5 fmt=D16_LOCKABLE kind=tex pool=scratch
  hr=00000000,8876086c,8876086c,8876086c,8876086c,8876086c`, the same for `cube` and `vol`, with `off: ...
  scratch=00000000`. `D24FS8`, `D24X4S4` and `D32F_LOCKABLE` are not in steps C3 and C5; step L4 has them as a
  scratch texture and offscreen plain surface with usage 0 and agrees: `L4 fmt=D24FS8 kind=tex pool=scratch
  pitch=I,I,I,I,I,I,I,I,I`, the same for `D24X4S4`, and `L4 fmt=D32F_LOCKABLE kind=tex pool=scratch
  pitch=4,8,12,16,20,32,48,52,64`. Their cube and volume kinds are not recorded and are taken with their rows
  (corrected 12 Nov 2026: the text that stood here said that the three are not in the probe)]
- OC-5. Block sizes. A resource in `DXT1` to `DXT5` whose level-0 width or height is not a multiple of 4 is refused
  in every pool, scratch included, for surfaces, textures and cube textures. `YUY2` and `UYVY`, whose unit is two
  texels wide, are not checked: the scratch pool creates them at every width and height from 1. Levels below level 0
  are not checked: a 64 x 64 `DXT1` texture has levels of 2 x 2 and 1 x 1. [For the refusal and for `YUY2` and
  `UYVY`: WIN+WARP, Windows run 10, step C4, `C4 fmt=DXT1 kind=tex pool=scratch
  grid=IIIIIIII/IIIIIIII/IIIIIIII/IIICIIIC/IIIIIIII/IIIIIIII/IIIIIIII/IIICIIIC`, the same grid for `DXT2` to `DXT5`
  in the four pools and for the scratch offscreen surface, `IIICIIIC` for every cube, and `C4 fmt=UYVY kind=tex
  pool=scratch grid=CCCCCCCC/CCCCCCCC/CCCCCCCC/CCCCCCCC/CCCCCCCC/CCCCCCCC/CCCCCCCC/CCCCCCCC`; MS "Compressed Texture
  Resources (Direct3D 9)" says only that "the compression block is always a 4 by 4 block of texels" and that lower
  levels are padded. The DXTn offscreen surface in the default and system-memory pools is out of the record's reach:
  WARP does not offer DXTn as a surface, so those grids are all `I`. WIN+WARP for the levels: resprobe 1 locks level
  5 (2 x 2) of a managed 64 x 64 `DXT1` texture, section L table L-1's note]
- OC-5a. Volume textures. The same holds for width and height; the depth is never checked (a `DXT1` volume of 4 x 4
  x 3 or 8 x 8 x 7 is created, one of 2 x 3 x 5 is not). `YUY2` and `UYVY` volumes are created in the scratch pool
  only (OC-4), at any size. [WIN+WARP, Windows run 10, step C4: `C4 fmt=DXT1 kind=vol size=4x8x7 default=00000000
  managed=00000000 systemmem=00000000 scratch=00000000`, `C4 fmt=DXT1 kind=vol size=2x3x5 default=8876086c
  managed=8876086c systemmem=8876086c scratch=8876086c` and `C4 fmt=YUY2 kind=vol size=1x1x1 default=8876086c
  managed=8876086c systemmem=8876086c scratch=00000000`]
- OC-5b. ATI1N and ATI2N with `VMMATE_D3D9_CAPS` are not checked for whole blocks: a surface, texture or cube texture
  of 4 x 4, 8 x 4, 5 x 6, 7 x 8 or 4 x 7 is created in every pool OC-2 allows. Sizes below 4 are created as well; no
  source or earlier fact covers them. A volume texture is created in the scratch pool and refused elsewhere (OF-8
  offers no volumes); a render target is refused. [NEEDS-SOURCE. retained. A driver's formats: a GPU record whose
  driver offers them decides, with AT-2; WARP cannot answer]
- OC-6. Depth formats as textures without the depth usage (withdrawn 12 Nov 2026 by Windows run 10, as its own
  clause provides: Windows refuses these creations in system memory and in scratch, the lines are quoted in OC-4c
  and OC-4d, and OC-4 and OC-4d apply instead; the text below is what was retained until then). `CreateTexture` and
  `CreateCubeTexture` with a format of table O-1's rows j or k, `Usage` without a bind usage, and
  `D3DPOOL_SYSTEMMEM` succeed, although `CheckDeviceFormat` refuses that format as a texture (OF-12) and OC-4 would
  refuse the creation. [NEEDS-SOURCE. retained: created. This answer is knowingly not Windows': our own comment at
  this place says that Windows refuses the creation and that the build keeps the other answer because nothing
  samples such a texture. Microsoft's pages do not decide it. WP-46 step 5; WIN+WARP is enough: the probe prints
  `CheckDeviceFormat`'s answer beside the creation's, so the record shows whether system memory follows the device's
  list. If the record refuses, OC-6 is withdrawn and OC-4 stands alone] In `D3DPOOL_SCRATCH` the same request
  succeeds by OC-4. [MS "D3DPOOL enumeration", the scratch sentences; our own test marks this row too as an answer
  not known to be Windows', so it stays NEEDS-SOURCE, retained: created, WP-46 step 5] In the default and managed
  pools it is refused (OC-4). A volume texture in a depth format is refused in the default, managed and
  system-memory pools and created in scratch.
- OC-6a. The Direct3D 9Ex table. On a Direct3D 9Ex device OC-1 to OC-6 give, for 16 x 16, one level, colour =
  `X8R8G8B8` and depth = `D24S8` (C = created, IC = `D3DERR_INVALIDCALL`):

| Texture or cube texture: pool, usage | colour | depth |
|---|---|---|
| default, 0 | C | IC |
| default, `RENDERTARGET` | C | IC |
| default, `DEPTHSTENCIL` | IC | C |
| default, `DYNAMIC` | C | IC |
| default, `DYNAMIC` with `RENDERTARGET` or `DEPTHSTENCIL` | IC | IC |
| managed, any usage | IC | IC |
| system memory, 0 | C | IC (amended 12 Nov 2026: OC-6 withdrawn) |
| system memory, `RENDERTARGET` or `DEPTHSTENCIL` | IC | IC |
| scratch, 0 | C | IC (amended 12 Nov 2026: OC-4d) |
| scratch, `RENDERTARGET`, `DEPTHSTENCIL` or `DYNAMIC` | IC | IC |

  Surfaces: a render target is C for colour and IC for depth; a depth buffer is C for depth and IC for colour; an
  offscreen plain surface is IC in the managed pool and C in the default, system-memory and scratch pools for both
  formats. Volume textures (colour): C in the default pool with usage 0 or `DYNAMIC`, IC with `RENDERTARGET`, IC in
  the managed pool. Without Direct3D 9Ex the table is the same except the managed rows, which then read C with usage
  0 and IC with a bind usage or `DYNAMIC` for colour, and IC for depth (corrected 12 Nov 2026: the sentence likened
  them to the system-memory rows, but system memory with `DYNAMIC`, for which the table has no row, is C for colour
  on both devices, OC-3: `C5 fmt=X8R8G8B8 kind=tex pool=systemmem
  hr=00000000,8876086c,8876086c,00000000,8876086c,8876086c`). [each cell from OC-1 to OC-6 and their sources; the
  two "C (OC-6)" cells are OC-6's NEEDS-SOURCE] Amended 12 Nov 2026 with Windows run 10: the two cells that read "C
  (OC-6)" are IC, and for depth the scratch offscreen plain surface and the scratch volume texture are IC as well
  (OC-4d). The colour column, the surface sentence for colour and the volume sentence are confirmed cell by cell:
  steps C5 and XC5 of docs/specs/probes/no/records/WIN-oprobe-x64-x86_64.txt and WIN-oprobe-x64-i686.txt, the
  `fmt=X8R8G8B8` lines. [WIN+WARP]
- OC-7. The `Usage` argument of `CreateRenderTargetEx`, `CreateDepthStencilSurfaceEx` and
  `CreateOffscreenPlainSurfaceEx` ("Combination of one or more D3DUSAGE constants which can be OR'd together. Value
  of 0 indicates no usage", MS, each of the three pages). A value with `D3DUSAGE_RENDERTARGET`,
  `D3DUSAGE_DEPTHSTENCIL` or `D3DUSAGE_DYNAMIC` is refused by all three methods, also where the bit repeats the
  method's own kind (`CreateRenderTargetEx` with `D3DUSAGE_RENDERTARGET`). [WIN+WARP, Windows run 10, step XC6,
  where WARP agrees with the retained answer: `XC6 usage=00000001 rt-ex=8876086c ds-ex=8876086c off-ex=8876086c`,
  the same for `usage=00000002` and `usage=00000200`; Microsoft does not say which constants are valid]
  `D3DUSAGE_WRITEONLY` (0x8) and `D3DUSAGE_AUTOGENMIPMAP` (0x400) are refused by all three methods as well (amended
  12 Nov 2026 from Windows run 10: the text that stood here retained that every bit but the three above is accepted;
  the record replaces it for these two). [WIN+WARP, step XC6: `XC6 usage=00000008 rt-ex=8876086c ds-ex=8876086c
  off-ex=8876086c`, the same for `usage=00000400`; the usage checks of the `Create*` methods are the runtime's]
  Every other bit, 0x800 included, is accepted and changes nothing a caller sees through these rules; whether
  `GetDesc` reports it is not specified. [NEEDS-SOURCE. retained: accepted. WARP refuses 0x800 (`XC6 usage=00000800
  rt-ex=8876086c ds-ex=8876086c off-ex=8876086c`), so every non-zero `Usage` of the record is refused; that may be a
  capability WARP lacks, so a GPU record decides. WARP also refuses 0x4, 0x400000, 0x4000000 and 0x80000000 on all
  three methods (Windows run 17 (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and
  WIN-oprobe-r17b-arm64-<arch>.txt, two oracle runs), step XC6, for example `XC6 usage=04000000 rt-ex=8876086c
  ds-ex=8876086c off-ex=8876086c`); the retained answer stands, a GPU record decides (amended 13 Nov 2026)]
- OC-8. Vertex and index buffers. `D3DPOOL_SCRATCH` and any pool value above it are refused. [MS
  "IDirect3DDevice9::CreateVertexBuffer": "Do not set to D3DPOOL_SCRATCH"; the HRESULT is the method's
  `D3DERR_INVALIDCALL`] `D3DPOOL_MANAGED` is refused on a Direct3D 9Ex device (OC-2). `D3DUSAGE_RENDERTARGET` or
  `D3DUSAGE_DEPTHSTENCIL` is refused. [MS "D3DUSAGE", table: neither has "yes" under buffer create]
  `D3DPOOL_MANAGED` with `D3DUSAGE_DYNAMIC` is refused, with or without `D3DUSAGE_WRITEONLY` (amended 12 Nov 2026
  from Windows run 10: the text that stood here said "is created", which the retained build answered; the record
  replaces it, and the rule follows Microsoft, as its own clause provided). [WIN+WARP, Windows run 10, step C7,
  whose columns are the usages 0, `DYNAMIC`, `WRITEONLY`, both, `RENDERTARGET` and `DEPTHSTENCIL`: `C7 kind=vb
  pool=managed hr=00000000,8876086c,00000000,8876086c,8876086c,8876086c`, the same for `kind=ib`; MS "D3DPOOL
  enumeration": "index buffers and vertex buffers cannot be created using D3DPOOL_MANAGED together with
  D3DUSAGE_DYNAMIC"]
- OC-9. `pSharedHandle`. "Reserved. Set this parameter to NULL. This parameter can be used in Direct3D 9 for Windows
  Vista to share resources" (MS, each `Create*` page). With a non-NULL `pSharedHandle` (amended 12 Nov 2026 from
  Windows run 10: the text that stood here said that it is tested before OC-1 to OC-8 and that a device without
  Direct3D 9Ex returns `E_NOTIMPL`):
  - On a device that is not Direct3D 9Ex every `Create*` method fails, nothing is created and `*pSharedHandle` is
    not written. The method's out pointer (`ppTexture`, `ppSurface` and the others) is set to NULL, and the memory
    `*pSharedHandle` points at is neither read nor written (the record shows no access that raises a guard-page
    exception in the process and no byte changed; an access that raises none, such as the kernel's, is not shown).
    (Added 13 Nov 2026 from Windows run 20.) [WIN+WARP, Windows run 20
    (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and WIN-oprobe-r20b-arm64-<arch>.txt, two oracle
    runs), step C8, the out pointer starting as 0x5A5A5A5A and `*pSharedHandle` holding the address of a 64 KiB
    block of 0xA5 kept under `PAGE_GUARD`: `C8 memory-guard kind=tex pool=default levels=1 hr=8876086c handle=kept
    fmt=X8R8G8B8 size=16x16x4 touched=none out=null block=untouched`, `out=null block=untouched` on all 62 `C8
    memory` lines and `touched=none` on all 14 `memory-guard` lines] A texture, cube texture, volume texture,
    offscreen plain surface, render target and depth buffer return `D3DERR_INVALIDCALL`, whatever the pool, the
    levels and the other arguments, so the order against OC-1 to OC-8 is not visible. A vertex or index buffer
    returns `D3DERR_NOTAVAILABLE` in the default, managed and system-memory pools, and `D3DERR_INVALIDCALL` in the
    scratch pool and with a pool value above it, so OC-8's pool refusal comes first. [WIN+WARP, Windows run 10, step
    C8, where `*pSharedHandle` is NULL: `C8 kind=tex pool=default levels=1 hr=8876086c handle=null`, the same value
    on every texture, cube, volume and offscreen line and for `kind=rt` and `kind=ds`; `C8 kind=vb pool=default
    levels=1 hr=8876086a handle=null` and `C8 kind=vb pool=scratch levels=1 hr=8876086c handle=null`. With
    `*pSharedHandle` pointing at memory, step L7: `L7 kind=tex fmt=X8R8G8B8 size=16x16 create=8876086c handle=kept`.
    No line of the record has `80004001`. The retained build answered `E_NOTIMPL` in every case; the record replaces
    it. Microsoft says only "Reserved"]
  - On a Direct3D 9Ex device, `D3DPOOL_DEFAULT` passes for textures, cube textures, volume textures and offscreen
    plain surfaces, and `CreateRenderTarget(Ex)` and `CreateDepthStencilSurface(Ex)`, which take no pool, always
    pass. [MS "Feature Summary (Direct3D 9 for Windows Vista)", Sharing Resources: "locate the resource in the
    default pool (D3DPOOL_DEFAULT)"] The resource is then created as OC-1 to OC-8 decide, and a `*pSharedHandle`
    that was NULL is not NULL after the call (amended 12 Nov 2026 from Windows run 10: the text that stood here said
    that `*pSharedHandle` is left as the caller set it, which the retained build did; the record replaces it).
    [WIN+WARP, Windows run 10, step XC8: `XC8 kind=tex pool=default levels=1 hr=00000000 handle=set`, the same for
    the cube, the volume, the offscreen surface, the render target and the depth buffer; Microsoft's text says the
    call "will generate a shared resource and return a valid handle"] The resource is still not shared: the value
    written names nothing that another device or process can open, and a non-NULL `*pSharedHandle` does not open
    another device's resource. [OWN: we do not share resources between devices or processes; run 10 has no
    default-pool line with a non-NULL `*pSharedHandle`] A vertex or index buffer is not created with a non-NULL
    `pSharedHandle` on a Direct3D 9Ex device either: `D3DERR_NOTAVAILABLE` in the default and system-memory pools,
    `D3DERR_INVALIDCALL` in the managed and scratch pools and with a pool value above them (amended 12 Nov 2026:
    "`D3DPOOL_DEFAULT` passes for every method" did not hold for buffers). [WIN+WARP, step XC8: `XC8 kind=vb
    pool=default levels=1 hr=8876086a handle=null` and `XC8 kind=vb pool=managed levels=1 hr=8876086c handle=null`,
    the same for `kind=ib`]
  - OC-9a. Opening (added 13 Nov 2026, LIC-O-10; O.9 called this case "OWN, not recorded"). On a Direct3D 9Ex
    device, a `*pSharedHandle` that is not NULL, in `D3DPOOL_DEFAULT` or for `CreateRenderTarget(Ex)` and
    `CreateDepthStencilSurface(Ex)`, asks to open a shared resource: "To open and access a previously created shared
    resource by using a nonNULL shared resource handle, set pSharedHandle to the address of that handle" and "When
    you open a shared resource, you must specify D3DPOOL_DEFAULT" (MS "Feature Summary (Direct3D 9 for Windows
    Vista)", Sharing Resources). (a) A value that names no resource, such as the address of the application's
    memory: the texture, cube texture, volume texture, offscreen plain surface, render target and depth buffer
    return `E_INVALIDARG` (0x80070057) and `*pSharedHandle` keeps its value; buffers are the bullet above's.
    (Amended 13 Nov 2026 from Windows run 17: the text that stood here retained that they are created as new
  resources and the handle is not written.) [WIN+WARP, Windows run 17
  (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two oracle
  runs), step XC8, `*pSharedHandle` holding the address of a 64 KiB block of 0xA5: `XC8 memory kind=tex pool=default
  levels=1 hr=80070057 handle=kept fmt=X8R8G8B8 size=16x16x4`, and the same HRESULT for Levels 0 and 2, the cube and
  volume textures, `kind=off`, `kind=rt` and `kind=ds`; the managed, scratch and pool-4 lines repeat the NULL-handle
  answers, and `kind=tex pool=systemmem levels=1` and `kind=off pool=systemmem` are `D3D_OK` (OM-6)] Nothing is
  created: the out pointer is set to NULL, and the memory the handle points at is neither read nor written. (Amended
  13 Nov 2026 from Windows run 20: the text that stood here took all three as OWN, the out pointer not written.)
  [WIN+WARP, Windows run 20 (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and
  WIN-oprobe-r20b-arm64-<arch>.txt, two oracle runs), step XC8, the out pointer starting as 0x5A5A5A5A and the block
  under `PAGE_GUARD`: `XC8 memory-guard kind=tex pool=default levels=1 hr=80070057 handle=kept fmt=X8R8G8B8
  size=16x16x4 touched=none out=null block=untouched`, the same for the cube, volume and offscreen kinds, `kind=rt`
  and `kind=ds`] A handle that another process shared, which Windows would open, is answered as a value that names
  no resource. [OWN: we share nothing between processes, the bullet above] (b) A value a device of this process
  wrote: the call creates a new resource and does not write `*pSharedHandle` (OWN, as the bullet above: we share
  nothing) when the size, format and kind are those the value was written for; with another size or format it
  returns `E_INVALIDARG`, as Windows answers for a handle it wrote. [OWN for the new resource; for the refusals,
  WIN+WARP, Windows run 17, step XC8: `XC8 open kind=tex first=00000000 handle=set same=00000000 size-8x8x2=80070057
  fmt-A8R8G8B8=80070057`, the same for the other five kinds, `kind=ds` with `fmt-D16=80070057` in place of the
  `A8R8G8B8` field] The value counts as one this process wrote while the resource it was written for, or one opened
  from it, lives; after the last of them is released it names no resource and is (a)'s. (Added 13 Nov 2026; the text
  that stood here gave the value no lifetime.) [NEEDS-SOURCE. retained: valid while a resource it names lives, the
  section O lane's reading. Microsoft's "Sharing Resources" (MS "Feature Summary (Direct3D 9 for Windows Vista)")
  speaks only of opening "a previously created shared resource" and gives the handle no lifetime. Every record opens
  the value while the first resource lives: Windows run 24
  (docs/specs/probes/no/records/WIN-oprobe-r24a-x64-<arch>.txt and WIN-oprobe-r24b-arm64-<arch>.txt, two oracle
  runs), step XC8, `XC8 open kind=tex first=00000000 handle=set same=00000000 size-8x8x2=80070057
  fmt-A8R8G8B8=80070057`. A later run of WP-46 step 8 that opens the value after every resource it names is
  released, and after the first is released while an opened one lives, decides; WIN+WARP is enough] -
  `D3DPOOL_SYSTEMMEM` passes for `CreateTexture` with `Levels` = 1 and for `CreateOffscreenPlainSurface(Ex)` when
  `*pSharedHandle` points at memory; the handle then names the application's memory (OM-6). The creation reads that
  memory and writes none of it; our device need not read it. [WIN+WARP, Windows run 20
  (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and WIN-oprobe-r20b-arm64-<arch>.txt, two oracle
  runs), step XC8: `XC8 memory-guard kind=tex pool=systemmem levels=1 hr=00000000 handle=kept fmt=X8R8G8B8
  size=16x16x4 touched=read out=set block=untouched`, the same for `kind=off`, in all four records; added 13 Nov
  2026] When `*pSharedHandle` is NULL both return `D3DERR_INVALIDCALL` (added 12 Nov 2026 from Windows run 10;
  OM-6a). `CreateTexture` in system memory with `Levels` other than 1 (0 included) returns `D3DERR_INVALIDCALL`. [MS
  "IDirect3DDevice9::CreateTexture": "Only textures with a single mipmap level are supported. The Levels argument
  must be 1. The Pool argument must be D3DPOOL_SYSTEMMEM"; for the offscreen surface, of which Microsoft says
  nothing: WIN+WARP, Windows run 10, step XL7, `XL7 kind=off fmt=X8R8G8B8 size=16x16 create=00000000 handle=kept
  memory-after-create=untouched lock=00000000 pitch=64 bits=app+0 ...`, the same for `kind=off-ex`; for the levels,
  `XL7 kind=tex fmt=X8R8G8B8 size=16x16 levels=0 create=8876086c` and the same for `levels=2`; for the NULL handle,
  step XC8: `XC8 kind=tex pool=systemmem levels=1 hr=8876086c handle=null` and `XC8 kind=off pool=systemmem levels=1
  hr=8876086c handle=null`] - Every other pool, and `D3DPOOL_SYSTEMMEM` for cube and volume textures, returns
  `D3DERR_INVALIDCALL`. [MS for the refusal: "When you open a shared resource, you must specify D3DPOOL_DEFAULT";
  for the value, WIN+WARP, Windows run 10, step XC8: `XC8 kind=tex pool=scratch levels=1 hr=8876086c handle=null`
  and `XC8 kind=cube pool=systemmem levels=1 hr=8876086c handle=null`] The out pointer is then set to NULL, except
  for a texture, cube texture, volume texture or buffer in `D3DPOOL_MANAGED`, where it keeps its value. (Added 13
  Nov 2026 from Windows run 20.) [WIN+WARP, Windows run 20
  (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and WIN-oprobe-r20b-arm64-<arch>.txt, two oracle
  runs), step XC8: `XC8 memory kind=tex pool=managed levels=1 hr=8876086c handle=kept fmt=X8R8G8B8 size=16x16x4
  out=untouched block=untouched`, the same for `kind=cube`, `kind=vol`, `kind=vb` and `kind=ib`, against `out=null`
  for `kind=off pool=managed`, in the scratch pool, with pool 4 and for the cube and volume textures in system
  memory; the block is untouched on every line] Buffers are the second bullet's (amended 12 Nov 2026 from Windows
  run 10: the text that stood here said that a buffer outside `D3DPOOL_DEFAULT` returns `D3DERR_NOTAVAILABLE`; that
  is so in system memory, and the managed pool returns `D3DERR_INVALIDCALL`).

### O.3 Locks, unlocks, dirty regions and `GetDC`

Which regions a lock accepts and where it points is section L (LK-1 to LK-4). This subsection adds the unlock, `GetDC`
and the dirty-region calls.

- OL-1. `UnlockRect` on a level that is not locked. For a level of a 2D texture, through
  `IDirect3DTexture9::UnlockRect` or the level's `IDirect3DSurface9::UnlockRect`, the answer is `D3D_OK` and nothing
  changes. For a face level of a cube texture through `IDirect3DCubeTexture9::UnlockRect` it is `D3D_OK` too in the
  managed, system-memory and scratch pools; the default pool is below. For every other call (a cube texture's face
  level through its `IDirect3DSurface9`; an offscreen plain surface; a render target; a depth buffer; a back buffer;
  `UnlockBox` on a volume level, through `IDirect3DVolumeTexture9` or `IDirect3DVolume9`) the answer is
  `D3DERR_INVALIDCALL`. This holds in every pool, except for the two default-pool cases below. (Amended 12 Nov 2026
  from Windows run 10: the text that stood here gave `D3DERR_INVALIDCALL` for a cube face through either interface,
  which the retained build answered; the record replaces it for `IDirect3DCubeTexture9::UnlockRect` in the three
  pools whose memory the runtime holds.) [WIN+WARP, Windows run 10, step L1, the first `unlock=` of each line: `L1
  obj=tex-level pool=managed via=surface unlock=00000000 lock=00000000 lock=8876086c unlock=00000000 unlock=00000000
  unlock=00000000`, `L1 obj=cube-face pool=managed via=cube unlock=00000000 ...`, `L1 obj=cube-face pool=managed
  via=surface unlock=8876086c lock=00000000 lock=8876086c unlock=00000000 unlock=8876086c unlock=8876086c`, `L1
  obj=volume-level pool=managed via=volumetexture unlock=8876086c ...`, `L1 obj=off pool=systemmem via=surface
  unlock=8876086c ...`; the system-memory and scratch lines are the same. Microsoft's pages say only "If the method
  fails, the return value can be D3DERR_INVALIDCALL" (MS "IDirect3DSurface9::UnlockRect",
  "IDirect3DTexture9::UnlockRect", "IDirect3DCubeTexture9::UnlockRect", "IDirect3DVolume9::UnlockBox")] In the
  default pool the memory is the driver's, and WARP's lines agree with the retained answers except in two cases,
  which stay NEEDS-SOURCE, retained, until a GPU record decides. A cube face through
  `IDirect3DCubeTexture9::UnlockRect`: retained `D3DERR_INVALIDCALL`; WARP answers `D3D_OK` (`L1 obj=cube-face
  pool=default-dynamic via=cube unlock=00000000 ...` and `L1 obj=cube-face pool=default via=cube unlock=00000000
  ...`). A level of a 2D texture through its surface: retained `D3D_OK`; WARP answers `D3DERR_INVALIDCALL` (`L1
  obj=tex-level pool=default-dynamic via=surface unlock=8876086c ...`). A second `UnlockRect` after a matching lock
  and unlock is this case. A second `LockRect` on a level that is already locked is not covered by this section;
  Windows run 10 records `D3DERR_INVALIDCALL` for it on every line of step L1.
- OL-2. Formats `IDirect3DSurface9::GetDC` serves: `D3DFMT_R5G6B5`, `D3DFMT_X1R5G5B5`, `D3DFMT_R8G8B8` and
  `D3DFMT_X8R8G8B8`. [MS "IDirect3DSurface9::GetDC": "IDirect3DSurface9::GetDC is valid on the following formats
  only: D3DFMT_R5G6B5, D3DFMT_X1R5G5B5, D3DFMT_R8G8B8, and D3DFMT_X8R8G8B8"] `D3DFMT_A8R8G8B8` and `D3DFMT_A1R5G5B5`
  are served as well. [WIN+WARP, Windows run 10, step L2: `L2 fmt=A8R8G8B8
  off-systemmem=getdc:00000000,dc:set,release:00000000 off-default=getdc:00000000,dc:set,release:00000000
  off-scratch=getdc:8876086c,dc:untouched tex-managed=getdc:00000000,dc:set,release:00000000 ...`, the same for
  `fmt=A1R5G5B5`. Microsoft's page says the opposite, "Formats that contain Alpha are not supported because the GDI
  implementations don't have a well-defined behavior on the alpha channel"; the record confirms the retained answer
  against it] Every other format returns `D3DERR_INVALIDCALL`, among them `A2R10G10B10`, `A8B8G8R8`, `R3G3B2`, `P8`,
  `L8`, `A8L8`, `V8U8`, `Q8W8V8U8`, `DXT1` and `DXT5`. [MS, the same sentence; "D3DERR_INVALIDCALL is returned if
  the argument is invalid" is the page's only failure value]
- OL-3. Other refusals of `GetDC`, each `D3DERR_INVALIDCALL` with `*phdc` not written:
  - `phdc` is NULL. [OWN. Windows does not survive the call: Windows run 10 records an access violation inside
    d3d9.dll, `L2 null-phdc crashed code=c0000005 at=d3d9.dll+6b6a8` in WIN-oprobe-x64-x86_64.txt and `L2 null-phdc
  crashed code=c0000005 at=d3d9.dll+eb2cf` in WIN-oprobe-x64-i686.txt, and Windows run 17
  (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two oracle
  runs) records the same crash in all four records (`L2 case=null-phdc crashed code=c0000005 at=d3d9.dll+6b6a8` in
  WIN-oprobe-r17a-x64-x86_64.txt). So no title passes NULL, and our answer stays as our own choice. Microsoft's
  sentence, "D3DERR_INVALIDCALL is returned if the argument is invalid", does not describe what Windows does here
  (amended 12 Nov 2026 from Windows run 10: the bullet stood under the MS tag)] - the surface is locked, or it is a
  level of a texture or cube texture of which any level or face is locked. [MS: "IDirect3DSurface9::GetDC will fail
  if the surface is already locked. If the surface is a member of a mipmap or cubemap, IDirect3DSurface9::GetDC
  fails if any other mipmap or cubemap member is locked"] - a context is already out on the surface, or on any other
  level or face of its texture. [MS: "Only one device context per surface can be returned at a time"; for the other
  levels, from the sentence above and "IDirect3DSurface9::GetDC causes an implicit lock"] - the surface could not be
  locked: a level of a default-pool texture that is not dynamic, a render target that was not created lockable, a
  depth buffer in a format that is not lockable. [MS: "IDirect3DSurface9::GetDC fails on render targets unless they
  were created lockable"; "IDirect3DSurface9::GetDC will fail on default pool (D3DPOOL_DEFAULT) surfaces unless they
  are dynamic (D3DUSAGE_DYNAMIC) or are lockable render targets", said of surfaces not created with
  `CreateOffscreenPlainSurface`] - the surface is multisampled. [WIN+WARP, Windows run 10, step L2, for a
  multisampled render target: `L2 case=rt-2-samples getdc=8876086c dc=untouched`, the same for `rt-4-samples`. It
  also follows from the sentence above if a multisampled render target is never lockable (MS
  "IDirect3DDevice9::CreateRenderTarget": "The creation of lockable, multisampled render targets is not supported");
  a multisampled back buffer is MS-11's question]
- OL-3a. A `D3DPOOL_SCRATCH` surface, an offscreen plain surface or a level of a texture, in whatever format, is
  refused by `GetDC` with `D3DERR_INVALIDCALL`, and `*phdc` is not written (amended 12 Nov 2026 from Windows run 10:
  the text that stood here said that a scratch surface in a format of OL-2 returns a context, which the retained
  build answered; the record replaces it, and the rule follows Microsoft, as its own clause provided). [WIN+WARP,
  Windows run 10, step L2: `off-scratch=getdc:8876086c,dc:untouched` and `tex-scratch=getdc:8876086c,dc:untouched`
  on all 28 format lines, and `L2 case=dc-out obj=off-scratch getdc=8876086c`; MS: "IDirect3DSurface9::GetDC will
  fail on D3DPOOL_SCRATCH surfaces"]
- OL-4. While a context is out on a surface (from `GetDC`'s success to `ReleaseDC`'s): `LockRect` on that surface,
  and on every level and face of its texture (but see below), returns `D3DERR_INVALIDCALL`. [MS: "When a device
  context is outstanding on a surface, the application may not call these methods", which lists
  `IDirect3DCubeTexture9::LockRect`, `IDirect3DSurface9::LockRect` and `IDirect3DTexture9::LockRect`; the HRESULT:
  WIN+WARP, Windows run 10, step L2, `lock=8876086c` and `other-lock=8876086c` on every `case=dc-out` line] The
  first `UnlockRect` on the surface returns `D3D_OK`, also on a cube face and an offscreen surface, where OL-1 would
  otherwise answer `D3DERR_INVALIDCALL`; the context stays valid and only `ReleaseDC` ends it. A second `UnlockRect`
  on the surface is answered as OL-1 answers a surface that is not locked: `D3D_OK` on a level of a 2D texture,
  `D3DERR_INVALIDCALL` on a system-memory offscreen plain surface and on a cube face. On a default-pool offscreen
  plain surface the second `UnlockRect` stays NEEDS-SOURCE, retained `D3D_OK`: WARP answers `D3DERR_INVALIDCALL`
  (the `obj=off-default` line below), the memory is the driver's, and a GPU record decides. (Amended 12 Nov 2026
  from Windows run 10: the text that stood here said that `UnlockRect` on any of them returns `D3D_OK` and changes
  nothing, however often; the record replaces the retained answer for the second call, outside the default pool.)
  [WIN+WARP, Windows run 10, step L2: `L2 case=dc-out obj=off-systemmem getdc=00000000 lock=8876086c unlock=00000000
  unlock=8876086c gdi=ok release=00000000 release=8876086c lock=00000000 px11=00102030 unlock=00000000`; `L2
  case=dc-out obj=off-default getdc=00000000 lock=8876086c unlock=00000000 unlock=8876086c gdi=ok ...`, which is
  WARP's; `L2 case=dc-out obj=cube-managed getdc=00000000 lock=8876086c unlock=00000000 unlock=8876086c
  other-lock=8876086c other-unlock=00000000 gdi=ok ...`; `L2 case=dc-out obj=tex-managed getdc=00000000
  lock=8876086c unlock=00000000 unlock=00000000 other-lock=8876086c other-unlock=00000000 gdi=ok ...`. Microsoft's
  list has no unlock method] On another level or face of the texture, through its surface: `LockRect` returns
  `D3DERR_INVALIDCALL`, an `UnlockRect` returns `D3D_OK`, and after it `LockRect` and `UnlockRect` there return
  `D3D_OK` while the context on the first surface is still out; one more `UnlockRect` there is answered as OL-1
  answers through a surface (`D3D_OK` on a level of a 2D texture, `D3DERR_INVALIDCALL` on a cube face). GDI still
  draws on the first surface and `ReleaseDC` succeeds. (Amended 13 Nov 2026 from Windows run 17: the text that stood
  here said that `LockRect` on every level and face returns `D3DERR_INVALIDCALL` while a context is out, and left a
  second unlock there unspecified.) [WIN+WARP, Windows run 17
  (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two oracle
  runs), step L2: `L2 case=dc-out obj=tex-managed getdc=00000000 lock=8876086c unlock=00000000 unlock=00000000
  other-via=surface other-lock=8876086c other-unlock=00000000 other-lock=00000000 other-unlock=00000000
  other-unlock=00000000 gdi=ok release=00000000 ...`, the same for `obj=tex-systemmem`, and for `obj=cube-managed`
  with `other-unlock=8876086c` last; the two pools' memory is the runtime's] After those calls the first surface's
  own `LockRect` still returns `D3DERR_INVALIDCALL`, through its `IDirect3DSurface9` and through the texture's or
  cube texture's `LockRect`. Through `IDirect3DTexture9`'s or `IDirect3DCubeTexture9`'s `LockRect` and `UnlockRect`
  the other level or face answers the five calls as through its surface, except that the last `UnlockRect` of a cube
  face is `D3D_OK`, as OL-1 answers through the cube texture outside the default pool. (Amended 13 Nov 2026 from
  Windows run 20: the text that stood here left the first surface's lock after these calls, and the calls through
  the texture interfaces, not specified.) [WIN+WARP, Windows run 20
  (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and WIN-oprobe-r20b-arm64-<arch>.txt, two oracle
  runs), step L2: `L2 case=dc-out-more obj=cube-managed via=cube getdc=00000000 other-lock=8876086c
  other-unlock=00000000 other-lock=00000000 other-unlock=00000000 other-unlock=00000000 first-lock=8876086c
  first-lock-via-surface=8876086c gdi=ok release=00000000`, against `other-unlock=8876086c` last on the
  `via=surface` line; for `obj=tex-managed` and `obj=tex-systemmem` the `via=texture` and `via=surface` lines have
  the same five values and `first-lock=8876086c`; the memory is the runtime's] The other calls Microsoft lists
  (`ColorFill`, `StretchRect`, `UpdateSurface`, `UpdateTexture`, `Present` on the surface's swap chain) are not
  specified: Microsoft says the application "may not call" them and gives no result, and the build does not test for
  a context there.
- OL-6. `ReleaseDC` succeeds (`D3D_OK`) only on the surface whose `GetDC` returned the handle, with that handle; what
  GDI drew is then the surface's content, as after a lock and unlock of the whole surface. With another handle, on
  another level of the same texture, or on a surface with no context out, it returns `D3DERR_INVALIDCALL` and an
  outstanding context stays out. [MS "IDirect3DSurface9::ReleaseDC": "This method will release only the device context
  returned by IDirect3DSurface9::GetDC. Otherwise, this method will fail"; "D3DERR_INVALIDCALL is returned if the
  argument is invalid"]
- OL-5. `IDirect3DTexture9::AddDirtyRect` and `IDirect3DCubeTexture9::AddDirtyRect`. NULL returns `D3D_OK`. [MS
  "IDirect3DTexture9::AddDirtyRect": "Specifying NULL expands the dirty region to cover the entire texture"] A
  rectangle returns `D3D_OK` when 0 <= left < right <= the width of level 0 and 0 <= top < bottom <= the height of
  level 0, and `D3DERR_INVALIDCALL` otherwise: empty, inverted, a negative edge, or past level 0. [For the refusals:
  WIN+WARP, Windows run 10, step L3, whose 17 columns are NULL, four rectangles inside the 16 x 8 level 0 and twelve
  that are empty, inverted, negative or past it: `L3 kind=tex pool=managed
  hr=00000000,00000000,00000000,00000000,00000000,8876086c,8876086c,... locked: inside=00000000 past=8876086c` (the
  twelve are all `8876086c`), the same values in the four other pools of the step. Microsoft says only "If the
  method fails, the return value can be D3DERR_INVALIDCALL" and "dirty regions are only recorded for level zero of a
  texture"] The pool and usage of the texture do not change the answer, nor does a lock in progress. The cube form
  looks at `FaceType`: a value above 5 returns `D3DERR_INVALIDCALL`, for NULL and for every rectangle (amended 12
  Nov 2026 from Windows run 10: the text that stood here said that the cube form does not look at `FaceType` and
  answers a value above 5 as a face, which the retained build did; the record replaces it). [WIN+WARP, step L3: `L3
  kind=cube pool=managed face=6 null=8876086c rect(0,0,16,16)=8876086c rect(0,0,17,16)=8876086c
  rect(4,4,4,8)=8876086c rect(-1,0,4,4)=8876086c`, the same for `face=7` and `face=2147483647` and in the four other
  pools, against `L3 kind=cube pool=managed face=5 null=00000000 rect(0,0,16,16)=00000000 rect(0,0,17,16)=8876086c
  ...`]
- OL-5a. `IDirect3DVolumeTexture9::AddDirtyBox` returns `D3D_OK` for NULL and for a box with 0 <= left < right <=
  the width, 0 <= top < bottom <= the height and 0 <= front < back <= the depth of level 0, and `D3DERR_INVALIDCALL`
  for every other box: empty, inverted in any direction, or past level 0, as OL-5 does for rectangles. The pool does
  not change the answer. (Amended 12 Nov 2026 from Windows run 10: the text that stood here said that every box,
  valid or not, returns `D3D_OK`, which the retained build answered; the record replaces it.) [MS
  "IDirect3DVolumeTexture9::AddDirtyBox" for NULL; WIN+WARP, Windows run 10, step L3, whose columns are NULL, the
  whole 8 x 8 x 4 level, its first texel, and six boxes that are empty, inverted in x, inverted in depth, past the
  right edge, past the back or wholly outside: `L3 kind=vol pool=managed
  hr=00000000,00000000,00000000,8876086c,8876086c,8876086c,8876086c,8876086c,8876086c`, the same in the four other
  pools. A box whose left edge is -1 (`D3DBOX` holds UINTs, so 4294967295) is `D3DERR_INVALIDCALL` as well: Windows
  run 17 (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two
  oracle runs), step L3, the tenth value of the five `kind=vol` lines, for example `L3 kind=vol pool=managed
  hr=00000000,00000000,00000000,8876086c,8876086c,8876086c,8876086c,8876086c,8876086c,8876086c` (amended 13 Nov 2026
  from Windows run 17: the text that stood here said that a box with a negative edge is not among the record's boxes
  and is taken with OL-5's rectangles)]
- OL-5b. What a dirty region does. `UpdateTexture` copies the dirty region of the source and nothing else (but for
  the bound on rectangles below): a texel of the destination outside it keeps what it held. A lock of the level
  without `D3DLOCK_NO_DIRTY_UPDATE` or `D3DLOCK_READONLY` makes it dirty, `AddDirtyRect` adds its rectangle or, with
  NULL, the whole texture, and a successful `UpdateTexture` leaves the source clean. So bytes written under
  `D3DLOCK_NO_DIRTY_UPDATE` reach the destination only after an `AddDirtyRect` that covers them, and `UpdateTexture`
  from a clean source changes nothing. (Amended 12 Nov 2026 from Windows run 10: the text that stood here said that
  `UpdateTexture` copies every level it copies in full, whatever the dirty regions are, also after
  `D3DLOCK_NO_DIRTY_UPDATE` locks with no `AddDirtyRect`, as our own choice; the record replaces the retained
  answer.) [WIN+WARP, Windows run 10, step S4, an 8 x 8 source in system memory, each pixel sampled from the
  destination: `S4 dirty: red-locked update=00000000 px=ffff0000 clean update=00000000 px=ffff0000
  blue-locked-no-dirty-update update=00000000 px=ffff0000 adddirty(0,0,4,4)=00000000 update=00000000
  px-inside=ff0000ff px-outside=ffff0000 adddirty(null)=00000000 update=00000000 px=ff0000ff`, and the same values
  on the Direct3D 9Ex device (`XS4`). Dirty regions are the runtime's, so WARP is enough. Microsoft allows more, "It
  is not guaranteed that only those bytes marked dirty will be copied" (MS "IDirect3DDevice9::UpdateTexture"); the
  rule follows what Windows does] The dirty region is the union of the rectangles added: two rectangles are copied
  as two, and a texel inside their bounding rectangle but in neither keeps what it held. A lock of level 0 with a
  rectangle, without `D3DLOCK_NO_DIRTY_UPDATE` and `D3DLOCK_READONLY`, makes that rectangle dirty and nothing else.
  Of a lower level the part that corresponds to the dirty region is copied, and only that part. (Amended 13 Nov 2026
  from Windows run 17: the text that stood here made the last clause our own and left the first two unspecified.)
  [WIN+WARP, Windows run 17 (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and
  WIN-oprobe-r17b-arm64-<arch>.txt, two oracle runs), step S4, an 8 x 8 system-memory source made red and copied,
  then written blue under `D3DLOCK_NO_DIRTY_UPDATE` (in `rect-lock`, green through the rectangle lock), each pixel
  sampled from the default-pool destination: `S4 two-rects: ... adddirty(0,0,4,4)=00000000
  adddirty(4,4,8,8)=00000000 update=00000000 first=ff0000ff second=ff0000ff between=ffff0000,ffff0000`; `S4
  rect-lock: ... lock(4,4,8,8)=00000000 update=00000000 inside=ff00ff00 outside=ffff0000`; `S4 two-levels: ...
  adddirty(0,0,4,4)=00000000 update=00000000 l0-inside=ff0000ff l0-outside=ffff0000 l1-inside=ff0000ff
  l1-outside=ffff0000`, level 1 copied at a texel inside the part that corresponds to the rectangle and not at one
  outside it; the same three lines on the Direct3D 9Ex device (`XS4`). Dirty regions are the runtime's] From 32
  rectangles added since the last copy, the texture is dirty as a whole: the next `UpdateTexture` copies every
  texel, those between and beyond the rectangles included, as after `AddDirtyRect(NULL)`; every `AddDirtyRect` still
  returns `D3D_OK`, and the source is clean after the copy. Two rectangles are kept apart (above). For 3 to 31
  rectangles Windows' answer is not recorded: an implementation may keep them apart, merge them into their bounding
  rectangle or mark the texture dirty as a whole. A merge may change only texels outside every rectangle added: such
  a texel takes the source's value instead of keeping the destination's, which is visible only where the two differ
  (the application wrote the source there under `D3DLOCK_NO_DIRTY_UPDATE` or outside a lock, (c), or changed the
  destination after the last copy by rendering into it, `ColorFill`, `StretchRect` or an `UpdateTexture` from
  another source); a lower level likewise takes the source's part that corresponds to the merged rectangle. It may
  not change the texels inside the rectangles added and their lower-level parts, the HRESULT of any `AddDirtyRect`
  or `UpdateTexture`, or the dirty state after a successful `UpdateTexture`. (Amended 13 Nov 2026 from Windows run
  24: the text that stood here let an implementation keep a limit of its own and merge past it, Windows' bound not
  recorded; retained: the kept build keeps 64 rectangles per face apart and past them merges them into their
  bounding rectangle, which differs from Windows from 32 rectangles on: from 32 to 64 it copies only the rectangles,
  and past 64 nothing beyond their bounding rectangle, where Windows copies the whole level.) [WIN+WARP, Windows run
  24 (docs/specs/probes/no/records/WIN-oprobe-r24a-x64-<arch>.txt and WIN-oprobe-r24b-arm64-<arch>.txt, two oracle
  runs), step S4, a 64 x 64 source written blue under `D3DLOCK_NO_DIRTY_UPDATE` after a red copy and n single-texel
  rectangles at (2i, 2j): `S4 many-rects n=32: red-locked update=00000000 adddirty-first-fail=none update=00000000
  inside-blue=32/32 between-blue=31/31 outside-box-blue=4033/4033 second-update=00000000 changed-after-second=0`,
  every texel blue for n = 64, 65, 128, 256 and 1024 as well (`outside-box-blue=127/127` at 1024) and on the
  Direct3D 9Ex device (`XS4`), against `S4 many-rects n=1: ... inside-blue=1/1 between-blue=0/0
  outside-box-blue=0/4095` and run 17's two rectangles kept apart (`S4 two-rects: ... between=ffff0000,ffff0000`).
  Microsoft allows the copy: "It is not guaranteed that only those bytes marked dirty will be copied" (MS
  "IDirect3DDevice9::UpdateTexture (d3d9helper.h)"); dirty regions are the runtime's. Recorded for one-level 2D
  textures; the other levels, and the face of a cube texture, are taken with them. For 3 to 31 rectangles
  NEEDS-SOURCE: a later run of `S4 many-rects` with n = 3 to 31 decides, WIN+WARP is enough] A lock of level 0 with
  a rectangle, without `D3DLOCK_NO_DIRTY_UPDATE` and `D3DLOCK_READONLY`, counts as one rectangle added; a lock of a
  lower level counts as none ((b)). (Added 13 Nov 2026; the text that stood here counted rectangles without saying
  whether a rectangle lock is one.) [NEEDS-SOURCE for the count. retained: the section O lane's reading, one
  rectangle per such lock. That the lock adds its rectangle to the dirty region is recorded and is Microsoft's
  (Windows run 24 (docs/specs/probes/no/records/WIN-oprobe-r24a-x64-<arch>.txt and WIN-oprobe-r24b-arm64-<arch>.txt,
  two oracle runs), step S4: `S4 rect-lock: red-locked update=00000000 lock(4,4,8,8)=00000000 update=00000000
  inside=ff00ff00 outside=ffff0000`; MS "IDirect3DTexture9::AddDirtyRect (d3d9helper.h)": "Dirty regions are
  automatically recorded when IDirect3DTexture9::LockRect is called without D3DLOCK_NO_DIRTY_UPDATE or
  D3DLOCK_READONLY"), but no record takes more than one rectangle lock between two copies or mixes one with
  `AddDirtyRect`, and Microsoft gives no count, so whether it counts toward the 32 is not shown. A later run of `S4
  many-rects` with 31 `AddDirtyRect` calls and one rectangle lock, and with 32 rectangle locks, each looking for the
  whole copy, decides; WIN+WARP is enough] Which texels of a lower level correspond to a rectangle whose edges are
  not multiples of 2^n is not recorded and not specified. (Amended 13 Nov 2026, LIC-O-9: the text that stood here
  named `D3DLOCK_NO_DIRTY_UPDATE` only; cases (a) to (c) are added.) [MS "IDirect3DTexture9::AddDirtyRect
  (d3d9helper.h)": "Dirty regions are automatically recorded when IDirect3DTexture9::LockRect is called without
  D3DLOCK_NO_DIRTY_UPDATE or D3DLOCK_READONLY"; the same sentence for the cube texture's `LockRect` on
  "IDirect3DCubeTexture9::AddDirtyRect (d3d9helper.h)"; MS "D3DLOCK": "By default, a lock on a resource adds a dirty
  region to that resource. This option prevents any changes to the dirty state of the resource", of
  `D3DLOCK_NO_DIRTY_UPDATE`] (a) A new texture. Every face of a texture that was never the source of an
  `UpdateTexture` is dirty as a whole, so its first `UpdateTexture` copies every level of every face, also bytes
  written under `D3DLOCK_NO_DIRTY_UPDATE`. [MS "IDirect3DDevice9::UpdateTexture (d3d9helper.h)":
  "IDirect3DDevice9::UpdateTexture retrieves the dirty portions of the texture by calculating what has been
  accumulated since the last update operation", which does not say what a texture that has had no update holds;
  WIN+WARP, Windows run 20 (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and
  WIN-oprobe-r20b-arm64-<arch>.txt, two oracle runs), step S4, a new system-memory source whose only lock writes
  blue under `D3DLOCK_NO_DIRTY_UPDATE`, copied to a destination made red by an earlier update: `S4 new-source:
  other-red update=00000000 px=ffff0000 first-lock-blue-no-dirty-update update=00000000 px=ff0000ff`, the same on
  the Direct3D 9Ex device (`XS4`). Recorded for level 0 of a 2D texture, the other levels and faces taken with it;
  dirty regions are the runtime's. (Amended 13 Nov 2026 from Windows run 20: the text that stood here was
  NEEDS-SOURCE, retained; the record confirms the retained answer.)] (b) A lock of a level n >= 1, whole or with a
  rectangle, makes nothing dirty: an `UpdateTexture` after it copies nothing written under
  `D3DLOCK_NO_DIRTY_UPDATE`, neither on that level nor on level 0. (Amended 13 Nov 2026 from Windows run 20: the
  text that stood here said that such a lock makes a region of its face dirty, held for level 0, and retained that a
  whole-level lock makes its whole face dirty, every level of it.) [MS "IDirect3DDevice9::UpdateTexture
  (d3d9helper.h)": "For performance reasons, dirty regions are only recorded for level zero of a texture", beside
  the same page's "Dirty regions are automatically recorded when LockRect or IDirect3DVolumeTexture9::LockBox is
  called without D3DLOCK_NO_DIRTY_UPDATE or D3DLOCK_READONLY", which the record shows to hold for level 0 only;
  WIN+WARP, Windows run 20 (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and
  WIN-oprobe-r20b-arm64-<arch>.txt, two oracle runs), step S4, a two-level source made red and copied, both levels
  then written blue under `D3DLOCK_NO_DIRTY_UPDATE`, and level 1 alone locked with flags 0, nothing written: `S4
  level1-only lock=whole: red-locked update=00000000 lock-l1=00000000 update=00000000 l0-inside=ffff0000
  l0-outside=ffff0000 l1-inside=ffff0000 l1-outside=ffff0000`, the same for `lock=(2,2,4,4)` and on the Direct3D 9Ex
  device (`XS4`). Recorded for 2D textures; a cube face's levels are taken with them. Dirty regions are the
  runtime's] (c) Application memory (OM-6, with `VMMATE_D3D9_COMPAT`). A texture on application memory follows OL-5b
  as every system-memory texture does: bytes the application writes into the memory outside a lock make nothing
  dirty, and reach the destination after an `AddDirtyRect` that covers them. A lock of level 0 that covers them is
  taken to do the same, by OL-5b's lock clause. [NEEDS-SOURCE for the lock. retained: the kept build copies such a
  texture whole at every `UpdateTexture`. No record locks an application-memory source after such a write; the case
  of (c) below with a lock of level 0 in place of `AddDirtyRect(NULL)` decides, WIN+WARP is enough] Without the
  switch the texture has memory of its own (OM-6a) and OL-5b applies to it as to every system-memory texture.
  (Amended 13 Nov 2026 from Windows run 20: the text that stood here retained that such a texture is copied as a
  whole at every `UpdateTexture`, so that bytes written outside a lock reach the destination.) [Microsoft names the
  ways to dirty a texture, "You can dirty a portion of a texture by locking it, or by calling one of the following
  methods" (MS "IDirect3DDevice9::UpdateTexture (d3d9helper.h)"), and no write outside a lock is among them, but the
  same page allows more: "It is not guaranteed that only those bytes marked dirty will be copied"; WARP copies the
  dirty region only: WIN+WARP, Windows run 20 (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and
  WIN-oprobe-r20b-arm64-<arch>.txt, two oracle runs), step XS4, a 16 x 16 `X8R8G8B8` system-memory texture on a 64
  KiB block of the probe's, filled red through a lock and copied, then blue written into the block: `XS4 app-memory:
  create=00000000 red-locked update=00000000 px=ffff0000 app-write-blue update=00000000 px=ffff0000
  adddirty(null)=00000000 update=00000000 px=ff0000ff`. Dirty regions are the runtime's]

### O.4 `StretchRect`, `UpdateTexture` and format conversion

- OS-1. Pools and surface kinds of `IDirect3DDevice9::StretchRect`. Both surfaces must be in `D3DPOOL_DEFAULT`. [MS
  "IDirect3DDevice9::StretchRect": "The source and destination surfaces must be created in the default memory pool"]
  The kinds: RT = a render-target surface, a back buffer, or a level of a texture or cube texture created with
  `D3DUSAGE_RENDERTARGET` (Microsoft's "RT" and "RT texture" columns, which answer alike on a Direct3D 9 driver); T =
  a level of a texture or cube texture with no bind usage; OP = an offscreen plain surface; DS = a depth-stencil
  surface; DT = a level of a texture created with `D3DUSAGE_DEPTHSTENCIL`. Our device reports
  `D3DDEVCAPS2_CAN_STRETCHRECT_FROM_TEXTURES` (0x10). The answers (yes = the copy is made if OS-2 and OS-3 pass; every
  "no" is `D3DERR_INVALIDCALL`, the method's only failure value):

| Source \ destination | T | RT | OP | DS | DT |
|---|---|---|---|---|---|
| T | no | yes | no | no | no |
| RT | no | yes | no | no | no |
| OP | no | yes | yes for a copy, no for a stretch (amended 12 Nov 2026, run 10) | no | no |
| DS | no | no | no | yes | no |
| DT | no | no | no | no | no |

  [MS, same page, tables "Direct3D 9 Driver (no stretching)" and "Direct3D 9 Driver (stretching)" for the first
  three rows and columns, with "If the source or destination surface is a texture surface (or a cube texture
  surface), you must use a Direct3D 9 driver that supports D3DDEVCAPS2_CAN_STRETCHRECT_FROM_TEXTURES"; for depth,
  "The source and destination surfaces must be plain depth stencil surfaces (not textures)"] OP to OP is "yes" for a
  copy, of the whole surface or between rectangles of one size, and `D3DERR_INVALIDCALL` when the copy stretches,
  with any filter, as Microsoft's stretching table says (amended 12 Nov 2026 from Windows run 10: the text that
  stood here said that OP to OP is "yes" whether or not the copy stretches, which the retained build answered; the
  record replaces it). [WIN+WARP, Windows run 10, step S1, with the caps bit reported (`# S1 DevCaps2=0000007f
  (CAN_STRETCHRECT_FROM_TEXTURES=1); ...`): `S1 mode=stretch src=OP dst: T=8876086c RT=00000000 RTT=00000000
  OP=8876086c DS=8876086c DT=- BB=00000000 CRT=00000000`, the same for `mode=stretch-linear`, against `S1 mode=copy
  src=OP dst: T=8876086c RT=00000000 RTT=00000000 OP=00000000 DS=8876086c DT=- BB=00000000 CRT=00000000` and the
  same for `mode=copy-part`. Every other cell the record holds agrees with the table; the DT row and column are not
  recorded, because WARP creates no depth texture. Microsoft's Windows Vista text ("the only remaining restriction
  is that the render target must have been created with render-target usage ... lifted if you are doing a simple
  copy (where the source and dest are the same format, same size and there are no sub-rectangles)", MS "Feature
  Summary (Direct3D 9 for Windows Vista)", StretchRect Improvements) is narrower than the record, in which the
  sub-rectangle copy passes] A device without the caps bit would answer "no" for the T row; ours always has it.
- OS-1a. Microsoft's further restrictions that this section does not turn into answers (not specified; WP-48 step 1
  records each): a stretch between rectangles of one surface; a compressed format at either end of a stretch; a depth
  copy that is not the whole surface, changes size or format, or is made between `BeginScene` and `EndScene`; a source
  and destination of different formats beyond what OS-5 offers.
- OS-2. Filter and rectangles. `Filter` must be `D3DTEXF_NONE` (0), `D3DTEXF_POINT` (1) or `D3DTEXF_LINEAR` (2);
  every other value, `D3DTEXF_ANISOTROPIC` (3) and the two quad filters (6, 7) among them, returns
  `D3DERR_INVALIDCALL`. [MS, same page: "Allowable values are D3DTEXF_NONE, D3DTEXF_POINT, or D3DTEXF_LINEAR"]
  `NONE` and `POINT` take the nearest source texel and `LINEAR` interpolates. A NULL rectangle is the whole surface.
  [MS: "A NULL for this parameter causes the entire source surface to be used", and the same for the destination] A
  source or destination rectangle that is empty or inverted (left >= right or top >= bottom) or reaches past its
  surface (right > width or bottom > height) or has a negative left or top returns `D3DERR_INVALIDCALL`, and nothing
  is copied (amended 12 Nov 2026 from Windows run 10: the text that stood here said that a negative left or top is
  taken as 0 before that test, which the retained build did; the record replaces it). [WIN+WARP, Windows run 10,
  step S2: `S2 rect=past-right (16,0,33,16) RT-RT-src=8876086c RT-RT-dst=8876086c RT-RT-both=8876086c
  OP-OP-src=8876086c OP-OP-dst=8876086c OP-RT-src=8876086c`, the same six values for the empty, inverted and outside
  rectangles and for `S2 rect=negative-left (-8,0,8,16) ...`, `negative-top`, `negative-both` and `all-negative`;
  `S2 negative-left pixels: hr=8876086c x0=ff00ff00 x7=ff00ff00 x8=ff00ff00 x15=ff00ff00 x16=ff00ff00`, the
  destination still green. The runtime checks rectangles before the driver sees the call]
- OS-3. Multisampling. A multisampled source render target is resolved (downsampled), and the result is what is
  copied, also when the copy scales or changes format. [MS, same page: "If the source rendertarget is multisampled,
  this results in downsampling the source rendertarget" for the copy; for scaling and conversion in the same call,
  WIN+WARP, Windows run 10, step S3, where WARP agrees with the retained answer: `S3 samples=4 source: ms (red) to
  RT-copy=00000000,px:ffff0000 RT-part=00000000 RT-half-size-none=00000000,px:ffff0000
  RT-half-size-linear=00000000,px:ffff0000 RT-R5G6B5=00000000 ...`. Windows run 17
  (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two oracle
  runs), step S3, with a source red in its left half and green in its right: `S3 samples=4 source: ms (red|green) to
  RT-copy=00000000,px:ff00ff00,seam:ffff0000,ff00ff00 ...
  RT-half-size-linear=00000000,px:ff00ff00,seam:ffff0000,ff00ff00`, the same for 2 and 8 samples: at full and at
  half size the two pixels beside the middle of the sampled row are red and green, and the centre is green. The seam
  lies on a pixel edge, so the order of resolve and scale is not shown (amended 13 Nov 2026 from Windows run 17: the
  text that stood here cited run 10's one-colour source only, which shows that the call succeeds and which colour
  arrives)] With `D3DTEXF_NONE` that order gives a destination pixel that covers the seam the resolved colour of one
  source pixel. [NEEDS-SOURCE. retained: the order above. WARP answers otherwise: Windows run 20
  (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and WIN-oprobe-r20b-arm64-<arch>.txt, two oracle
  runs), step S3, on a 25 x 25 destination whose pixel 12 covers source x = 15.36 to 16.64: `S3 samples=4 source: ms
  (red|green) to ... RT-25-none=00000000,px:ff808000,seam:ffff0000,ff808000
  RT-25-linear=00000000,px:ff808000,seam:ffff0000,ff808000`, the same for 2 and 8 samples, so pixel 12 is half red
  and half green with either filter. The record cannot tell whether WARP scales the samples before it resolves them
  or filters linearly where `D3DTEXF_NONE` is asked; what `StretchRect` writes is the driver's, so a GPU record
  decides (added 13 Nov 2026 from Windows run 20)] `StretchRect` with a depth format at either end returns
  `D3DERR_INVALIDCALL` when either surface is multisampled. [NEEDS-SOURCE. retained. WARP answers otherwise: `S3
  samples=4 depth: DS-DS=00000000 ms-to-DS=00000000 DS-to-ms=00000000 ms-to-ms=00000000`, the same for 2 and 8
  samples. A driver answer, so a GPU record decides] A multisampled colour destination is accepted. [WIN+WARP, step
  S3, where WARP agrees: `S3 samples=4 destination: ms from RT-copy=00000000 RT-stretch=00000000 OP-copy=00000000
  back-to-RT=00000000`]
- OS-4. `IDirect3DDevice9::UpdateTexture` accepts exactly a source in `D3DPOOL_SYSTEMMEM` and a destination in
  `D3DPOOL_DEFAULT`; each of the other 15 pool pairs returns `D3DERR_INVALIDCALL`, a scratch or managed source
  included. [MS "IDirect3DDevice9::UpdateTexture": "The source texture must be in system memory (D3DPOOL_SYSTEMMEM)";
  "The destination texture must be in the D3DPOOL_DEFAULT memory pool"; "If the method fails, the return value can be
  D3DERR_INVALIDCALL"]
- OS-5. `IDirect3D9::CheckDeviceFormatConversion`. An `Adapter` of 1 or more returns `D3DERR_INVALIDCALL`, as in
  OF-1. `DeviceType` is looked at: `D3DDEVTYPE_SW` (3) returns `D3DERR_NOTAVAILABLE` where `HAL` returns `D3D_OK`:
  recorded for `X8R8G8B8` to `A8R8G8B8`, taken for every such pair. (Amended 12 Nov 2026 from Windows run 10: the
  text that stood here said that `Adapter` and `DeviceType` are not looked at, which the retained build answered;
  the record replaces it, and for the adapter the rule follows Microsoft, as its own clause provided.) [MS: "This
  method returns D3DERR_INVALIDCALL when this value equals or exceeds the number of display adapters in the system";
  WIN+WARP, Windows run 10, step F4: `F4 adapter=1 src=X8R8G8B8 dst=A8R8G8B8 hr=8876086c`, as all 26 lines of
  adapter 1, against `F4 adapter=0 src=X8R8G8B8 dst=A8R8G8B8 hr=00000000`; `F4 adapter=0 devtype=3 src=X8R8G8B8
  dst=A8R8G8B8 hr=8876086a`] `D3DDEVTYPE_REF` (2) and `D3DDEVTYPE_NULLREF` (4) answer as `HAL`; the values 0 and 5,
  which are no member of `D3DDEVTYPE`, return `D3DERR_INVALIDDEVICE` (0x8876086B), where `CheckDeviceFormat` returns
  `D3DERR_INVALIDCALL` (OF-1a). (Amended 13 Nov 2026 from Windows run 17: the text that stood here retained that
  they answer as `HAL`.) [WIN+WARP, Windows run 17 (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and
  WIN-oprobe-r17b-arm64-<arch>.txt, two oracle runs), step F4: `F4 adapter=0 devtype=0 src=X8R8G8B8 dst=A8R8G8B8
  hr=8876086b`, `F4 adapter=0 devtype=2 src=X8R8G8B8 dst=A8R8G8B8 hr=00000000`, the same for `devtype=4`, and
  `hr=8876086b` for `devtype=5`. Microsoft's page names `D3DERR_INVALIDCALL` for a failure ("If the method fails,
  the return value is D3DERR_INVALIDCALL", MS "IDirect3D9::CheckDeviceFormatConversion (d3d9helper.h)"); the record
  holds another value, and an argument check is the runtime's] The values 6 and up, `D3DDEVTYPE_FORCE_DWORD`
  (0x7FFFFFFF) among them, return `D3DERR_INVALIDDEVICE` as well. (Amended 13 Nov 2026 from Windows run 20: the text
  that stood here retained that they answer as `HAL`.) [WIN+WARP, Windows run 20
  (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and WIN-oprobe-r20b-arm64-<arch>.txt, two oracle
  runs), step F4: `F4 adapter=0 devtype=6 src=X8R8G8B8 dst=A8R8G8B8 hr=8876086b`, the same for 7, 2147483647 and
  2147483648; an argument check is the runtime's] - A source format equal to the target format returns `D3D_OK`
  whatever the value is: a format the device does not offer (`YUY2`), a depth format, a value that is no format at
  all (200); only `D3DFMT_UNKNOWN` to `D3DFMT_UNKNOWN` is not: it returns `D3DERR_INVALIDCALL`. [WIN+WARP, Windows
  run 10, step F4, where WARP agrees with the retained answer: `F4 adapter=0 src=200 dst=200 hr=00000000`, the same
  for `L8`, `DXT1`, `YUY2`, `D24S8` and `XXXX`, and `F4 adapter=0 src=UNKNOWN dst=UNKNOWN hr=8876086c`] - Otherwise
  the answer is `D3D_OK` when the source is a format of table O-1's rows a to i (without the switch rows of OF-5,
  OF-7 and OF-8) or the `NULL` FOURCC (retained; no source covers it) and the target is one of `A8R8G8B8`,
  `X8R8G8B8`, `R5G6B5`, `X1R5G5B5`, `A1R5G5B5` and `A2R10G10B10`; `D3DERR_NOTAVAILABLE` in every other case.
  `D3DFMT_UNKNOWN` on either side returns `D3DERR_INVALIDCALL` (amended 12 Nov 2026 from Windows run 10: the text
  that stood here counted it among the `D3DERR_NOTAVAILABLE` cases; `F4 adapter=0 src=UNKNOWN dst=X8R8G8B8
  hr=8876086c` and `F4 adapter=0 src=X8R8G8B8 dst=UNKNOWN hr=8876086c`). [MS
  "IDirect3D9::CheckDeviceFormatConversion": "The method will return D3DERR_NOTAVAILABLE when the hardware does not
  support conversion between the two formats"; the six targets are a subset of the page's 13 target formats; OWN for
  the choice, a device capability] The source set is wider than Microsoft's ("The source format must be a FOURCC
  format or a valid back buffer format"): `L8` to `X8R8G8B8` is `D3D_OK` today. [NEEDS-SOURCE. retained. Windows run
  10, step F4, shows that the runtime does not enforce Microsoft's source sentence: WARP accepts a source that is
  neither a FOURCC nor a back buffer format (`F4 adapter=0 src=A16B16G16R16F dst=X8R8G8B8 hr=00000000`) and refuses
  FOURCC sources (`F4 adapter=0 src=YUY2 dst=X8R8G8B8 hr=8876086a`, the same for `UYVY` and `DXT1`). WARP's own set
  has no `L8` source (`F4 adapter=0 src=L8 dst=X8R8G8B8 hr=8876086a`) and no `NULL` source, and has targets beyond
  our six (`F4 adapter=0 src=X8R8G8B8 dst=A8B8G8R8 hr=00000000`). The record does not show whether the runtime or
  the driver makes these answers, so the sets stay ours, and a GPU record decides]

### O.5 Memory layout: pitch, levels, faces, application memory

These rules describe the memory a lock returns in the managed, system-memory and scratch pools, which the Direct3D 9
runtime owns. In the default pool (dynamic textures, offscreen plain surfaces, lockable render targets and depth
buffers) the driver owns the memory; the build answers there as in the other pools, and that is retained without a
rule except where one says so.

- OM-1. Pitch. The `Pitch` of `D3DLOCKED_RECT` (and `RowPitch` of `D3DLOCKED_BOX`) for a level W texels wide is the
  bytes of one row, rounded up to a multiple of 4. The bytes of one row are W x the bytes per texel of table O-2, or
  for `DXT1` to `DXT5` the number of 4 x 4 blocks across, ceil(W / 4), x 8 (`DXT1`) or 16 (`DXT2` to `DXT5`), or for
  `YUY2` and `UYVY` ceil(W / 2) x 4. `SlicePitch` is the pitch x the rows of the level, where rows = the height, or
  ceil(height / 4) for DXTn. [MS "D3DLOCKED_RECT structure": "The pitch for DXTn formats ... refers to the number of
  bytes in a row of blocks. For example, if you have a width of 16, then you will have a pitch of 4 blocks (4*8 for
  DXT1, 4*16 for DXT2-5.)"; MS "D3DFORMAT" for the bits per texel. WIN+WARP for widths whose row is already a
  multiple of 4: `A8R8G8B8` 64 wide gives 256, `DXT1` 64 wide 128 and 128 wide 256, the 2 x 2 level of a `DXT1`
  texture 8, and a 16 x 16 x 16 `A8R8G8B8` volume row 64 and slice 1024, in the managed, system-memory and scratch
  pools (resprobe 1 and 2: lines `L A8R8G8B8 ... NULL hr=00000000 pitch=256`, `P DXT1 scratch-surface NULL
  hr=00000000 pitch=256`, section L table L-1 and its note). For the rounding to 4, which those records cannot show:
  WIN+WARP, Windows run 10, step L4, the pitches at the widths 1, 2, 3, 4, 5, 8, 12, 13 and 16 in the managed,
  system-memory and scratch pools: `L4 fmt=R5G6B5 kind=tex pool=managed pitch=4,4,8,8,12,16,24,28,32`, `L4 fmt=L8
  kind=tex pool=managed pitch=4,4,4,4,8,8,12,16,16`, `L4 fmt=R8G8B8 kind=tex pool=scratch
  pitch=4,8,12,12,16,24,36,40,48`, `L4 fmt=X8R8G8B8 kind=tex pool=managed pitch=4,8,12,16,20,32,48,52,64`, `L4
  fmt=DXT5 kind=tex pool=managed pitch=I,I,I,16,I,32,48,I,64`, `L4 fmt=YUY2 kind=tex pool=scratch
  pitch=4,4,8,8,12,16,24,28,32` and `L4 kind=vol fmt=R5G6B5 pool=managed size=5x3x2 lock=00000000 rowpitch=12
  slicepitch=36`. A `DXT1` level 13 wide has 32: Windows run 17
  (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two oracle
  runs), step L4, `L4 fmt=DXT1 kind=tex pool=managed size=52x4 levels=3 level=2 pitch=32`, the same in the
  system-memory and scratch pools (amended 13 Nov 2026: it stood on Microsoft's formula alone); for managed 4 x 4
  textures, Windows run 20 (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and
  WIN-oprobe-r20b-arm64-<arch>.txt, two oracle runs), step F3, whose lock's pitch prints now that its buffer has 40
  bytes: `F3 fmt=G32R32F check=00000000 create=00000000 lock=00000000 ... pitch=32`, and 16 for `X8R8G8B8`, 8 for
  `R5G6B5` and `L16`, 4 for `A8` and `L8` (added 13 Nov 2026)] ATI1N and ATI2N are AT-2's.

Table O-2 (bytes per texel; Microsoft's bit counts from "D3DFORMAT" divided by 8, except the last row):

| Bytes | Formats |
|---|---|
| 1 | `R3G3B2`, `A8`, `L8`, `A4L4`, `P8` |
| 2 | `R5G6B5`, `X1R5G5B5`, `A1R5G5B5`, `A4R4G4B4`, `X4R4G4B4`, `A8R3G3B2`, `A8L8`, `A8P8`, `L16`, `V8U8`, `R16F`, `D16`, `D16_LOCKABLE` |
| 3 | `R8G8B8` |
| 4 | `A8R8G8B8`, `X8R8G8B8`, `A8B8G8R8`, `X8B8G8R8`, `A2B10G10R10`, `A2R10G10B10`, `G16R16`, `Q8W8V8U8`, `X8L8V8U8`, `G16R16F`, `R32F`, `D32`, `D32F_LOCKABLE`, `D24X8`, `D24S8`, `D24FS8`, `D24X4S4` |
| 8 | `A16B16G16R16`, `A16B16G16R16F`, `G32R32F` |
| 16 | `A32B32G32R32F` |
| 4, retained | `D15S1`: Microsoft describes it as a 16-bit format, which would be 2. The build answers 4. [NEEDS-SOURCE. retained: 4. Windows run 10: not answered. The scratch pool refuses `D15S1` (OC-4d), so step L4 has nothing to lock (`L4 fmt=D15S1 kind=off pool=scratch pitch=I,I,I,I,I,I,I,I,I`), and WARP offers no `D15S1` depth buffer, nor a default-pool `D15S1` surface (Windows run 17, step L4: `L4 fmt=D15S1 kind=off pool=default check=8876086a pitch=I,I,I,I,I,I,I,I,I`; amended 13 Nov 2026). A GPU record of a locked `D15S1` surface decides] |

- OM-1a. The pitch of the formats outside table O-1 (added 12 Nov 2026 from Windows run 10). A scratch texture or
  offscreen plain surface in a format of OC-4a has OM-1's pitch with these bytes per texel: 2 for `L6V5U5`,
  `CxV8U8`, `G8R8_G8B8` and `R8G8_B8G8`; 4 for `A2W10V10U10`, `V16U16`, `X8L8V8U8` and `D32_LOCKABLE`; 8 for
  `Q16W16V16U16` and `MULTI2_ARGB8`; 1 for `S8_LOCKABLE`. `BINARYBUFFER` (OC-4a) has 1 byte per texel: a scratch
  texture 16 wide has a pitch of 16. [WIN+WARP, Windows run 17
  (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two oracle
  runs), step C3: `C3 fmt=BINARYBUFFER ... pitch: off-scratch=I tex-scratch=16`. At the other widths the pitch is
  the width rounded up to 4: Windows run 20 (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and
  WIN-oprobe-r20b-arm64-<arch>.txt, two oracle runs), step L4, `L4 fmt=BINARYBUFFER kind=tex pool=scratch
  pitch=4,4,4,4,8,8,12,16,16` at the widths 1, 2, 3, 4, 5, 8, 12, 13 and 16; the managed and system-memory textures
  and the offscreen plain surfaces are not created there (`pitch=I,I,I,I,I,I,I,I,I`). (Amended 13 Nov 2026 from
  Windows run 20: the text that stood here was NEEDS-SOURCE for the other widths, retained none.)] (Added 13 Nov
  2026 from Windows run 17.) `A1` has a pitch of 4 at every width from 1 to 16. [WIN+WARP, Windows run 10, step L4,
  the widths of OM-1: `L4 fmt=L6V5U5 kind=tex pool=scratch pitch=4,4,8,8,12,16,24,28,32`, `L4 fmt=A2W10V10U10
  kind=tex pool=scratch pitch=4,8,12,16,20,32,48,52,64`, `L4 fmt=MULTI2_ARGB8 kind=tex pool=scratch
  pitch=8,16,24,32,40,64,96,104,128`, `L4 fmt=S8_LOCKABLE kind=tex pool=scratch pitch=4,4,4,4,8,8,12,16,16` and `L4
  fmt=A1 kind=tex pool=scratch pitch=4,4,4,4,4,4,4,4,4`; the `kind=off` lines are the same] For `G8R8_G8B8` and
  `R8G8_B8G8`, whose unit is two texels wide, the record cannot tell W x 2 from ceil(W / 2) x 4: both round to the
  recorded pitch. `A1` has one bit per texel, so its row is ceil(W / 8) bytes, rounded up to a multiple of 4 as OM-1
  says: 4 from 1 to 32 texels wide, 8 from 33 to 64, 256 at 2048. [MS "Feature Summary (Direct3D 9 for Windows
  Vista)", One Bit Surfaces: "A one-bit surface has one bit per texel"; WIN+WARP for the widths 1 to 16, Windows
  runs 10 and 13, step L4: `L4 fmt=A1 kind=tex pool=scratch pitch=4,4,4,4,4,4,4,4,4` and `L4 fmt=A1 kind=off
  pool=scratch pitch=4,4,4,4,4,4,4,4,4`. Above 16 texels: Windows run 20
  (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and WIN-oprobe-r20b-arm64-<arch>.txt, two oracle
  runs), step L4, `L4 wide fmt=A1 kind=tex pool=scratch widths=17,32,33,64,2048 pitch=4,4,8,8,256`, the same for
  `kind=off`; scratch memory is the runtime's. (Amended 13 Nov 2026 from Windows run 20: the text that stood here
  was NEEDS-SOURCE above 16 texels, retained none.)] A lock of a rectangle of an `A1` level, and where its `pBits`
  points, is not specified: a left edge that is not a multiple of 8 has no byte address, and no record locks a
  rectangle of `A1`. (Amended 13 Nov 2026, LIC-O-7: the text that stood here said only that the pitch above 16
  texels is not recorded and not specified.)
- OM-2. Levels of one face. The levels of a 2D texture, or of one face of a cube texture, lie in one block of memory
  in level order with no gap and no padding between levels: the pointer a whole-level lock of level n returns equals
  the pointer of level 0 plus the sum, over the levels before n, of pitch x rows (OM-1). For an 8 x 8 `A8R8G8B8`
  texture with 4 levels the offsets are 0, 256, 320 and 336; for a 4 x 4 `L8` texture with 3 levels 0, 16 and 24.
  Which of these pointers can be compared, and what a later lock returns, is OM-2a's (amended 12 Nov 2026, LIC-O-1:
  the sentence that stood here said that the pointers do not change between locks as long as the texture lives; for
  the managed pool it misstated the build it claimed to retain, and it is withdrawn). [WIN+WARP, Windows run 10,
  step L5: `L5 pool=managed kind=tex fmt=A8R8G8B8 size=8x8 levels=4 l0=off:0,pitch:32,first:00000000
  l1=off:256,pitch:16,first:00000000 l2=off:320,pitch:8,first:00000000 l3=off:336,pitch:4,first:00000000 stable=1`
  and `L5 pool=managed kind=tex fmt=L8 size=4x4 levels=3 l0=off:0,pitch:4,first:00000000
  l1=off:16,pitch:4,first:00000000 l2=off:24,pitch:4,first:00000000 stable=1`; the system-memory and scratch lines
  are identical. Microsoft says nothing about where levels lie] Volume textures: not specified (each level is locked
  on its own; WP-47 step 5 records the differences for a scratch volume).
- OM-2a. Lock pointers between locks (added 12 Nov 2026, LIC-O-1; it replaces OM-2's withdrawn sentence). What
  Microsoft states: each lock method "returns a structure that contains a pointer to the storage backing the
  resource", and "after locking a texture, the application subsequently relinquishes direct access to locked
  textures by unlocking them" (MS "Locking Resources (Direct3D 9)"). No Microsoft page says that a later lock of the
  same level returns the same pointer, and none says that it may differ. Of managed resources Microsoft says that
  they "are backed by system memory" (MS "D3DPOOL enumeration") and "exist both in video and system memory" (MS
  "Managing Resources (Direct3D 9)"): that describes a copy and promises no address. The rule has three parts. (1)
  In the three pools of OM-2 a pointer is the application's from the lock to its unlock. While a level of a 2D
  texture or cube texture is locked, the block of OM-2 and OM-3 does not move: the memory at OM-2's offsets from
  that level's pointer is where the other levels of the face lie (OM-4; what a read or a write there gives is
  OM-2b's; amended 12 Nov 2026, LIC-O-4: the text that stood here said "the bytes at OM-2's offsets from that
  level's pointer are the other levels'"), and where another level or face of the same texture is locked meanwhile,
  its pointer has OM-2's and OM-3's offset from the first. [MS, the two sentences above, for the lock to the unlock;
  the block is OM-2's and OM-4's NEEDS-SOURCE] (2) System-memory and scratch pools: a level's pointer is the same at
  every lock for as long as the texture lives, so OM-2's and OM-3's offsets also hold between pointers of different
  locks. [WIN+WARP, Windows run 10, step L5: `stable=1` on every 2D texture line (`kind=tex`) of the two pools, in
  both records of the x64 runner. The cube and volume lines of the step carry no such flag, so cube textures are
  taken with the 2D ones (corrected 12 Nov 2026: the text that stood here said "every texture line"); cube textures
  are recorded since Windows run 17 (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and
  WIN-oprobe-r17b-arm64-<arch>.txt, two oracle runs), step L5: `stable=1` on all 36 cube lines of the two pools, for
  example `L5 pool=systemmem kind=cube fmt=L8 edge=4 levels=3 face=0 l0=off:0,pitch:4 l1=off:16,pitch:4
  l2=off:24,pitch:4 stable=1` (amended 13 Nov 2026 from Windows run 17: they were taken with the 2D ones)] On
  application memory (OM-6) the pointer is in the application's block at every lock. (3) Managed pool: a level's
  lock pointer does not move. It is the same at every lock for as long as the texture lives, after draws and after
  `EvictManagedResources` as well, so part (2) holds for the managed pool too, and the system-memory copy of a
  managed level that the application can lock is kept: it is never given back and fetched again (OM-5). (Amended 12
  Nov 2026, our decision on the record: the text that stood here said that a managed level's pointer may move
  after its unlock and that an implementation which keeps every copy conforms as well; it retained the current
  build, which frees managed copies by default, and left the decision open until step L8 was recorded. The
  decision: the record decides, and the consequence is accepted: managed-pool levels are never handed over.)
  [WIN+WARP, Windows run 13 (docs/specs/probes/no/records/WIN-oprobe-r13-<runner>-<arch>.txt, cited until 13 Nov
  2026 as the raw records in the lead's drive), step L8: all five lines, the same in the four records, have
  `same-pointer` equal to `locked` in all three rounds, for example `L8 fmt=A8R8G8B8 size=256 levels=0 count=9
  after-draw: locked=9 same-pointer=9 same-bytes=9 after-second-draw: locked=9 same-pointer=9 same-bytes=9
  after-evict: locked=9 same-pointer=9 same-bytes=9`; Windows run 17, step L8, the same five lines in all four
  records; and run 10, step L5, `stable=1` on every managed 2D texture line. The managed copy is the runtime's, so
  WARP is enough. Step L8 asks 2D textures; cube textures are taken with them (Windows run 17's step L5 shows only
  that a managed cube level's pointer is the same at a second lock, with no draw or eviction between: `stable=1` on
  its 18 managed cube lines). Microsoft promises nothing about the pointer after the unlock] A lockable level in the
  default pool is the driver's memory (LK-2a): nothing is specified about its pointer between locks.
- OM-2b. Other levels through a locked level's pointer (added 12 Nov 2026, LIC-O-4; rewritten the same day after the
  decision on OM-2a (3). The text that stood here left two cases unspecified, the bytes at the other levels'
  offsets under a read-only lock of level 0 and under a lock of another level, because a managed copy could have
  been given back; with OM-2a (3) no copy is given back, and both are settled). In the managed, system-memory and
  scratch pools the levels of a face are one block that stays where it is (OM-2, OM-2a (2) and (3)), so: (1)
  Reading. Under every lock of a level of a 2D texture or cube texture, whatever its flags, whole or with a
  rectangle, the bytes at OM-2's and OM-3's offsets of the other levels and faces are those levels' contents (OM-5):
  through a read-only lock of level 0, and through a lock of level n >= 1 for the levels before and after it, level
  0 included. [(1) and the first sentence of (3): WIN+WARP, Windows run 17
  (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two oracle
  runs), step L9, the same in all four records: `L9 pool=managed ro-l0: l1=50505050 l2=60606060 l3=70707070
  through-l1: l0=40404040 l2=60606060 l3=70707070 l2-after-write: own-lock=ffffffff ...`, and the same line for
  `pool=systemmem`. Each level n was filled with 0x40404040 + 0x10101010 x n through its own lock, and the 16 bytes
  of 0xFF written at level 1's pointer + 64 are the whole of level 2. Recorded for whole-level locks of 2D textures;
  the rectangle and cube forms are taken with them as OM-2 and OM-3 place the block] (2) Writing through level 0:
  OM-4 and OM-4a. (3) Writing through a lock of level n >= 1, or of another face, at another level's offset: the
  bytes are what that level's own lock returns afterwards, since it is the same memory. The device does not sample
  them after the unlock of that lock, nor after a read-only lock of their own level: a draw samples the level's
  earlier content. Such a write is the application's error (LK-1, LK-4), and OM-4 is a rule for level 0; when the
  bytes reach the device later is not specified, at the latest at the next unlock that covers them, as in OM-4a.
  Microsoft tells applications to "stay within the memory allocated for the dimensions of the surface" (MS "Width
  vs. Pitch (Direct3D 9)") and says nothing more. (Amended 13 Nov 2026 from Windows run 20: the text that stood here
  left the sampling unspecified, NEEDS-SOURCE, retained: not carried until a later unlock covers the bytes; the
  record confirms the retained answer.) [WIN+WARP, Windows run 20
  (docs/specs/probes/no/records/WIN-oprobe-r20a-x64-<arch>.txt and WIN-oprobe-r20b-arm64-<arch>.txt, two oracle
  runs), step L9, the managed texture drawn after `EvictManagedResources` and before the lock of level 1: `L9
  pool=managed ro-l0: ... l2-after-write: own-lock=ffffffff sample-l2=60606060 pre-sample-l2=60606060`, and the two
  cases of their own, `L9 pool=managed case=l0-through-l1 pre-sample-l0=40404040 lock=00000000 own-lock=eeeeeeee
  sample-l0=40404040` and `case=l2-through-rect-l1`, whose lock of the rectangle (0, 0, 1, 1) of level 1 gives
  `own-lock=ffffffff sample-l2=60606060`. WARP agrees with the retained answer. Recorded for managed 2D textures;
  cube faces are taken with them]
- OM-3. Cube faces. The six faces lie in the same block in the order of `D3DCUBEMAP_FACES` (+X, -X, +Y, -Y, +Z, -Z),
  each face's levels as OM-2, and each face starts on the next multiple of 16 bytes after the previous face's last
  level. For a cube texture of edge 4 in `L8` with 3 levels a face holds 16 + 8 + 4 = 28 bytes, so level 0 of face f
  lies 32 x f bytes after level 0 of +X. [WIN+WARP, Windows run 10, step L5: `L5 pool=managed kind=cube fmt=L8
  edge=4 levels=3 face=1 l0=off:32,pitch:4 l1=off:48,pitch:4 l2=off:56,pitch:4`, and `L5 pool=managed kind=cube
  fmt=A8R8G8B8 edge=8 levels=4 face=1 l0=off:352,pitch:32 l1=off:608,pitch:16 l2=off:672,pitch:8
  l3=off:688,pitch:4`, where a face of 340 bytes starts the next one at 352; the system-memory and scratch lines are
  identical]
- OM-4. Filling a chain through level 0. For a 2D texture or cube texture with more than one level and without
  `D3DUSAGE_AUTOGENMIPMAP`: while level 0 of a face is locked, bytes the application writes at the offsets of that
  face's other levels (OM-2) are those levels' contents after the unlock, for sampling and for later locks, as if
  each level had been locked, written and unlocked. (Amended 12 Nov 2026, LIC-O-3, from Windows run 10: the sentence
  that stood here said that the same lock taken with a rectangle has the same effect on the other levels. That holds
  for later locks and not for sampling; OM-4a says which locks carry the bytes to the device.) [WIN+WARP, Windows
  run 10, step L6, the two lines OM-4a quotes: after the whole-level lock of level 0, level 1's own lock reads the
  green that was written through level 0 (`through-whole-lock: l1-reads=ff00ff00`) in the managed and in the
  system-memory pool, and the managed texture samples it (`sample-l1=ff00ff00`). The lock is the runtime's; the
  sampled pixel is WARP's and agrees. Microsoft tells applications to "stay within the memory allocated for the
  dimensions of the surface" (MS "Width vs. Pitch (Direct3D 9)") and does not describe this] With
  `D3DUSAGE_AUTOGENMIPMAP` only level 0 exists for the application. [MS "Automatic Generation of Mipmaps (Direct3D
  9)": "Only the top texture level is accessible to the application"] Volume textures and other faces: a write
  outside the locked level or face is the application's error (LK-1, LK-4); not specified.
- OM-4a. Which locks of level 0 carry OM-4 (added 12 Nov 2026, LIC-O-3, from Windows run 10). For later locks OM-4
  holds at every lock of level 0, whole or with a rectangle, the first and every later one: the bytes written at
  another level's offset are what that level's own lock returns. [WIN+WARP, step L6 of
  docs/specs/probes/no/records/WIN-oprobe-x64-x86_64.txt and WIN-oprobe-x64-i686.txt, identical: `L6 pool=managed
  l1-l0=256 pitch0=32 pitch1=16 own-locks: sample-l0=ffff0000 sample-l1=ff0000ff through-whole-lock:
  l1-reads=ff00ff00 sample-l1=ff00ff00 through-rect-lock: l1-reads=ffffffff sample-l1=ff00ff00 sample-l0=ffff0000`
  and `L6 pool=systemmem ... through-whole-lock: l1-reads=ff00ff00 through-rect-lock: l1-reads=ffffffff`. Both locks
  of the line come after every level had been locked, filled and, managed, drawn, so neither is the texture's first
  lock of level 0] For sampling: after the unlock of a whole-level lock of level 0 that is not read-only, the device
  samples what was written at the other levels' offsets, at every such lock and not only at the first. [WIN+WARP,
  the managed line: `through-whole-lock: ... sample-l1=ff00ff00`, green, where `own-locks` had sampled blue. Which
  part of a managed copy goes to the device is the runtime's work ("The Direct3D run time has its own management
  algorithm", MS "Managing Resources (Direct3D 9)"), so WARP is enough. The retained build carried the other levels
  to the device only at the first lock of level 0; the record replaces that answer] After the unlock of a lock of
  level 0 taken with a rectangle the device does not sample what was written at another level's offsets, at least
  outside the part of that level that corresponds to the rectangle: with the rectangle (0, 0, 1, 1) on the 8 x 8
  texture, level 1's own lock returns the white that was written and the centre of level 1 still samples the earlier
  green. [WIN+WARP, the managed line: `through-rect-lock: l1-reads=ffffffff sample-l1=ff00ff00`] What the device
  samples inside the part that corresponds to the rectangle is not recorded and not specified. The bytes a rectangle
  lock left in the copy reach the device at the next unlock that covers them: a later whole-level lock of level 0,
  as above, or a lock of that level itself. [OWN, from OM-5 and the lines above; not recorded] With
  `D3DLOCK_READONLY` or `D3DLOCK_NO_DIRTY_UPDATE` on the lock of level 0 nothing is specified for what the device
  samples of the other levels; what is read there is OM-2b's (amended 12 Nov 2026).
- OM-5. Contents between locks. What a caller sees of a lockable level is its contents, never whether the
  implementation keeps a system-memory copy of them. A lock that is not `D3DLOCK_DISCARD` returns, in every row of
  the level, exactly the bytes that the application last wrote there (through this level's lock, through OM-4,
  through `GetDC`, or as the destination of `UpdateSurface` or `UpdateTexture`), bit for bit, also for formats the
  device stores in another layout (palettized, luminance, 16-bit, 24-bit and packed formats, DXTn) and after any
  number of draws that sample the texture. A level that was never written reads as zeros. [MS "D3DPOOL enumeration":
  managed resources "are backed by system memory", "Only the system-memory copy is directly modified"; system-memory
  and scratch resources "can be locked"; for the zeros, WIN+WARP, Windows run 10, step L5: every `first:` field is
  zero in the managed, system-memory and scratch pools, for example OM-2's lines and `L5 pool=scratch kind=vol
  fmt=L8 size=4x4x4 levels=3 l0=off:0,rowpitch:4,slicepitch:16,first:00 l1=off:64,rowpitch:4,slicepitch:8,first:00
  l2=off:80,rowpitch:4,slicepitch:4,first:00`] The system-memory copy of a managed, system-memory or scratch level
  is kept for as long as the resource lives: its lock pointer does not move (OM-2a), and that is behaviour. (Amended
  12 Nov 2026, our decision on the record, with OM-2a (3): the text that stood here let an implementation
  free any copy once the device holds the level and fetch the bytes back at the next lock, and said that which
  levels are freed has no rule.) For a lockable level in the default pool, where nothing is specified about the
  pointer, an implementation may hand its copy over to the device and fetch the bytes back at the next lock,
  wherever that returns the same bytes; which of those are freed, and when, is not behaviour and has no rule. [OWN:
  memory management is ours; the earlier statement that named another implementation's practice here is withdrawn
  and nothing replaces it] For a level the device has rendered to (a lockable render target, a dynamic render-target
  texture, OD-3's depth buffers) the lock returns the device's current contents.
- OM-6. Application memory on Direct3D 9Ex. On a Direct3D 9Ex device, `CreateTexture` with `D3DPOOL_SYSTEMMEM`,
  `Levels` = 1 and a non-NULL `pSharedHandle` whose `*pSharedHandle` points at memory creates a texture on that
  memory. [MS "IDirect3DDevice9::CreateTexture": "In Windows Vista CreateTexture can create a texture from a system
  memory pointer"; "*pSharedHandle must be a valid pointer to system memory with a size in bytes of texture width *
  texture height * bytes per pixel of the texture format"] With `VMMATE_D3D9_COMPAT`: `LockRect` returns that
  pointer as `pBits` for the whole level (a rectangle is offset from it by LK-2), the pitch is OM-6b's (amended 12
  Nov 2026 from Windows run 10: the text that stood here said OM-1's), the contents are what the application's
  memory holds (nothing is zeroed or copied at creation), bytes the application writes there outside a lock are the
  level's contents at the next use, and the memory is not freed or written after the texture's last release.
  `CreateOffscreenPlainSurface(Ex)` in `D3DPOOL_SYSTEMMEM` behaves the same. [MS "Feature Summary (Direct3D 9 for
  Windows Vista)", Texture Creation in System Memory: "This API wraps the supplied memory in a texture. Do not
  deallocate this memory until you are done with it"; for the pointer identity and the offscreen surface, where
  Microsoft names `CreateTexture` only and does not say what `LockRect` returns: WIN+WARP, Windows run 10, step XL7,
  `XL7 kind=tex fmt=X8R8G8B8 size=16x16 create=00000000 handle=kept memory-after-create=untouched lock=00000000
  pitch=64 bits=app+0 first=a5 app-sees-lock-write=1 lock-sees-app-write=1 ...`, the same fields for `kind=off` and
  `kind=off-ex`, each ending `after-release: byte0=11 byte1=22 byte4095=a5`] The restrictions are OC-9's (one level,
  system memory).
- OM-6a. Without `VMMATE_D3D9_COMPAT` (the default) the same calls succeed and create an ordinary system-memory
  resource with memory of its own, zeroed; `LockRect` returns that memory, not the application's, and the
  application's memory is never read or written. [OWN: the switch's off state keeps the behaviour of before the
  switch. It is not Windows' answer, OM-6 being confirmed; the switch exists to flip it] When `*pSharedHandle` is
  NULL the calls return `D3DERR_INVALIDCALL`, with and without the switch (amended 12 Nov 2026 from Windows run 10:
  the text that stood here said that they then succeed with memory of their own, which the retained build did; the
  record replaces it). [WIN+WARP, Windows run 10, step XC8, whose handle points at NULL: `XC8 kind=tex
  pool=systemmem levels=1 hr=8876086c handle=null` and `XC8 kind=off pool=systemmem levels=1 hr=8876086c
  handle=null`, against step XL7, whose handle points at memory and whose creations succeed. The step descriptions
  give no other difference between the two; the XC8 lines do not print the format or the size]
- OM-6b. The pitch of application memory (amended 12 Nov 2026 from Windows run 10: the text that stood here retained
  OM-1's pitch, 12 for a 5-texel `R5G6B5` row, for the texture as well; the record replaces it, and the rule follows
  Microsoft, as its own clause provided). For a texture on application memory the pitch is the width multiplied by
  the bytes per texel, not rounded: 10 for a 5-texel `R5G6B5` row and 3 for a 3-texel `L8` row; the memory is read
  and written with that pitch. [MS "IDirect3DDevice9::CreateTexture": "The pitch of the texture must be equal to the
  width multiplied by the number of bytes per pixel"; WIN+WARP, Windows run 10, step XL7: `XL7 kind=tex fmt=R5G6B5
  size=5x4 create=00000000 handle=kept memory-after-create=untouched lock=00000000 pitch=10 bits=app+0 first=a5
  app-sees-lock-write=1 lock-sees-app-write=1 rect(1,1)=app+12 ...` and `XL7 kind=tex fmt=L8 size=3x3
  create=00000000 handle=kept memory-after-create=untouched lock=00000000 pitch=3 bits=app+0 ...`] For an offscreen
  plain surface on application memory the pitch is OM-1's, rounded up to a multiple of 4: 12 and 4 for the same two
  rows. [WIN+WARP, step XL7: `XL7 kind=off fmt=R5G6B5 size=5x4 create=00000000 handle=kept
  memory-after-create=untouched lock=00000000 pitch=12 bits=app+0 first=a5 app-sees-lock-write=1
  lock-sees-app-write=1 rect(1,1)=app+14 ...`, the same for `kind=off-ex`, and `pitch=4` for `L8`; Microsoft names
  `CreateTexture` only] The two agree wherever W x bytes per texel is a multiple of 4. A `DXT1` texture on
  application memory has OM-1's pitch. [WIN+WARP, step XL7: `XL7 kind=tex fmt=DXT1 size=8x8 create=00000000
  handle=kept memory-after-create=untouched lock=00000000 pitch=16 ...`] The memory must hold pitch x rows bytes of
  this rule's answer; with DXTn "the application is responsible for allocating the correct size" (MS "Feature
  Summary").

### O.6 Priorities and clip planes

- OP-1. `IDirect3DResource9::SetPriority` and `GetPriority`. A resource in `D3DPOOL_MANAGED` (a texture, cube
  texture, volume texture, vertex buffer or index buffer) starts at priority 0; `SetPriority` stores the new value,
  any DWORD, and returns the previous one; `GetPriority` returns the stored one. On a device that is not Direct3D
  9Ex, on a resource in any other pool `SetPriority` returns 0 and stores nothing, and `GetPriority` returns 0; on a
  Direct3D 9Ex device OP-1b applies (amended 12 Nov 2026 from Windows run 10: the text that stood here made no
  difference between the two devices). [MS "IDirect3DResource9::SetPriority": "Returns the previous priority value
  for the resource"; "This method returns 0 on non-managed resources"; "Managed resources have a default priority of
  0"; MS "IDirect3DResource9::GetPriority": "This method returns 0 on nonmanaged resources"]
- OP-1a. Surfaces keep no priority, whatever their pool: on a level surface of a managed texture, on an offscreen
  plain surface, a render target or a depth buffer, `SetPriority` returns 0 and a following `GetPriority` returns 0;
  the texture's own priority is not changed by a call on its level surface. [For a level of a managed texture:
  WIN+WARP, Windows run 10, step P1, `P1 obj=tex-level-of-priority-3 pool=managed get=0 set(5)=0 get=0
  set(4294967295)=0 get=0` and `P1 obj=tex pool=managed set(3)=0 level-set get=3`; Microsoft's sentences speak of
  managed resources and do not say whether such a level is one. The standalone surfaces are never managed (OC-2), so
  OP-1 covers them] On a Direct3D 9Ex device the standalone surfaces are OP-1b's and keep a priority; a level
  surface answers 0 there too (amended 12 Nov 2026 from Windows run 10).
- OP-1b. Direct3D 9Ex (amended 12 Nov 2026 from Windows run 10: the text that stood here said that every resource
  answers 0 on a Direct3D 9Ex device, which the retained build answered; the record replaces it, and the rule
  follows Microsoft, as its own clause provided). On a Direct3D 9Ex device a resource in `D3DPOOL_DEFAULT` keeps a
  priority as OP-1's managed resources do: it starts at 0, `SetPriority` stores any DWORD and returns the previous
  value, and `GetPriority` returns the stored one. This holds for textures, cube textures, volume textures, vertex
  buffers and index buffers, with and without `D3DUSAGE_DYNAMIC`, and for offscreen plain surfaces, render targets,
  depth buffers and the back buffer. Resources in the system-memory and scratch pools answer 0, and so does the
  level surface of a texture, on which a call does not change the texture's priority (OP-1a). [MS
  "IDirect3DResource9::SetPriority": "When this method is called using an IDirect3D9Ex interface, only resources
  created with the D3DPOOL_DEFAULT flag will be affected"; WIN+WARP, Windows run 10, step XP1: `XP1 obj=tex
  pool=default get=0 set(5)=0 get=5 set(4294967295)=5 get=4294967295`, the same values for `cube`, `vol`, `vb` and
  `ib`, for `pool=default-dynamic`, and for `XP1 obj=off pool=default ...`, `obj=rt`, `obj=ds` and `obj=backbuffer`;
  `XP1 obj=tex pool=systemmem get=0 set(5)=0 get=0 set(4294967295)=0 get=0`; `XP1 obj=tex-level-of-priority-3
  pool=default get=0 set(5)=0 get=0 set(4294967295)=0 get=0` with `XP1 obj=tex pool=default set(3)=0 level-set
  get=3`. Priorities are the runtime's, so WARP is enough]
- OP-2. `SetClipPlane` and `GetClipPlane`. Our device has 6 user clip planes (`D3DCAPS9::MaxUserClipPlanes` = 6;
  OWN). An `Index` of 0 to 5 names that plane. An `Index` of 6 or more, up to 0xFFFFFFFF, is accepted with `D3D_OK`
  and names plane 5: `SetClipPlane(6, p)` changes what `GetClipPlane(5)`, `GetClipPlane(6)` and `GetClipPlane(40)`
  return, and plane 5 of a state block. [WIN+WARP, Windows run 10, step P2, on a device with the same limit: `P2
  MaxUserClipPlanes=6`, `P2 index=6 set(7,0,0,100)=00000000 then get: 0=00000000,1,100 1=00000000,2,100
  2=00000000,3,100 3=00000000,4,100 4=00000000,5,100 5=00000000,7,100 6=00000000,7,100` and `P2 get index=40
  hr=00000000 plane=11,0,0,100`; the indices 7, 31, 32 and 4294967295 behave the same. The record confirms the
  retained answer against Microsoft's sentence: "If the method fails, the return value is D3DERR_INVALIDCALL. This
  error indicates that the value in Index exceeds the maximum clipping plane index supported by the device or that
  the array at pPlane is not large enough to contain four floating-point values" (MS
  "IDirect3DDevice9::SetClipPlane"; "IDirect3DDevice9::GetClipPlane" says the same). The runtime keeps the planes of
  a device with software vertex processing, so WARP is enough] A NULL `pPlane` returns `D3DERR_INVALIDCALL` from
  both methods. [OWN] Windows does not survive the call: it raises an access violation inside d3d9.dll in both
  methods, so no title passes NULL, and our answer stays as our own choice. (Amended 12 Nov 2026 from Windows run
  10: the text that stood here gave `D3DERR_INVALIDCALL` for a NULL `pPlane` without saying that Windows does not
  survive it.) [WIN+WARP, step P2: `P2 null-plane-set crashed code=c0000005 at=d3d9.dll+7e2f8` and `P2
  null-plane-get crashed code=c0000005 at=d3d9.dll+117bd0` in WIN-oprobe-x64-x86_64.txt; `P2 null-plane-set crashed
  code=c0000005 at=d3d9.dll+669bf` and `P2 null-plane-get crashed code=c0000005 at=d3d9.dll+1273ee` in
  WIN-oprobe-x64-i686.txt; Windows run 17 (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and
  WIN-oprobe-r17b-arm64-<arch>.txt, two oracle runs), step P2, the same in all four records, for example `P2 set
  index=0 plane=NULL crashed code=c0000005 at=d3d9.dll+7e2f8` and `P2 get index=0 plane=NULL crashed code=c0000005
  at=d3d9.dll+117bd0` in WIN-oprobe-r17a-x64-x86_64.txt]

### O.7 Depth buffers and `Clear`

- OD-1. A depth buffer larger than the render target is valid: `SetDepthStencilSurface`, `Clear` and the draw calls
  succeed, and pixel (x, y) of the render target is tested against and written to texel (x, y) of the depth buffer, so
  the part of the depth buffer outside the render target's width and height is not touched by a draw. [MS
  "IDirect3DDevice9::SetDepthStencilSurface": "The size of the depth stencil surface must be greater than or equal to
  the size of the render target"; the texel correspondence is OWN, the only one that keeps (0, 0) shared] A depth
  buffer smaller than the render target breaks Microsoft's restriction, which is "validated only when using the debug
  runtime when any of the IDirect3DDevice9 Draw methods are called" (same page): not specified.
- OD-2. The area `Clear` clears. With `pRects` NULL and `Count` 0 it is the viewport rectangle; with rectangles,
  each rectangle clipped to the viewport rectangle. [MS "IDirect3DDevice9::Clear": "Coordinates are clipped to the
  bounds of the viewport rectangle. To indicate that the entire viewport rectangle is to be cleared, set this
  parameter to NULL and Count to 0"] `D3DCLEAR_ZBUFFER` and `D3DCLEAR_STENCIL` clear the same area of the depth
  buffer, texel for pixel (OD-1). A viewport cannot leave the render target (MS "IDirect3DDevice9::SetViewport":
  `D3DERR_INVALIDCALL` "if pViewport describes a region that cannot exist within the render target surface"), and
  `SetRenderTarget` sets it to the whole new target (MS "IDirect3DDevice9::SetRenderTarget": "Setting a new render
  target will cause the viewport ... to be set to the full size of the new render target"). So with a 4 x 4 depth
  buffer behind a 1 x 1 render target, `Clear` changes depth texel (0, 0) only and the other 15 keep their values;
  with a depth buffer the size of the render target and the default viewport, all of it is cleared. [MS for the
  area; that the depth buffer's part outside the render target keeps its values: WIN+WARP, Windows run 10, step P3,
  where WARP agrees with the retained answer, `P3 fmt=D16_LOCKABLE rt=1x1 ds=4x4 preset=11.. setds=00000000
  clear(z=0.5)=00000000 pitch=8
  texels=8000,1111,1111,1111/1111,1111,1111,1111/1111,1111,1111,1111/1111,1111,1111,1111`, and the same pattern for
  `D32F_LOCKABLE`]
- OD-2a. Failures of `Clear`. `D3DCLEAR_ZBUFFER` or `D3DCLEAR_STENCIL` with no depth buffer set returns
  `D3DERR_INVALIDCALL` and clears nothing, the render target included. [MS "IDirect3DDevice9::Clear":
  "IDirect3DDevice9::Clear will fail if you: Try to clear either the depth buffer or the stencil buffer of a render
  target that does not have an attached depth buffer"] `D3DCLEAR_STENCIL` with a depth buffer that has no stencil
  bits (`D16`, `D32`, `D24X8`, the lockable formats) returns `D3DERR_INVALIDCALL`, alone and together with the other
  flags, and clears nothing, as in the first case (amended 12 Nov 2026 from Windows run 10: the text that stood here
  said that the call returns `D3D_OK`, ignores the stencil flag and carries out the other flags, which the retained
  build did; the record replaces it, and the rule follows Microsoft, as its own clause provided). [MS, the same
  list: Clear will fail if you "Try to clear the stencil buffer when the depth buffer does not contain stencil
  data"; WIN+WARP, Windows run 10, step P3, the flag values 0, 1, 2, 4, 6, 3, 5, 7, 8 and 9 in that order: `P3 clear
  ds=D16 0=8876086c,00adbeef 1=00000000,00adbeef 2=00000000,00adbeef 4=8876086c,00adbeef 6=8876086c,00adbeef
  3=00000000,00adbeef 5=8876086c,00adbeef 7=8876086c,00adbeef 8=8876086c,00adbeef 9=00000000,00adbeef`, the same ten
  HRESULTs for `D24X8`, `D16_LOCKABLE` and `D32F_LOCKABLE`, while the `ds=D24S8` line has `00000000` for 4, 6, 5 and
  7. That nothing is cleared, the render target included: Windows run 17
  (docs/specs/probes/no/records/WIN-oprobe-r17a-x64-<arch>.txt and WIN-oprobe-r17b-arm64-<arch>.txt, two oracle
  runs), step P3, `P3 clear ds=D16 0=8876086c,00101010 1=00000000,00a0b0c0 ... 5=8876086c,00101010` and `P3 clear
  ds=D16_LOCKABLE ... 4=8876086c,00101010,z=ffff` (amended 13 Nov 2026: it was OWN, run 10's pixel field being
  unusable)] The same lines record, and this section makes no rule of it, that a `Flags` of 0 or of 8 alone returns
  `D3DERR_INVALIDCALL` and that 9 returns `D3D_OK`.
- OD-3. Lockable depth buffers. A depth buffer in `D3DFMT_D16_LOCKABLE` or `D3DFMT_D32F_LOCKABLE` can be locked (MS
  "D3DFORMAT": "A lockable format where the depth value is represented as a standard IEEE floating-point number";
  `D3DFMT_D16_LOCKABLE` is the one depth format with a defined bit order). After the device has written it, by
  `Clear` with `D3DCLEAR_ZBUFFER` or by a draw with depth writes, the next `LockRect` returns the device's values: a
  texel cleared to z holds z x 65535 as a 16-bit integer (to the nearest integer in the build; the rounding is the
  driver's), or z as a 32-bit float; a texel the device did not write (OD-2) holds what it held before. [MS for
  lockability; for the read-back, WIN+WARP, Windows run 10, step P3, where WARP offers both formats and agrees with
  the retained answer: OD-2's line, and `P3 fmt=D32F_LOCKABLE rt=1x1 ds=4x4 preset=11.. setds=00000000
  clear(z=0.5)=00000000 pitch=16 texels=3f000000,11111111,11111111,11111111/...`. The rounding stays the driver's:
  WARP stores `4ccc` for z = 0.3 and `199a` for z = 0.1 (`P3 fmt=D16_LOCKABLE rt=4x4 ds=4x4 clear(z=0.3)=00000000
  pitch=8 texels=4ccc,4ccc,4ccc,4ccc/...`), and 0.3 x 65535 is 19660.5, so a build that rounds that half up stores
  `4ccd` and differs from WARP by one there] The other depth formats cannot be locked as depth buffers (`LockRect`
  returns `D3DERR_INVALIDCALL`). [MS "D3DFORMAT": "A non-lockable format" for `D3DFMT_D24FS8`; for the rest "All
  depth-stencil formats except D3DFMT_D16_LOCKABLE indicate no particular bit ordering per pixel"; the HRESULT is
  retained]

### O.8 Tests

Each item is a case list that the implementation's crate tests check; every case fails on a wrong answer. Formats are
`D3DFMT_` names, "Check(usage, type, format)" is `CheckDeviceFormat` with adapter 0 and adapter format `X8R8G8B8`, C =
created, IC = `D3DERR_INVALIDCALL`, NA = `D3DERR_NOTAVAILABLE`, RT = `D3DUSAGE_RENDERTARGET`, DS =
`D3DUSAGE_DEPTHSTENCIL`. Cases on a NEEDS-SOURCE rule test the retained answer and move when the rule is settled.

| # | Rule | Cases |
|---|---|---|
| OF-T1 | OF-1, OF-1a | adapter 1 gives IC; adapter format `UNKNOWN` gives IC for device types 1 to 3, for `A8R8G8B8` and for an unknown FOURCC (IC, not NA), and on device type 4 OK for `A8R8G8B8` and NA for the FOURCC; with adapter format `X8R8G8B8`: device types 0 and 5 IC, device type 2 as HAL, device type 3 NA for `A8R8G8B8`, device type 4 OK for `A8R8G8B8`, also with adapter format `DXT1`; on HAL the adapter formats `A8R8G8B8`, `DXT1` and `D24S8` give NA and `R5G6B5` answers as `X8R8G8B8`; resource types 0, 6, 7 and 8 IC (amended 12 Nov 2026, run 10) |
| OF-T1a | OF-1a | device types 6, 7, 0x7FFFFFFF and 0x80000000, with adapter formats `X8R8G8B8` and `UNKNOWN`, for `A8R8G8B8` and the FOURCC 'XXXX': IC; device type 3 with adapter format `UNKNOWN`: IC, not NA; adapter 1 with device type 4: IC; no case for an unrecorded pair (added 13 Nov 2026, LIC-O-8); Windows run 20 records these answers (amended 13 Nov 2026) |
| OF-T1b | OF-1a | on HAL and on REF, Check(0, TEXTURE, `A8R8G8B8`) with adapter format `X1R5G5B5` and `A2R10G10B10` OK, with `A1R5G5B5`, 200 and `X4R4G4B4` NA; on NULLREF with adapter format 200 OK; on device type 3 with 200 NA (added 13 Nov 2026, Windows run 17) |
| OF-T2 | OF-2, OF-3, OF-12, table O-1 | Check(0, TEXTURE, `A8R8G8B8`) and Check(0, VOLUMETEXTURE, `DXT1`) OK; `YUY2`, `UYVY`, `ATI2` and 0x12345678 give NA on SURFACE, TEXTURE, CUBETEXTURE and VOLUMETEXTURE; `D24S8`: (0, SURFACE) OK, (0, TEXTURE) NA, (DS, TEXTURE) OK, (DS, CUBETEXTURE) OK, (DS, VOLUMETEXTURE) IC, (RT, SURFACE) NA; `D16_LOCKABLE`: (DS, SURFACE) OK, (DS, TEXTURE) NA; (DS, SURFACE, `A8R8G8B8`) IC; (RT, VOLUMETEXTURE, `A8R8G8B8`) IC; (RT, TEXTURE, `L8`) NA; (RT, SURFACE, `R5G6B5`) and (RT, TEXTURE, `A2R10G10B10`) OK. Autogeneration on TEXTURE: `X8R8G8B8`, `A16B16G16R16F`, `Q8W8V8U8` OK; `A1R5G5B5`, `DXT1`, `A32B32G32R32F`, `L8` `D3DOK_NOAUTOGEN`; with DS, `D24S8` IC; without DS, `D24S8` NA; `YUY2` NA; VOLUMETEXTURE `X8R8G8B8` IC; with `DYNAMIC`, `X8R8G8B8` NA (the five IC cases of this item amended 12 Nov 2026, run 10: OF-2b). sRGB read and write on TEXTURE: `A8R8G8B8`, `L8`, `DXT1`, `R5G6B5` OK; `A2R10G10B10`, `A16B16G16R16F`, `V8U8`, `L16` NA |
| OF-T2b | OF-2b | IC for: (DS + `AUTOGENMIPMAP`, TEXTURE) with `D24S8`, `A8R8G8B8`, `YUY2` and 0x12345678; (RT, VOLUMETEXTURE), (DS, VOLUMETEXTURE), (`AUTOGENMIPMAP`, VOLUMETEXTURE) and (`AUTOGENMIPMAP` + `DYNAMIC`, VOLUMETEXTURE) with `A8R8G8B8`, `D24S8` and 0x12345678; on SURFACE each of `AUTOGENMIPMAP`, `DYNAMIC`, `QUERY_SRGBREAD`, `QUERY_SRGBWRITE`, `QUERY_VERTEXTEXTURE`, `QUERY_FILTER` and `QUERY_POSTPIXELSHADER_BLENDING` with `A8R8G8B8`, `YUY2` and 0x12345678; (DS, TEXTURE), (DS, CUBETEXTURE) and (DS, SURFACE) with `A8R8G8B8`, `L8`, `DXT1`, `YUY2` and `R8G8B8`; (`AUTOGENMIPMAP`, TEXTURE), (`AUTOGENMIPMAP` + `DYNAMIC`, TEXTURE) and (`AUTOGENMIPMAP`, CUBETEXTURE) with `MULTI2_ARGB8`. Not IC: (DS, TEXTURE, 0x12345678) NA; (`AUTOGENMIPMAP`, TEXTURE, `L6V5U5`) NA; (`DYNAMIC`, VOLUMETEXTURE, `A8R8G8B8`) OK (added 12 Nov 2026, run 10) |
| OF-T2c | OF-2b (4), (4a), (5c), (5d) | IC for (DS, TEXTURE), (DS, CUBETEXTURE) and (DS, SURFACE) with `A1`, `MULTI2_ARGB8`, `CxV8U8`, `V16U16` and `G8R8_G8B8`; NA for (DS, TEXTURE), (DS, CUBETEXTURE) and (DS, SURFACE) with `VERTEXDATA`, `INDEX16`, `INDEX32` and `A2B10G10R10_XR_BIAS`; IC for (DS, VOLUMETEXTURE) and (DS + `AUTOGENMIPMAP`, TEXTURE) with each of those four; `UNKNOWN`: IC for (0, TEXTURE), (0, SURFACE), (DS, TEXTURE), (RT, CUBETEXTURE) and (0, VOLUME); `BINARYBUFFER`: IC for (DS, TEXTURE), (DS, SURFACE), (RT, SURFACE), (0, CUBETEXTURE), (0, VOLUMETEXTURE) and (0, VOLUME), NA for (0, SURFACE) (added 13 Nov 2026, LIC-O-5; amended 13 Nov 2026, Windows run 20: `UNKNOWN` and `BINARYBUFFER` were NA, and the four others' NA was retained) |
| OF-T2d | table O-1 notes, OF-2b (3), (3b) | Check(RT + `AUTOGENMIPMAP`, SURFACE): `A8R8G8B8` and `A16B16G16R16F` OK; `R32F`, `R5G6B5` and `A2R10G10B10` `D3DOK_NOAUTOGEN`; `L8`, `DXT1` and `D24S8` NA (for `L8`, `R32F` and `A2R10G10B10` table O-1's answer, retained; WARP answers OK); Check(RT + `QUERY_SRGBREAD`, SURFACE) and Check(RT + `QUERY_FILTER`, SURFACE) give, for `A8R8G8B8`, `L8` and `D24S8`, the TEXTURE answer; Check(RT + `QUERY_VERTEXTEXTURE`, SURFACE) IC for `A8R8G8B8`, `D24S8` and 200, with and without `VMMATE_D3D9_COMPAT`; Check(`AUTOGENMIPMAP`, SURFACE, `A8R8G8B8`) IC and Check(RT + DS + `AUTOGENMIPMAP`, SURFACE, `A8R8G8B8`) IC (added 13 Nov 2026, LIC-O-6; amended 13 Nov 2026, Windows run 20: the NA cases were retained, and the three other pairs were not tested) |
| OF-T2e | OF-2b (2a), (5c), table O-1 notes | Check(0, VOLUME, `A8R8G8B8`) OK; Check(RT, VOLUME, `A8R8G8B8`), Check(DS, VOLUME, `D24S8`), Check(`AUTOGENMIPMAP`, VOLUME, `A8R8G8B8`) and Check(`QUERY_VERTEXTEXTURE`, VOLUME, `A8R8G8B8`) IC, with and without `VMMATE_D3D9_COMPAT`; Check(0, TEXTURE, `BINARYBUFFER`) IC; Check(0, SURFACE, `BINARYBUFFER`) NA (added 13 Nov 2026, Windows run 17) |
| OF-T3 | OF-2a | Check(`QUERY_FILTER` + `QUERY_WRAPANDMIP` + `QUERY_POSTPIXELSHADER_BLENDING`, TEXTURE, `A32B32G32R32F`) OK; Check(`DYNAMIC`, TEXTURE, `DXT1`) OK; Check(`QUERY_FILTER`, TEXTURE, `YUY2`) NA; Check(`QUERY_FILTER`, SURFACE, `A8R8G8B8`) and Check(`DYNAMIC`, SURFACE, `DXT1`) IC (amended 12 Nov 2026, run 10: OF-2b) |
| OF-T3a | OF-2a, OF-2b (3a), (5a), (5b) | Check(`DMAP`, TEXTURE, `A8R8G8B8`) OK; Check(`DMAP`, CUBETEXTURE, `A8R8G8B8`), Check(`DMAP`, VOLUMETEXTURE, `A8R8G8B8`) and Check(`DMAP`, VOLUME, `A8R8G8B8`) IC; Check(`SOFTWAREPROCESSING`, TEXTURE, `A8R8G8B8`) and Check(`QUERY_WRAPANDMIP`, VOLUMETEXTURE, `L8`) OK; Check(`SOFTWAREPROCESSING`, SURFACE, `A8R8G8B8`), Check(`QUERY_WRAPANDMIP`, SURFACE, `A8R8G8B8`), Check(`QUERY_LEGACYBUMPMAP`, SURFACE, `V8U8`) and Check(0x04000000, TEXTURE, `A8R8G8B8`) IC; Check(`QUERY_LEGACYBUMPMAP`, TEXTURE, `A8R8G8B8`) OK (retained; moves when a record settles it) (added 13 Nov 2026, Windows run 17) |
| OF-T3b | OF-2a, OF-2b (5a) | Check(0x4, TEXTURE, `A8R8G8B8`), Check(0x400000, SURFACE, `A8R8G8B8`), Check(0x80000000, CUBETEXTURE, `L8`) and Check(0x4, VOLUME, 200) IC (added 13 Nov 2026, Windows run 20) |
| OF-T4 | OF-4 | `NULL`: (RT, SURFACE), (RT, TEXTURE) and (RT + 0x80000, SURFACE) OK; (0, TEXTURE), (DS, SURFACE), (RT + `DYNAMIC`, SURFACE) and (RT + 0x40000, SURFACE) NA |
| OF-T4a | OF-4, OF-2b (5a) | Check(RT + 0x04000000, SURFACE, `NULL`) IC and Check(RT + 0x04000000, SURFACE, `A8R8G8B8`) IC (added 13 Nov 2026, Windows run 17) |
| OF-T5 | OF-5 | with `VMMATE_D3D9_MSAA`: (DS, TEXTURE) OK for `INTZ`, `DF24`, `DF16`; (0, TEXTURE), (DS, SURFACE), (DS, CUBETEXTURE) and (DS + `QUERY_SRGBREAD`, TEXTURE) NA; (DS + `AUTOGENMIPMAP`, TEXTURE) and (DS, VOLUMETEXTURE) IC, with and without the switch (amended 12 Nov 2026, run 10: OF-2b); without the switch every other one NA |
| OF-T6 | OF-6 | without `VMMATE_D3D9_COMPAT`: (`QUERY_VERTEXTEXTURE`, TEXTURE, `A8R8G8B8`) NA; with it OK for `A8R8G8B8`, `L8`, `DXT1`, `A32B32G32R32F`, `V8U8`, and NA for (DS + `QUERY_VERTEXTEXTURE`, TEXTURE, `D24S8`) and for `YUY2` |
| OF-T7 | OF-7 | `X8L8V8U8` without the switch: NA on every type, and a managed texture is IC; with it: (0, TEXTURE) OK, (RT, TEXTURE) NA, (`QUERY_SRGBREAD`, TEXTURE) NA, (`AUTOGENMIPMAP`, TEXTURE) `D3DOK_NOAUTOGEN`; a texel with U = 127, V = -127, L = 255 samples as (1, -1, 1, 1); U = -128 samples -1 in red; U = 0x40 and V = 0x20 sample 64/127 and 32/127 in red and green; L = 0x41 samples 65/255 in blue and L = 0x01 samples 1/255, each within 1/510 (the 7-bit answer that stood before 13 Nov 2026 gives 32/127 and 0, so these two cases fail on it; amended 13 Nov 2026) |
| OF-T8 | OF-8 | with `VMMATE_D3D9_CAPS`, for `ATI1` and `ATI2`: usage 0 OK on SURFACE, TEXTURE, CUBETEXTURE; `DYNAMIC` OK on TEXTURE and CUBETEXTURE and IC on SURFACE; RT and DS NA on each; `QUERY_SRGBREAD` NA on TEXTURE and CUBETEXTURE and IC on SURFACE; (`AUTOGENMIPMAP`, TEXTURE) `D3DOK_NOAUTOGEN`; VOLUME and VOLUMETEXTURE NA with usage 0; without the switch NA on each with usage 0 (AT-3); the SURFACE cases amended 12 Nov 2026, run 10: OF-2b |
| OF-T9 | OF-9 | the channels read as 1: green and blue for `R16F` and `R32F`; blue for `G16R16`, `G16R16F` and `G32R32F`; none for `A8R8G8B8`, `A16B16G16R16F`, `A8`. Sampled: `R32F` 0.25 gives (0.25, 1, 1, 1); `A8` 0x80 gives (0, 0, 0, 0x80); `L8` 0x80 gives (0x80, 0x80, 0x80, 0xFF); `A8L8` (l 0x40, a 0x80) gives (0x40, 0x40, 0x40, 0x80) |
| OF-T10 | OF-10 | with `VMMATE_D3D9_CAPS`, the answer in force, OF-10 (1): an `ATI2` block whose first half decodes to 0x40 and second half to 0xC0 samples as (0xC0, 0x40, 0xFF, 0xFF); an `ATI1` block decoding to 0x80 samples as (0x80, 0, 0, 0xFF). Note: on 16 Nov 2026 the answer in force becomes OF-10 (2), unless a GPU record of WP-45 step 3 has overruled it, and these cases change in the same commit to (0x40, 0xC0, 0xFF, 0xFF) and (0x80, 0xFF, 0xFF, 0xFF) (or to the record's values); the test reads no clock (amended 13 Nov 2026) |
| OF-T11 | OF-11 | with `VMMATE_D3D9_MSAA`: an `INTZ` texture cleared to depth 0.5 samples as (0.5, 0.5, 0.5, 0.5); `DF16` and `DF24` sample 0.5 in red (the test reads red only) |
| OC-T1 | OC-1 | pool 4 and 0x7FFFFFFF IC; width 0, height 0, volume depth 0 IC; format 12345 in the scratch pool IC |
| OC-T2 | OC-2 | managed offscreen plain surface IC; on Direct3D 9Ex a managed texture, cube texture and volume texture IC; without it a managed `A8R8G8B8` texture C |
| OC-T3 | OC-3 | `A8R8G8B8` textures: managed + `WRITEONLY` IC; system memory + `AUTOGENMIPMAP` IC; managed + `AUTOGENMIPMAP` with Levels 0 and 1 C, with Levels 2 IC; volume + `AUTOGENMIPMAP` IC; scratch + `AUTOGENMIPMAP` IC (amended 12 Nov 2026, run 10); scratch + `DYNAMIC` IC; managed + `DYNAMIC` IC; system memory + `DYNAMIC` C; default + `DYNAMIC` C; default + `DYNAMIC` + RT IC; volume + RT IC; managed + RT IC; system memory + DS (`D24S8`) IC; default + RT + DS IC; default + DS + `AUTOGENMIPMAP` (`D24S8`) C |
| OC-T4 | OC-4, OC-4a, OC-4b | `YUY2` offscreen surface: default IC, system memory IC, scratch C; `YUY2` texture: managed IC, scratch C; `D24S8` render target IC; `A8R8G8B8` depth buffer IC; `L8` render target IC; `D24S8` offscreen surface in the default pool C. Scratch surfaces and scratch textures in `L6V5U5` (61), `A2W10V10U10` (67), `CxV8U8` (117), `A1` and `S8_LOCKABLE` C, and the same formats IC in every other pool; an unknown FOURCC and the value 200 in scratch IC (amended 12 Nov 2026, run 10: OC-4a). `NULL`: render target C; texture + RT in the default pool C; texture with usage 0, cube texture + RT, offscreen surface, and any scratch request IC. With `VMMATE_D3D9_MSAA`: `INTZ` texture + DS in the default pool C, usage 0 in scratch IC (amended 12 Nov 2026, OC-4c), usage 0 managed IC; without it all IC |
| OC-T4c | OC-4c | with `VMMATE_D3D9_MSAA`, for `INTZ`, `DF24` and `DF16`, 16 x 16, one level: texture with `DEPTHSTENCIL` in the default pool C; IC for a texture with usage 0 in each of the four pools and with `DYNAMIC` in system memory, a cube texture with usage 0 in system memory and in scratch and with `DEPTHSTENCIL` in the default pool, a volume texture in system memory and in scratch, an offscreen plain surface in the default, system-memory and scratch pools, a render target and a depth buffer. Without the switch every one IC |
| OC-T4e | OC-4a | scratch cube texture (edge 16) and volume texture (16 x 16 x 4) C in each of the twelve formats; scratch texture, cube texture and volume texture in `BINARYBUFFER` C; scratch offscreen plain surface and default, managed and system-memory texture in `BINARYBUFFER` IC; `VERTEXDATA`, `INDEX16`, `INDEX32` and `A2B10G10R10_XR_BIAS` IC as scratch texture, cube texture, volume texture and offscreen plain surface (added 13 Nov 2026, Windows run 17) |
| OC-T5 | OC-5 | for `DXT1` to `DXT5` and every width and height from 1 to 8: an offscreen surface (default, system memory, scratch), a texture and a cube texture (width = height; default, managed, system memory, scratch) is C exactly when width and height are multiples of 4. For `YUY2` and `UYVY` the same grid: scratch C at every size, the other pools IC at every size |
| OC-T5a | OC-5a | `DXT1`, `DXT3`, `DXT5` volumes in the four pools: 1 x 1 x 1 IC, 2 x 3 x 5 IC, 4 x 4 x 3 C, 8 x 8 x 8 C, 4 x 8 x 7 C; `YUY2` volume 24 x 8 x 8: scratch C, managed IC |
| OC-T5b | OC-5b | with `VMMATE_D3D9_CAPS`, `ATI1` and `ATI2` at 4 x 4, 8 x 4, 5 x 6, 7 x 8, 4 x 7, 1 x 1 and 2 x 2: texture C in the four pools, offscreen surface C in default, system memory and scratch, managed cube texture C; volume: managed IC, scratch C; render target IC |
| OC-T6 | OC-4d (OC-6 withdrawn) | amended 12 Nov 2026 with Windows run 10: `D24S8` and `D16` as texture, cube texture and volume texture with usage 0: IC in all four pools; `D24S8` and `D16` offscreen plain surface in scratch IC; `D16_LOCKABLE` texture, cube texture, volume texture and offscreen plain surface in scratch C |
| OC-T6a | OC-6a | every cell of the table, on a Direct3D 9Ex device and without one, and the surface and volume sentences |
| OC-T7 | OC-7 | on Direct3D 9Ex, for each of the three `Ex` surface methods: usage 0 C; usage RT, DS, `DYNAMIC`, `WRITEONLY` and `AUTOGENMIPMAP` each IC; usage 0x800 C (amended 12 Nov 2026, run 10: `WRITEONLY` and `AUTOGENMIPMAP` added; 0x800 retained, WARP answers IC, a GPU record decides) |
| OC-T8 | OC-8 | buffers: scratch IC; pool 4 IC; managed on Direct3D 9Ex IC; managed C; managed + `DYNAMIC` and managed + `DYNAMIC` + `WRITEONLY` IC (amended 12 Nov 2026, run 10); default + `DYNAMIC` on Direct3D 9Ex C; default + RT IC; system memory + DS IC |
| OC-T9 | OC-9 | amended 12 Nov 2026, run 10. Non-NULL `pSharedHandle` without Direct3D 9Ex, with `*pSharedHandle` NULL and with it pointing at memory: IC for a texture, cube texture, volume texture and offscreen surface in each of the four pools and with pool 4, for a render target and a depth buffer, and with width 0; a buffer NA in the default, managed and system-memory pools and IC in scratch and with pool 4; nothing is created and `*pSharedHandle` is unchanged. With Direct3D 9Ex: the default pool passes for the texture, cube texture, volume texture, offscreen surface, render target and depth buffer, and a NULL `*pSharedHandle` is not NULL afterwards; a buffer is NA in the default and system-memory pools and IC in managed, scratch and pool 4; with `*pSharedHandle` pointing at memory a texture in system memory with Levels 1 passes, with Levels 0 or 2 IC, and an offscreen surface in system memory passes; with `*pSharedHandle` NULL both are IC; texture in managed or scratch IC; cube and volume texture in system memory IC; offscreen surface in scratch IC; with `*pSharedHandle` pointing at memory every failing creation sets the out pointer to NULL, except on Direct3D 9Ex a texture, cube texture, volume texture or buffer in the managed pool, which leaves it as it was, and no creation writes the memory (amended 13 Nov 2026, Windows run 20) |
| OC-T9a | OC-9a | on Direct3D 9Ex, with `*pSharedHandle` holding the address of a 64 KiB block of 0xA5: a default-pool texture, cube texture, volume texture and offscreen plain surface, a render target and a depth buffer each `E_INVALIDARG`, `*pSharedHandle` still the address, the out pointer NULL and the block still all 0xA5; a default-pool vertex buffer and index buffer NA (added 13 Nov 2026, LIC-O-10; amended 13 Nov 2026, Windows run 17: the six creations were `D3D_OK`, the retained answer; amended 13 Nov 2026, Windows run 20: the out pointer was "not set", OWN) |
| OC-T9b | OC-9a (b) | on Direct3D 9Ex, a default-pool texture created with a NULL `*pSharedHandle`, the value written passed back with the same description: `D3D_OK`, a second resource; with 8 x 8 or with `A8R8G8B8`: `E_INVALIDARG` (added 13 Nov 2026, Windows run 17); after the texture and every resource opened from the value are released, the value passed back gives `E_INVALIDARG` (retained, NEEDS-SOURCE; added 13 Nov 2026) |
| OL-T1 | OL-1 | `UnlockRect` on a never-locked level: texture level 0 and 1, through the texture and through the level surface, `D3D_OK`; cube face of a managed, system-memory or scratch cube texture through `IDirect3DCubeTexture9` `D3D_OK`, of a default-pool one IC (retained; WARP answers `D3D_OK`, a GPU record decides), and through its surface IC (amended 12 Nov 2026, run 10); offscreen surface, lockable render target, `D16_LOCKABLE` depth buffer IC; `UnlockBox` on a volume level IC; the same answers for a second unlock after lock and unlock |
| OL-T2 | OL-2 | `GetDC` on a system-memory offscreen surface: `R5G6B5`, `X1R5G5B5`, `R8G8B8`, `X8R8G8B8` succeed; `A8R8G8B8` and `A1R5G5B5` succeed (amended 12 Nov 2026, run 10: settled); `A2R10G10B10`, `A8B8G8R8`, `R3G3B2`, `P8`, `L8`, `A8L8`, `V8U8`, `Q8W8V8U8`, `DXT1`, `DXT5` IC |
| OL-T3 | OL-3, OL-3a | IC for: NULL `phdc` (our own choice; Windows does not survive the call, run 10); the surface locked; level 0 while level 1 of the same texture is locked; a second `GetDC` on the surface and on level 1 while level 0's context is out; a default-pool texture level that is not dynamic; a render target that is not lockable; a multisampled render target. A scratch `X8R8G8B8` offscreen surface and level 0 of a scratch `X8R8G8B8` texture IC (amended 12 Nov 2026, run 10) |
| OL-T4 | OL-4, OL-6 | with a context out on level 0 of a two-level texture: `LockRect` on levels 0 and 1 IC; `UnlockRect` on level 0 `D3D_OK` twice and on level 1 `D3D_OK` once, and the context is still out (a third `GetDC` is IC); `ReleaseDC` with another handle IC, on level 1 with the right handle IC, on level 0 with the right handle `D3D_OK`, again IC; then `LockRect` succeeds and shows a pixel GDI set. With a context out on a system-memory offscreen surface and on face +X of a managed cube texture: `LockRect` IC, the first `UnlockRect` `D3D_OK`, the second IC, GDI still draws and `ReleaseDC` is `D3D_OK`; on a default-pool offscreen surface the second `UnlockRect` is `D3D_OK` (retained; WARP answers IC, a GPU record decides) (amended 12 Nov 2026, run 10) |
| OL-T4a | OL-4 | context out on level 0 of a managed two-level texture: level 1's surface `LockRect` IC, `UnlockRect` `D3D_OK`, `LockRect` `D3D_OK`, `UnlockRect` `D3D_OK`, `UnlockRect` `D3D_OK`; for face +X of a managed cube texture with face -X the same, the last `UnlockRect` IC; then GDI draws and `ReleaseDC` is `D3D_OK` (added 13 Nov 2026, Windows run 17); through `IDirect3DTexture9`'s `LockRect` and `UnlockRect` level 1 gives the same five answers, through `IDirect3DCubeTexture9`'s face -X the same with the last `UnlockRect` `D3D_OK`; afterwards level 0's own `LockRect` is IC through its surface and through the texture (amended 13 Nov 2026, Windows run 20) |
| OL-T5 | OL-5, OL-5a | 64 x 32 texture: NULL, (0, 0, 64, 32), (0, 0, 1, 1), (63, 31, 64, 32) `D3D_OK`; (0, 0, 65, 32), (0, 0, 64, 33), (-1, 0, 4, 4), (0, -1, 4, 4), (4, 4, 4, 8), (8, 8, 4, 4), (64, 0, 70, 4) IC; the same on a cube texture of edge 32 with face 0 and with face 5; with face 6, 7 and 0x7FFFFFFF NULL and every rectangle IC. Volume 8 x 8 x 8: NULL, (0, 0, 0, 8, 8, 8) and (0, 0, 0, 1, 1, 1) `D3D_OK`; an empty box, a box inverted in x, a box with front after back, a box past the right edge, a box past the back and a box outside IC (amended 12 Nov 2026, run 10); a box (0xFFFFFFFF, 0, 0, 4, 4, 4) IC (added 13 Nov 2026, Windows run 17) |
| OL-T5b | OL-5b | amended 12 Nov 2026, run 10. An 8 x 8 system-memory texture and a default-pool texture: lock the source, fill it red, unlock, `UpdateTexture`: the destination is red; fill the source blue under `D3DLOCK_NO_DIRTY_UPDATE`, `UpdateTexture`: the destination is still red; `AddDirtyRect(0, 0, 4, 4)`, `UpdateTexture`: blue inside that rectangle, red outside it; `AddDirtyRect(NULL)`, `UpdateTexture`: all blue |
| OL-T5c | OL-5b (a), (b) | 8 x 8 system-memory source and default-pool destination, made red by a first update from another source: (a) the new source's first lock writes blue under `D3DLOCK_NO_DIRTY_UPDATE`, `UpdateTexture`: the destination is blue; (b) a two-level source filled red through locks and copied, then both levels filled blue under `D3DLOCK_NO_DIRTY_UPDATE` and level 1 locked with flags 0, whole and with the rectangle (2, 2, 4, 4), nothing written, `UpdateTexture`: both levels are still red, inside and outside the rectangle; a one-level source after a copy, filled blue under `D3DLOCK_NO_DIRTY_UPDATE`, then locked and unlocked with `D3DLOCK_READONLY`, `UpdateTexture`: the destination is still red (added 13 Nov 2026, LIC-O-9; amended 13 Nov 2026, Windows run 20: (a) was retained, and (b) expected level 0 blue and level 1 green, the retained answer) |
| OL-T5d | OL-5b (c) | on Direct3D 9Ex with `VMMATE_D3D9_COMPAT`: a 16 x 16 `X8R8G8B8` texture on application memory, filled red through a lock and copied; blue written into the application's memory outside a lock, `UpdateTexture`: the destination is still red; `AddDirtyRect(NULL)`, `UpdateTexture`: blue; without the switch the destination stays red after both copies (added 13 Nov 2026, LIC-O-9; amended 13 Nov 2026, Windows run 20: the first copy was blue, the retained answer) |
| OL-T5e | OL-5b | 8 x 8 system-memory source and default-pool destination, red through a lock and copied, then blue under `D3DLOCK_NO_DIRTY_UPDATE`: `AddDirtyRect(0, 0, 4, 4)` and `AddDirtyRect(4, 4, 8, 8)`, `UpdateTexture`: (1, 1) and (6, 6) blue, (6, 1) and (1, 6) red; a new pair, the same fill, then `LockRect` of (4, 4, 8, 8) with flags 0 writing green: (6, 6) green, (1, 1) red; a two-level pair, both levels blue under the flag, `AddDirtyRect(0, 0, 4, 4)`: level 0 (1, 1) blue and (6, 6) red, level 1 (0, 0) blue and (3, 3) red (added 13 Nov 2026, Windows run 17) |
| OL-T5f | OL-5b | 64 x 64 system-memory source and default-pool destination, red through a lock and copied, then the whole source blue under `D3DLOCK_NO_DIRTY_UPDATE`; 32 and 65 single-texel rectangles at (2i, 2j), each on a new pair: `AddDirtyRect` `D3D_OK` every time, `UpdateTexture` `D3D_OK`, every texel of the destination blue; a second `UpdateTexture` leaves the destination unchanged (added 13 Nov 2026; amended 13 Nov 2026, Windows run 24: a texel between the rectangles was red or blue); 31 single-texel rectangles added with `AddDirtyRect` and a 32nd made by a lock of level 0 with that rectangle and flags 0: every texel blue (retained, NEEDS-SOURCE; added 13 Nov 2026) |
| OS-T1 | OS-1 | all 25 kind pairs of the table with both pools default, as whole copies; OP to OP as a sub-rectangle copy yes, as a stretch with `POINT` and with `LINEAR` no (amended 12 Nov 2026, run 10); for T to RT, OP to OP, OP to RT and RT to RT every one of the 16 pool pairs (yes only for default to default); T to RT on a device without the caps bit: no |
| OS-T2 | OS-2 | filters 0, 1, 2 accepted; 3, 6, 7, 8 and 0x7FFFFFFF IC; on a 16 x 16 pair, source rectangle (0, 0, 0, 4), (4, 0, 2, 4), (0, 0, 17, 16) and (0, 0, 16, 17) IC, and the same as destination rectangles; (-2, 0, 4, 4) and (0, -2, 4, 4) IC as source and as destination rectangle, and the destination is unchanged (amended 12 Nov 2026, run 10) |
| OS-T3 | OS-3 | a 4-sample 32 x 32 render target with a red left half and a green right half: to a 1-sample 32 x 32 target and to a 16 x 16 target with `NONE` and with `LINEAR`, each `D3D_OK` and, on row e/2 of a destination e pixels wide, the pixel at x = e/2 - 1 red and the one at x = e/2 green; to a target of another format `D3D_OK` with those colours (amended 13 Nov 2026, Windows run 17: the colours were "pixels red or green, the middle column between"); 4-sample depth buffer to 1-sample depth buffer and the reverse IC (amended 12 Nov 2026, run 10: retained; WARP answers `D3D_OK`, a GPU record decides); 1-sample render target to 4-sample render target `D3D_OK`; to a 25 x 25 target with `NONE`, the pixel (12, 12) red or green, not a mix (retained; WARP gives ff808000, a GPU record decides; added 13 Nov 2026, Windows run 20) |
| OS-T4 | OS-4 | the 16 pool pairs: `D3D_OK` only for system memory to default |
| OS-T5 | OS-5 | equal formats `L8`, `DXT1`, `YUY2`, `D24S8` and 200 `D3D_OK`; `UNKNOWN` to `UNKNOWN`, `UNKNOWN` to `X8R8G8B8` and `X8R8G8B8` to `UNKNOWN` IC; `X8R8G8B8` to `A8R8G8B8`, `A8R8G8B8` to `X8R8G8B8`, `R5G6B5` to `X8R8G8B8`, `L8` to `X8R8G8B8` `D3D_OK`; `R32F` to `R16F`, `X8R8G8B8` to `L8`, `A8` to `L8`, `A8L8` to `L8`, `L16` to `L8`, `L8` to `A8`, `L8` to `L16`, `L8` to `A8L8`, `X8R8G8B8` to `A8B8G8R8`, `YUY2` to `X8R8G8B8`, `D24S8` to `X8R8G8B8` NA; adapter 1 IC for every pair; device type 3 NA for `X8R8G8B8` to `A8R8G8B8` (amended 12 Nov 2026, run 10) |
| OS-T5a | OS-5 | `X8R8G8B8` to `A8R8G8B8` with device types 0 and 5 `D3DERR_INVALIDDEVICE`, with 2 and 4 `D3D_OK` (added 13 Nov 2026, Windows run 17); with device types 6, 7, 0x7FFFFFFF and 0x80000000 `D3DERR_INVALIDDEVICE` (amended 13 Nov 2026, Windows run 20) |
| OM-T1 | OM-1 | pitches: `X8R8G8B8` 13 wide 52; `DXT1` 13 wide 32 with 2 rows for a height of 7; `DXT5` 4 wide 16; `R5G6B5` 3 wide 8 and 5 wide 12; `L8` 1 wide 4; `R8G8B8` 13 wide 40; `YUY2` 5 wide 12; `A8R8G8B8` 64 wide 256; `DXT1` 64 wide 128 and 2 wide 8; one format of each row of table O-2 at width 1 (4, 4, 4, 4, 8, 16); `D15S1` 1 wide 4 (retained); a 16 x 16 x 16 `A8R8G8B8` volume: row 64, slice 1024 |
| OM-T1a | OM-1a | scratch textures: `L6V5U5` 3 wide 8 and 13 wide 28; `A2W10V10U10` 13 wide 52; `MULTI2_ARGB8` 1 wide 8 and 13 wide 104; `S8_LOCKABLE` 5 wide 8; `A1` 1 wide 4 and 16 wide 4 (added 12 Nov 2026, run 10) |
| OM-T1b | OM-1a | scratch `A1` texture and offscreen plain surface: 17 wide 4, 32 wide 4, 33 wide 8, 64 wide 8, 2048 wide 256 (Windows run 20); no case for rectangle locks (added 13 Nov 2026, LIC-O-7) |
| OM-T1c | OM-1a | a scratch `BINARYBUFFER` texture has pitch 4 at the widths 1 to 4, 8 at 5 and 8, 12 at 12, and 16 at 13 and 16 (added 13 Nov 2026, Windows run 17; amended 13 Nov 2026, Windows run 20: the width 16 only) |
| OM-T2 | OM-2 | whole-level lock pointers minus level 0's: 8 x 8 `A8R8G8B8` with 4 levels 0, 256, 320, 336; 4 x 4 `L8` with 3 levels 0, 16, 24; 64 x 64 `DXT1` with 7 levels 0, 2048, 2560, 2688, 2720, 2728, 2736; in the system-memory and scratch pools, between the pointers of separate locks; in the managed pool through level 0's lock as in OM-T4 (bytes written at level 0's pointer plus the offset are what the level's own lock reads), because OM-2a (3) lets pointers of separate locks differ (amended 12 Nov 2026, LIC-O-1; the second-lock check is OM-T2a's) |
| OM-T2a | OM-2a | system-memory and scratch 8 x 8 `A8R8G8B8` textures with 4 levels and edge-4 `L8` cube textures with 3: every level's pointer is the same at a second and a third lock, with a lock of another level between them. Managed 8 x 8 `A8R8G8B8` texture with 4 levels: lock, write a pattern, unlock, draw with the texture, lock again, and again after `EvictManagedResources`: the bytes are the pattern in every level and every level's pointer is the one of its first lock (amended 12 Nov 2026, OM-2a (3): the test first asserted nothing about the pointer). A managed edge-4 `L8` cube texture with 3 levels: every level's pointer is the same at a second lock, after a draw and after `EvictManagedResources` (the last two taken with the 2D texture; added 13 Nov 2026, Windows run 17) |
| OM-T2b | OM-2b | managed and system-memory 8 x 8 `A8R8G8B8` texture with 4 levels, every level filled through its own lock with its own colour and, managed, the texture drawn: a whole-level lock of level 0 with flags 0, one with the rectangle (0, 0, 1, 1) and one with `D3DLOCK_READONLY` each show the colours of levels 1, 2 and 3 at offsets 256, 320 and 336; a lock of level 1 shows level 0's colour at -256 and those of levels 2 and 3 at +64 and +80; 16 bytes written at +64 under that lock are what level 2's own lock returns after the unlock. What the device samples of level 2 after that write is OM-T2c's (amended 12 Nov 2026, OM-2a (3): the test first asserted nothing under a read-only lock of level 0 or a lock of level 1) |
| OM-T2c | OM-2b (3) | managed 8 x 8 `A8R8G8B8` texture with 4 levels, level n filled with 0x40404040 + 0x10101010 x n through its own lock, drawn with `D3DSAMP_MAXMIPLEVEL` 0 and 3, `EvictManagedResources`, and drawn with `D3DSAMP_MAXMIPLEVEL` 2 (samples 0x60606060); lock level 1 whole with flags 0, write 16 bytes of 0xFF at +64, unlock; a read-only lock of level 2 reads 0xFFFFFFFF; a draw with `D3DSAMP_MAXMIPLEVEL` 2 samples 0x60606060; the same with 256 bytes of 0xEE written at -256 under the whole lock of level 1 (level 0's own lock reads 0xEEEEEEEE, a draw with `D3DSAMP_MAXMIPLEVEL` 0 samples 0x40404040) and with 16 bytes of 0xFF written at +64 under a lock of the rectangle (0, 0, 1, 1) of level 1 (added 13 Nov 2026, Windows run 17; amended 13 Nov 2026, Windows run 20: the sampled value was retained) |
| OM-T3 | OM-3 | cube texture, edge 4, `L8`, 3 levels: level 0 of face f at 32 x f, its levels at +16 and +24; a face of two levels of 12 and 4 bytes: offsets 0, 12, 16, 28 for the first two faces |
| OM-T4 | OM-4 | managed and system-memory 8 x 8 `A8R8G8B8` texture with 4 levels: lock level 0, write 64 bytes of 0x7F at offset 256, unlock; a read-only lock of level 1 shows 0x7F in all 64 bytes, and (managed) a draw that samples level 1 only gives 0x7F7F7F7F. With `AUTOGENMIPMAP` the write does not become level 1 |
| OM-T4a | OM-4a | managed 8 x 8 `A8R8G8B8` texture with 4 levels, every level filled through its own lock and the texture drawn: a second whole-level lock of level 0 that writes 16 green texels at offset 256: level 1's lock reads green and level 1 samples green; then a lock of level 0 with the rectangle (0, 0, 1, 1) that writes 16 white texels at offset 256: level 1's lock reads white and the centre of level 1 still samples green; a system-memory texture: both reads the same |
| OM-T5 | OM-5 | for managed textures in `A8R8G8B8`, `P8`, `L8`, `R5G6B5`, `R8G8B8` and `DXT1`: lock, write a pattern, unlock, draw with the texture, lock again: the same bytes in every row; a fresh level reads as zeros; a system-memory texture after `UpdateTexture` still reads its pattern |
| OM-T6 | OM-6, OM-6a, OM-6b | a 4 x 2 `A8R8G8B8` system-memory texture created on 32 bytes of 0xAB: with `VMMATE_D3D9_COMPAT` the lock pointer is the memory, the pitch 16 and the first byte 0xAB; without it the pointer is another, the pitch 16 and the first byte 0; the same for an offscreen surface; with the switch a 5 x 4 `R5G6B5` texture on application memory reports pitch 10 and a 5 x 4 `R5G6B5` offscreen surface pitch 12; with `*pSharedHandle` NULL the texture and the offscreen surface are IC (amended 12 Nov 2026, run 10) |
| OP-T1 | OP-1, OP-1a, OP-1b | managed texture, cube texture, volume texture, vertex buffer and index buffer: `SetPriority(5)` returns 0, `GetPriority` 5, `SetPriority(7)` returns 5; default, system-memory and scratch textures and a default buffer: `SetPriority(5)` returns 0 and `GetPriority` 0; level 0 surface of a managed texture: `SetPriority(3)` returns 0, `GetPriority` 0, and the texture's priority is unchanged; offscreen surface 0. On Direct3D 9Ex: a default texture, a default dynamic texture, a default buffer, an offscreen surface in the default pool, a render target and a depth buffer: `SetPriority(5)` returns 0, `GetPriority` 5, `SetPriority(7)` returns 5; system-memory and scratch textures 0; the level 0 surface of a default texture 0, and the texture's priority is unchanged (amended 12 Nov 2026, run 10) |
| OP-T2 | OP-2 | set planes 0 to 4 to distinct values and read each back; `SetClipPlane(5, a)` then `SetClipPlane(6, b)`: `GetClipPlane` of 5, 6, 40 and 0xFFFFFFFF all return b with `D3D_OK`, and planes 0 to 4 are unchanged; NULL `pPlane` IC for both methods (amended 12 Nov 2026, run 10: our own choice; Windows does not survive the call) |
| OD-T1 | OD-1 | a 16 x 16 render target with a 64 x 64 `D24S8` depth buffer, depth test on: clear colour and depth, draw a quad over the top-left 8 x 8: pixel (2, 2) is the quad's colour and (12, 12) the clear colour |
| OD-T2 | OD-2, OD-3 | a 4 x 4 `D16_LOCKABLE` depth buffer: with a 4 x 4 render target clear to 1.0 (all 16 texels read 0xFFFF); with a 1 x 1 render target clear to 0.5: texel (0, 0) reads 0x7FFF or 0x8000 and the other 15 still 0xFFFF; `D32F_LOCKABLE` cleared to 0.25 reads 0.25; `LockRect` on a `D24S8` depth buffer IC |
| OD-T2a | OD-2a | `Clear` with `D3DCLEAR_ZBUFFER` + `D3DCLEAR_TARGET` and no depth buffer: IC and the target keeps its colour; `Clear` with `D3DCLEAR_STENCIL`, with `D3DCLEAR_STENCIL` + `D3DCLEAR_TARGET` and with all three flags on a `D16` and on a `D16_LOCKABLE` depth buffer: IC and the target keeps its colour; the same three calls on a `D24S8` depth buffer: `D3D_OK` (amended 12 Nov 2026, run 10); on `D16_LOCKABLE` cleared to 1.0, the refused calls leave the centre texel 0xFFFF (added 13 Nov 2026, Windows run 17) |

### O.9 Open rules

The rows are section F's, to fold in. Every rule below was unconfirmed, value retained, until Windows
run 10 was judged on 12 Nov 2026; the last column now says what that record settled and what is still open, and "not
answered" means that the record cannot answer the rule (amended 12 Nov 2026): "retained" is the answer the current
build gives, learned from its tests and comments, not from a probe record, so no rule
of this section carries TODAY. "WARP" in the last column means a WIN+WARP record settles the rule; "WARP if it
agrees" means the driver decides and a WARP record settles it only when it equals the retained answer; "GPU" means
WARP cannot answer.

| Rule | What is retained until settled | Windows probe |
|---|---|---|
| OF-1 | adapter format `D3DFMT_UNKNOWN` gives `D3DERR_INVALIDCALL` on HAL, REF and SW; `NULLREF` does not look at it (retained: on every device type) | settled: WIN+WARP run 10, step F1 |
| OF-1a | the device type, the adapter format and the resource type are checked (retained: none of them) | settled: WIN+WARP runs 10 and 17, step F1, with Microsoft's display-format table (the adapter formats; amended 13 Nov 2026), and run 20, step F1, for the device types 6 and up (`D3DERR_INVALIDCALL`, as Microsoft's text gave; amended 13 Nov 2026); open: the order of the unrecorded pairs (run 17: 200 meets `SW`'s NA, invisible) |
| OF-3 (note), OF-2a | `AUTOGENMIPMAP` on a surface is `D3DERR_INVALIDCALL` (OF-2b; retained: as on a texture); the unnamed usage bits change nothing on the three texture types | settled: WIN+WARP runs 10 and 17, step F2: the surface, `DYNAMIC`, `QUERY_FILTER`, `QUERY_POSTPIXELSHADER_BLENDING`, `SOFTWAREPROCESSING`, `QUERY_WRAPANDMIP`, `DMAP` and 0x04000000 (amended 13 Nov 2026); run 20, step F2: the bits without a name (`D3DERR_INVALIDCALL`, taken for every such bit from the four recorded: 0x4, 0x400000, 0x80000000 and 0x04000000; retained: no change), and `RENDERTARGET` on `SURFACE` with `AUTOGENMIPMAP`, `QUERY_SRGBREAD` or `QUERY_FILTER` (as on `TEXTURE`; WARP agrees) and with `QUERY_VERTEXTEXTURE` (`D3DERR_INVALIDCALL`, OF-2b (3b); retained: the `TEXTURE` answer) (amended 13 Nov 2026); open: `QUERY_LEGACYBUMPMAP` on the texture types (WARP: the four bump formats only; GPU) |
| OF-2b | the requests the runtime refuses with `D3DERR_INVALIDCALL` before the format is looked at (added 12 Nov 2026; retained: `D3DERR_NOTAVAILABLE` or `D3DOK_NOAUTOGEN`) | settled: WIN+WARP run 10, step F2, and run 17, step F2 (`VOLUME`, (2a), (3a), (5a), (5b)) and step C3 ((5c)); run 20, step F2: (3b), (4a) (the four values answer as a value that is no format; WARP agrees with the retained `D3DERR_NOTAVAILABLE`), (5c) beyond usage 0 and (5d) `UNKNOWN` (`D3DERR_INVALIDCALL`; retained: `D3DERR_NOTAVAILABLE`) (amended 13 Nov 2026) |
| OF-4 | `NULL` with render-target usage on any type, and the usage mask | run 10: not answered, WARP does not offer `NULL`. 0x04000000: settled, WIN+WARP run 17, step F2 (OF-2b comes first; `D3DERR_INVALIDCALL` on every format and type; amended 13 Nov 2026). `NULL` itself: GPU |
| OF-7 | `X8L8V8U8` samples as (U, V, L, 1), L with all 8 bits (amended 13 Nov 2026; retained: the top 7 bits of L) | settled from Microsoft's text, L's 8 bits OWN (amended 13 Nov 2026); WARP does not offer the format (runs 10, 17 and 20, step F3), and a GPU record checks it |
| OF-8, OC-5b, OF-10 | ATI1N and ATI2N with `VMMATE_D3D9_CAPS`: types, usages, sizes, sampled channels; OF-10's channels are option C, the retained mapping until 16 Nov 2026, then BC5's order with Direct3D 9's defaults (amended 13 Nov 2026) | runs 10, 17 and 20: not answered, WARP does not offer them (steps F3 and C4); GPU, and for OF-10 a record of WP-45 step 3 on a GPU overrules either set when it comes; `VMMATE_D3D9_CAPS` flips its default only after a Mac title check: a Direct3D 9 title with ATI2N normal maps rendered with (1)'s order and with (2)'s, each compared against a reference render |
| OF-9 (luminance) | `L8`, `L16`, `A8L8`, `A4L4` replicate luminance into red, green and blue | settled for `L8`, `L16` and `A8L8`: WIN+WARP run 10, step F3 (WARP agrees); `A4L4`: not answered, WARP does not offer it; GPU |
| OF-11 | `INTZ` in all four channels; `DF16`, `DF24` in red | run 10: not answered, WARP does not offer them (step F3); GPU |
| OC-1 | a zero dimension gives `D3DERR_INVALIDCALL` | settled: WIN+WARP run 10, step C1 |
| OC-3 | `AUTOGENMIPMAP`: Levels above 1 refused, scratch refused (retained: accepted), depth textures accepted; `DYNAMIC` in scratch and with a bind usage refused | settled: WIN+WARP run 10, step C2, for Levels, scratch, `DYNAMIC` in scratch and `RENDERTARGET` + `DYNAMIC`; the two depth cells: not answered, WARP creates no depth texture; GPU |
| OC-4 | managed and system-memory creations follow `CheckDeviceFormat` | settled: WIN+WARP run 10, step C3 |
| OC-4a | scratch creates the `D3DFORMAT` members outside table O-1 (retained: refused) and refuses unknown FOURCCs and values that are no format | settled: WIN+WARP run 10, steps C3 and L4, for ten members, and two that WARP offers (`V16U16`, `Q16W16V16U16`), as texture and offscreen surface; and run 17, step C3, for their cube and volume kinds and the five further members (`BINARYBUFFER` created in scratch; amended 13 Nov 2026) |
| OC-4b | `NULL` as a render-target texture; refused elsewhere | run 10: not answered, WARP does not offer `NULL` (step C3); GPU |
| OC-4c | `INTZ`, `DF24`, `DF16` with the switch: only the default-pool depth texture is created | settled for a device that does not offer them (WIN+WARP run 10, steps C3 and C5, and run 13, step C5 with the three formats); GPU for the scratch pool of a device that offers them |
| OC-4d | scratch refuses the depth formats of row j and creates the lockable ones | settled: WIN+WARP run 10, steps C3 and C5 (`D24FS8`, `D24X4S4`, `D32F_LOCKABLE`: step L4, texture and offscreen surface only; corrected 12 Nov 2026) |
| OC-5, OC-5a | DXTn level 0 must be whole blocks in every pool; `YUY2`, `UYVY` and volume depth unchecked | settled: WIN+WARP run 10, step C4 (DXTn offscreen surfaces outside scratch: not answered, WARP offers none) |
| OC-6 | withdrawn 12 Nov 2026: system memory and scratch refuse depth-format textures | settled: WIN+WARP run 10, step C5 |
| OC-7 | `Ex` surface methods refuse RT, DS, `DYNAMIC`, `WRITEONLY` and `AUTOGENMIPMAP` in `Usage` (retained for the last two: accepted); every other bit accepted | settled for the five refusals: WIN+WARP run 10, step XC6; the other bits: WARP refuses 0x800 (run 10) and 0x4, 0x400000, 0x4000000 and 0x80000000 (run 17), the retained answer stands; GPU |
| OC-8 | managed + dynamic buffers are refused, as Microsoft says (retained: created) | settled: WIN+WARP run 10, step C7 |
| OC-9 | without Direct3D 9Ex `D3DERR_INVALIDCALL`, buffers `D3DERR_NOTAVAILABLE` (retained: `E_NOTIMPL`); on Direct3D 9Ex the handle is written (retained: left), buffers are refused, and a NULL `*pSharedHandle` in system memory is refused; application memory for offscreen surfaces | settled: WIN+WARP run 10, steps C8, XC8, L7 and XL7; a non-NULL `*pSharedHandle` in the default pool on Direct3D 9Ex: settled, WIN+WARP run 17, step XC8 (`E_INVALIDARG`; the retained "created, handle not written" is replaced; amended 13 Nov 2026); an open of a value our device wrote: OWN (OC-9a (b)); the out pointer and the memory: settled, WIN+WARP run 20, steps C8 and XC8 (the out pointer set to NULL on a failure, kept in the managed pool on Direct3D 9Ex; the memory never written, and read by a successful system-memory creation (`touched=read`); the OWN "not written" is replaced; amended 13 Nov 2026); how long a value our device wrote can be opened: retained, valid while a resource it names lives (NEEDS-SOURCE, a later WARP run; added 13 Nov 2026) |
| OL-1 | unlock of an unlocked level: `D3D_OK` for 2D texture levels and, outside the default pool, for a cube face through the cube texture (retained: `D3DERR_INVALIDCALL` there), `D3DERR_INVALIDCALL` elsewhere | settled: WIN+WARP run 10, step L1, outside the default pool; in the default pool WARP differs in two cells (a cube face through the cube texture: `D3D_OK`; a 2D texture level through its surface: `D3DERR_INVALIDCALL`), the retained answers stand; GPU |
| OL-2 | `GetDC` serves `A8R8G8B8` and `A1R5G5B5` (Microsoft: not supported) | settled: WIN+WARP run 10, step L2 (the retained answer confirmed against Microsoft's sentence) |
| OL-3 (multisampled), OL-3a | multisampled surface refused; scratch surface refused, as Microsoft says (retained: served); a NULL `phdc` crashes Windows, and our `D3DERR_INVALIDCALL` is our own choice | settled: WIN+WARP run 10, step L2 |
| OL-4 | with a context out: `LockRect` `D3DERR_INVALIDCALL`; the first `UnlockRect` `D3D_OK`, the second as OL-1 (retained: always `D3D_OK`) | settled: WIN+WARP run 10, step L2; the second unlock on a default-pool offscreen surface: WARP answers `D3DERR_INVALIDCALL`, the retained `D3D_OK` stands, GPU; a lock and a second unlock on another level or face through its surface: settled, WIN+WARP run 17, step L2 (amended 13 Nov 2026); the first surface's own lock after that (`D3DERR_INVALIDCALL`) and the texture interfaces: settled, WIN+WARP run 20, step L2 (amended 13 Nov 2026) |
| OL-5, OL-5a | `AddDirtyRect` refuses rectangles outside level 0 and a face above 5 (retained: face not checked); `AddDirtyBox` refuses invalid boxes (retained: accepts every box) | settled: WIN+WARP run 10, step L3 |
| OL-5b | `UpdateTexture` copies the dirty region only (retained, OWN: every level in full); a read-only lock adds no dirty region (MS) | settled: WIN+WARP run 10, steps S4 and XS4, for level 0, run 17, steps S4 and XS4, for a lower level, a rectangle lock and two rectangles, and run 20, steps S4 and XS4, for (a) a new texture (dirty as a whole, the retained answer), (b) a lock of level n >= 1 (nothing dirty; retained: the whole face) and (c) an application-memory source (follows the dirty region; retained: copied whole) (amended 13 Nov 2026); the number of rectangles: from 32 on the texture is dirty as a whole, WIN+WARP run 24, step S4 `many-rects` (retained: 64 kept apart, then a merge into their bounding rectangle; amended 13 Nov 2026); 3 to 31: not recorded, an implementation's choice meanwhile (a later WARP run); a rectangle lock of level 0 counts as one rectangle: retained, the lane's reading, NEEDS-SOURCE (added 13 Nov 2026) |
| OS-1 | offscreen plain to offscreen plain: a copy yes, a stretch no, as Microsoft's table says (retained: also when stretching) | settled: WIN+WARP run 10, step S1; the DT row and column are not recorded |
| OS-2 | rectangle refusals; negative edges refused (retained: taken as 0) | settled: WIN+WARP run 10, step S2 |
| OS-3 | a multisampled source is copied, scaled and converted in one call; a multisampled colour destination is accepted; multisampled depth refused | settled for the colour cases: WIN+WARP run 10, step S3 (WARP agrees; one colour, so the order of resolve and scale is not shown); the order: run 20, step S3, WARP mixes a seam pixel with `D3DTEXF_NONE`, which the retained order does not, so the retained answer stands, GPU (amended 13 Nov 2026); multisampled depth: WARP accepts it, the retained answer stands; GPU |
| OS-5 | adapter 1 or more `D3DERR_INVALIDCALL`, as Microsoft says, and device type `SW` `D3DERR_NOTAVAILABLE` (retained: neither checked); `UNKNOWN` `D3DERR_INVALIDCALL`; a format converts to itself; sources beyond Microsoft's list | settled: WIN+WARP run 10, step F4, for the adapter, device type 3, `UNKNOWN` and self-conversion, run 17, step F4, for device types 0, 2, 4 and 5, and run 20, step F4, for 6 and up (`D3DERR_INVALIDDEVICE`; retained: as `HAL`) (amended 13 Nov 2026); open: the source and target sets, where WARP's differ from ours (GPU) |
| OM-1 | pitch rounded up to 4; `D15S1` 4 bytes per texel | settled for the rounding: WIN+WARP run 10, step L4; `D15S1`: not answered, the scratch pool refuses it and WARP does not offer it (run 17); GPU |
| OM-1a | the pitches of the formats the scratch pool creates outside table O-1 (added 12 Nov 2026) | settled: WIN+WARP run 10, step L4; `A1` above 16 texels and `BINARYBUFFER` at the nine widths: WIN+WARP run 20, step L4 (ceil(W / 8) and W, rounded to 4; amended 13 Nov 2026); `A1` rectangle locks not specified (amended 13 Nov 2026, LIC-O-7) |
| OM-2, OM-3 | levels contiguous in level order; cube faces on 16-byte boundaries | settled: WIN+WARP run 10, step L5 |
| OM-2a | managed, system-memory and scratch lock pointers never change (part (3) amended 12 Nov on our decision: the retained "a managed pointer may move" is replaced) | settled: part (2), WIN+WARP run 10, step L5, and for cube textures run 17, step L5 (`stable=1`); part (3), WIN+WARP runs 13 and 17, step L8, all four records each, for 2D textures, with cube textures taken with them |
| OM-2b (other levels through a locked level's pointer; added 12 Nov, LIC-O-4; rewritten after OM-2a (3)) | under every lock the other levels' bytes are their contents; bytes written through another level's lock are what the level's own lock returns; what the device samples of them is not specified | settled for the bytes: WIN+WARP run 17, step L9 (`ro-l0`, `through-l1`, `own-lock`; amended 13 Nov 2026); what the device samples after a write through another level's lock: settled, WIN+WARP run 20, step L9 (the earlier content; WARP agrees with the retained answer; amended 13 Nov 2026); when the bytes reach the device later: not specified |
| OM-4 | a chain written through level 0 changes every level | settled: WIN+WARP run 10, step L6 (the sampled pixel is WARP's and agrees) |
| OM-4a | every whole-level lock of level 0 carries the other levels to the device; a rectangle lock does not (outside the rectangle's part) | settled: WIN+WARP run 10, step L6; the part inside the rectangle is not recorded |
| OM-5 | a fresh level reads as zeros; the copies of managed, system-memory and scratch levels are kept (amended 12 Nov, with OM-2a (3)) | settled: WIN+WARP run 10, step L5 |
| OM-6, OM-6b | `LockRect` returns the application's pointer; a texture's pitch is width x bytes per pixel, as Microsoft says (retained: OM-1's); an offscreen surface's is OM-1's | settled: WIN+WARP run 10, step XL7 |
| OP-1a, OP-1b | level surfaces keep no priority; on Direct3D 9Ex default-pool resources and standalone surfaces keep one, as Microsoft says (retained: 0) | settled: WIN+WARP run 10, steps P1 and XP1 |
| OP-2 | a clip plane index past the last is accepted and names the last plane (Microsoft: `D3DERR_INVALIDCALL`); a NULL `pPlane` crashes Windows, and our `D3DERR_INVALIDCALL` is our own choice | settled: WIN+WARP run 10, step P2 |
| OD-2, OD-3 | `Clear` leaves depth texels outside the render target; a lockable depth buffer reads back the device's values | settled: WIN+WARP run 10, step P3 (WARP agrees); the rounding stays the driver's |
| OD-2a | `D3DCLEAR_STENCIL` on a depth buffer without stencil is `D3DERR_INVALIDCALL`, as Microsoft says (retained: succeeds) | settled: WIN+WARP run 10, step P3, for the HRESULT; that nothing is cleared is not shown, the step's pixel field is unusable |

Twelve retained answers stood against a source before Windows run 10 was judged (amended 12 Nov 2026), and the
record decided all twelve. Ten are replaced by Windows' answer, which is the source's: OC-8, OL-3a, OS-1, OS-5's
adapter, OM-6b, OP-1b and OD-2a, which Microsoft's text contradicted; OC-6, withdrawn; and OC-3's scratch
autogeneration and OC-4a, which Microsoft's tables and sentences pointed against. Two are confirmed against
Microsoft's text: OL-2 (`GetDC` serves the two alpha formats) and OP-2 (an index past the last names the last
plane). No retained answer stands against both Microsoft's text and the record. Two stand against Microsoft's text
with the record's support (OL-2, OP-2), and two wait for a GPU record: OS-5's source set and OC-3's autogenerated
depth texture. Where a retained answer or a choice of ours differs from WARP's driver answer, the rule says so.
Still NEEDS-SOURCE, retained, after runs 10, 17 and 20 (amended 13 Nov 2026): OF-4 for `NULL` itself, OF-8 with
OC-5b, OF-10 (option C: retained until 16 Nov 2026), OF-9's `A4L4`, OF-11, OC-3's two depth cells, OC-4b, OC-4c's
scratch pool on a device that offers the three formats, OC-7's bits beyond the five it refuses (WARP refuses every
one asked), OL-1's two default-pool cells, OL-4's second unlock on a default-pool offscreen surface, OS-3's
multisampled depth and its order of resolve and scale (run 20: WARP mixes the seam pixel with `D3DTEXF_NONE`),
OS-5's source and target sets, OM-1's `D15S1` and OF-2a's `QUERY_LEGACYBUMPMAP` on the texture types, which need a
GPU record; and what no run has asked, which a later WARP run settles: OF-1a's unrecorded orders, OL-5b's answer for
3 to 31 dirty rectangles and whether a rectangle lock counts as one, the lock route of OL-5b (c) and how long OC-9a
(b)'s shared value can be opened. Windows run 17 settled, replacing the retained answer where it differed (amended
13 Nov 2026): OM-2b's bytes read and written through another level's lock, OF-1a's adapter formats, OF-2a's and
OF-2b's `DMAP`, `SURFACE`, `VOLUME` and 0x04000000 cases, OF-4's 0x04000000, OC-4a's cube and volume kinds and five
members (`BINARYBUFFER` created in scratch), OC-9a (`E_INVALIDARG`), OS-5's device types 0 to 5, OL-4's lock after
an unlock on another level, and OL-5b's lower level, rectangle lock and two rectangles. OF-7 is settled from
Microsoft's text, with L's 8 bits OWN (amended 13 Nov 2026). Windows run 20 settled, replacing the retained answer
where it differed (amended 13 Nov 2026): OF-2a's bits without a name and OF-2b's (3b), (5c) beyond usage 0 and (5d),
all `D3DERR_INVALIDCALL`; OS-5's device types 6 and up (`D3DERR_INVALIDDEVICE`); OC-9's and OC-9a's out pointer
(NULL) and memory; OL-4's texture interfaces; OL-5b (b) (a lower level's lock makes nothing dirty) and (c)
(application memory follows the dirty region). It confirmed the retained answer or Microsoft's text for OF-1a's
device types 6 and up, OF-2b (4a)'s four values, the other `RENDERTARGET` pairs on `SURFACE` of table O-1's notes,
OM-1a's `A1` above 16 texels and `BINARYBUFFER` at the nine widths, OM-2b's sampling after a write through another
level's lock, OL-4's first-surface lock and OL-5b (a). No record of run 20 offers `X8L8V8U8`, `ATI1` or `ATI2` (step
F3), so OF-7 and OF-10 stand as they are. Windows run 24 settled OL-5b's bound, replacing the retained answer
(amended 13 Nov 2026): from 32 rectangles the texture is dirty as a whole (retained: 64 kept apart, then a merge
into their bounding rectangle); every other line repeats run 20.

### O.10 What the clean lane must delete and write

Tier 1: the eight items below are redacted (bodies and docs; found by brace matching,
not displayed) and written again from the rules named. Nothing of the removed text is a source.

| File | Item | Write from |
|---|---|---|
| vmmate-d3d `d3d9/core.rs` | `release_cpu` | OM-5 with OM-2a (3): the copies of managed, system-memory and scratch levels are kept; only a default-pool level's copy may be handed over, where a later lock returns the same bytes (amended 12 Nov 2026: the row first allowed any policy) |
| vmmate-d3d9 `format.rs` | `view_swizzle` | OF-10 (the channel mapping of ATI2N and ATI1N with the switch: (1) until 16 Nov 2026, then (2), unless a GPU record overrules them; identity otherwise) |
| `format.rs` | `info_ext` | OF-3 for the base table, and the rows each switch adds: OF-8 with AT-2 (`VMMATE_D3D9_CAPS`), OF-5 (`VMMATE_D3D9_MSAA`), OF-7 (`VMMATE_D3D9_COMPAT`) |
| `format.rs` | `replicates` | OF-11 |
| `resource.rs` | module doc | a doc that names d3d9-tables.md section L and section O as the sources, and no other project |
| `resource.rs` | `check_device_format_ext` | OF-2 to OF-8 and OF-12 with table O-1; `RESZ` from MS-12 |
| `resource.rs` | `check_create_ext` | OC-1 to OC-6 with OC-4a, OC-4b, OC-4c, OC-5, OC-5a, OC-5b, and AT-3, AT-3a |
| `resource.rs` | test `d3d9ex_resource_access` | OC-T6a, OC-T7 and OC-T8 |

Tests that reach the stubs are ignored with `rewrite: d3d9-tables.md section O` until the rewrite passes them; the
redaction commit lists them.

Note of 12 Nov 2026 (LIC-O-1, LIC-O-2). `release_cpu`: OM-2a (3) lets a managed level's pointer move, so a rewrite
that frees copies and one that keeps them both conform. The retained build frees by default. A rewrite whose default
keeps every copy changes, against the retained build, how much of a 32-bit title's address space its managed
textures hold; whether to accept that is our decision, not a rule's. (Superseded 12 Nov 2026, our
decision on the record: OM-2a (3) now says that a managed level's pointer does not move, so the rewrite keeps the
copies of managed levels and `release_cpu` gives back default-pool copies only, OM-5.) `check_create_ext`: OC-4c and
OC-4d, with OC-6 withdrawn, say what is created in `INTZ`, `DF24`, `DF16` and the depth formats. The lock code:
OM-4a.

Tier 2: the code stays. In each of the 28 items the comment loses the other project's name, its file names and its
test names, and cites the rule instead: `com.rs` `app_memory` (OM-6), `check_device_format` (OF-1), `stretch_rect`
(OS-2, OS-3), `set_priority` (OP-1, OP-1b), `do_unlock` (OL-4), `pool_of` (OP-1a, OP-1b), `dirty_rect_ok` (OL-5);
`compat_tests.rs` `system_memory_on_app_memory_follows_the_switch` (OM-6, OM-6a); `core.rs` `chain_of` (OM-4),
`depth_written` (OD-3), `clear` (OD-2); `cpustore.rs` module doc (OM-2) and `faces_are_aligned` (OM-3); `format.rs`
`one_filled` (OF-9) and `pitch` (OM-1, OM-1a); `resource.rs` `check_format_conversion` (OS-5), `clip_plane_slot`
(OP-2), `check_stretch` (OS-1), `dc_format` (OL-2), `unlock_unlocked` (OL-1) and the tests `surface_blocks_creation`
(OC-4, OC-5), `volume_blocks_creation` (OC-5a), `shared_handles` (OC-9), `stretch_rules` (OS-1), `getdc_formats`
(OL-2), `update_texture_pools` (OS-4) and `ati_formats_with_caps` (OF-8, OC-5b); `tests/device.rs`
`depth_buffer_larger_than_render_target` (OD-1). Two neighbouring comments in `resource.rs` carry the same kind of
citation and belong to section N's items, not to these 28: `check_swap_chain` and `check_present_interval`.

Note of 12 Nov 2026 (Windows run 10 judged; the rule ids say what changed). Tier 1: `check_device_format_ext` is
written from OF-2b as well, which comes before every other check; `check_create_ext` from OC-3's scratch refusal of
`AUTOGENMIPMAP` and from OC-4a as amended, with OM-1a's pitches; the test `d3d9ex_resource_access` from OC-T7 and
OC-T8 as amended. Tier 2 items whose rule, or a rule beside it, was amended, so that the kept code is checked
against the new text and changed where it differs: `check_device_format` (OF-1 for `NULLREF`, OF-1a);
`unlock_unlocked` (OL-1: a cube face through `IDirect3DCubeTexture9`, outside the default pool); `dc_format` and the
test `getdc_formats` (OL-3a: scratch surfaces are refused); `do_unlock` (OL-4: the second unlock, a default-pool
offscreen surface apart); `dirty_rect_ok` (OL-5: the face; OL-5a: boxes); `check_stretch` and the test
`stretch_rules` (OS-1: no stretch between offscreen plain surfaces); `stretch_rect` (OS-2: negative edges are
refused); `check_format_conversion` (OS-5: the adapter, device type 3, `UNKNOWN`); `app_memory` and the test
`system_memory_on_app_memory_follows_the_switch` (OM-6a: a NULL `*pSharedHandle` is refused; OM-6b: the texture's
pitch); the test `shared_handles` (OC-9: no `E_NOTIMPL`, the handle written on Direct3D 9Ex, buffers);
`set_priority` and `pool_of` (OP-1b: default-pool resources and standalone surfaces on Direct3D 9Ex); `clear`
(OD-2a: the stencil flag); `pitch` (OM-1a). Kept code outside the 36 items changes with OC-7 (the three `Ex` surface
methods refuse `D3DUSAGE_WRITEONLY` and `D3DUSAGE_AUTOGENMIPMAP`), OC-8 (managed dynamic buffers are refused) and
OL-5b (`UpdateTexture` copies the dirty region only).

Note of 13 Nov 2026 (Windows run 17 judged; the rule ids say what changed). Tier 1: `check_device_format_ext` from
OF-2b (2a), (3a), (5a) to (5c) and OF-4; `check_create_ext` from OC-4a (`BINARYBUFFER`). Tier 2, checked against the
new text and changed where it differs: `check_device_format` (OF-1a: adapter formats other than the four display
formats are NA); `check_format_conversion` (OS-5: device types 0 and 5); `do_unlock` (OL-4: another level's lock
after its unlock); `pitch` (OM-1a: `BINARYBUFFER`); the test `shared_handles` (OC-9a). Kept code outside the items
changes with OL-5b (dirty rectangles kept apart; rectangle locks).

Note of 13 Nov 2026 (Windows run 20 judged; the rule ids say what changed). Tier 1: `check_device_format_ext` from
OF-2a and OF-2b (3b), (5a) (every undefined bit, taken from the four recorded), (5c) and (5d); `check_create_ext`
and the test `shared_handles` from OC-9 and OC-9a (the out pointer set to NULL on a failure, kept in the managed
pool on Direct3D 9Ex). Tier 2, checked against the new text and changed where it differs: `check_format_conversion`
(OS-5: device types 6 and up); `do_unlock` (OL-4: the texture interfaces while a context is out); `pitch` (OM-1a:
`BINARYBUFFER` and `A1`, confirmed). Kept code outside the items changes with OL-5b (b) (a lock of level n >= 1
makes nothing dirty) and (c) (application memory is copied by its dirty region only).

Note of 13 Nov 2026 (Windows run 24 judged). Kept code outside the items changes with OL-5b: from 32 dirty
rectangles since the last copy, the texture is dirty as a whole (the kept 64-rectangle merge into a bounding
rectangle does not match Windows). OC-9a (b)'s lifetime of a shared value is the retained reading, NEEDS-SOURCE; the
test `shared_handles` keeps it.
