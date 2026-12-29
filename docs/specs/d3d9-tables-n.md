# Behaviour specification: Direct3D 9 tables, section N (device, swap chain and presentation)

Section N of [d3d9-tables.md](d3d9-tables.md), kept in a file of its own so that two authors never edit one file.
Specification, written on 12 Nov 2026 by an author who did not write the implementation.
This file describes behaviour
only. It contains no code from Wine, vkd3d, DXVK or the modules it replaces. The source tags are those of
d3d9-tables.md's "Source tags" table.

## N. Device, swap chain and presentation (added 12 Nov 2026)

These rules replace the statements in `crates/vmmate-d3d/src/d3d9` and `crates/vmmate-d3d9/src/resource.rs` that
named another implementation or its tests as their source (exposure list of 12 Nov 2026, "N", 22 items): in
`com.rs` the three exports after `Direct3DCreate9Ex`, the device's default-pool counter, the cursor, the swap
chain's re-creation, `CreateAdditionalSwapChain`, `CheckDeviceState`, `Reset` and the refusal of the Ex interfaces;
in `fullscreen9.rs` the module's account of focus loss, the three device states, the message filter, the state a
Direct3D 9Ex `Reset` ends in and the focus part of going fullscreen; in `mod.rs` the switch for a multisampled back
buffer after `Present`; in `msaa_tests.rs` one test's reset case; and in `resource.rs` the swap chain shape, the
presentation interval and their test. The window's style, rectangle and z-order on going fullscreen are section
B's and are not restated.

Sources. Microsoft's pages, each named where it is used: "IDirect3DDevice9::Reset", "IDirect3DDevice9Ex::ResetEx",
"IDirect3DDevice9::TestCooperativeLevel", "IDirect3DDevice9Ex::CheckDeviceState", "Lost Devices (Direct3D 9)",
"Feature Summary (Direct3D 9 for Windows Vista)", "S_PRESENT", "D3DERR", "D3DPRESENT_PARAMETERS", "D3DSWAPEFFECT",
"D3DPRESENT", "D3DCREATE", "IDirect3D9::CreateDevice", "IDirect3D9Ex::CreateDeviceEx",
"IDirect3DDevice9::CreateAdditionalSwapChain", "IDirect3DDevice9::Present", "IDirect3DDevice9Ex::PresentEx",
"IDirect3DDevice9::SetCursorProperties", "IDirect3DDevice9::ShowCursor", "Direct3DCreate9Ex function",
"IUnknown::QueryInterface" and "WM_ACTIVATEAPP message" on learn.microsoft.com; Microsoft's DirectX-Specs, "D3D
Translation Layer Resource Interop" (github.com/microsoft/DirectX-Specs, d3d/TranslationLayerResourceInterop.md) for
the 9On12 functions; and Microsoft's header values through the `windows` crate's documentation
(`D3DPRESENT_BACK_BUFFERS_MAX` = 3, `D3DPRESENT_BACK_BUFFERS_MAX_EX` = 30). Windows run 10 covers this section
(amended 12 Nov 2026 from Windows run 10: the text that stood here said that no Windows record covers the section
yet). Run 10 is the probe of [windows-probes-no.md](windows-probes-no.md) WP-40 to WP-44, built at be80f671, in four
records, `docs/specs/probes/no/records/WIN-nprobe-<runner>-<arch>.txt`: the runners x64 (Windows Server 2025, build
26100) and arm64 (Windows 11, build 26200), each with an x86_64 and an i686 process, `d3d9.dll` 6.2.26100.33648,
.33296, .9549 and .9711 in that order, and WARP answering every device call. In the rules "step A5" means the record
lines that begin with `A5` (part A is WP-40, B is WP-41, C is WP-42, D is WP-43 and E is WP-44; the number is the
step's), "all four" means that the line stands in the four records, and "x64" means the two records of the x64
runner. A line cut with "..." is quoted for the keys that are left. The arm64 processes were not granted the
foreground (`# foreground SetForegroundWindow=0 fg_is_window=0`), so step C6, the real focus change, is read from
x64 only. Where Microsoft is silent the rule is NEEDS-SOURCE and keeps the answer of the current build
(learned from our own code and tests), and [windows-probes-no.md](windows-probes-no.md)
WP-40 to WP-44 name the probe step that settles it. Three retained answers contradict a sentence of Microsoft's
(NR-5, NL-5 (c) with NULL, NC-2; also NC-4 across `Reset`): each rule quotes the sentence, and we decided on
12 Nov 2026 that they keep today's answer until the record. (amended 12 Nov 2026 from Windows run 10) The record has
decided the four: it sides with the retained answer for NR-5's `TestCooperativeLevel`, for NL-5 (c) and for NC-2's
equal width, and with Microsoft for NC-4. It also sides with Microsoft against the retained answer for NP-4 and for
NL-5 (a) with a minimized window.

Windows run 13 (added 13 Nov 2026) is the probe built at 52810c95 on the same runners, Windows builds and `d3d9.dll`
versions (two oracle runs, 13a for the arm64 records and 13b for the x64 ones), in four records
`docs/specs/probes/no/records/WIN-nprobe-r13-<runner>-<arch>.txt`. Outside steps C10 and
C12, which 52810c95 changed or added, each record repeats run 10's record of its runner and architecture line for
line, apart from values that are handles, pointers or addresses (the `wp` of `id=0085` and `id=0014`, the `lp` of
the position messages and of `id=0024`, the thread id in the `lp` of `id=001c`, the values step A1 prints on arm64,
see NX-3 and NX-4, and the elapsed seconds of the `exit` line), messages that come from the shell and
not from the runtime (`id=007f`, `id=031f` and how many `id=0085` and `id=0014` arrive), three position messages
that run 13 lacks (one `id=0047` in step C11 and one in the 9ex/split/0 block of step C10 before its `from=ok` case,
both in the x64 i686 record, and one `id=0046` in step C6 of the x64 x86_64 record) and one `released` line of step
C8, which follows the cases run 13 added to step C10 and step C12 on the same device and so is no repeat of run 10's
(NF-4). Every state line and every HRESULT is the same. So where run 10's two x64
records disagree, run 13's disagree the same way (NL-2, NR-1b): the difference follows the architecture of the
process, not the run. A rule that cites run 10 alone stands for run 13 as well.

Windows run 20 (added 13 Nov 2026) is the probe built at 41503f4f on the same runners, Windows builds and `d3d9.dll`
versions (two oracle runs, 20a for the arm64 records and 20b for the x64 ones), in four records
docs/specs/probes/no/records/WIN-nprobe-r20a-arm64-<arch>.txt and WIN-nprobe-r20b-x64-<arch>.txt. 41503f4f adds step
C16, cases (d) and (e) of step C10, the `sim-away-again`, `away-sent` and `back-sent-nofg` cases, new devices for
the noreset cases, step C15's wait in step C6, `mode_now` on the in-reset lines and the `above`, `topmost` and
`aapp` keys at the end of every state line (WP-42), and its arm64 processes, which again had no foreground, skip 41
cases per record. Compared by script with handle and pointer keys masked, each record repeats run 17's record of its
runner and architecture in every state line and HRESULT, apart from the cases 41503f4f changed: the noreset cases
and step C6's 9Ex lines, which now start from a new device or wait for the message (NL-2), step C4's nested 9Ex
case, which follows the noreset case on its new device, the arm64 cases of step C10 (b), which are now skipped, step
C13's `cds` keys
after the destruction, which are now called (NL-5), and on arm64 the window keys of steps C8, C10 and C11, which now
start from a new device in place of a TRUE that changed nothing there. The two x64 records now agree in every line
apart from `waited`, except `topmost` and `above` in step C14 and NR-1b's 9Ex case (c). Every arm64 line that was
not skipped
agrees with the x64 line apart from `fg`, except `topmost` and `above` (NL-3's z-order), step C10 cases (d) and (e)
(NR-1a, NR-1b), window keys that a step without lines left, and the 9Ex fullscreen keys that the arm64 comment
names. Arm64 took 721 and 744 seconds, x64 148 and 150.

Windows run 24 (added 13 Nov 2026) is the probe built at 75024222 on the same runners, Windows builds and `d3d9.dll`
versions (two oracle runs, 24a for the arm64 records and 24b for the x64 ones), in four records
docs/specs/probes/no/records/WIN-nprobe-r24a-arm64-<arch>.txt and WIN-nprobe-r24b-x64-<arch>.txt. 75024222 adds step
C17 (a plain `Reset` against `ResetEx` on a 9Ex device, NL-2; WP-42), which the arm64 processes skip, having no
foreground again. Compared by script with handle and pointer keys masked, each record repeats run 20's record of its
runner and architecture in every line outside step C17 except message lines that name no rule: paint and frame
messages (0x000F, 0x0014, 0x0046, 0x0047, 0x0083, 0x0085, 0x031F, 0x0322) differ in number, as do 0x007F and 0x001A
in the x64 records; one 0x0003 and 0x0024 pair at the focus window is missing from each x64 record; and step C15's
last 0x007E line in 9ex/same/nwc, the display's return at the arrangement's end, now follows step C17. No state
line, HRESULT or message line that a rule cites moved. Arm64 took 638 and 654 seconds, x64 124 and 121.

Who answers. Everything in this section is the Direct3D 9 runtime's work, not the driver's: parameter checks, device
states, the focus window, the cursor's rules and the export table do not depend on the adapter. A record from the
hosted runners (HAL device on WARP) therefore settles each rule; only NM-1's pixel contents are undefined by
Microsoft and are not settled by any record. (amended 12 Nov 2026 from Windows run 10) One answer of the record may
depend on the adapter: WARP refuses `OVERLAY` on a 9Ex device. NP-1 follows the record and leaves an adapter with
overlay hardware to a GPU record (amended 12 Nov 2026, our decision on the record: the sentence that stood
here kept the refusal apart as possibly the adapter's and the retained answer in force).

Words. A **Direct3D 9Ex device** is a device created from an object of `Direct3DCreate9Ex` (or the 9On12 function of
NX-1), by `CreateDevice` or `CreateDeviceEx`; a **Direct3D 9 device** is one created from an object of
`Direct3DCreate9` [WIN, Windows run 10, step A4, for a device that `CreateDevice` makes on a 9Ex object: `A4 qi
kind=9exc obj=dev iid=ex hr=00000000 ptr=1 ref_before=3 ref_after=4`, all four; no other step makes such a device,
so the other rules hold for it by this answer alone]. The **implicit swap chain** is the one the device is created
with. The **focus window** is `hFocusWindow` of the creation call, or the device window when that is NULL (NF-1).
HRESULT values: `D3DERR_DEVICELOST` 0x88760868, `D3DERR_DEVICENOTRESET` 0x88760869, `D3DERR_NOTAVAILABLE`
0x8876086A, `D3DERR_INVALIDCALL` 0x8876086C, `S_PRESENT_OCCLUDED` 0x08760878 (`d3d9.h`), and
`S_PRESENT_MODE_CHANGED` 0x08760877 (added 12 Nov 2026 from Windows run 10, whose lines print the value, NL-5a; the
name is MS "S_PRESENT"'s as remembered, and the lead checks the pair against `d3d9.h`).

### N.0 The items and their rules

| Tier | File | Item | Rules |
|---|---|---|---|
| 1 | vmmate-d3d `com.rs` | `Direct3DCreate9On12Ex` | NX-1, NX-1a, NX-1b, NX-2 |
| 1 | `com.rs` | `Direct3D9EnableMaximizedWindowedModeShim` | NX-3 |
| 1 | `com.rs` | `Direct3D9ForceHybridEnumeration` | NX-4 |
| 2 | `com.rs` | `Gamma9` (the line above it: the live default-pool resources) | NR-3 |
| 2 | `com.rs` | `Cursor9` | NC-1, NC-3 |
| 2 | `com.rs` | `reset_swapchain` | NR-6, NR-7 |
| 2 | `com.rs` | `set_cursor_properties` | NC-2, NC-4 |
| 2 | `com.rs` | `show_cursor` | NC-1, NC-3 |
| 2 | `com.rs` | `create_additional_swap_chain` | NS-1 to NS-4, NP-6 |
| 1 | `com.rs` | `check_device_state` | NL-5, NL-5a |
| 1 | `com.rs` | `reset_with` | NR-1 to NR-5 (with NR-1a, NR-1b, NR-1c, NR-5a), NR-8, NR-9 |
| 2 | `com.rs` | `qi_not_ex` | NQ-1, NQ-1a, NQ-2 |
| 1 | `fullscreen9.rs` | module doc | NL-1 to NL-4 (with NL-2a, NL-2b, NL-2c), NL-7, NL-8, NF-1 |
| 1 | `fullscreen9.rs` | `STATE_OK` (the three states) | NL-1 |
| 1 | `fullscreen9.rs` | `FILTERED` | NF-3, NF-3a, NF-3b |
| 2 | `fullscreen9.rs` | `set_state` | NR-8 |
| 1 | `fullscreen9.rs` | `apply` | NF-1, NF-2, NF-4 to NF-6 (with NF-4a, NF-5a) |
| 1 | vmmate-d3d `mod.rs` | `msaa_discard` | NM-1 |
| 2 | `msaa_tests.rs` | `multisampled_swap_chain_presents_and_resets` | NM-2 |
| 2 | vmmate-d3d9 `resource.rs` | `check_swap_chain` | NP-1 to NP-3 (order: NP-5, NP-5a) |
| 2 | `resource.rs` | `check_present_interval` | NP-4 |
| 2 | `resource.rs` | `swap_chain_shapes` (test) | NP-T1 |

(12 Nov 2026, Windows run 10) Two rules were added from the record, NR-1c with `reset_with` and NL-5a with
`check_device_state`. The record also changes what four tier 2 items must do: `create_additional_swap_chain` applies
NP-1 to NP-4 (NP-6), `check_present_interval` depends on `Windowed` (NP-4), `Gamma9`'s counter gains state blocks
and queries (NR-3), and `set_cursor_properties` and `Cursor9` follow NC-2 and NC-4 as amended.

### N.1 Exports of the DLL

- NX-1. `HRESULT WINAPI Direct3DCreate9On12Ex(UINT SDKVersion, D3D9ON12_ARGS *pOverrideList, UINT
  NumOverrideEntries, IDirect3D9Ex **ppOutputInterface)` "creates the Direct3D9Ex active display adapter enumerator
  with optional overrides to use D3D9On12", and "if zero is specified for NumOverrideEntries, this method behaves
  like Direct3DCreate9Ex" (MS DirectX-Specs, "Function: Direct3DCreate9On12Ex"). An override entry applies only when
  its `Enable9On12` is TRUE ("Set TRUE to use 9On12 with the corresponding adapter", same page). So with
  `NumOverrideEntries` = 0, a NULL list, or a list in which no entry has `Enable9On12` TRUE, the call returns what
  `Direct3DCreate9Ex(SDKVersion, ppOutputInterface)` returns, HRESULT and object. [MS for zero entries; WIN, Windows
  run 10, step A2, for a list whose entries all have `Enable9On12` FALSE: `A2 on12ex n=1 enable=0 hr=00000000 obj=1
  entry_changed=0`, all four; the line prints the HRESULT, the object and that the entry was not written, and does
  not ask the object for `IID_IDirect3D9Ex`]
- NX-1a. An entry with `Enable9On12` TRUE is ignored, whatever its `pD3D12Device` and queues: the call still
  behaves as `Direct3DCreate9Ex`, the list is never read past `NumOverrideEntries` entries and is never written,
  and no reference is taken on anything in it. There is no Direct3D 12 mapping layer in this implementation. Every
  device then answers `E_NOINTERFACE` for `IDirect3DDevice9On12`, as Microsoft specifies for a device that is not a
  9On12 device ("If the D3D9 device is not a 9on12 device, QueryInterface will fail with E_NOINTERFACE", same
  page). [OWN; MS for the QueryInterface answer]
- NX-1b. `ppOutputInterface` NULL: Windows does not survive the call, so no application depends on an answer
  (amended 12 Nov 2026 from Windows run 10: the text that stood here said that the call returns `D3DERR_INVALIDCALL`
  and nothing is created, as a NEEDS-SOURCE answer). Our own choice stays the error our build returns:
  `D3DERR_INVALIDCALL`, and nothing is created. When the call fails with a non-NULL pointer, NULL is stored through
  it ("If the function fails, NULL is inserted here", MS "Direct3DCreate9Ex function"). [MS for the NULL stored;
  WIN, Windows run 10, step A2, for the NULL pointer: `A2 on12ex out=null crashed code=c0000005 at=d3d9.dll+8e4d1
  thread=main` (the x64 x86_64 record; the other three have the line with another offset); OWN for the HRESULT]
- NX-2. `IDirect3D9 * WINAPI Direct3DCreate9On12(UINT SDKVersion, D3D9ON12_ARGS *pOverrideList, UINT
  NumOverrideEntries)` follows NX-1 and NX-1a with `Direct3DCreate9` in place of `Direct3DCreate9Ex`: "If zero is
  specified for NumOverrideEntries, this method behaves like Direct3DCreate9" (MS DirectX-Specs, "Function:
  Direct3DCreate9On12"). It returns the object or NULL. [MS; OWN for enabled entries]
- NX-3. The DLL exports the name `Direct3D9EnableMaximizedWindowedModeShim`. The function takes one 32-bit argument
  (`stdcall` on x86: it removes 4 bytes), returns the 32-bit value 0 for every argument and changes nothing: no
  later call of any rule in this file depends on it. Microsoft documents neither the export nor its meaning. [WIN,
  Windows run 10, step A1, for the export and the argument bytes: `A1 export ord=36
  name=Direct3D9EnableMaximizedWindowedModeShim` (x64; ordinal 33 on arm64, and the ordinal is no part of this rule)
  and `A1 shim present=1 argbytes=4 ret0=00000000 ret1=00000000` (the x64 i686 record). NEEDS-SOURCE for the return
  value (amended 12 Nov 2026 from Windows run 10: the text that stood here asked the probe what the function returns
  for 0 and 1): three records return 0 for both arguments, and the arm64 i686 record has `A1 shim present=1
  argbytes=4 ret0=72d11090 ret1=72d11090`, which is not a defined value (it reads like an address, or a register
  left as it was). The records disagree, so no value is a rule; retained: 0. A further run would have to print the
  value for several arguments in more than one process on each runner: a value that changes from process to process
  says that the function returns nothing a caller can use. Run 13 (added 13 Nov 2026) repeats 0 for both arguments
  in the three records that had it, and the arm64 i686 record has another address-like value, `A1 shim present=1
  argbytes=4 ret0=72b31090 ret1=72b31090`: there the value changes from process to process. Retained: 0, which six
  of the eight lines of the two runs return. The probe at 367bc269 calls the function with 0, 1 and 2 in two
  processes (WP-40 step 1). Run 17 (amended 13 Nov 2026 from Windows run 17
  (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt and WIN-nprobe-r17b-x64-<arch>.txt, two oracle
  runs)) makes those calls: three records return 0 for 0, 1 and 2 in both processes, `A1 shim present=1 argbytes=na
  ret0=00000000 ret1=00000000 ret2=00000000 base=40e70000` (x64 x86_64), and the arm64 i686 record returns one value
  in both processes for every argument, `A1 shim present=1 argbytes=4 ret0=72b91090 ret1=72b91090 ret2=72b91090
  base=72b90000`, the DLL's base plus 0x1090, as the address-like values of runs 10 and 13 are: an address, not a
  value. Retained: 0. OWN for "changes nothing": this implementation has no compatibility shim to switch]
- NX-4. The DLL exports ordinal 16 without a name. The function takes one 32-bit argument (4 bytes on x86), returns
  the 32-bit value 0 and changes nothing: there is one adapter, and nothing to choose between. The crate may give
  the function any internal name; no export name goes with it. [WIN, Windows run 10, step A1, for the unnamed
  ordinal and the argument bytes: `A1 export ord=16 name=-` (all four) and `A1 ord16 present=1 named=0 argbytes=4
  ret0=00000000` (the x64 i686 record). NEEDS-SOURCE for the return value (amended 12 Nov 2026 from Windows run 10:
  the text that stood here asked the probe for the return value for 0): the four records return four values for
  argument 0, 00000000 above, `A1 ord16 present=1 named=0 argbytes=na ret0=0000000b` (x64 x86_64), `A1 ord16
  present=1 named=0 argbytes=na ret0=24286000` (arm64 x86_64) and `A1 ord16 present=1 named=0 argbytes=4
  ret0=72d11120` (arm64 i686); none is a defined value, so no value is a rule; retained: 0. A further run would have
  to show one value twice, in two processes and for two arguments, before any value is a rule. Run 13 (added 13 Nov
  2026): the x64 records repeat their values, `A1 ord16 present=1 named=0 argbytes=na ret0=0000000b` (x64 x86_64)
  included, and the arm64 records print others, `A1 ord16 present=1 named=0 argbytes=na ret0=5c526000` (arm64
  x86_64) and `A1 ord16 present=1 named=0 argbytes=4 ret0=72b31120` (arm64 i686), so on arm64 the value changes from
  process to process; the probe passes one argument only, so the condition above is not met; retained: 0, which only
  the x64 i686 record returns, the x64 x86_64 one returning `0000000b` in both runs, so 0 is our own choice (OWN)
  until the condition is met. The probe at 367bc269 calls the function with 0, 1 and 2 in two processes (WP-40 step
  1), which meets it once recorded. Run 17 (amended 13 Nov 2026 from Windows run 17
  (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt and WIN-nprobe-r17b-x64-<arch>.txt, two oracle
  runs)) records it: each record repeats its own values in both processes, and the records disagree: `A1 ord16
  present=1 named=0 argbytes=4 ret0=00000000 ret1=00000001 ret2=00000002 base=75260000` (x64 i686, the argument
  back), `A1 ord16 present=1 named=0 argbytes=na ret0=0000000b ret1=0000000d ret2=0000000d base=40e70000` (x64
  x86_64), `A1 ord16 present=1 named=0 argbytes=na ret0=80296000 ret1=80296000 ret2=80296000 base=7ffc0000` (arm64
  x86_64, another value than in run 13) and `A1 ord16 present=1 named=0 argbytes=4 ret0=72b91120 ret1=72b91120
  ret2=72b91120 base=72b90000` (arm64 i686, the DLL's base plus 0x1120). The condition is met within single records,
  but no value holds across them, so no value is a rule; retained: 0, our own choice (OWN). OWN for "changes
  nothing"]
- NX-5. The rest of the export table (which names and ordinals Windows exports beside those of NX-1 to NX-4 and the
  documented `Direct3DCreate9` and `Direct3DCreate9Ex`) is not specified here; WP-40 step 1 records Windows' whole
  table for a later rule. (12 Nov 2026, Windows run 10: the record holds the table, 23 entries with ordinals 16 to
  38, of which 16 to 19, 22 and 23 have no name, with `A1 export ord=20 name=Direct3DCreate9On12` and `A1 export
  ord=21 name=Direct3DCreate9On12Ex` in all four; from ordinal 24 on the two runners give the same names other
  ordinals, so a rule could fix ordinals 16 to 23 and the set of names only. Still not specified here.)
- NX-T. Tests: NX-T1, `Direct3DCreate9On12Ex(D3D_SDK_VERSION, NULL, 0, &p)` returns `S_OK` and an object that
  answers `IID_IDirect3D9Ex`; NX-T2, the same with one entry whose `Enable9On12` is TRUE and whose other members are
  NULL: the same answers, the entry's bytes unchanged, and a device created from the object answers `E_NOINTERFACE`
  for `IDirect3DDevice9On12` (the interface id is the one Microsoft's `d3d9on12.h` declares; the lane takes it from
  the Windows SDK header or the `windows` crate, since DirectX-Specs does not print it); NX-T3, a NULL out pointer
  returns `D3DERR_INVALIDCALL` (amended 12 Nov 2026, run 10: the test checks our own choice, NX-1b; Windows does not
  survive the call); NX-T4, `Direct3DCreate9On12(D3D_SDK_VERSION, NULL, 0)` returns an object that refuses
  `IID_IDirect3D9Ex` (NQ-1); NX-T5, the DLL's export table has `Direct3D9EnableMaximizedWindowedModeShim` by name
  and ordinal 16 without a name, and both functions return 0 for arguments 0 and 1 (amended 12 Nov 2026, run 10: the
  export table is Windows'; the return values are the retained ones, since Windows' are not defined values, NX-3 and
  NX-4).

### N.2 The Ex interfaces

- NQ-1. `QueryInterface` for `IID_IDirect3D9Ex` on an object of `Direct3DCreate9`, for `IID_IDirect3DDevice9Ex` on a
  Direct3D 9 device, and for `IID_IDirect3DSwapChain9Ex` on a swap chain of a Direct3D 9 device (implicit or
  additional) returns `E_NOINTERFACE` (0x80004002) and stores NULL through the out pointer; the object's reference
  count does not change. This holds on every interface pointer of the object, its `IUnknown` included. Every other
  interface id is answered as before. [WIN, Windows run 10, step A4: `A4 qi kind=9 obj=d3d iid=ex hr=80004002 ptr=0
  ref_before=2 ref_after=2`, and the same HRESULT, NULL and unchanged count for the device and for both swap chains,
  all four. NEEDS-SOURCE still for the object's other interface pointers, since the step asks through one pointer;
  retained: as written]
- NQ-1a. With a NULL out pointer Windows does not survive the same calls, so no application depends on an answer
  (amended 12 Nov 2026 from Windows run 10: the text that stood here said that the calls return `E_POINTER`
  (0x80004003), from Microsoft's sentence). Our own choice stays the error our build returns, `E_POINTER`, which is
  what Microsoft's sentence asks. ["If ppvObject (the address) is nullptr, then this method returns E_POINTER", MS
  "IUnknown::QueryInterface"; WIN, Windows run 10, step A4: `A4 qi-null kind=9 obj=d3d crashed code=c0000005
  at=d3d9.dll+90639 thread=main` (the x64 x86_64 record; all twelve cases of the step, the objects, devices and swap
  chains of every kind, end the same way in all four records, at other offsets); OWN for the HRESULT]
- NQ-2. The same three calls on an object of `Direct3DCreate9Ex`, on a Direct3D 9Ex device and on its swap chains
  return `S_OK` and the Ex interface. [MS "Direct3DCreate9Ex function", "IDirect3D9Ex::CreateDeviceEx": the calls
  return these interfaces; WIN, Windows run 10, step A4, for the device `CreateDevice` makes on a 9Ex object: `A4 qi
  kind=9exc obj=dev iid=ex hr=00000000 ptr=1 ref_before=3 ref_after=4`, all four, and its swap chains answer `S_OK`
  as well]
- NQ-T. Tests: NQ-T1, the three refusals with the out pointer preset to a non-NULL value (it is NULL afterwards) and
  the reference count read before and after; NQ-T2, the three with a NULL out pointer return `E_POINTER` (amended 12
  Nov 2026, run 10: the test checks our own choice, NQ-1a; Windows does not survive the calls); NQ-T3, the three
  successes on Ex objects, for a `CreateDeviceEx` device and for a `CreateDevice` device of the Ex object.

### N.3 Presentation parameters

These rules apply to the `D3DPRESENT_PARAMETERS` of `CreateDevice`, `CreateDeviceEx`, `Reset` and `ResetEx`; NP-6 says
what `CreateAdditionalSwapChain` checks.

- NP-1. `SwapEffect`. The values are `D3DSWAPEFFECT_DISCARD` 1, `FLIP` 2, `COPY` 3, `OVERLAY` 4 and `FLIPEX` 5;
  `OVERLAY` and `FLIPEX` are "only available in Direct3D9Ex" (MS "D3DSWAPEFFECT"). A Direct3D 9 device accepts 1 to
  3 and a Direct3D 9Ex device 1 to 3 and 5. Every other value (0, 6, 0xFFFFFFFF), 4 or 5 on a Direct3D 9 device, and
  `OVERLAY` (4) on a Direct3D 9Ex device, is refused with `D3DERR_INVALIDCALL` (amended 12 Nov 2026, the lead's
  decision on the record: the text that stood here said that a Direct3D 9Ex device accepts 1 to 5, and kept
  "accepted" for `OVERLAY` as a retained answer; a retained answer does not stand against the only recorded lines).
  [MS for the sets; WIN, Windows run 10, step A5, for the HRESULT: `A5 reset kind=9 se=00000000 count=1 hr=8876086c
  ...`, `A5 reset kind=9 se=00000004 count=1 hr=8876086c ...` and `A5 reset kind=9ex se=00000006 count=1 hr=8876086c
  ...`, all four, with `A5 reset kind=9ex se=00000005 count=1 hr=00000000 ...` for `FLIPEX`. For `OVERLAY` on a 9Ex
  device, WIN, step A5, all four: `A5 reset kind=9ex se=00000004 count=1 hr=8876086c count_after=1 ...` and `A5
  create kind=9ex se=00000004 count=1 hr=8876086c count_after=1`, the same for every count, in `Reset` and in
  `CreateDeviceEx`. Microsoft's page says of `OVERLAY` that "the overlay operation is performed in hardware" and
  names no capability bit that a caller could test, so the rule follows the record and ties the answer to nothing.
  NEEDS-SOURCE: an adapter with overlay hardware, which the record's adapter (WARP) is not; our device has none, so
  the refusal is our answer either way; a GPU record decides whether such an adapter accepts it]
- NP-2. `BackBufferCount`. "This value can be between 0 and D3DPRESENT_BACK_BUFFERS_MAX (or
  D3DPRESENT_BACK_BUFFERS_MAX_EX when using Direct3D 9Ex). Values of 0 are treated as 1" (MS
  "D3DPRESENT_PARAMETERS"); the limits are 3 and 30 (`d3d9.h`). A count above the device kind's limit is refused
  with `D3DERR_INVALIDCALL`, and the structure's `BackBufferCount` is left as the caller wrote it. [MS for the
  range; WIN, Windows run 10, step A5, for the HRESULT and for the value left in the structure: `A5 reset kind=9
  se=00000001 count=4 hr=8876086c count_after=4 ...` and `A5 reset kind=9ex se=00000001 count=31 hr=8876086c
  count_after=31 ...` beside `A5 reset kind=9ex se=00000001 count=30 hr=00000000 count_after=30 ...`, all four.
  Microsoft's "the runtime will fail the method call and fill this value with the number of back buffers that could
  be created" does not describe a count above the limit]
- NP-3. "D3DSWAPEFFECT_COPY requires that BackBufferCount be set to 1" (MS "D3DPRESENT_PARAMETERS"). With `COPY`, a
  count of 0 or 1 is accepted and 2 or more is refused with `D3DERR_INVALIDCALL`. [MS; WIN, Windows run 10, step A5,
  for the HRESULT and for 0 being accepted: `A5 reset kind=9 se=00000003 count=0 hr=00000000 count_after=1 ...` and
  `A5 reset kind=9 se=00000003 count=2 hr=8876086c count_after=2 ...`, all four, 9Ex the same]
- NP-4. `PresentationInterval`. The accepted values are `D3DPRESENT_INTERVAL_DEFAULT` 0, `ONE` 1, `TWO` 2, `THREE`
  4, `FOUR` 8 and `IMMEDIATE` 0x80000000 (MS "D3DPRESENT"; `d3d9.h`), each alone, for a fullscreen swap chain; a
  windowed swap chain accepts `DEFAULT`, `ONE` and `IMMEDIATE` only and refuses `TWO`, `THREE` and `FOUR` with
  `D3DERR_INVALIDCALL` (amended 12 Nov 2026 from Windows run 10: the text that stood here said that the six values
  are accepted for a windowed and for a fullscreen swap chain; the retained build answered so, and the record
  replaces it and agrees with Microsoft's sentence quoted below); the device's `D3DCAPS9::PresentationIntervals`
  reports the five non-zero ones (0x8000000F). Any other value (3, 5, 16, 0x80000001, 0xFFFFFFFF) is refused with
  `D3DERR_INVALIDCALL`. [MS for the values and for the windowed set: "Windowed mode supports
  D3DPRESENT_INTERVAL_DEFAULT, D3DPRESENT_INTERVAL_IMMEDIATE, and D3DPRESENT_INTERVAL_ONE". WIN, Windows run 10,
  step A6, for the windowed refusals and the HRESULT of a refused value: `A6 reset kind=9 interval=00000002
  hr=8876086c tcl=88760869 recover=00000000`, the same line for 4 and 8 and with hr=8876086c for 9Ex, `A6 reset
  kind=9 interval=00000003 hr=8876086c tcl=88760869 recover=00000000`, all four. `A6 caps kind=9 intervals=8000000f`
  (all four) is WARP's caps value, an adapter's answer that settles nothing about ours; the 0x8000000F of this rule
  is what our own device reports, OWN (amended 12 Nov 2026 after review: the tag that stood here took the line as
  WIN for the caps value). The step is windowed only: `TWO` to `FOUR` on a fullscreen swap chain rest on Microsoft's
  values and the caps, and are not in the record]
- NP-5. Order (for `CreateDevice` and `CreateDeviceEx` see NP-5a; amended 12 Nov 2026). For the checks a
  `BackBufferCount` of 0 counts as 1; NP-1 to NP-3 are checked together, then NP-4, then the multisample members
  (MS-9 to MS-11 of section E, with `VMMATE_D3D9_MSAA` on). The first failing check gives the HRESULT; all of them
  give `D3DERR_INVALIDCALL`, so the order among them does not show. A refused `Reset` does not leave things as they
  were (amended 12 Nov 2026 from Windows run 10: the text that stood here said that zero and unknown members are
  filled first, and that a refused call changed nothing: no device created, and a refused `Reset` leaving the swap
  chain, every binding, the device state of NL-1 and an open state block recording as they were, NR-1 step 4; the
  retained build answered so, and the record replaces it). On a Direct3D 9 device the old state is given up before
  the checks (NR-1c): after a refused `Reset` the device is not reset, `GetTexture(0)` no longer returns a texture
  bound before and an open recording has ended (amended 12 Nov 2026 after review: the text that stood here said "its
  bindings are dropped"; the `bound` key is read while the device is not reset, NR-1c), and the next `Reset` with
  good parameters succeeds. A Direct3D 9Ex device stays operational and keeps its recording (NR-7). A zero
  `BackBufferCount` is written back as 1 only by a `Reset` that succeeds; a refused one leaves the 0. A refused
  creation call creates no device (NP-5a). [WIN, Windows run 10, step A5: `A5 reset kind=9 se=00000000 count=0
  hr=8876086c count_after=0 w_after=640 fmt_after=22 tcl=88760869 bound=0 recover=00000000` beside `A5 reset kind=9
  se=00000001 count=0 hr=00000000 count_after=1 ...`, all four, and for 9Ex `A5 reset kind=9ex se=00000006 count=1
  hr=8876086c ... tcl=00000000 ...`; the refused lines of step A6 (NP-4) show the same state. NEEDS-SOURCE still:
  the order among the checks, and what a refused `Reset` leaves in zero sizes and in `D3DFMT_UNKNOWN`, since the
  step passes 640, 480 and 22; retained: NP-5a's answer, the format written and the sizes left (amended 12 Nov 2026
  after review: the tag that stood here retained "filled as NS-3 says", against both recorded directions: a refused
  `Reset` does not write the count back, and a refused creation call writes the format and not the sizes). A run
  that refuses a `Reset` with zero sizes and `D3DFMT_UNKNOWN` decides it]
- NP-5a. `CreateDevice` and `CreateDeviceEx` (added 12 Nov 2026, LIC-N-7; it corrects NP-5, whose order holds for
  `Reset` and `ResetEx`, and NS-3's for `CreateAdditionalSwapChain`). The two creation calls check NP-1 to NP-4 and
  the multisample members before the sizes and the count are filled; for these checks a `BackBufferCount` of 0
  counts as 1 and `D3DFMT_UNKNOWN` as `D3DFMT_X8R8G8B8`. So a refused `CreateDevice` leaves zero sizes and a zero
  count as they were, and it writes `D3DFMT_X8R8G8B8` (22) into a `BackBufferFormat` of `D3DFMT_UNKNOWN` (amended 12
  Nov 2026 from Windows run 10: the text that stood here said that nothing is filled before the checks and that the
  structure is left as it was, `D3DFMT_UNKNOWN` included; the retained build answered so, and the record replaces it
  for the format). One that succeeds has written NS-3's filled values back. [WIN, Windows run 10, step A5: `A5
  create-fill kind=9 se=00000000 hr=8876086c w_after=0 h_after=0 fmt_after=22 count_after=0` and `A5 create-fill
  kind=9 se=00000001 hr=00000000 w_after=624 h_after=441 fmt_after=22 count_after=1`, all four, 9Ex the same]
- NP-6. `CreateAdditionalSwapChain` applies NP-1 to NP-4 as `Reset` does, with the count limit of the device's kind
  (3 on a Direct3D 9 device, 30 on a Direct3D 9Ex device) and NP-4's windowed set, and it applies MS-9 to MS-11
  (amended 12 Nov 2026 from Windows run 10: the text that stood here said that the call refuses only a count above
  30 on either kind of device and does not check the swap effect, the limit of 3, NP-3 or the interval; the retained
  build answered so, and the record replaces it). A refusal returns `D3DERR_INVALIDCALL` and creates nothing. [WIN,
  Windows run 10, step A7: `A7 asc kind=9 case=se0 hr=8876086c w_after=640 h_after=480 fmt_after=22 count_after=1
  nsc=1`, `A7 asc kind=9 case=count4 hr=8876086c w_after=640 h_after=480 fmt_after=22 count_after=4 nsc=1` beside
  `A7 asc kind=9ex case=count4 hr=00000000 w_after=640 h_after=480 fmt_after=22 count_after=4 nsc=1`, `A7 asc
  kind=9ex case=count31 hr=8876086c w_after=640 h_after=480 fmt_after=22 count_after=31 nsc=1`, and hr=8876086c for
  the cases se6, copy2, interval2 and interval3 on both kinds, all four. NEEDS-SOURCE still for swap effects 4 and
  5, since the step asks 0 and 6 only (retained: as NP-1; added 12 Nov 2026 after review), and for the multisample
  members, which the step does not ask (retained: MS-9 to MS-11)]
- NP-T. Tests. NP-T1 (a pure function of swap effect, count and device kind): 0 and 6 refused on both kinds; 1, 2
  and 3 accepted on both with count 1; 5 accepted on 9Ex and refused on 9, and 4 refused on both kinds (amended 12
  Nov 2026, our decision on the record: the test first expected 4 accepted on 9Ex); `COPY` with 0 and 1
  accepted and with 2 refused; `DISCARD` and `FLIP` with 3 accepted and 4 refused on 9, with 30 accepted and 31
  refused on 9Ex. NP-T2 (amended 12 Nov 2026, run 10; a pure function of the interval and of `Windowed`): intervals
  0, 1 and 0x80000000 accepted for both; 2, 4 and 8 accepted fullscreen and refused windowed; 3, 5, 6, 7, 9, 16 and
  0x80000001 refused for both. NP-T3 (device; amended 12 Nov 2026, run 10): a `Reset` with swap effect 0 and a zero
  count returns `D3DERR_INVALIDCALL`; afterwards, on a Direct3D 9 device, `TestCooperativeLevel` is
  `D3DERR_DEVICENOTRESET`, `GetTexture(0)` no longer returns a texture bound before (amended 12 Nov 2026 after
  review: the text that stood here said "is no longer bound"), the count in the caller's structure is still 0, and a
  `Reset` with `DISCARD` then succeeds; on a Direct3D 9Ex device `TestCooperativeLevel` is `S_OK` after the refusal.
  NP-T4 (amended 12 Nov 2026, run 10): `CreateAdditionalSwapChain` is refused with count 31, with swap effect 0,
  with `COPY` and count 2 and with interval 2 on both kinds of device, and with count 4 it is refused on a Direct3D
  9 device and succeeds on a Direct3D 9Ex device (NP-6).
- NP-Ta. Tests added 12 Nov 2026. NP-T5 (NP-5a): a `CreateDevice` with zero sizes, `D3DFMT_UNKNOWN`, a zero count
  and swap effect 0 returns `D3DERR_INVALIDCALL`, leaves the sizes and the count as they were and leaves the format
  at `D3DFMT_X8R8G8B8` (amended 12 Nov 2026, run 10); the same call with `DISCARD` succeeds and has filled them.

### N.4 Additional swap chains

- NS-1. `CreateAdditionalSwapChain` with `Windowed` = FALSE returns `D3DERR_INVALIDCALL` and creates nothing,
  whether the implicit swap chain is windowed or fullscreen. [WIN, Windows run 10, step A7: `A7 asc kind=9
  case=fullscreen hr=8876086c w_after=1024 h_after=768 fmt_after=22 count_after=1 nsc=1 mode=1024x768`, all four,
  9Ex the same; Microsoft's "any given device can support only one full-screen swap chain" (MS
  "IDirect3DDevice9::CreateAdditionalSwapChain") does not say it. NEEDS-SOURCE still for a fullscreen request while
  the implicit swap chain is fullscreen, where the record has NS-2's windowed request only; retained: as written]
- NS-2. While the implicit swap chain is fullscreen, `CreateAdditionalSwapChain` returns `D3DERR_INVALIDCALL` for
  windowed parameters too. [WIN, Windows run 10, step C3: `C3 asc arr=9/same/0 hr=8876086c`, all four, and the same
  answer with a separate device window and on a 9Ex device]
- NS-3. A NULL parameter pointer: Windows does not survive the call, so no application depends on an answer; our own
  choice stays the error our build returns, `D3DERR_INVALIDCALL` (amended 12 Nov 2026 from Windows run 10: the text
  that stood here gave that HRESULT as Microsoft's, from "This value cannot be NULL", same page). On the way in, a
  `BackBufferWidth` or `BackBufferHeight` of 0 becomes the client width or height of the swap chain's window, at
  least 1 ("they will be set to the client area width and height of the hwnd", same page), the window being
  `hDeviceWindow` or, when that is NULL, the focus window (MS "D3DPRESENT_PARAMETERS", hDeviceWindow);
  `D3DFMT_UNKNOWN` becomes `D3DFMT_X8R8G8B8` (22), the display format here (MS: "use the current display-mode
  format"); a `BackBufferCount` of 0 becomes 1. The filled values are written back into the caller's structure, also
  when the call then fails. The check order is: NULL pointer, NS-1 and NS-2 (before anything is filled), the fills,
  NP-6. [MS for the fills, which the record shows for a call that succeeds: `A7 asc kind=9 case=zero hr=00000000
  w_after=624 h_after=441 fmt_after=22 count_after=1 nsc=1`, all four. WIN, Windows run 10, step A7, for the NULL
  pointer: `A7 asc kind=9 case=null crashed code=c0000005 at=d3d9.dll+294bb thread=main` (the x64 x86_64 record; the
  9Ex case and the other three records end the same way); OWN for its HRESULT. NEEDS-SOURCE for the write-back on
  failure and the order; retained: as written; run 10: not answered, since no failing case of step A7 has a zero
  member]
- NS-4. An additional swap chain counts as a `D3DPOOL_DEFAULT` resource for NR-3. A device that is lost or not reset
  (NL-1) answers `CreateAdditionalSwapChain` as an operational one does. [WIN, Windows run 10, step C5: `C5 asc-lost
  arr=9/same/0 hr=8876086c`, all four, which is step C3's answer for the operational device and not the
  `D3DERR_DEVICELOST` that Microsoft allows (the call "can also fail with D3DERR_DEVICELOST" on a lost device, MS
  "Lost Devices"). The device of that line is fullscreen and not reset, not lost (the `Reset` before the step left
  it so, NR-2), so the line cannot tell "as when operational" from a refusal for the state. NEEDS-SOURCE still for a
  lost device and for a windowed device that is not reset; retained: as written]
- NS-T. Tests: NS-T1, a fullscreen request on a windowed device is refused, its structure is unchanged, and
  `GetSwapChain(0)` still presents; NS-T2, a windowed request on a fullscreen device is refused; NS-T3, a windowed
  request with zero sizes on a windowed device succeeds and the structure holds the client size, format 22 and
  count 1; NS-T4, a live additional swap chain makes a Direct3D 9 `Reset` fail (NR-3) and its release lets it
  succeed.

### N.5 Device states

- NL-1. A device is operational, lost, or not reset. `TestCooperativeLevel` on a Direct3D 9 device returns `D3D_OK`
  when operational, `D3DERR_DEVICELOST` when "the device is lost but cannot be restored at the current time" and
  `D3DERR_DEVICENOTRESET` when it can be reset (MS "IDirect3DDevice9::TestCooperativeLevel"; "D3DERR"). A device
  starts operational. A state changes only by NL-2, NL-3 and `Reset` (N.7). [MS]
- NL-2. Becoming lost. "The device makes a transition to the lost state when an event, such as the loss of keyboard
  focus in a full-screen application, causes rendering to become impossible" (MS "Lost Devices"), and "the focus
  window alerts Direct3D when an application switches from foreground mode to background mode" (MS
  "IDirect3D9::CreateDevice"). The event here is a `WM_ACTIVATEAPP` message with `wParam` FALSE arriving at the
  watched focus window (NF-1) while the implicit swap chain is fullscreen. On it, in this order: (1) the display
  returns to the desktop's mode (NL-2b; amended 12 Nov 2026); (2) an operational device becomes lost (a device that
  is not reset stays not reset); (3) the device window is minimized (NL-2a), if it is visible and the device was
  created without `D3DCREATE_NOWINDOWCHANGES`; (4) the message goes on to the application's procedure. Both kinds of
  device do all four. With a separate device window a Direct3D 9Ex device then puts the display back in the
  fullscreen mode after (4), and its `Present` returns `S_OK` (it is not occluded), while `CheckDeviceState` on the
  device window answers as NL-5 (b) says (amended 13 Nov 2026 from Windows run 17: the text that stood here said
  that both kinds do all four, with no exception). A `Reset` on a Direct3D 9Ex device takes the path of a `ResetEx`
  given no display mode, wherever this rule, NL-3, NL-5 and NR-1a speak of a `ResetEx`: the fullscreen mode comes
  from the present parameters (the back buffer's width, height and format and `FullScreen_RefreshRateInHz`), and the
  window steps, the transitions and the state answers do not depend on which of the two calls was made; a `Reset`
  has no mode argument, so NR-7a's refusal of a missing mode is `ResetEx`'s alone (added 13 Nov 2026;
  NEEDS-SOURCE: no record calls `Reset` on a 9Ex device that is or becomes fullscreen, and the
  one record that calls both on the same 9Ex device, Windows run 10's step B4, windowed to windowed, gives the same
  state after either call, `B4 after kind=9ex call=reset rt1_set=00000000 hr=00000000 zfunc=8 magfilter=2` and the
  same with `call=resetex`, all four, repeated in runs 13, 17 and 20; retained: the kept build's answer, as written
  here; WP-42 step 17, a planned case, would settle it by making the same sequence with `Reset` and with `ResetEx`,
  each on a new 9Ex device in 9ex/same/0, 9ex/split/0 and 9ex/same/nwc: to windowed, to fullscreen, `WM_ACTIVATEAPP`
  FALSE and a reset to fullscreen from the occluded state, each followed by a state line with every key and
  `mode_now` on each call line). (Amended 13 Nov 2026 from Windows run 24
  (docs/specs/probes/no/records/WIN-nprobe-r24a-arm64-<arch>.txt and WIN-nprobe-r24b-x64-<arch>.txt, two oracle
  runs): the text that stood here kept the whole sentence NEEDS-SOURCE and named step 17 as planned.) Step C17
  settles it on x64 alone, for going windowed, going fullscreen, this rule's FALSE and NR-8's call from the occluded
  state: in 9ex/same/0, 9ex/split/0 and 9ex/same/nwc, in both x64 records, the `Reset` pass and the `ResetEx` pass
  give the same call lines, state lines and message lines once `call=`, the label's prefix and handles are masked,
  apart from one `WM_ERASEBKGND` at the device window in the x86_64 record's 9ex/split/0 `Reset` pass; for example
  `C17 reset arr=9ex/same/0 call=reset to=fullscreen hr=00000000 mode_now=800x600` and `C17 state arr=9ex/same/0
  at=reset-away tcl=00000000 present=08760878 cds_null=00000000 cds_dev=08760878 cds_other=00000000 ... iconic=1 ...
  mode=1024x768 above=other topmost=1 aapp=0/focus/1`, the same with `call=resetex` and `at=resetex-away`. The arm64
  processes skip the step (`# C17 skipped no-foreground arr=9ex/same/0`, the same for the other two arrangements,
  both records), so nothing here comes from arm64. NEEDS-SOURCE still, retained as written: the same on arm64; the
  format and refresh rate of the mode a `Reset` sets, since the records show only its size; and the paths that step
  C17 does not take after a `Reset`, NL-3's TRUE and NR-1a's message during the call. [MS for the transition. WIN,
  Windows run 10, steps C4 and C6, for a Direct3D 9 device, the trigger, (1), (3) and the order: after the bare
  message `C4 state arr=9/same/0 at=sim-away tcl=88760868 present=88760868 ... iconic=1 visible=1
  rect=-32000,-32000,-31840,-31972 mode=1024x768` (all four), and after the real focus change `C6 state
  arr=9/split/0 at=away tcl=88760868 present=88760868 ... fg=other active=none iconic=1 ... mode=1024x768` (x64).
  For the order, with a separate device window that window receives the mode switch, `C4 msg arr=9/split/0 win=dev
  id=007e wp=00000020 lp=03000400`, and its minimizing, `C4 msg arr=9/split/0 win=dev id=0005 wp=00000001
  lp=00000000`, before the application's procedure receives `C4 msg arr=9/split/0 win=focus id=001c wp=00000000
  lp=00000000` (the same id order in all four). For "both kinds of device do all four" on a Direct3D 9Ex device,
  runs 10 and 13 (NEEDS-SOURCE until run 17; amended 12 Nov 2026 from Windows run 10): On the bare message it does
  all four where the device window is the focus window (`C4 state arr=9ex/same/0 at=sim-away tcl=00000000
  present=08760878 cds_null=00000000 cds_dev=08760878 cds_other=00000000 ... iconic=1 ... mode=1024x768`, x64), and
  with a separate device window the display is back in the fullscreen mode when the message returns (`C4 state
  arr=9ex/split/0 at=sim-away tcl=00000000 present=00000000 cds_null=08760878 cds_dev=08760878 cds_other=08760878
  ... iconic=1 ... mode=800x600`, x64). On the real focus change the two x64 records disagree: the x86_64 one shows
  no reaction in 9ex/split/0 and 9ex/same/nwc (`C6 state arr=9ex/split/0 at=away tcl=00000000 present=00000000
  cds_null=08760878 cds_dev=00000000 cds_other=08760878 ... iconic=0 ... mode=800x600`), the i686 one a minimized,
  occluded device window in 9ex/split/0 and an occluded device in the desktop's mode in 9ex/same/nwc, and in
  9ex/same/0 neither reacts; arm64 shows nothing for step C6. Run 17 settles it for a device that has had no
  `ResetEx` since it went fullscreen (below). (Amended 13 Nov 2026 from Windows run 13: its two x64 records repeat
  these step C6 lines of run 10 exactly, the x86_64 one with no reaction and the i686 one minimized, so the two
  disagree by the architecture of the process and not by chance, and a repeat on the same runner settles nothing;
  NR-1b's step C10 case (c) splits the same way.) (Amended 13 Nov 2026 from Windows run 17
  (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt and WIN-nprobe-r17b-x64-<arch>.txt, two oracle
  runs): the text that stood here kept "both kinds of device do all four" for 9Ex as NEEDS-SOURCE, since the two x64
  records of runs 10 and 13 disagreed on step C6.) For a device that has had no `ResetEx` since it went fullscreen,
  all four records, step C4's first bare message: `C4 state arr=9ex/same/0 at=sim-away tcl=00000000 present=08760878
  cds_null=00000000 cds_dev=08760878 cds_other=00000000 ...` with `iconic=1` and `mode=1024x768`, and `C4 state
  arr=9ex/split/0 at=sim-away tcl=00000000 present=00000000 cds_null=08760878 cds_dev=08760878 cds_other=08760878
  ...` with `iconic=1` and `mode=800x600`; step C13, `C13 state arr=9ex/split/0 at=away tcl=00000000
  present=00000000 cds_null=08760878 cds_dev=08760878 cds_other=08760878 ...`; and on a real focus change step C15,
  both x64 records: `C15 away arr=9ex/same/0 n=1 waited=203 activateapp=1 tcl=00000000 present=08760878
  cds_null=00000000 cds_dev=08760878 cds_other=00000000 ...`, `C15 away arr=9ex/same/nwc n=1 waited=203
  activateapp=1 tcl=00000000 present=08760878 ...` with `iconic=0 visible=1 rect=80,80,720,560 mode=1024x768`, and
  `C15 away arr=9ex/split/0 n=1 waited=203 activateapp=1 tcl=00000000 present=00000000 cds_null=08760878
  cds_dev=08760878 cds_other=08760878 ...` with `iconic=1` and `mode=800x600`, after `C15 msg arr=9ex/split/0
  win=dev id=007e wp=00000020 lp=03000400`, `C15 msg arr=9ex/split/0 win=dev id=0005 wp=00000001 lp=00000000`, `C15
  msg arr=9ex/split/0 win=focus id=001c wp=00000000 ...` and `C15 msg arr=9ex/split/0 win=dev id=007e wp=00000020
  lp=02580320` in this order. After a `ResetEx` the records split: in step C4's noreset case the x64 i686 process
  does all four (`C4 state arr=9ex/split/0 at=sim-away-noreset tcl=00000000 present=00000000 cds_null=08760878
  cds_dev=08760878 cds_other=08760878 ...`), while in the x64 x86_64 and both arm64 processes the message reaches
  the application and nothing else follows (`C4 state arr=9ex/split/0 at=sim-away-noreset tcl=00000000
  present=00000000 cds_null=08760878 cds_dev=00000000 cds_other=08760878 ... iconic=0 ...`), and the same in
  9ex/same/nwc; step C6's 9Ex lines differ between the records from case to case (runs 10 to 17). That case stays
  NEEDS-SOURCE; retained: both kinds of device do all four. (Amended 13 Nov 2026 from Windows run 20
  (docs/specs/probes/no/records/WIN-nprobe-r20a-arm64-<arch>.txt and WIN-nprobe-r20b-x64-<arch>.txt, two oracle
  runs): the text that stood here left step C6's split between the two x64 processes unexplained.) With step C15's
  wait in step C6 the x86_64 process reacts as the i686 one does, `C6 state arr=9ex/split/0 at=away tcl=00000000
  present=00000000 cds_null=08760878 cds_dev=08760878 cds_other=08760878 ... iconic=1 ... waited=203 activateapp=1`
  in both records, and the same in 9ex/same/nwc, which is consistent with a split that came from a probe reading the
  state before the message had arrived; the two x64 records now agree in every step C6 line. On a new device the
  bare message does all four in both x64 records (the arm64 lines agree and are not answers, being 9Ex fullscreen
  lines without the foreground) (`C4 state arr=9ex/split/0 at=sim-away-noreset tcl=00000000 present=00000000
  cds_null=08760878 cds_dev=08760878 cds_other=08760878 ...` with `iconic=1`), and the real focus change in both x64
  records (`C6 state arr=9ex/same/0 at=away-noreset tcl=00000000 present=08760878 cds_null=00000000 cds_dev=08760878
  cds_other=00000000 ...` with `mode=1024x768`). The case after a `ResetEx` is not repeated on a new device and
  stays as written, and so does step C6's 9ex/same/0 `away` case, which follows a `ResetEx` that left the window
  minimized and which run 20 repeats from run 17 in both x64 records (`C6 state arr=9ex/same/0 at=away tcl=00000000
  present=00000000 cds_null=08760878 cds_dev=00000000 cds_other=08760878` with `mode=800x600`): the device is
  neither occluded nor out of the fullscreen mode; NEEDS-SOURCE, retained: all four. (Amended 13 Nov 2026 from
  Windows run 24 (docs/specs/probes/no/records/WIN-nprobe-r24a-arm64-<arch>.txt and WIN-nprobe-r24b-x64-<arch>.txt,
  two oracle runs): the text that stood here had no case after a `ResetEx` on a new device.) Step C17's `ResetEx`
  pass is that case, a new device that `ResetEx` took windowed and back to fullscreen before the bare message, and
  both x64 records show all four, with the separate device window's exception: `C17 state arr=9ex/same/0
  at=resetex-away tcl=00000000 present=08760878 cds_null=00000000 cds_dev=08760878 cds_other=00000000 ... iconic=1
  ... mode=1024x768`, `C17 state arr=9ex/split/0 at=resetex-away tcl=00000000 present=00000000 cds_null=08760878
  cds_dev=08760878 cds_other=08760878 ... iconic=1 ... mode=800x600`, and in 9ex/same/nwc the answer of 9ex/same/0
  with `iconic=0` (NL-7); x64 only, the arm64 processes skipping the step. The earlier cases that split, each on a
  device that had been through step C4's or C6's earlier messages and calls, and step C6's 9ex/same/0 `away` case
  stay as written. Also NEEDS-SOURCE: "a device that is not reset stays not reset", since no device of the record is
  not reset and still watched (NF-1); retained: as written]
- NL-2a. The minimizing of NL-2 (3) (added 12 Nov 2026, LIC-N-3). After it the device window is minimized
  (`IsIconic`) and is still the thread's active window, and where it was the foreground window it still is: the
  minimizing does not hand activation to another window, and no activation message arrives for it (amended 12 Nov
  2026 from Windows run 10: the text that stood here said that the result is that of `ShowWindow` with `SW_MINIMIZE`
  (6), which "Minimizes the specified window and activates the next top-level window in the Z order" (MS "ShowWindow
  function"), so that the system has given activation to the next top-level window, and that it is not
  `SW_SHOWMINIMIZED`, not `SW_SHOWMINNOACTIVE` and not `SW_FORCEMINIMIZE`; the retained build answered so, and the
  record replaces it). Which request gives that result the record does not say, and this rule fixes the result only.
  The request is made whenever the device window is visible (`IsWindowVisible`), also when it is already minimized;
  which messages the system then sends is the system's affair. [WIN, Windows run 10, step C4, where the process
  keeps the foreground and receives the bare message: `C4 state arr=9/same/0 at=sim-away tcl=88760868
  present=88760868 cds_null=na cds_dev=na cds_other=na proc_focus=other proc_dev=other fg=focus active=focus
  iconic=1 visible=1 rect=-32000,-32000,-31840,-31972 mode=1024x768` (x64; arm64 has the line with fg=other), and no
  0006 or 0086 line among the step's messages in any record. NEEDS-SOURCE still that a window already minimized is
  asked again; retained: it is. The second message of step C4 leaves every key as it was, which a request that
  changes nothing gives as well (amended 13 Nov 2026 from Windows run 20
  (docs/specs/probes/no/records/WIN-nprobe-r20a-arm64-<arch>.txt and WIN-nprobe-r20b-x64-<arch>.txt, two oracle
  runs): the text that stood here had only run 10's second message, which follows a restore). Run 20 sends the
  second message with no window change between, all four: `C4 state arr=9/same/0 at=sim-away-again iconic_before=1
  tcl=88760868 present=88760868`, and between the two messages only `C4 msg arr=9/same/0 win=focus id=001c
  wp=00000000 lp=00000000`, no line for the device window, every key as it was; the same in 9/split/0 and the two
  9Ex arrangements that are not `nwc`. The application's procedure receives each FALSE while the focus window is the
  active window and the device window is already minimized (`aapp=0/focus/1` on those lines, all four). Whether the
  request is made again shows neither way; retained: it is]
- NL-2b. The mode of NL-2 (1) (added 12 Nov 2026, LIC-N-8; it replaces "the mode it had before the device went
  fullscreen" as first pushed). The display returns to the mode stored in the registry, the desktop's mode, when the
  current mode differs from it in width, height or colour depth: "If lpDevMode is NULL, all the values currently in
  the registry will be used for the display setting. Passing NULL for the lpDevMode parameter and 0 for the dwFlags
  parameter is the easiest way to return to the default mode after a dynamic mode change" (MS
  "ChangeDisplaySettingsW function"). Going windowed and the device's release return to the same mode, so all three
  end alike. It is not the mode from before fullscreen when the display was already in a temporary mode then
  (another fullscreen application's): that mode is not put back. [MS for what the request does; WIN, Windows run 10,
  step C11, that Windows returns to the registry mode and not to an earlier temporary one: after `C11 tempmode
  arr=9/split/0 set=640x480 cds=0` the record has `C11 state arr=9/split/0 at=temp-away tcl=88760868
  present=88760868 ... mode=1024x768` and `C11 state arr=9/split/0 at=temp-windowed ... mode=1024x768`, all four.
  The release is not a clean case in the record (the probe puts the mode back itself before it); retained for the
  release: the registry mode]
- NL-2c. The window steps and a device window of another thread (added 12 Nov 2026, for the section N lane's
  question through the lead). NL-2 (3) and NL-3 (1) are made inside the handling of the `WM_ACTIVATEAPP` message, on
  the thread that received it, in NL-2's and NL-3's order, with the window and the size that the fullscreen swap
  chain had when the message arrived, and they are complete before the message goes on to the application's
  procedure, whichever thread owns the device window. They are the waiting requests: `ShowWindow`, not
  `ShowWindowAsync` (which "Sets the show state of a window without waiting for the operation to complete"), and
  `SetWindowPos` without `SWP_ASYNCWINDOWPOS` (with which "the system posts the request to the thread that owns the
  window. This prevents the calling thread from blocking its execution while other threads process the request").
  What an application observes when another thread owns the device window: (a) in its procedure for the focus
  window, when the `WM_ACTIVATEAPP` arrives (step 4), the device window is already minimized (`IsIconic`), or NL-3
  (1)'s placing has already been made; (b) the owning thread gets the messages of the minimizing or the placing as
  sent messages when it next retrieves messages ("Messages sent between threads are processed only when the
  receiving thread executes message retrieval code", MS "SendMessage function"); (c) the focus window's thread waits
  meanwhile. How long it waits: while the owning thread is inside `Reset` or another device call, until that call
  sends a message of its own or returns and the thread's loop runs again; that wait is the retained behaviour and no
  fault. It does not wait for ever, and two things that bind the implementation see to that: the handling holds no
  lock that a device call needs while it waits, and a device call on the owning thread waits for the focus window's
  thread only inside a message send (the mode switch's broadcast, a request on the focus window), where "the sending
  thread will process incoming nonqueued messages while waiting for its message to be processed" (MS "SendMessage
  function"), so the step is taken there. Late steps. Waiting or not, a step takes effect when the owning thread
  takes it, and that can be after a device call on that thread has ended or changed the fullscreen state the step
  was made for. An application whose two threads race like this may observe each of these: (1) NL-3 (1)'s placing
  after a `Reset` to windowed: the window is at (0, 0) with the old back buffer's size, where section B's restore
  leaves a window anyway, since the restore keeps the rectangle (FS-2b); (2) the placing after a `Reset` to another
  fullscreen size: the window has the old size until the next NL-3 or `Reset` places it; (3) NL-2 (3)'s minimizing
  after a `Reset` to windowed: the windowed device's window is minimized. The steps keep their order among
  themselves. An implementation that drops a step whose fullscreen state has ended when the owning thread takes it
  conforms as well, and none of the three is then seen. [MS "ShowWindowAsync function" and MS "SetWindowPos
  function" for what the non-waiting requests are, MS "SendMessage function" for (b) and for the wait's end;
  NEEDS-SOURCE that Windows makes the waiting requests; retained: the current build's answer, the waiting requests
  with the values of the moment the message arrived; OWN for the two binding conditions and for the late steps. A
  request that does not wait changes (a) and (c) and nothing else: the application's procedure can then see the
  window not yet minimized or placed, and the focus window's thread does not wait; that is a departure from the
  retained build, and the lead decides whether a lane may carry it. (Amended 13 Nov 2026 from Windows run 20
  (docs/specs/probes/no/records/WIN-nprobe-r20a-arm64-<arch>.txt and WIN-nprobe-r20b-x64-<arch>.txt, two oracle
  runs): the text that stood here said "Not probed: nprobe has no arrangement with a device window on another
  thread", and N.10 listed the rule as unprobed.) Step C16 makes that arrangement, without message lines. (a) holds
  in every record for the minimizing, `C16 state arr=9/split/0 at=away tcl=88760868 present=88760868 ... iconic=1
  ... aapp=0/focus/1` (the device window was minimized when the application's procedure received the FALSE; the same
  for 9Ex in both x64 records, the arm64 9Ex lines not being answers), and in both x64 records for the placing, `C16
  state arr=9/split/0 at=back tcl=88760869 present=88760868 ... fg=dev active=focus iconic=0 visible=1
  rect=0,0,800,600 mode=1024x768 above=other topmost=1 aapp=1/focus/0` (the arm64 processes skip the TRUE); the
  second thread ends when told to, `C16 released arr=9/split/0 ret=0 thread=ended`, all four. A request that does
  not wait could give these lines as well while the owning thread waits in its loop, so which request Windows makes,
  (b), (c) and the late steps stay NEEDS-SOURCE with the answers retained. Two answers that the one-thread cases
  lack are recorded and not ruled: after the TRUE the Direct3D 9 device window is the foreground window, where a 9Ex
  one leaves the focus window there (`C16 state arr=9ex/split/0 at=back tcl=00000000 present=00000000 ...
  fg=focus`), and the device window is not topmost after the creation (`C16 state arr=9/split/0 at=created
  tcl=00000000 present=00000000 ... topmost=0`, all four) but is after the TRUE (x64); retained for both: the
  one-thread answers] (12 Nov 2026, Windows run 10: this rule is not in the run. Two amended rules touch what it
  rests on. NL-2a no longer names the request that minimizes, and what is said here of the waiting request holds for
  whichever request it is. NR-1a (1) now says that a `WM_ACTIVATEAPP` FALSE that arrives while a `Reset` from
  windowed to fullscreen restyles the device window is neither acted on nor passed on, so in that span none of this
  rule's steps is made. The answers (a) to (c) and the late steps still follow; the record's one-thread lines agree
  with (a): the device window is minimized before the application's procedure receives the message, NL-2.)
- NL-3. Coming back. On `WM_ACTIVATEAPP` with `wParam` TRUE at the watched focus window while the implicit swap
  chain is fullscreen: (1) unless `D3DCREATE_NOWINDOWCHANGES`, the device window is restored from its minimized
  state and is at (0, 0) with the back buffer's width and height; (2) for a Direct3D 9 device the display stays in
  the desktop's mode: the message switches no mode, and the fullscreen mode comes back with the next `Reset` that
  succeeds (NF-4 (4)); (3) a lost Direct3D 9 device becomes not reset, and a lost Direct3D 9Ex device becomes
  operational ("Full screen applications can resume rendering when they receive a WM_ACTIVATEAPP callback message",
  MS "Feature Summary (Direct3D 9 for Windows Vista)"); a device in another state keeps it; (4) the message goes on
  to the application. (5) While the focus window is itself minimized, as NL-2 (3) leaves it where the device window
  is the focus window, a `WM_ACTIVATEAPP` TRUE at it is neither acted on nor passed to the application's procedure:
  the device stays lost, the window minimized and the display in the desktop's mode, and the next `Reset` is NR-2's.
  (6) The order: (1) comes first, the device window's style being set and the window restored, placed and sent
  `WM_ACTIVATE`, and (4) comes last. (Amended 13 Nov 2026 from Windows run 17: the text that stood here had no (5)
  and no (6).) (7) While the foreground window is none of the application's windows, a `WM_ACTIVATEAPP` TRUE at the
  watched focus window is not acted on as a TRUE and goes on to the application's procedure with `wParam` FALSE;
  while the focus window is minimized (5) holds instead and nothing reaches the procedure. For a Direct3D 9 device
  NL-2 then acts on that FALSE, so an operational device becomes lost and its window minimized in the desktop's
  mode; this part rests on the arm64 runner alone (Windows run 17), since the x64 case of Windows run 20 starts from
  a device that is already lost. A Direct3D 9Ex device's TRUE goes on as FALSE as well; whether NL-2 then acts is
  NEEDS-SOURCE, retained: it does. The records have the foreground at another process's window (x64, the probe's
  helper) and at a window that is none of the probe's (arm64, `fg=other`, the probe's first window not being the
  foreground window); what the runtime compares, the focus window, its thread or its process, is NEEDS-SOURCE, and
  this rule takes the application's windows. While a fullscreen entry restyles the device window (NR-1a (1)), the
  conversion comes first: a TRUE that arrives then without the foreground becomes a FALSE, which NR-1a (1)
  withholds, so it is neither acted on nor passed on (added 13 Nov 2026 for the section N lane's question;
  NEEDS-SOURCE: no record has a TRUE without the foreground during an entry, since the arm64 processes, which lack
  the foreground, send no TRUE inside a call, and the nearest record, step C14's `Reset` from windowed while another
  process's window holds the foreground, has a TRUE that comes with the foreground NF-2 takes and reaches the
  procedure as TRUE after the placing messages, `C14 msg arr=9/split/0 win=focus id=001c wp=00000001 lp=0000185c` in
  the x64 x86_64 record of Windows run 24; retained: the section N lane's order, as written here; a case that sends
  `WM_ACTIVATEAPP` TRUE to the focus window from inside the device window's first message of a `Reset` from windowed
  to fullscreen, as step C10's armed trigger sends FALSE, while another process's window holds the foreground and
  keeps it, would settle it). (Added 13 Nov 2026 from Windows runs 17 and 20: the retained answer acted on every
  TRUE as (1) to (4).) A Direct3D 9 device leaves the not-reset state only through a successful `Reset` ("Reset ...
  is the only method by which an application can change the device from a lost to an operational state", MS "Lost
  Devices"). (Amended 12 Nov 2026, our decision on the record: the text that stood here said under (1) that
  the window is placed "without activating it and without changing its z-order" and retained that it is not restored
  from its minimized state, and said under (2) that the display goes back to the fullscreen mode, for both kinds.
  Where step C10 case (b) speaks, the record replaces the retained text.) [MS for (3) and the Reset sentence. WIN
  for (1) to (6), Windows run 17 (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt and
  WIN-nprobe-r17b-x64-<arch>.txt, two oracle runs), the noreset cases of steps C4 and C6, which print the state
  after FALSE and after TRUE with no call between (amended 13 Nov 2026: the text that stood here gave (1) and (2)
  for Direct3D 9 by inference from step C10 case (b) of runs 10 and 13, and was NEEDS-SOURCE for a state line after
  the TRUE, the 9Ex mode, (3) for Direct3D 9, activation, z-order, the order and an arm64 line). For a separate
  device window, x64: `C4 state arr=9/split/0 at=sim-back-noreset tcl=88760869 present=88760868 cds_null=na
  cds_dev=na cds_other=na proc_focus=other proc_dev=app fg=focus active=focus iconic=0 visible=1 rect=0,0,800,600
  mode=1024x768`, after `C4 msg arr=9/split/0 win=dev id=0005 wp=00000000 lp=02580320`, `C4 msg arr=9/split/0
  win=dev id=0006 wp=00000001 lp=00000000` and `C4 msg arr=9/split/0 win=focus id=001c wp=00000001 lp=00000000` in
  this order, with style messages on the device window before them and no `id=007e` line, and then `C4 reset-noreset
  arr=9/split/0 hr=00000000` and a state line with `mode=800x600`; the same in step C6. For
  `D3DCREATE_NOWINDOWCHANGES`: `C4 state arr=9/same/nwc at=sim-back-noreset tcl=88760869 present=88760868 ...
  rect=80,80,720,560 mode=1024x768`. For 9Ex, the mode and (3): `C6 state arr=9ex/same/nwc at=back-noreset
  tcl=00000000 present=00000000 cds_null=08760878 cds_dev=00000000 cds_other=08760878 ...` with `mode=800x600`,
  after `C6 state arr=9ex/same/nwc at=away-noreset tcl=00000000 present=08760878 ...` in the desktop's mode. For
  (5), x64 in steps C4 and C6 (step C6 makes the device again first): `C4 state arr=9/same/0 at=sim-back-noreset
  tcl=88760868 present=88760868 ... iconic=1 visible=1 rect=-32000,-32000,-31840,-31972 mode=1024x768`, with no
  message between it and the FALSE's state line, then `C4 reset-noreset arr=9/same/0 hr=88760868`; in step C6 the
  minimized focus window is activated, `C6 msg arr=9/same/0 win=focus id=0006 wp=00200001 lp=00000000`, and no
  `id=001c` line reaches its procedure. For (7), Windows run 20
  (docs/specs/probes/no/records/WIN-nprobe-r20a-arm64-<arch>.txt and WIN-nprobe-r20b-x64-<arch>.txt, two oracle
  runs), step C6's TRUE sent while the helper's window is the foreground window, both x64 records: `# C6 send
  arr=9/split/0 msg=001c wp=1 ret=0`, then `C6 msg arr=9/split/0 win=focus id=001c wp=00000000 lp=00000000` and `C6
  state arr=9/split/0 at=back-sent-nofg tcl=88760868 present=88760868 ... fg=other active=none iconic=1`, the same
  in 9/same/nwc, 9ex/split/0 and 9ex/same/nwc, and with the focus window minimized no line at all (`C6 state
  arr=9/same/0 at=back-sent-nofg tcl=88760868 present=88760868 ... aapp=na`, also in 9ex/same/0); the x64 device is
  already lost and minimized before the TRUE (`C6 state arr=9/split/0 at=away-sent tcl=88760868 present=88760868`),
  so these lines show the message going on as FALSE and the device not brought back, not NL-2 acting. That NL-2 acts
  is the arm64 runner's line of Windows run 17 quoted below, where the device was operational before the TRUE (`C4
  state arr=9/same/0 at=sim-away-reset tcl=00000000 present=00000000`); run 20's arm64 processes skip every TRUE
  case. For (5) on a Direct3D 9Ex device, the new device of step C4's noreset case, both x64 records: `C4 state
  arr=9ex/same/0 at=sim-back-noreset tcl=00000000 present=08760878 cds_null=00000000 cds_dev=08760878
  cds_other=00000000 ... iconic=1` with no `id=001c` line after the FALSE's state line, then `C4 reset-noreset
  arr=9ex/same/0 hr=00000000`, the same in step C6 (amended 13 Nov 2026: the list below named (5) for 9Ex as
  NEEDS-SOURCE). For (6), when the TRUE reaches the application's procedure the device window is restored and the
  focus window active: `C4 state arr=9/split/0 at=sim-back-noreset tcl=88760869 present=88760868 ... aapp=1/focus/0`
  (x64, run 20). NEEDS-SOURCE still: z-order (run 20: in steps C1 to C6, C10, C11 and C13 every x64 device window of
  one thread that is not `nwc` has `topmost=1`, before and after the FALSE and the TRUE (in step C14, created while
  the helper holds the foreground, the two x64 processes differ), and every arm64 line has `topmost=0`, so the
  runners disagree; `above` names no window the probe can tell apart); a device in another state; when (2) and (3)
  happen against the messages; a separate focus window that the application minimized; what brings back a device
  whose minimized focus window is restored. Retained for these: (5) holds for both kinds and for any minimized focus
  window, a TRUE that arrives once it is restored is NL-3's, and the rest as written. Every recorded answer of this
  rule has the focus window in the foreground (x64). The arm64 processes never have it, and in Windows run 17
  (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt) the probe's TRUE reaches the application as FALSE,
  `C4 msg arr=9/same/0 win=focus id=001c wp=00000000 lp=00000000` after `# C4 send arr=9/same/0 msg=001c wp=1
  ret=0`, and an operational device becomes lost in the desktop's mode (`C4 state arr=9/same/0 at=sim-back
  tcl=88760868 present=88760868 ...`, the same in 9/same/nwc and 9/split/0); in the noreset cases the device stays
  lost. What a process without the foreground sees is (7) (amended 13 Nov 2026 from Windows runs 17 and 20: the text
  that stood here kept it NEEDS-SOURCE, NF-1, with this rule's answers retained)]
- NL-3a. A lost device whose focus window is destroyed (added 12 Nov 2026, from the review of the section N
  rules: no rule said what follows). When the watched focus window of a fullscreen device is destroyed, the watch
  ends (NF-5). The destruction changes nothing else: the device keeps its state, the display its mode, and the
  device window, where it is another window, its style and place. A device that NL-2 had made lost therefore stays
  lost, and no `WM_ACTIVATEAPP` can reach it any more, so NL-3 never happens for it. `TestCooperativeLevel` on a
  Direct3D 9 device returns `D3DERR_DEVICELOST` for as long as the application calls nothing else. The device is not
  lost for good: `Reset` on it is NR-2's and NR-1c's. The first `Reset` returns `D3DERR_DEVICELOST` and leaves the
  device not reset, and the next `Reset` with good parameters is a `Reset` of a device that is not reset and
  succeeds (NR-1 step 8), as it does for a lost device whose window lives. A `Reset` to windowed parameters needs a
  device window that exists (NP-2). A `Reset` to fullscreen parameters with a device window that exists also
  succeeds; the focus window (NF-1) no longer exists, so no watch begins, the device is operational and NL-2 cannot
  make it lost. A Direct3D 9Ex device in the same case is brought back by `ResetEx` or `Reset` at the first call
  (NR-8). (a) These calls do not restore the device window: a fullscreen `Reset` with no focus window switches the
  display to its mode and leaves a minimized device window minimized, and the `Reset` to windowed leaves it
  minimized as well; a Direct3D 9Ex device's `Present` then returns `S_PRESENT_OCCLUDED` (NL-4) and
  `CheckDeviceState` answers as NL-5 says (added 13 Nov 2026 from Windows run 17). [NF-5 for the end of the watch.
  NR-2 and NR-1c, Windows run 10, step C4, for the two calls on a lost device whose window lives. WIN for all of it,
  Windows run 17 (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt and WIN-nprobe-r17b-x64-<arch>.txt,
  two oracle runs), step C13 case (b), all four (amended 13 Nov 2026: the text that stood here was NEEDS-SOURCE for
  all of it once the window is destroyed, with the answer taken from NR-2 and NR-1c, and named WP-42 step 13 to
  decide; the record confirms that answer and adds (a)): `C13 state arr=9/split/0 at=destroyed tcl=88760868
  present=88760868 cds_null=na cds_dev=na cds_other=na proc_focus=na proc_dev=app fg=other active=other iconic=1
  ...`, `C13 reset arr=9/split/0 n=1 to=fullscreen hr=88760868`, `C13 state arr=9/split/0 at=destroyed-fs1
  tcl=88760869 present=8876086c ...`, `C13 reset arr=9/split/0 n=2 to=fullscreen hr=00000000`, `C13 state
  arr=9/split/0 at=destroyed-fs2 tcl=00000000 present=00000000 ... iconic=1 visible=1
  rect=-32000,-32000,-31840,-31972 mode=800x600` (the call has the mode message and no `id=0005` line) and `C13
  reset arr=9/split/0 n=3 to=windowed hr=00000000`. For 9Ex: `C13 reset arr=9ex/split/0 n=1 to=fullscreen
  hr=00000000` and `C13 state arr=9ex/split/0 at=destroyed-fs1 tcl=00000000 present=08760878 cds_null=na
  cds_dev=00000000 cds_other=na ...`. The same calls with a focus window that lives are NF-4's (amended 13 Nov 2026
  for LIC-N-12; the text that stood here said "NEEDS-SOURCE still: the same calls with a focus window that lives,
  where NF-4 (5) restores the window; retained: as NF-4 says"): a 9Ex device window that is the focus window stays
  minimized, a separate one is restored after a bare message, and NF-4 keeps the other cases NEEDS-SOURCE]
- NL-4. `Present` (the device's, a swap chain's, and `PresentEx`) on a device that is not operational shows nothing
  and returns `D3DERR_DEVICELOST` on a Direct3D 9 device ("Present will return D3DERR_DEVICELOST if the device is
  either 'lost' or 'not reset'", MS "IDirect3DDevice9::TestCooperativeLevel"), except that a Direct3D 9 device which
  a failed `Reset` left not reset returns `D3DERR_INVALIDCALL` (NR-5; amended 12 Nov 2026 from Windows run 10: the
  text that stood here gave `D3DERR_DEVICELOST` for every Direct3D 9 device that is not operational, from
  Microsoft's sentence; the record replaces it for the state after a failed `Reset`, the only not-reset state it
  holds, and a device that NL-3 made not reset keeps Microsoft's answer), and `S_PRESENT_OCCLUDED` on a Direct3D 9Ex
  device ("when a fullscreen application is minimized, PresentEx will return S_PRESENT_OCCLUDED", MS "Feature
  Summary"). This check comes before every other check of `Present`, and it is made for an additional swap chain's
  `Present` as well. [MS; WIN, Windows run 10, step C4. For `Present` (not `PresentEx`) on a 9Ex device: `C4 state
  arr=9ex/same/0 at=sim-away tcl=00000000 present=08760878 ...`, all four. For a Direct3D 9 device: lost, `C4 state
  arr=9/same/0 at=sim-away tcl=88760868 present=88760868 ...`, and not reset after a failed `Reset`, `C4 state
  arr=9/same/0 at=sim-away-reset tcl=88760869 present=8876086c ...`, all four. NEEDS-SOURCE still for additional
  swap chains, which the step cannot ask (none exists on a fullscreen device, NS-2), and `Present` on a device that
  NL-3 made not reset returns `D3DERR_DEVICELOST` (amended 13 Nov 2026 from Windows run 17
  (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt and WIN-nprobe-r17b-x64-<arch>.txt, two oracle
  runs), the noreset case of step C4, x64: `C4 state arr=9/split/0 at=sim-back-noreset tcl=88760869 present=88760868
  ...`; it was NEEDS-SOURCE, retained as written)]
- NL-5. `IDirect3DDevice9Ex::CheckDeviceState(hDestinationWindow)`. Microsoft: "When this parameter is NULL,
  S_PRESENT_OCCLUDED is returned when another device has fullscreen ownership. When the window handle is not NULL,
  window's client area is checked for occlusion" (MS "IDirect3DDevice9Ex::CheckDeviceState"), and "occlusion means
  that the presentation window is minimized or another device entered the fullscreen mode on the same monitor ...
  Occlusion will not occur if the client area is covered by another Window" (MS "S_PRESENT"). The answers (amended
  12 Nov 2026 from Windows run 10: the text that stood here called them the current build's; the record confirms (b)
  and (c) and replaces (a) for two arguments):
  - (a) implicit swap chain windowed: `S_OK` for NULL, the device window and another window, and
    `S_PRESENT_OCCLUDED` for a minimized window and for a value that is no window (amended 12 Nov 2026 from Windows
    run 10: the text that stood here said `S_OK` for every argument, those two included; the retained build answered
    so, and the record replaces it and agrees with Microsoft's "S_PRESENT" sentence for the minimized window); NL-5a
    adds the answer after a mode change;
  - (b) implicit swap chain fullscreen, argument equal to its device window: `S_PRESENT_OCCLUDED` from NL-2's
    handling of a deactivation until the next `Reset` or `ResetEx` that succeeds or NL-3, also where `Present`
    returns `S_OK` meanwhile (a separate device window, NL-2); `S_OK` otherwise, also where a `Reset` left the
    window minimized and `Present` returns `S_PRESENT_OCCLUDED` (NL-3a) (amended 13 Nov 2026 from Windows run 17:
    the text that stood here said `S_OK` when the device is operational and `S_PRESENT_OCCLUDED` otherwise);
  - (c) implicit swap chain fullscreen, any other argument, NULL included: `S_PRESENT_OCCLUDED` when the device is
    operational (the display is in its fullscreen mode, also while the device window is minimized), `S_OK` otherwise
    (amended 13 Nov 2026 from Windows run 17: the text that stood here gave the reason as the fullscreen window
    covering the screen), and `S_OK` as well once the watched focus window has been destroyed and a `ResetEx` has
    taken the device fullscreen again, although it is then operational in its fullscreen mode (amended 13 Nov 2026
    from Windows run 20: the text that stood here gave `S_PRESENT_OCCLUDED` there, a case no record had answered).

  [WIN, Windows run 10. Step A8 for (a): `A8 cds kind=9ex arg=null hr=00000000`, the same for `arg=dev` and
  `arg=other`, `A8 cds kind=9ex arg=minimized hr=08760878` and `A8 cds kind=9ex arg=invalid hr=08760878`, all four.
  Steps C1 and C4 for (b) and (c): `C1 state arr=9ex/same/0 at=created tcl=00000000 present=00000000
  cds_null=08760878 cds_dev=00000000 cds_other=08760878 ...` for an operational device (all four) and `C4 state
  arr=9ex/same/0 at=sim-away tcl=00000000 present=08760878 cds_null=00000000 cds_dev=08760878 cds_other=00000000
  ...` for an occluded one (x64). (c) with NULL stands against Microsoft's sentence quoted above, which names
  another device's fullscreen ownership and not this device's, and the record sides with the answer that was
  retained. (Amended 13 Nov 2026 from Windows run 17 (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt
  and WIN-nprobe-r17b-x64-<arch>.txt, two oracle runs): the text that stood here was NEEDS-SOURCE for (b) with a
  minimized device window and a device that is not occluded, with two x64 lines in conflict, and retained (b) by the
  device's state.) For (b) and (c), all four records: `C1 state arr=9ex/same/0 at=created tcl=00000000
  present=00000000 cds_null=08760878 cds_dev=00000000 cds_other=08760878 ...` and `C4 state arr=9ex/same/0
  at=sim-away tcl=00000000 present=08760878 cds_null=00000000 cds_dev=08760878 cds_other=00000000 ...`. For (b)
  after NL-2 with no `Reset` since: `C4 state arr=9ex/split/0 at=sim-away tcl=00000000 present=00000000
  cds_null=08760878 cds_dev=08760878 cds_other=08760878 ...`, all four, and the same in steps C13 and C15. After a
  `Reset`: `C4 state arr=9ex/same/0 at=sim-away-reset tcl=00000000 present=00000000 cds_null=08760878
  cds_dev=00000000 cds_other=08760878 ... iconic=1 ...` (x64; on arm64 the window is not minimized before that call,
  `C4 state arr=9ex/same/0 at=sim-away-refused ... iconic=0 ...`), and `C13 state arr=9ex/split/0 at=destroyed-fs1
  tcl=00000000 present=08760878 cds_null=na cds_dev=00000000 cds_other=na ...`, all four (run 17). For (c): every
  9Ex state line in the fullscreen mode has `cds_null` and `cds_other` at 0x08760878 (233 lines, all four; 12 more
  print `na`), and every line in the desktop's mode has them at 0 or 0x08760877 (65 lines; 8 more print `na`). Run
  20 (docs/specs/probes/no/records/WIN-nprobe-r20a-arm64-<arch>.txt and WIN-nprobe-r20b-x64-<arch>.txt, two oracle
  runs) calls them after step C13's destruction as well, in both x64 records (the arm64 lines agree and are under
  its no-foreground comment): `C13 state arr=9ex/split/0 at=destroyed tcl=00000000 present=00000000
  cds_null=08760878 cds_dev=08760878 cds_other=08760878` before the calls, then `C13 state arr=9ex/split/0
  at=destroyed-fs1 tcl=00000000 present=08760878 cds_null=00000000 cds_dev=00000000 cds_other=00000000 ...` with
  `mode=800x600`, and the same at `destroyed-fs2`; these two are the only fullscreen 9Ex lines of run 20 (77 lines
  per x64 record and 34 per arm64 record carry it) without 0x08760878 for NULL and the other window. The two run 10
  lines that stood in conflict are the cases before and after a `Reset`. Also NEEDS-SOURCE for (a) with a minimized
  window that is not the device window, since step A8 minimizes the device window itself; retained: the same answer
  (added 12 Nov 2026 after review)]
- NL-5a. The mode-changed answer (added 12 Nov 2026 from Windows run 10). After a `ResetEx` that takes a Direct3D
  9Ex device from fullscreen to windowed, and with it the display back to the desktop's mode, `Present` and
  `CheckDeviceState` (for NULL, the device window and another window) return 0x08760877, which Microsoft names
  `S_PRESENT_MODE_CHANGED` (MS "IDirect3DDevice9Ex::PresentEx" lists it among the return values; the number is the
  record's), in place of NL-5 (a)'s `S_OK`; `TestCooperativeLevel` stays `S_OK` (NL-6). On x64 the next `ResetEx`,
  which the record makes to fullscreen, ends the answer, and NL-5 (b) and (c) hold after it. [WIN, Windows run 10,
  step C2: `C2 state arr=9ex/same/0 at=windowed tcl=00000000 present=08760877 cds_null=08760877 cds_dev=08760877
  cds_other=08760877 proc_focus=app proc_dev=app ... mode=1024x768`, all four; the retained build answers `S_OK`
  there, and the record replaces it. Windows run 24 (docs/specs/probes/no/records/WIN-nprobe-r24a-arm64-<arch>.txt
  and WIN-nprobe-r24b-x64-<arch>.txt, two oracle runs), step C17, x64 only: the same after a plain `Reset` to
  windowed, `C17 state arr=9ex/same/0 at=reset-windowed tcl=00000000 present=08760877 cds_null=08760877
  cds_dev=08760877 cds_other=08760877`, ended by the next `Reset` to fullscreen, `C17 state arr=9ex/same/0
  at=reset-fullscreen tcl=00000000 present=00000000`, both records, all three arrangements (added 13 Nov 2026; the
  text that stood here cited `ResetEx` calls only). NEEDS-SOURCE: what ends the answer beside that `ResetEx` (a
  later `Present`, a `ResetEx` that stays windowed), whether a windowed device that was never fullscreen gives it
  after another process changes the mode, and whether `Present` shows the frame; retained: the frame is shown, and
  only a `Reset` or `ResetEx` that succeeds ends the answer. The two runners disagree on what follows: on arm64
  every `ResetEx` to fullscreen of steps C2 to C6 returns `S_OK`, the display stays in the desktop's mode and the
  answers stay 0x08760877 (`C2 state arr=9ex/same/0 at=fullscreen2 tcl=00000000 present=08760877 cds_null=08760877
  cds_dev=08760877 cds_other=08760877 ... mode=1024x768`), where x64 gets the mode; step C10's calls get the mode on
  arm64 as well (amended 12 Nov 2026 after review: the tag that stood here said "every later `ResetEx`"). That is
  not a rule: the arm64 processes never had the foreground, and a further run would have to show an arm64 process
  that holds it]
- NL-6. `TestCooperativeLevel` on a Direct3D 9Ex device "always returns S_OK" (MS
  "IDirect3DDevice9Ex::CheckDeviceState", remarks), in every state. A device whose implicit swap chain is windowed
  is not watched (NF-1) and never becomes lost through activation changes. [MS; WIN, Windows run 10, step A8, for
  the windowed device: `A8 deact kind=9 tcl=00000000 present=00000000`, all four; the step sends the bare message
  and makes no real focus change]
- NL-7. `D3DCREATE_NOWINDOWCHANGES`: "Direct3D must not alter the focus window in any way" (MS "D3DCREATE"). With
  the flag, NL-2 and NL-3 still switch the display mode and change the device state, and skip only their window
  steps (NL-2 (3), NL-3 (1)); NF-1's watch and NF-2's foreground step are done as without the flag, and the messages
  that arrive during the mode switches of NL-2 and NL-3 are withheld as without it (NF-3a; added 12 Nov 2026). [WIN,
  Windows run 10, steps C1, C4 and C6: the window is watched (`C1 state arr=9/same/nwc at=created ...
  proc_focus=other proc_dev=other ...`, all four), and a deactivation changes the state and the mode and leaves the
  window alone: `C4 state arr=9/same/nwc at=sim-away tcl=88760868 present=88760868 ... iconic=0 visible=1
  rect=80,80,720,560 mode=1024x768` (all four) and, after the real focus change, `C6 state arr=9/same/nwc at=away
  tcl=88760868 present=88760868 ... iconic=0 visible=1 rect=80,80,720,560 mode=1024x768` (x64). Windows does not
  read Microsoft's sentence strictly: it watches the window. NEEDS-SOURCE still for NF-2's foreground step with the
  flag at creation (NF-2); retained: as written]
- NL-8. With `VMMATE_D3D9_FOCUS_LOSS=0` in the environment (read once per process) the focus window is never
  watched: NL-2, NL-3 and NF-1 to NF-6 do nothing, and a device never becomes lost through activation. [OWN]
- NL-T. Tests (a fullscreen device on a window of the test, the activation messages sent to the focus window with
  `SendMessageW`). NL-T1, Direct3D 9, with a separate device window, where the system grants the foreground (amended
  13 Nov 2026 from Windows run 17: where the device window is the focus window, which NL-2 minimizes, the TRUE below
  changes nothing, NL-3 (5) and NL-T11; amended 12 Nov 2026, run 10: `Reset` is no longer called on the lost device
  here, since it would leave the device not reset and unwatched, NR-2; NR-T13 has that call): after `WM_ACTIVATEAPP`
  FALSE, `TestCooperativeLevel` and `Present` return `D3DERR_DEVICELOST`, the display mode is the one from before
  the device and the window is minimized; after `WM_ACTIVATEAPP` TRUE, `TestCooperativeLevel` returns
  `D3DERR_DEVICENOTRESET`, `Present` `D3DERR_DEVICELOST`, the window is no longer minimized and the mode is still
  the one from before the device (amended 12 Nov 2026, our decision on the record, NL-3: the test first
  expected the fullscreen mode here); `Reset` then succeeds, all three return `D3D_OK` and the mode is the
  fullscreen one. NL-T2, Direct3D 9Ex, with `D3DCREATE_NOWINDOWCHANGES` (amended 13 Nov 2026 from Windows run 17:
  without the flag the minimized focus window swallows the TRUE, NL-3 (5), and with a separate device window
  `Present` stays `S_OK` after FALSE, NL-2; with the flag step C6 has these answers): after FALSE,
  `TestCooperativeLevel` is `S_OK`, `Present` and `CheckDeviceState(device window)` are `S_PRESENT_OCCLUDED` and
  `CheckDeviceState(NULL)` is `S_OK`; after TRUE, `Present` and `CheckDeviceState(device window)` are `S_OK` and
  `CheckDeviceState(NULL)` is `S_PRESENT_OCCLUDED`. NL-T3: a second FALSE on a not-reset Direct3D 9 device leaves it
  not reset. NL-T4: with `D3DCREATE_NOWINDOWCHANGES` the states and the mode follow NL-T1 and the window is neither
  minimized nor moved. NL-T5 (amended 12 Nov 2026, run 10): a windowed device ignores both messages, and
  `CheckDeviceState` is `S_OK` for NULL and `S_PRESENT_OCCLUDED` for a minimized window and for a value that is no
  window. NL-T6: with `VMMATE_D3D9_FOCUS_LOSS=0` (a child process) NL-T1's first half finds `D3D_OK` everywhere.
- NL-Ta. Tests added 12 Nov 2026 (NL-T's setup). NL-T7 (NL-2a; amended 12 Nov 2026, run 10): after `WM_ACTIVATEAPP`
  FALSE the device window is minimized (`IsIconic`) and is still the thread's active window (`GetActiveWindow`); a
  second `WM_ACTIVATEAPP` FALSE leaves it minimized and the device lost. NL-T8 (NL-2b): where the test machine lists
  a second mode, the display is in the desktop's mode after `WM_ACTIVATEAPP` FALSE, after `Reset` to windowed and
  after release. NL-T9 (NL-2c; added later on 12 Nov 2026): the device window is made by a second thread that runs a
  message loop and the focus window by the test's thread; with a fullscreen device, `WM_ACTIVATEAPP` FALSE is sent
  to the focus window, and inside the application's procedure for that message `IsIconic` of the device window is
  already true.
  NL-T10 (NL-3a, NL-T's setup with a separate focus window): after `WM_ACTIVATEAPP` FALSE the focus window is
  destroyed; `TestCooperativeLevel` returns `D3DERR_DEVICELOST`; `Reset` with the same fullscreen parameters returns
  `D3DERR_DEVICELOST` and `TestCooperativeLevel` then `D3DERR_DEVICENOTRESET`; the same `Reset` again returns
  `D3D_OK` and `TestCooperativeLevel` `D3D_OK`.
- NL-Tb. Tests added 13 Nov 2026 from Windows run 17 (NL-T's setup). NL-T10a (NL-3a (a), NL-T10's setup): after the
  destruction, a `Reset` with fullscreen parameters returns `D3DERR_DEVICELOST` and the next one `D3D_OK`; the
  device window is then still minimized (`IsIconic`) and the display in the back buffer's mode; on a Direct3D 9Ex
  device both calls return `D3D_OK`, `Present` then returns `S_PRESENT_OCCLUDED` and `CheckDeviceState` on the
  device window returns `S_OK` (it fails on NL-5 (b) as it stood). NL-T11 (NL-3 (5), Direct3D 9, the device window
  as the focus window): after `WM_ACTIVATEAPP` FALSE and then TRUE, `TestCooperativeLevel` returns
  `D3DERR_DEVICELOST`, the window is still minimized, the application's procedure has not received the TRUE, and
  `Reset` returns `D3DERR_DEVICELOST`, after which `TestCooperativeLevel` returns `D3DERR_DEVICENOTRESET`. NL-T12
  (NL-3 (6) and NL-4, Direct3D 9, a separate device window, where the system grants the foreground): after FALSE and
  then TRUE, `TestCooperativeLevel` returns `D3DERR_DEVICENOTRESET` and `Present` `D3DERR_DEVICELOST`, the display
  is in the desktop's mode, the device window is not minimized and is at (0, 0) with the back buffer's size, and its
  `WM_ACTIVATE` arrives before the application's procedure receives the TRUE. NL-T13 (NL-2, Direct3D 9Ex, a separate
  device window): once `WM_ACTIVATEAPP` FALSE has reached the application's procedure, the display is in the
  fullscreen mode, `Present` returns `S_OK`, `CheckDeviceState` on the device window `S_PRESENT_OCCLUDED`, and the
  device window is minimized. NL-T14 (NL-5 (b), Direct3D 9Ex): with the device window as the focus window, after
  FALSE and a `ResetEx` to fullscreen parameters that leaves the window minimized, `CheckDeviceState` on the device
  window returns `S_OK` while `Present` returns `S_OK`; NL-T13 has the case before a `ResetEx`.
- NL-Tc. Tests added 13 Nov 2026 from Windows run 20 (NL-T's setup). NL-T15 (NL-3 (7), Direct3D 9, a separate device
window, an operational fullscreen device): while a window of another process is the foreground window, send
`WM_ACTIVATEAPP` TRUE to the focus window: the application's procedure receives it with `wParam` FALSE,
`TestCooperativeLevel` returns `D3DERR_DEVICELOST` and the device window is minimized; sent again with the focus
window minimized (the device window as the focus window), it reaches no procedure (the loss is the arm64 record's of
run 17; x64 run 20 cannot show it). NL-T16 (NL-3 (5), Direct3D 9Ex,
the device window as the focus window): after FALSE and then TRUE, `Present` returns `S_PRESENT_OCCLUDED`, the
window is still minimized, the application's procedure has not received the TRUE, and `ResetEx` to fullscreen
returns `D3D_OK`. NL-T17 (NL-5 (c), Direct3D 9Ex, a separate focus window): after FALSE, destroy the focus window
and `ResetEx` to fullscreen: `CheckDeviceState` with NULL and with another window returns `S_OK` while the display
is in the fullscreen mode (it fails on NL-5 (c) as it stood).
- NL-Td. Test added 13 Nov 2026 from Windows run 24 (NL-T's setup). NL-T18 (NL-2's `Reset` sentence, Direct3D 9Ex,
the device window as the focus window, a fullscreen device): `Reset` to windowed, then to fullscreen, then
`WM_ACTIVATEAPP` FALSE, then `Reset` to fullscreen; after each step `TestCooperativeLevel`, `Present`,
`CheckDeviceState` (NULL, the device window, another window), the display mode and the window's minimized state
equal those of the same sequence with `ResetEx` on a second device: 0x08760877 after going windowed, `S_OK` in the
fullscreen mode after going fullscreen, `S_PRESENT_OCCLUDED`, the desktop's mode and a minimized window after the
FALSE, and `S_OK` in the fullscreen mode with the window still minimized after the last call. NL-T18a (NF-4 (5)):
after NL-T18's last call, `WM_ACTIVATEAPP` TRUE (withheld, NL-3 (5)) and a further `ResetEx` to fullscreen leave the
window minimized, with `Present` `S_OK` (added 13 Nov 2026, from step C4's `reset-back`). NL-T18b (NF-4a,
NEEDS-SOURCE, retained answer): on NL-T18's device, operational in the fullscreen mode, a FALSE sent from inside the
window's first message of a `ResetEx` to another fullscreen size: the call returns `D3D_OK`, the display is in that
size's mode, `Present` returns `S_OK` and the window is minimized (added 13 Nov 2026).

### N.6 The focus window

- NF-1. The watch. "The focus window alerts Direct3D when an application switches from foreground mode to background
  mode" and, for windowed mode, `hFocusWindow` "may be NULL only if the hDeviceWindow member of
  pPresentationParameters is set to a valid, non-NULL value" (MS "IDirect3D9::CreateDevice"). A device watches its
  focus window, which is the device window of the fullscreen parameters when `hFocusWindow` was NULL, from the
  moment its implicit swap chain goes fullscreen (creation or `Reset`) until it goes windowed, the device is
  released, or a Direct3D 9 `Reset` fails (NR-1c; amended 12 Nov 2026 from Windows run 10: the text that stood here
  named the first two ends only; the retained build kept the watch across a failed `Reset`, and the record replaces
  that). The watch is visible to the application: while it lasts, the window's `GWLP_WNDPROC` value is not the
  application's procedure, and every message still reaches that procedure (through `CallWindowProcW` for a Unicode
  window and `CallWindowProcA` otherwise, as the window was when the watch began) except those NF-3 withholds. A
  Direct3D 9Ex `ResetEx` from fullscreen to fullscreen keeps the watch. A Direct3D 9 `Reset` of that kind gives the
  watch up with the old state (NR-1c) and takes it again when it goes fullscreen: in between, the application's
  procedure receives the old window's style and position messages (NF-3), and when the call returns `GWLP_WNDPROC`
  is as before; at the call's first message the watch still acts (NR-1b), and where in the call it ends is not
  recorded (amended 12 Nov 2026 after review and from Windows run 13: the text that stood here said that a `Reset`
  from fullscreen to fullscreen keeps the watch, for both kinds; step C2's third fullscreen call in `9/same/0` shows
  the application's procedure receiving `id=007c` and `id=007d` with `wp` `GWL_STYLE`, which a watched window's
  procedure does not receive when the call comes from windowed). A `Reset` that names another focus window (only
  possible when `hFocusWindow` was NULL and the device window changes) moves it. [MS for the role of the focus
  window; WIN, Windows run 10, steps C1, C2, C4 and C8, for the visible window procedure and the watch's span, all
  four: `C1 state arr=9/same/0 at=created ... proc_focus=other proc_dev=other ...`, `C2 state arr=9/same/0
  at=fullscreen2 ... proc_focus=other proc_dev=other ...`, `C2 state arr=9/same/0 at=windowed ... proc_focus=app
  proc_dev=app ...`, `C8 released arr=9/split/0 proc_focus=app proc_dev=app ...` and, with a separate focus window,
  `C1 state arr=9/split/0 at=created ... proc_focus=other proc_dev=app ...`; for the third end, `C4 reset-away
  arr=9/same/0 hr=88760868` and then `C4 state arr=9/same/0 at=sim-away-reset tcl=88760869 present=8876086c ...
  proc_focus=app proc_dev=app ...`. NEEDS-SOURCE still: a NULL `hFocusWindow` and a `Reset` that moves the watch,
  which no step asks, and "every message still reaches that procedure" for one message the record misses (in
  9ex/same/0 no `WM_ACTIVATEAPP` TRUE line reaches the application's procedure before `C4 state arr=9ex/same/0
  at=sim-back ...` in any record, while the other arrangements print one on x64. On arm64 the two other 9Ex
  arrangements print the message there with `wp=00000000` (`C4 msg arr=9ex/split/0 win=focus id=001c wp=00000000
  lp=00000000`, and the same line for `9ex/same/nwc`), so the application's procedure received FALSE where the probe
  sent TRUE, in processes that never had the foreground; x64 prints `wp=00000001` there, and a Direct3D 9 device did
  in all four records of run 10; in Windows run 17 (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt
  and WIN-nprobe-r17b-x64-<arch>.txt, two oracle runs) the arm64 Direct3D 9 devices get FALSE there as well, `C4 msg
  arr=9/same/0 win=focus id=001c wp=00000000 lp=00000000` after `# C4 send arr=9/same/0 msg=001c wp=1 ret=0` (also
  in 9/same/nwc and 9/split/0), and an operational device becomes lost in the desktop's mode, `C4 state arr=9/same/0
  at=sim-back tcl=88760868 present=88760868 ...` (amended 13 Nov 2026); amended 12 Nov 2026 after review: the note
  that stood here said that the other arrangements print one, for every record). (Amended 13 Nov 2026 from Windows
  run 20 (docs/specs/probes/no/records/WIN-nprobe-r20a-arm64-<arch>.txt and WIN-nprobe-r20b-x64-<arch>.txt, two
  oracle runs): the x64 processes do the same when another process's window is the foreground window, `C6 msg
  arr=9/split/0 win=focus id=001c wp=00000000 lp=00000000` after `# C6 send arr=9/split/0 msg=001c wp=1 ret=0`, both
  records, so the FALSE follows the foreground and not the runner (NL-3 (7)); the message does reach the procedure.)
  NEEDS-SOURCE as well for "with the same parameters" (NF-T2) where the message is `WM_ACTIVATEAPP`; retained: as
  written]
- NF-2. Foreground. When a device begins to watch a window (NF-1: every entry into fullscreen from creation or from
  windowed), it asks the system to make that window the foreground window (`SetForegroundWindow`), so that the
  application's procedure receives the activation and focus messages the system sends for it; a refusal by the
  system is ignored. A Direct3D 9Ex `Reset` or `ResetEx` that ends fullscreen brings the focus window to the
  foreground as well when the device was fullscreen on the same focus window before: when the call returns, the
  focus window (not a separate device window) is the foreground and active window, and its procedure has received
  the activation messages during the call (amended 12 Nov 2026 from Windows run 10: the text that stood here
  excepted every `Reset` from fullscreen to fullscreen on the same focus window; the retained build answered so, and
  the record replaces it for a Direct3D 9Ex device. For a Direct3D 9 device the exception stays, retained: the
  record has no such call that succeeds away from the foreground, NR-2). This is also done with
  `D3DCREATE_NOWINDOWCHANGES`. [WIN, Windows run 10, step C6, x64 only: `C6 state arr=9ex/split/0 at=away ...
  fg=other active=none ...`, `C6 reset-away arr=9ex/split/0 hr=00000000`, `C6 state arr=9ex/split/0 at=away-reset
  ... fg=focus active=focus ...`, the same in 9ex/same/0 and 9ex/same/nwc, with `C6 msg arr=9ex/same/0 win=focus
  id=0086 wp=00200001 lp=00000000` and `C6 msg arr=9ex/same/0 win=focus id=0006 wp=00200001 lp=00000000` during the
  call; the record shows the result, not who asked for it. NEEDS-SOURCE for `Reset` (not `ResetEx`) on a Direct3D
  9Ex device, since step C6 calls `ResetEx`; retained: the same (added 12 Nov 2026 after review). WIN for creation
  and for going fullscreen from windowed, Windows run 17
  (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt and WIN-nprobe-r17b-x64-<arch>.txt, two oracle
  runs), step C14, both x64 records, every arrangement (amended 13 Nov 2026: the text that stood here was
  NEEDS-SOURCE for both, since step C1 began with the probe in the foreground): `C14 state arr=9/same/0
  at=before-create tcl=na present=na cds_null=na cds_dev=na cds_other=na proc_focus=app proc_dev=app fg=other
  active=none ...`, during the call `C14 msg arr=9/same/0 win=focus id=0086 wp=00000001 lp=00000000` and `C14 msg
  arr=9/same/0 win=focus id=0006 wp=00000001 lp=00000000`, then `C14 create arr=9/same/0 hr=00000000` and `C14 state
  arr=9/same/0 at=created-away ... fg=focus active=focus ...`; the same for `C14 reset arr=9/same/0 to=fullscreen
  hr=00000000`. The record shows the result, not who asked; arm64 skips the step (`# C14 skipped no-foreground
  arr=9/same/0`). The focus window is activated where it is the device window, against section B's FS-3a, which is
  OWN until WP-23 step 2]
- NF-3. Withheld messages. While Direct3D itself changes the device window (section B's restyling, placing and
  showing on going fullscreen, its restore where NF-3b says so (amended 12 Nov 2026), and NL-2's minimizing and
  NL-3's placing together with the mode switches of NL-2 and NL-3), and that window is the watched window, the
  application's procedure receives none of the messages that arrive for it during the change, except
  `WM_DISPLAYCHANGE` (0x007E); each withheld message gets the system's default processing (`DefWindowProcW` or
  `DefWindowProcA`, by the window's kind) and its result. Messages from before and after the change are not touched,
  and neither are the `WM_ACTIVATEAPP` message of NL-2 and NL-3 itself, the messages NF-2's foreground request
  causes, or those the mode switch of going fullscreen or windowed causes. When the device window is not the watched
  window (a separate focus window), nothing is withheld from the device window, and from the focus window only the
  `WM_ACTIVATEAPP` FALSE of NR-1a (1) (amended 12 Nov 2026 from Windows run 10: the text that stood here said that
  nothing is withheld from either window; the retained build answered so, and the record replaces it for that one
  message). A change ends, and the withholding with it, at the mode switch on going fullscreen and, in NL-2, when
  the `WM_ACTIVATEAPP` has been passed on. Windows sends a block of position messages after each of these points,
  and the application's procedure of a watched device window receives it: ids 0x0046, 0x0083, 0x0085, 0x0014, 0x0047
  and 0x031F after the mode switch of going fullscreen, and 0x0046, 0x0083, 0x0047, 0x0083 and 0x031F after the
  `WM_ACTIVATEAPP` FALSE; with `D3DCREATE_NOWINDOWCHANGES` neither block arrives. During a `Reset` from fullscreen
  to fullscreen it receives a style pair (0x007C, 0x007D) and two blocks of 0x0046, 0x0083, 0x0047 and 0x031F, fewer
  messages than a separate device window gets in the same call (added 12 Nov 2026 from Windows run 10: the text that
  stood here did not say where a change ends, and named no message that follows it). Microsoft says only that
  "applications can expect messages to be sent to them during this call" (MS "IDirect3DDevice9::Reset"). [WIN,
  Windows run 10, steps C1, C2 and C4, read by comparing the same arrangement, where the application's procedure is
  under the watch, with the split one, whose device window is not watched; the ids are the same in all four records.
  Going fullscreen: the split device window receives its restyling and placing before the mode switch, from `C1 msg
  arr=9/split/0 win=dev id=007c wp=fffffffffffffff0 lp=f0600fdff0` on (the x64 x86_64 record), and the watched
  window receives none of that: `C1 msg arr=9/same/0 win=focus id=007e wp=00000020 lp=02580320` and the block after
  it are all it gets, beside a 0282, and with `D3DCREATE_NOWINDOWCHANGES` the block is missing too. Deactivation:
  the split device window receives 007c, 007d, 0046, 0024, 0083, 0047, 0003, 0005 and 0083 before the focus window's
  001c, and the watched window only `C4 msg arr=9/same/0 win=focus id=007e wp=00000020 lp=03000400` before `C4 msg
  arr=9/same/0 win=focus id=001c wp=00000000 lp=00000000`, then the block. NEEDS-SOURCE still: what causes the
  blocks that follow (the record cannot tell Direct3D from the system, and an application receives them either way),
  which messages of a fullscreen to fullscreen `Reset` are withheld (the two arrangements differ there and the
  record does not pair their messages), and the default processing of a withheld message, which no line shows;
  retained: as written]
- NF-3a. `WM_ACTIVATEAPP` during a change (added 12 Nov 2026, LIC-N-4 and LIC-N-6). A `WM_ACTIVATEAPP` message that
  arrives for the watched device window while NF-3 withholds messages is withheld like every other message: NL-2 and
  NL-3 do not act on it, the application's procedure does not receive it, and it gets default processing. No such
  message arises from NL-2 itself (amended 12 Nov 2026 from Windows run 10: the text that stood here called the
  system's own message, sent when NL-2's minimizing hands activation to another application's window and nested
  inside the message being handled, the usual case; by NL-2a as amended the minimizing does not move activation, and
  the record shows exactly one `WM_ACTIVATEAPP` at the application's procedure for each deactivation). With a
  separate focus window what happens to such a message during a `Reset` from fullscreen depends on the kind of
  device and on its state, NR-1a (2) and (3) (amended 12 Nov 2026 after review: the text that stood here said "acted
  on and passed on as NL-2 and NL-3 say" for every such call), and it is neither acted on nor passed on when it
  arrives while a `Reset` from windowed to fullscreen restyles the device window (NR-1a; amended 12 Nov 2026 from
  Windows run 10: the text that stood here said that nothing is withheld with a separate focus window, so that such
  a message is always acted on and passed on; the retained build answered so, and the record replaces it for the
  second case). With `D3DCREATE_NOWINDOWCHANGES` the span of NL-2 and NL-3 is withheld in the same way, although
  only the mode switch is left in it (NL-7). [WIN, Windows run 10, step C10, for the separate focus window: NR-1a's
  lines. NEEDS-SOURCE still for "withheld and not acted on" where the device window is the watched window, with and
  without `D3DCREATE_NOWINDOWCHANGES`; retained: as written. Steps C4 and C6 do not answer it: one `WM_ACTIVATEAPP`
  reaches the application's procedure for each deactivation (`C4 msg arr=9/same/0 win=focus id=001c wp=00000000
  lp=00000000` and `C4 msg arr=9/same/nwc win=focus id=001c wp=00000000 lp=00000000`, all four), which agrees with
  the retained answer, but no line shows that a second one arose. A further run would have to send a second
  `WM_ACTIVATEAPP` FALSE from the watched window's own procedure while the first is handled]
- NF-3b. The restore on going windowed and on release (added 12 Nov 2026, from the review of
  the section N lane; it narrows NF-3's clause on the restore, which as first pushed contradicted NF-4's last
  sentence). NF-4 holds: on going windowed and on release the watch ends first (NF-5), then the display mode comes
  back, then section B's restore is made (12 Nov 2026, Windows run 10: NF-4 as amended puts the style's return
  before the mode switch and the position after it; this rule's answer still follows, since the watch has ended
  before both). (Amended 13 Nov 2026, LIC-N-11: in a Direct3D 9 `Reset` to windowed parameters the watch still acts
  on a deactivation while the style comes back (NF-4), but withholds nothing in that call, so this rule's answer
  holds there as well.) The window is no longer watched then, so the application's procedure receives the messages
  of the mode switch and of the restore (the style and position messages) inside `Reset` and inside the last
  `Release`, like any other message. The restore's messages are withheld only where the window is still watched
  while it is restored: (1) NF-4 (1), the earlier device window of a device that goes fullscreen on another device
  window, when that earlier window is the watched one; (2) a window that another device still watches (NF-6); (3) a
  window whose watch ended under an application's procedure (NF-5): the application's procedure on top receives
  them, and the procedure the watch passes messages on to does not. A restore handed to another thread (section B)
  is made after the watch has ended, and nothing of it is withheld. [WIN, Windows run 10, step C2: inside the call
  that ends with `C2 reset arr=9/same/0 to=windowed hr=00000000` the application's procedure receives `C2 msg
  arr=9/same/0 win=focus id=007c wp=fffffffffffffff0 lp=f0600fe7e0` (the x64 x86_64 record), 007d, `C2 msg
  arr=9/same/0 win=focus id=007e wp=00000020 lp=03000400` and the position messages 0046, 0083, 0085, 0047 and 031f,
  in all four records by id; they are the ids the unwatched device window gets in the split arrangement.
  NEEDS-SOURCE still for the release, which has no line of its own (in `9/same/0` it happens in step 9, under a
  second procedure), and for cases (1) to (3), which are not probed; retained: the current build's answers]
- NF-4. Order on going fullscreen (amended 12 Nov 2026 from Windows run 10: the text that stood here put the mode
  switch, (4), before the restyling and placing, (5); the retained build did so, and the record replaces it. The
  steps keep their numbers, which other rules cite, and the order is 1, 2, 3, 5, 4): (1) when the device was
  fullscreen on another device window, that window gets section B's restore first; (2) the watch begins or moves
  (NF-1); (3) NF-2's foreground request, when the watch is new; (5) the device window is restyled and placed
  (section B); (4) the display mode switches to the back buffer's size (the mode given to `ResetEx` or
  `CreateDeviceEx`, NR-7a; amended 12 Nov 2026, and again from Windows run 13: the text that stood here said that
  `CreateDeviceEx`'s mode argument is not used), and after the switch the device window receives a further block of
  position messages (NF-3). (5) and a device window that NL-2 has minimized (added 13 Nov 2026 for the section N
  lane's question LIC-N-12; the text that stood here said nothing of a minimized window, and NL-3a kept the restore
  of (5) for it as NEEDS-SOURCE): where the device window is the watched focus window, a fullscreen `Reset` or
  `ResetEx` of a Direct3D 9Ex device that succeeds does not restore it, and it stays minimized at its minimized
  position while the display takes the fullscreen mode and the device is operational (NR-8). Later fullscreen calls
  on the same device leave it minimized as well, for as long as nothing restores it: a TRUE that NL-3 (5) withholds
  and the focus window's return to the foreground restore nothing (amended 13 Nov 2026 for the unit's verify; the
  text that stood here spoke only of the first call after NL-2, and the retained build restored the window at the
  second call). With a separate device window the same call after a bare `WM_ACTIVATEAPP` FALSE restores the window
  to the fullscreen rectangle, which is (5) as written. Two cases stay NEEDS-SOURCE with the restore of (5)
  retained: a separate 9Ex device window after a real focus change, which the x64 records leave minimized while the
  focus window takes the foreground back and receives a TRUE; and a Direct3D 9 device window that is the focus
  window, which the records restore after a refused `Reset` and leave minimized after a `Reset` that failed on the
  lost device and a TRUE that NL-3 (5) withheld, so that what decides between the two is not shown. A
  `WM_ACTIVATEAPP` FALSE that arrives during (5) of a `Reset` from windowed is neither acted on nor passed on (NR-1a
  (1)); a deactivation that arrives during (4) is handled by NL-2 as for a fullscreen device. On going windowed and
  on release: the watch ends (NF-5), then the window's style comes back, then the display mode, then the window's
  position (amended 12 Nov 2026 from Windows run 10: the text that stood here said "then the display mode comes
  back, then section B's restore"; the record puts the style's return before the mode switch and the rest of the
  restore after it). (Amended 13 Nov 2026, LIC-N-11.) A Direct3D 9 `Reset` from fullscreen to windowed parameters
  differs from that order in one point: the watch still acts on a deactivation (NL-2) while the window's style comes
  back and ends after it, before the display mode comes back; it withholds nothing from the start of the call, so
  the restore's messages reach the application's procedure (NF-3b). The record has this for a separate focus window:
  NR-1b's call has NL-2 acting on a `WM_ACTIVATEAPP` FALSE sent to the focus window at the device window's first
  message of the call, `id=007c` with `wp` `GWL_STYLE`, and the call that ends with `C2 reset arr=9/same/0
  to=windowed hr=00000000` hands `id=007c` and `id=007d` to the application's procedure. NEEDS-SOURCE: whether the
  watch still acts there when the device window is the focus window, and where after the style it ends; retained
  (OWN until a record): as stated. A Direct3D 9Ex `ResetEx` to windowed parameters and the release of a fullscreen
  device of either kind keep the order as written, the watch ending first: for 9Ex the records disagree by
  architecture and the retained answer is the kept build's (NR-1b); no record has a deactivation during a release
  (NEEDS-SOURCE, retained: as written). [WIN, Windows run 10, steps C1 and C2, the device window's messages in the
  split arrangement, the same id order in all four records, the lines quoted from the x64 x86_64 one. Going
  fullscreen: `C1 msg arr=9/split/0 win=dev id=007c wp=fffffffffffffff0 lp=f0600fdff0` and the block up to 0047,
  0003 and 0005 come first, then `C1 msg arr=9/split/0 win=dev id=007e wp=00000020 lp=02580320`, then 0046, 0083,
  0085, 0014, 0047 and 031f. Going windowed: `C2 msg arr=9/split/0 win=dev id=007d wp=fffffffffffffff0
  lp=f0600fe7e0`, then `C2 msg arr=9/split/0 win=dev id=007e wp=00000020 lp=03000400`, then the position messages;
  the release prints the same order before `C8 released arr=9/split/0 proc_focus=app proc_dev=app ...`. (2) before
  (5): step C10, NR-1a (1). Run 13's records give run 10's id orders, apart from messages of the shell (`id=007f`,
  `id=031f`) and the paint messages `id=0085` and `id=0014` (added 13 Nov 2026). Where the window ends after the
  release is section B's FS-2b; for 9Ex the two runs give different lines, but in run 13 the release follows step
  C10 case (c) and step C12, which run 13 added on the same device, so the lines are not one case repeated and
  settle nothing between them: `C8 released arr=9ex/split/0 proc_focus=app proc_dev=app fg=focus iconic=0
  rect=0,0,660,500 mode=1024x768` in both x64 records of run 10, `C8 released arr=9ex/split/0 proc_focus=app
  proc_dev=app fg=focus iconic=0 rect=0,0,800,600 mode=1024x768` in both of run 13, and `C8 released arr=9/split/0
  proc_focus=app proc_dev=app fg=focus iconic=0 rect=0,0,800,600 mode=1024x768` in the four x64 records of the two
  runs. NEEDS-SOURCE still: (1), (3) (NF-2) and a deactivation during (4), which no step asks; retained: as written.
  For (5) and a minimized device window, x64 only (the arm64 9Ex fullscreen lines are not answers): Windows run 24
  (docs/specs/probes/no/records/WIN-nprobe-r24a-arm64-<arch>.txt and WIN-nprobe-r24b-x64-<arch>.txt, two oracle
  runs), step C17, both passes and both x64 records, `C17 state arr=9ex/same/0 at=reset-away-reset tcl=00000000
  present=00000000 ... iconic=1 visible=1 rect=-32000,-32000,-31840,-31972 mode=800x600` and `C17 state
  arr=9ex/split/0 at=resetex-away-reset tcl=00000000 present=00000000 ... iconic=0 visible=1 rect=0,0,800,600
  mode=800x600`; the same in step C4, `C4 state arr=9ex/same/0 at=sim-away-reset tcl=00000000 present=00000000 ...
  iconic=1` in the x64 records of runs 10 to 24, and in step C6's 9ex/same/0 `away-reset`. After a real focus
  change: `C6 state arr=9ex/split/0 at=away-reset tcl=00000000 present=00000000 ... iconic=1 ... aapp=1/focus/1` in
  both x64 records of runs 20 and 24. Direct3D 9: `C4 state arr=9/same/0 at=sim-away-reset tcl=00000000
  present=00000000 ... iconic=0 visible=1 rect=0,0,800,600 mode=800x600` in all four records of runs 17, 20 and 24,
  after `C4 reset-refused arr=9/same/0 se=0`, and `C4 state arr=9/same/0 at=sim-back-reset tcl=00000000
  present=00000000 ... iconic=1` in all four of runs 10 and 13, after `C4 reset-away arr=9/same/0 hr=88760868`
  (added 13 Nov 2026). For the later calls, x64, runs 10 to 24, all ten records: step C4's second call on the same
  9Ex device, after a TRUE that NL-3 (5) withheld, `C4 reset-back arr=9ex/same/0 hr=00000000` and `C4 state
  arr=9ex/same/0 at=sim-back-reset tcl=00000000 present=00000000 ... iconic=1 visible=1
  rect=-32000,-32000,-31840,-31972 mode=800x600`, and step C6's call after `SetForegroundWindow(focus)`, `C6 state
  arr=9ex/same/0 at=back-reset tcl=00000000 present=00000000 ... iconic=1` (added 13 Nov 2026).]
- NF-4a. Step (4) when NL-2 acted earlier in the same call (added 12 Nov 2026, LIC-N-10; the Direct3D 9 half written
  the same day from Windows run 13 and after review). Direct3D 9Ex: a `ResetEx` from fullscreen to other fullscreen
  parameters keeps the watch (NF-1), so a `WM_ACTIVATEAPP` FALSE can be acted on by NL-2 after the call began and
  before step (4): the display is then in the desktop's mode and the device window minimized. The call goes on
  regardless. Step (5) restores and places the window and step (4) switches the display to the call's mode, in
  NF-4's order; the call returns `D3D_OK`, the device is operational (NR-8) and the window is not minimized. That is
  recorded with a separate device window only, since step C10 runs in the split arrangements. Where the device
  window is the watched focus window, NF-4 (5) governs the window whenever in the call the message lands: a FALSE
  that reaches the focus window during a `ResetEx` or `Reset` from fullscreen to fullscreen parameters, after the
  call's first message to the window and before the call's own mode message, is acted on by NL-2 (the desktop's mode
  message, the window minimized, the message going on to the application's procedure); the call then sends its own
  mode message and returns `D3D_OK`, the device is operational and the display in the call's mode, and the window is
  still minimized after the call, as after a call made with the window already minimized (added 13 Nov 2026 for the
  unit's verify; the text that stood here gave "the window is not minimized" for every 9Ex device; NEEDS-SOURCE: no
  record has a deactivation during a call in 9ex/same/0; retained: as written here; step C10's armed cases (b) and
  (d) made in 9ex/same/0 would settle it). A FALSE from inside the call's mode message is NR-1a's and NF-3a's.
  Direct3D 9: the call does not reach (4). When NL-2 acts during a `Reset` of an operational fullscreen device, the
  call returns `D3DERR_DEVICELOST`, whatever parameters it was given (NR-1a (2)). The display stays in the desktop's
  mode, where NL-2 (1) put it, and the device window minimized; by NR-1c the device is not reset, not lost, and no
  longer watched, so NL-3 does not happen for it and sets no mode; the next `Reset` that succeeds makes NF-4's steps
  again. So for Direct3D 9 step (4) is neither done and then undone nor done with the device left lost, and the call
  does not return `D3D_OK`. (A `Reset` from windowed has no such case: NR-1a (1).) [WIN for 9Ex, Windows run 10,
  step C10 case (b) of arrangement `9ex/split/0` in docs/specs/probes/no/records/WIN-nprobe-x64-x86_64.txt: inside
  the armed `ResetEx` the lines come in this order: `C10 msg arr=9ex/split/0 win=dev id=007e wp=00000020
  lp=03000400` (the desktop's 1024 x 768, NL-2 (1)), `C10 msg arr=9ex/split/0 win=focus id=001c wp=00000000
  lp=00000000` (the message going on to the application), `C10 msg arr=9ex/split/0 win=dev id=0005 wp=00000000
  lp=02580320` (the window restored), `C10 msg arr=9ex/split/0 win=dev id=007e wp=00000020 lp=01e00280` (the call's
  640 x 480), then `C10 in-reset arr=9ex/split/0 from=lost size=640x480 hr=00000000 trigger=1 trig_win=dev
  trig_msg=007c` and a state line with `tcl=00000000 present=00000000`, `iconic=0` and `mode=640x480`; the i686
  record has the same order, arm64 is not an instance (no mode message before the `id=001c` line). WIN for Direct3D
  9, Windows run 13, step C10 case (c), all four records, NR-1b's lines: the one recorded call in which NL-2 acted
  on an operational Direct3D 9 device during a `Reset`. It is a call to windowed parameters. WIN for a call to other
  fullscreen parameters, Windows run 17 (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt and
  WIN-nprobe-r17b-x64-<arch>.txt, two oracle runs), step C13 case (a), all four (amended 13 Nov 2026: the text that
  stood here took that call with the recorded call to windowed parameters, NEEDS-SOURCE, and named WP-42 step 13
  case (a) to decide): from `C13 state arr=9/split/0 at=before tcl=00000000 present=00000000 ... mode=800x600`, the
  call has `C13 msg arr=9/split/0 win=dev id=007e wp=00000020 lp=03000400`, `C13 msg arr=9/split/0 win=dev id=0005
  wp=00000001 lp=00000000` and `C13 msg arr=9/split/0 win=focus id=001c wp=00000000 lp=00000000` in this order, then
  `C13 in-reset arr=9/split/0 from=ok size=640x480 hr=88760868 trigger=1 trig_win=dev trig_msg=007c` and `C13 state
  arr=9/split/0 at=in-reset-fs tcl=88760869 present=8876086c cds_null=na cds_dev=na cds_other=na proc_focus=app
  proc_dev=app ... iconic=1 visible=1 rect=-32000,-32000,-31840,-31972 mode=1024x768`. For 9Ex the same step repeats
  run 10, `C13 in-reset arr=9ex/split/0 from=ok size=640x480 hr=00000000 trigger=1 trig_win=dev trig_msg=007c` and a
  state line with `tcl=00000000 present=00000000` and `mode=640x480`, all four; on x64 the window is restored
  (`iconic=0 visible=1 rect=0,0,800,600`), and the arm64 records leave it minimized, print no restore, and print the
  mode message only after the call's line (`C13 msg arr=9ex/split/0 win=focus id=007e wp=00000020 lp=01e00280`); the
  runners disagree on the window, so the retained answer stands for it: not minimized. The retained build's answer,
  `D3D_OK` with the mode switched and the device lost, is not kept]
- NF-5. End of the watch. On going windowed, on release and when a Direct3D 9 `Reset` fails (NR-1c), the window gets
  its earlier procedure value back (amended 12 Nov 2026 after review: the text that stood here named the first two
  only; the third is NF-1's, from Windows run 10), unless the application has put its own procedure on top
  meanwhile; then the value is left alone and the watch's procedure only passes messages on from then on. When the
  watched window is destroyed (`WM_NCDESTROY`), the watch ends the same way before the message is passed on. A
  message that arrives for a window whose watch has just ended is passed to the window's current procedure, or gets
  default processing when there is none. No message is ever dropped. [OWN]
- NF-5a. Watching again under an application's procedure (added 12 Nov 2026, LIC-N-5). When a watch ended while the
  application's own procedure was on top (NF-5) and a device later begins to watch the same window (a `Reset` back
  to fullscreen, or another device), the window's `GWLP_WNDPROC` value is not changed: the watch's procedure that is
  still in the chain underneath becomes the watch again. The application's procedure stays on top and receives every
  message first, also those NF-3 withholds from the procedure below it, and a message passes through the watch's
  procedure once. NF-5 applies again at the end of that watch. [WIN, Windows run 10, steps C8 and C9: `C9 subclass
  arr=9/same/0 at=fullscreen hr=00000000 top=app2 seen2=1 seen1=1`, with the same `top` and counts at `installed`,
  `windowed` and `released` and on a 9Ex device, and `C8 released arr=9/same/0 proc_focus=app2 proc_dev=app2 ...`,
  all four; the step also records NF-5's own case. NEEDS-SOURCE still whether the device then reacts to a
  deactivation, NF-T8's last check, which the step does not ask; retained: as written]
- NF-6. Two devices with one focus window ("A single focus window is shared by each device created by an
  application", MS "IDirect3D9::CreateDevice"): the device that began to watch last is the one NL-2 and NL-3 act
  on; the window's procedure is replaced once, and the end of the earlier device's watch does not end the later
  one's. [MS for the sharing; OWN for the rest; not probed]
- NF-T. Tests: NF-T1, a fullscreen device's focus window has another `GWLP_WNDPROC` value than before, and the value
  from before after `Reset` to windowed, after release and after a `Reset` that fails on a lost device (NF-1;
  amended 12 Nov 2026, run 10); NF-T2, a user message (`WM_APP + 1`) sent while fullscreen reaches the application's
  procedure with the same parameters and its result comes back; NF-T3, with the device window as focus window, the
  application's procedure sees no `WM_SIZE` between a `WM_ACTIVATEAPP` FALSE and the return of that `SendMessageW`
  and no `WM_WINDOWPOSCHANGED` before the `WM_ACTIVATEAPP` itself reaches it (amended 12 Nov 2026, run 10: a
  `WM_WINDOWPOSCHANGED` after it is NF-3's later block and is allowed), and with a separate focus window the device
  window's procedure sees the minimize; NF-T4, an application subclass installed while fullscreen survives the
  release, and messages still reach both the subclass and the original procedure; NF-T5, destroying the focus window
  while fullscreen leaves no watch (a later device on a new window works and the old procedure received
  `WM_NCDESTROY`); NF-T6, an ANSI window's procedure receives ANSI text while watched (`WM_SETTEXT` through
  `SetWindowTextA`); NF-T7, the foreground window after a fullscreen `CreateDevice` is the focus window (skipped
  when the session grants no foreground change).
- NF-Ta. Tests added 12 Nov 2026. NF-T8 (NF-5a): the application puts a procedure of its own on the focus window
  while fullscreen; after `Reset` to windowed and `Reset` back to fullscreen `GWLP_WNDPROC` is still that procedure,
  a user message reaches it once and the original procedure once, a `WM_ACTIVATEAPP` FALSE makes the device lost,
  and after release both procedures still receive a user message once. NF-3a has no test of its own: NF-T3 already
  checks what the application's procedure receives before the `WM_ACTIVATEAPP` reaches it (amended 12 Nov 2026 after
  review: the text that stood here said "receives nothing during the change", which NF-T3 as amended no longer
  checks), and a nested `WM_ACTIVATEAPP` FALSE there changes nothing a caller can read. NF-T9 (NF-3b): with the
  device window as focus window, the application's procedure receives `WM_STYLECHANGED` (0x007D) and
  `WM_WINDOWPOSCHANGED` (0x0047) between the call of `Reset` to windowed and its return, and again between the call
  of the last `Release` of a fullscreen device and its return; NF-T3's check holds for going fullscreen and for
  `WM_ACTIVATEAPP` only. NF-T10 (NF-4a, NL-T's setup with a separate device window whose procedure sends
  `WM_ACTIVATEAPP` FALSE to the focus window on its first `WM_STYLECHANGING` of the call): a `ResetEx` of a
  fullscreen Direct3D 9Ex device to another fullscreen size returns `D3D_OK`, the display is in the new size and
  `CheckDeviceState` on the device window answers `D3D_OK`; the same `Reset` on a Direct3D 9 device that was
  operational returns `D3DERR_DEVICELOST`, `TestCooperativeLevel` then returns `D3DERR_DEVICENOTRESET`, the display
  is in the desktop's mode, and the next `Reset` succeeds and puts the display in the new size (NF-4a; amended 13
  Nov 2026 from Windows run 17, step C13 case (a): the test was first taken from NR-1b's record).
- NF-Tb. Tests added 13 Nov 2026 from Windows run 17. NF-T11 (NF-2; a regression test of the retained answer, where
  the system grants the foreground, with another process's window in the foreground): after `CreateDevice` with
  fullscreen parameters, and after a `Reset` from windowed to fullscreen parameters, the focus window is the
  foreground window (`GetForegroundWindow`) and its procedure received `WM_ACTIVATEAPP` TRUE and `WM_ACTIVATE`
  during the call.

### N.7 Reset

- NR-1. `IDirect3DDevice9::Reset` on a Direct3D 9 device, in order (the list is the order that stood here until
  Windows run 10; the note under it gives the order that holds now):
  1. a lost device returns `D3DERR_DEVICELOST` (NR-2), before the parameter pointer is looked at;
  2. a NULL pointer returns `D3DERR_INVALIDCALL` ("This value cannot be NULL", MS "IDirect3DDevice9::Reset");
  3. zero sizes, an unknown format and a zero count are filled in and written back as in NS-3;
  4. NP-5's checks; a refusal returns `D3DERR_INVALIDCALL` and changes nothing, the device state included;
  5. an open state block recording ends (NR-9), and the device gives up its own references to everything bound
     except the implicit swap chain's back buffer and the automatic depth stencil;
  6. NR-3's check; a refusal returns `D3DERR_INVALIDCALL` and the device becomes not reset (NR-5);
  7. the swap chain is made anew; a failure returns its error and the device becomes not reset (NR-5);
  8. the device becomes operational, section B and N.6 apply for the new `Windowed` value, and `D3D_OK` is
     returned. NR-1a says what a deactivation during the call changes (amended 12 Nov 2026).

  (amended 12 Nov 2026 from Windows run 10: the list above is the text that stood here, and its step numbers stay,
  since other rules cite them. Its order was the retained build's, and the record replaces it. Windows gives up the
  old state before it validates (NR-1c), so the order is now 2, 5, 1, 3, 4, 6, 7, 8, and the steps read:)

  - step 2, first: a NULL pointer. Windows does not survive the call, so no application depends on an answer; our
    own choice stays the error our build returns, `D3DERR_INVALIDCALL`, and the call changes nothing, on a lost
    device too;
  - step 5: an open state block recording ends (NR-9), and the device gives up its own references to everything
    bound except the implicit swap chain's back buffer and the automatic depth stencil; a call that fails after this
    point leaves the device not reset and its focus window unwatched (NR-1c);
  - step 1: a lost device returns `D3DERR_DEVICELOST` (NR-2);
  - step 3: zero sizes, an unknown format and a zero count are filled in as in NS-3; a zero count is written back
    only when the call succeeds (NP-5);
  - step 4: NP-5's checks; a refusal returns `D3DERR_INVALIDCALL`;
  - step 6: NR-3's check; a refusal returns `D3DERR_INVALIDCALL`;
  - step 7: the swap chain is made anew; a failure returns its error;
  - step 8: the device becomes operational, section B and N.6 apply for the new `Windowed` value, and `D3D_OK` is
    returned. NR-1a says what a deactivation during the call changes.

  [WIN, Windows run 10, all four records. Step 5 before steps 4 and 6: steps A5, B5 and B2, NR-1c's and NR-5a's
  lines. The give-up before step 1 is shown for the state and the watch only (step C4); the recording and the
  bindings there are NEEDS-SOURCE (NR-1c) (amended 12 Nov 2026 after review: the tag that stood here gave NR-1c's
  lines for step 5 before steps 4, 6 and 1 alike). Steps 3, 6 and 8: `A5 reset kind=9 se=00000001 count=0
  hr=00000000 count_after=1 ...` and `B1 held kind=9 obj=tex-default create=00000000 reset=8876086c tcl=88760869
  present=8876086c reset2=00000000 tcl2=00000000`. Step 2: `B1 null kind=9 crashed code=c0000005 at=d3d9.dll+e1d0d
  thread=main` (the x64 x86_64 record; the 9Ex case and the other three records end the same way); OWN for its
  HRESULT and its place. NEEDS-SOURCE still: where step 1 stands among steps 3, 4 and 6, since no lost device of the
  record has refused parameters or a held resource (retained: before them); the order of steps 4 and 6, which give
  one HRESULT; and step 7, which no step asks]
- NR-1a. A deactivation during `Reset` (added 12 Nov 2026 for the clean lane's questions LIC-N-1 and LIC-N-2; it
  replaces the second sentence of step 8 as first pushed; amended 12 Nov 2026 from Windows run 10, and again the
  same day after review and from Windows run 13. Two texts stood here before. The first, the retained build's, said
  that NL-2 acts on a `WM_ACTIVATEAPP` FALSE that arrives during the call as at any other time; that a Direct3D 9
  device which NL-2 made lost during the call is lost when the call ends, whatever the call returns, where it ends
  with the implicit swap chain fullscreen; and that a device which entered the call not reset is not made lost and
  is left operational by a call that succeeds. The second said under (2) that the message is acted on and passed on
  as NL-2 says in every call from fullscreen to fullscreen, and kept the first text's clause for a call that
  succeeds. The records replace both.) (1) From windowed to fullscreen: a `WM_ACTIVATEAPP` FALSE that arrives at the
  watched focus window while the call restyles the device window is neither acted on by NL-2 nor passed to the
  application's procedure: the call returns `D3D_OK`, the display is in the fullscreen mode and the device is
  operational. A TRUE that NL-3 (7) turns into a FALSE counts as such a message (added 13 Nov 2026; NEEDS-SOURCE,
  see NL-3 (7)). (2) From fullscreen, Direct3D 9. For an operational device NL-2 acts in full (the mode, the
  minimizing, the message going on), and the call returns `D3DERR_DEVICELOST`; this is recorded for a call to
  windowed parameters (NR-1b), and for a call to other fullscreen parameters (NF-4a; amended 13 Nov 2026 from
  Windows run 17: the text that stood here took that call with the one to windowed parameters). For a device that
  was sent FALSE and then TRUE before the call, which is then not reset and still watched (NL-3; amended 13 Nov 2026
  from Windows run 17: the text that stood here said the record does not print its state), the message reaches the
  application's procedure at once, no mode switch and no minimizing follow, and the call to other fullscreen
  parameters returns `D3DERR_DEVICELOST`. By NR-1c each of these failing calls leaves the device not reset, never
  lost. No recorded Direct3D 9 call during which the message arrived succeeded. (3) A Direct3D 9Ex device: during a
  `ResetEx` to other fullscreen parameters NL-2 acts in full, and the device is operational after a call that
  succeeds, in every case (NR-8, NF-4a). NR-1b says what holds where the call ends windowed. [WIN, step C10 of
  Windows runs 10 and 13 (run 10: docs/specs/probes/no/records; run 13:
  docs/specs/probes/no/records/WIN-nprobe-r13-<runner>-<arch>.txt, cited until 13 Nov 2026 as the raw records in the
  lead's drive). For (1): `C10 in-reset arr=9/split/0 from=ok hr=00000000 trigger=1 trig_win=dev trig_msg=007c` and
  `C10 state arr=9/split/0 at=in-reset-ok tcl=00000000 present=00000000 ... proc_focus=other proc_dev=app ...
  mode=800x600`, all four, and no line with `win=focus id=001c` among the call's messages in any record. For (2),
  the operational device: NR-1b's lines. For (2), the other device, x64, both runs: `C10 msg arr=9/split/0 win=focus
  id=001c wp=00000000 lp=00000000` directly after the call's first message, with no `id=007e` and no `id=0005` line
  anywhere in the call, then `C10 in-reset arr=9/split/0 from=notreset size=640x480 hr=88760868 trigger=1
  trig_win=dev trig_msg=007c` and `C10 state arr=9/split/0 at=in-reset-notreset tcl=88760869 present=8876086c ...
  proc_focus=app proc_dev=app ... mode=1024x768`. For (3): `C10 in-reset arr=9ex/split/0 from=lost size=640x480
  hr=00000000 trigger=1 trig_win=dev trig_msg=007c` and `C10 state arr=9ex/split/0 at=in-reset-lost tcl=00000000
  present=00000000 cds_null=08760878 cds_dev=00000000 cds_other=08760878 ... mode=640x480`, all four. (Amended 13
  Nov 2026 from Windows run 17 (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt and
  WIN-nprobe-r17b-x64-<arch>.txt, two oracle runs): the text that stood here was NEEDS-SOURCE for three things,
  among them what made the second device's call fail and what its state was, and the operational device's call to
  other fullscreen parameters.) The second device, x64: `C10 state arr=9/split/0 at=pre-notreset tcl=88760869
  present=88760868 cds_null=na cds_dev=na cds_other=na proc_focus=other proc_dev=app ... iconic=0 visible=1
  rect=0,0,800,600 mode=1024x768`, and from the same state a `Reset` with no message and the device's own fullscreen
  parameters succeeds, `C4 reset-noreset arr=9/split/0 hr=00000000`; so, by inference, the message makes the call
  fail. A call to other fullscreen parameters from that state with no message is not recorded; retained: it
  succeeds. On arm64 the device is still lost before the call (`C10 state arr=9/split/0 at=pre-notreset tcl=88760868
  present=88760868 ...`), and its failure is NR-2's. The operational device: NF-4a, step C13 case (a), all four.
  NEEDS-SOURCE still, for every kind: a message that arrives later in a call than at its first message; retained for
  that: as (1) for a call from windowed, as (2) and (3) otherwise. (Amended 13 Nov 2026 from Windows run 20
  (docs/specs/probes/no/records/WIN-nprobe-r20a-arm64-<arch>.txt and WIN-nprobe-r20b-x64-<arch>.txt, two oracle
  runs): the text that stood here said that every recorded trigger is the call's first message.) Step C10 case (d)
  sends the FALSE from inside the first message after the call's first `WM_DISPLAYCHANGE`, from windowed to
  fullscreen, and the two runners record different events, so they settle neither: the mode switch reaches the
  device window first on x64 and the focus window first on arm64, and the trigger fires in the second. On x64,
  inside the watched focus window's `WM_DISPLAYCHANGE`, the message is neither acted on nor passed on, as (1) and
  NF-3a say: `C10 in-reset arr=9/split/0 from=ok-late hr=00000000 trigger=1 trig_win=focus trig_msg=007e
  mode_now=800x600` and `C10 state arr=9/split/0 at=in-reset-ok-late tcl=00000000 present=00000000 ... iconic=0 ...
  aapp=na`, both records, the same for 9Ex. On arm64, inside the device window's, NL-2 acts in full and the message
  goes on, and the call then switches the mode again and returns `D3D_OK` with the device lost and its window
  minimized: `C10 in-reset arr=9/split/0 from=ok-late hr=00000000 trigger=1 trig_win=dev trig_msg=007e
  mode_now=800x600` and `C10 state arr=9/split/0 at=in-reset-ok-late tcl=88760868 present=88760868 ... iconic=1 ...
  mode=800x600 ... aapp=0/focus/1`, both records; arm64 has no 9Ex event, its display not switching without the
  foreground]
- NR-1b. A deactivation during a `Reset` that ends windowed (added 12 Nov 2026, LIC-N-9; rewritten the same day from
  Windows run 13, whose step C10 case (c) is this case. The text that stood here said that a `Reset` to windowed
  which succeeds leaves a Direct3D 9 device operational also when a `WM_ACTIVATEAPP` FALSE reached the watched focus
  window during the call, and gave that as its own choice, NEEDS-SOURCE; the record replaces it). Direct3D 9: when a
  `WM_ACTIVATEAPP` FALSE reaches the watched focus window of an operational fullscreen device during a `Reset` to
  windowed parameters, before the watch has ended, NL-2 acts on it as at any other time: the display returns to the
  desktop's mode, the device window is minimized and the message goes on to the application. The call then returns
  `D3DERR_DEVICELOST`. By NR-1c the device is not reset and no longer watched: `TestCooperativeLevel` returns
  `D3DERR_DEVICENOTRESET` and `Present` `D3DERR_INVALIDCALL`, and the device window stays minimized. A second
  `Reset` to windowed succeeds. No call leaves the device lost: a call that fails ends not reset. A message that
  arrives after the watch has ended finds no watch and changes nothing (NF-5), and the call succeeds. The section N
  lane's own case, a message sent from another thread, is one of these two according to when it arrives. Direct3D
  9Ex: the same call returns `D3D_OK` and the device is operational and windowed (NR-8). [WIN, Windows run 13
  (docs/specs/probes/no/records/WIN-nprobe-r13-<runner>-<arch>.txt, cited until 13 Nov 2026 as the raw records in
  the lead's drive), step C10 case (c), the same in all four records: `C10 in-reset arr=9/split/0
  from=ok-to-windowed hr=88760868 trigger=1 trig_win=dev trig_msg=007c`, then `C10 state arr=9/split/0
  at=in-reset-ok-to-windowed tcl=88760869 present=8876086c ... proc_focus=app proc_dev=app ... iconic=1 visible=1
  rect=-32000,-32000,-31840,-31972 mode=1024x768`, then `C10 in-reset-again arr=9/split/0 hr=00000000`. Inside the
  call the x64 records have, in this order, `C10 msg arr=9/split/0 win=dev id=007e wp=00000020 lp=03000400`, `C10
  msg arr=9/split/0 win=dev id=0005 wp=00000001 lp=00000000` and `C10 msg arr=9/split/0 win=focus id=001c
  wp=00000000 lp=00000000`. For 9Ex, all four: `C10 in-reset arr=9ex/split/0 from=ok-to-windowed hr=00000000
  trigger=1 trig_win=dev trig_msg=007c` with `tcl=00000000` in the state line and `C10 in-reset-again
  arr=9ex/split/0 hr=00000000`. NEEDS-SOURCE for 9Ex: whether NL-2 acts on the message. The x64 x86_64 record shows
  it passed on and nothing else, `C10 state arr=9ex/split/0 at=in-reset-ok-to-windowed tcl=00000000 present=08760877
  cds_null=08760877 cds_dev=08760877 cds_other=08760877 proc_focus=app proc_dev=app fg=focus active=focus iconic=0
  visible=1 rect=0,0,660,500 mode=1024x768`; the other three show the device window minimized, `... present=08760878
  cds_null=00000000 cds_dev=08760878 cds_other=00000000 proc_focus=app proc_dev=app ... iconic=1 visible=1
  rect=-32000,-32000,-31840,-31972 mode=1024x768`. Retained: the kept build's answer, which is the x64 x86_64
  record's: in a `ResetEx` to windowed parameters the watch ends before the style comes back (NF-4), so the message
  is passed on and nothing else happens, and the device window is not minimized (amended 13 Nov 2026, LIC-N-11: the
  text that stood here retained "NL-2 acts, as it says for both kinds", which is NL-2's general text and not what
  the kept build does in this call). The x64 x86_64 process is also the one whose 9Ex device shows no reaction to
  step C6's real focus change, in runs 10 and 13 alike (NL-2; added 13 Nov 2026). (Amended 13 Nov 2026 from Windows
  run 20: with step C15's wait in step C6 that process reacts as the other does, NL-2, so the two splits are not
  one; this one stays, `C10 state arr=9ex/split/0 at=in-reset-ok-to-windowed tcl=00000000 present=08760877` in run
  20's x86_64 record.) (Amended 13 Nov 2026 from Windows run 20
  (docs/specs/probes/no/records/WIN-nprobe-r20a-arm64-<arch>.txt and WIN-nprobe-r20b-x64-<arch>.txt, two oracle
  runs): the text that stood here said "Not recorded: a message that arrives after the watch has ended; that clause
  is NF-5's".) Step C10 case (e) records it, from fullscreen to windowed after the style has come back and the mode
  has switched: the call returns `D3D_OK` and the device is operational and windowed in all four records (`C10
  in-reset arr=9/split/0 from=ok-to-windowed-late hr=00000000 trigger=1 trig_win=dev trig_msg=007e
  mode_now=1024x768` and `C10 state arr=9/split/0 at=in-reset-ok-to-windowed-late tcl=00000000 present=00000000 ...
  proc_focus=app proc_dev=app`, arm64), as this rule and NF-5 say. Whether the application's procedure receives the
  message differs with the window it was sent from, as in NR-1a: on arm64, from the device window's
  `WM_DISPLAYCHANGE`, it does (`aapp=0/focus/0`); on x64, from the focus window's own, it does not (`aapp=na`).
  NEEDS-SOURCE for that; retained: it does (NF-5). (Amended 13 Nov 2026 from Windows run 17
  (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt and WIN-nprobe-r17b-x64-<arch>.txt, two oracle
  runs): run 17 repeats run 13's step C10 case (c) lines in all four records, the 9Ex split included, and nothing
  changes.)]
- NR-1c. A Direct3D 9 `Reset` gives up the old state before it validates (added 12 Nov 2026 from Windows run 10; it
  is the one cause behind the amendments of NR-1, NR-1a, NR-2, NR-5, NR-5a, NR-9, NP-5, NL-4 and NF-1, which refer
  to it). Once `Reset` has been called on a Direct3D 9 device with a pointer that is not NULL, an open state block
  recording has ended (NR-9) and the device has given up its bindings (NR-1 step 5; what the record shows of it is
  that `GetTexture(0)` no longer returns a texture bound before), whatever the call then returns. If it fails, for
  whatever reason, the device is not reset, whatever state it was in: `TestCooperativeLevel` returns
  `D3DERR_DEVICENOTRESET`, `Present` returns `D3DERR_INVALIDCALL` (NR-5), `GetRenderTarget(0)` and
  `GetDepthStencilSurface` return `D3DERR_INVALIDCALL` (NR-5a), and a device whose implicit swap chain was
  fullscreen is no longer watched, so its focus window has the application's procedure again (NF-1). A later `Reset`
  with good parameters succeeds once the cause of the failure is gone (NR-1 step 8). The failures in the record are
  a refused swap effect, count and interval (NP-5), a held resource (NR-3) and a lost device (NR-2). The retained
  build validated first and changed nothing when it refused; the record replaces that. A Direct3D 9Ex device gives
  nothing up: a refused `Reset` or `ResetEx` leaves it operational and its recording open (NR-7). [WIN, Windows run
  10, all four records: step A5, `A5 reset kind=9 se=00000006 count=1 hr=8876086c count_after=1 w_after=640
  fmt_after=22 tcl=88760869 bound=0 recover=00000000`; step A6, `A6 reset kind=9 interval=00000003 hr=8876086c
  tcl=88760869 recover=00000000`; step B1, `B1 held kind=9 obj=rt create=00000000 reset=8876086c tcl=88760869
  present=8876086c reset2=00000000 tcl2=00000000`; step B5, `B5 rec kind=9 case=refused reset=8876086c
  end=8876086c`; step C4, `C4 reset-away arr=9/same/0 hr=88760868` and then `C4 state arr=9/same/0 at=sim-away-reset
  tcl=88760869 present=8876086c ... proc_focus=app proc_dev=app ...`. NEEDS-SOURCE still (the list amended 12 Nov
  2026 after review and from Windows run 13 (docs/specs/probes/no/records/WIN-nprobe-r13-<runner>-<arch>.txt, cited
  until 13 Nov 2026 as the raw records in the lead's drive); the list that stood here had (a) and (b) only). (a) The
  end of the watch after a held resource on a fullscreen device, since step B1 runs on a windowed device (a refused
  parameter is recorded, amended 13 Nov 2026 from Windows run 17
  (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt and WIN-nprobe-r17b-x64-<arch>.txt, two oracle
  runs), step C2, all four, in all three arrangements: `C2 state arr=9/same/0 at=refused tcl=88760869
  present=8876086c cds_null=na cds_dev=na cds_other=na proc_focus=app proc_dev=app ...`). (b) What `GetTexture(0)`
  returns after a lost device's failure, which step C4 does not print (the recording ends, amended 13 Nov 2026 from
  Windows run 17, step B5, all four: `B5 rec kind=9 case=lost tcl=88760868 reset=88760868 end=8876086c`). (c) The
  two Get answers after a failure other than a held resource's, since one line has them (NR-5a). (d) On a Direct3D
  9Ex device, the recording across a refused `ResetEx`: a refused `Reset` keeps it (step B5), and a refused
  `ResetEx` leaves the device operational (run 13, step C12: `C12 modearg arr=9ex/split/0 call=resetex
  case=full-null hr=8876086c tcl=00000000 ...`, all four), but no step has a recording open across one. This rule's
  answer for (a) to (d): as after the failures that are recorded. (e) The display mode and the device window after a
  failed `Reset` of a fullscreen device. Three such calls are recorded, and they differ. A lost device's failure
  touches neither: step C4 has no message in the call, and the window stays minimized and the display in the
  desktop's mode (`C4 state arr=9/same/0 at=sim-away-reset tcl=88760869 present=8876086c ... iconic=1 ...
  mode=1024x768`, all four). The x64 call of step C10 case (b) hands the window its style and position back before
  it fails: `C10 state arr=9/split/0 at=in-reset-notreset tcl=88760869 present=8876086c ... iconic=0 visible=1
  rect=0,0,800,600 mode=1024x768`. In run 13's step C10 case (c), all four records, NL-2 acted during the failing
  `Reset` of an operational fullscreen device, and the call leaves the window minimized and the display in the
  desktop's mode, where NL-2 put them (NR-1b's lines). A refused parameter on an operational fullscreen device with
  no deactivation is recorded (amended 13 Nov 2026 from Windows run 17, step C2, all four, three arrangements; the
  text that stood here said that no failing call of that kind was recorded): the call sends the style and the mode
  messages, `C2 msg arr=9/same/0 win=focus id=007c ...` and `C2 msg arr=9/same/0 win=focus id=007e wp=00000020
  lp=03000400`, and leaves the window at its rectangle and not minimized, `... iconic=0 visible=1 rect=0,0,800,600
  mode=1024x768`, as the answer below says. A held resource on such a device is still not recorded. This rule's
  answer for it: the device leaves fullscreen as NF-4 says (style, mode, position); a lost device, and one on which
  NL-2 acted during the call, stay as NL-2 left them. Run 17 prints the focus window's procedure, the mode and the
  window after a refused `Reset` of a fullscreen device (step C2), and `EndStateBlock` after a lost device's `Reset`
  (step B5). The `bound` key of step A5 is 0 on every line of the record (after a `Reset` that succeeds it is 0 by
  NR-6), and after a failure it is read while the device is not reset, where NR-5a shows Get calls refused; so the
  record shows that `GetTexture(0)` no longer returns the texture, not that the binding is gone]
- NR-2. A lost Direct3D 9 device (NL-2, before NL-3) answers `Reset` with `D3DERR_DEVICELOST`, and the call leaves
  it not reset and its focus window unwatched (NR-1c): `TestCooperativeLevel` then returns `D3DERR_DEVICENOTRESET`
  and `Present` `D3DERR_INVALIDCALL`, a `WM_ACTIVATEAPP` TRUE that arrives afterwards finds no watch and changes
  nothing, the display mode included, and a `Reset` after that message succeeds (amended 12 Nov 2026 from Windows
  run 10: the text that stood here said "and changes nothing"; the retained build answered so, and the record
  replaces it). [MS: `D3DERR_DEVICELOST` is among Reset's return values, and "if the device is lost but cannot be
  restored at the current time" describes the state (MS "IDirect3DDevice9::TestCooperativeLevel"). WIN, Windows run
  10, step C4, all four: `C4 reset-away arr=9/same/0 hr=88760868`, then `C4 state arr=9/same/0 at=sim-away-reset
  tcl=88760869 present=8876086c ... proc_focus=app proc_dev=app ...`, then after the TRUE message `C4 state
  arr=9/same/0 at=sim-back tcl=88760869 present=8876086c ... iconic=1 ... mode=1024x768`, then `C4 reset-back
  arr=9/same/0 hr=00000000`. A second `Reset` without the TRUE message between succeeds, and a refused parameter on
  a lost device answers `D3DERR_DEVICELOST` (amended 13 Nov 2026 from Windows run 17
  (docs/specs/probes/no/records/WIN-nprobe-r17a-arm64-<arch>.txt and WIN-nprobe-r17b-x64-<arch>.txt, two oracle
  runs), step C4, all four: `C4 reset-refused arr=9/same/0 se=0 hr=88760868`, then `C4 reset-away arr=9/same/0
  hr=00000000`; the text that stood here was NEEDS-SOURCE for the second call, retained by NR-1c as a `Reset` of a
  device that is not reset). Also NEEDS-SOURCE for a `Reset` with windowed parameters on a lost device, which no
  step makes (every recorded `Reset` of a lost device has fullscreen parameters); retained: the same answer (added
  12 Nov 2026 after review)]
- NR-3. "Reset will fail unless the application releases all resources that are allocated in D3DPOOL_DEFAULT,
  including those created by the IDirect3DDevice9::CreateRenderTarget and
  IDirect3DDevice9::CreateDepthStencilSurface methods", and the application "should release any swap chains created
  with IDirect3DDevice9::CreateAdditionalSwapChain" (MS "Lost Devices"). A Direct3D 9 `Reset` returns
  `D3DERR_INVALIDCALL` while the application holds a reference to: a texture, cube texture, volume texture, vertex
  buffer or index buffer of `D3DPOOL_DEFAULT`; a surface of `CreateRenderTarget`, `CreateDepthStencilSurface` or, in
  the default pool, `CreateOffscreenPlainSurface`; an additional swap chain; a back buffer of the implicit swap
  chain or the automatic depth stencil surface, current or from before an earlier `Reset`. A state block or a query
  that the application holds makes it fail as well (amended 12 Nov 2026 from Windows run 10: the text that stood
  here listed state blocks and queries among the objects that do not make it fail; the retained build answered so,
  and the record replaces it and agrees with Microsoft's Reset page, which says the application "should release"
  state blocks). Resources of the managed, system-memory and scratch pools, shaders and vertex declarations do not
  make it fail. [MS for the default-pool resources and additional swap chains; WIN, Windows run 10, step B1, for the
  HRESULT, the implicit surfaces, state blocks and queries: `B1 held kind=9 obj=sb create=00000000 reset=8876086c
  tcl=88760869 present=8876086c reset2=00000000 tcl2=00000000` and the same line for `obj=query`, `obj=backbuffer`,
  `obj=autods` and `obj=rt`, while `obj=vs`, `decl`, `tex-managed`, `tex-sysmem`, `vb-managed`, `plain-sysmem` and
  `plain-scratch` have reset=00000000, all four. NEEDS-SOURCE still for an implicit surface from before an earlier
  `Reset`, which the step does not hold; retained: it blocks]
- NR-4. A default-pool resource that the application has released completely but that is still bound to the device
  (as a render target, depth stencil, texture, stream source or index buffer) does not make `Reset` fail: the
  device's own bindings are dropped first (NR-1 step 5). A default-pool resource that only a state block still
  holds: not specified. [WIN, Windows run 10, step B2: `B2 bound obj=tex-default release=0 reset=00000000
  tcl=00000000`, and the same for `vb-default`, `ib-default`, `rt` and `ds`, all four. For a resource that only a
  state block holds the record has `B2 sbheld reset=8876086c tcl=88760869 reset_after=8876086c` (all four): the
  first failure is NR-3's for any held state block, and the second, after the block's release, is not explained by
  the line, which prints no release counts. That case stays not specified until a run prints them]
- NR-5. After a `Reset` that failed, at whichever step after the give-up of NR-1c, `TestCooperativeLevel` returns
  `D3DERR_DEVICENOTRESET` and `Present` returns `D3DERR_INVALIDCALL`, until a `Reset` succeeds; the bindings of step
  5 stay dropped. A device that was lost is not reset as well after its `Reset` failed (NR-2). (amended 12 Nov 2026
  from Windows run 10: the text that stood here named only a failure at NR-1 step 6 or 7, gave `D3DERR_DEVICELOST`
  for `Present` (NL-4) and said that a device that was lost stays lost; the retained build answered so, and the
  record replaces these three and confirms `D3DERR_DEVICENOTRESET`.) The `TestCooperativeLevel` answer contradicts
  Microsoft's sentence: "If a call to IDirect3DDevice9::Reset fails, the device will be placed in the 'lost' state
  (as indicated by a return value of D3DERR_DEVICELOST from a call to IDirect3DDevice9::TestCooperativeLevel) unless
  it is already in the 'not reset' state" (MS "IDirect3DDevice9::Reset"), and the record sides with the answer that
  was retained against it. [WIN, Windows run 10, step B1: `B1 held kind=9 obj=tex-default create=00000000
  reset=8876086c tcl=88760869 present=8876086c reset2=00000000 tcl2=00000000`, all four, and every failing line of
  steps A5 and A6 for `TestCooperativeLevel`; step C4 for the lost device: NR-2's lines]
- NR-5a. Render target 0 after a refused `Reset` (added 12 Nov 2026, from the clean lane's note). When render target
  0 was a surface of the application's and not the implicit back buffer, and `Reset` fails at step 6, no target can
  be read until a `Reset` succeeds: `GetRenderTarget(0)` and `GetDepthStencilSurface` both return
  `D3DERR_INVALIDCALL`, and after the next `Reset` that succeeds target 0 is the back buffer (amended 12 Nov 2026
  from Windows run 10: the text that stood here said that `GetRenderTarget(0)` answers as for an index that has no
  target, which is 0x88760866 in step B3's line, and that the automatic depth stencil and an implicit back buffer
  that was target 0 stay bound; the retained build answered so, and the record replaces it). Whether the targets are
  gone or the two calls are refused for the device's state the record cannot say, and a caller sees the same either
  way. [WIN, Windows run 10, step B2: `B2 heldrt reset=8876086c tcl=88760869 rt0=8876086c ds=8876086c
  reset_after=00000000 rt0_after=00000000`, all four. NEEDS-SOURCE still for a device whose target 0 was the
  implicit back buffer when `Reset` failed, which the step does not ask; retained by NR-1c: the same two answers]
- NR-6. After a successful Direct3D 9 `Reset`: "all state information" is lost (MS "IDirect3DDevice9::Reset"), so
  every render state, sampler state, texture stage state, transform, light, material, clip plane, shader constant
  and binding has the value a new device has; render target 0 is back buffer 0 of the new swap chain, render targets
  1 to 3 are NULL, the depth stencil is the new automatic one when `EnableAutoDepthStencil` is TRUE and NULL
  otherwise, and the viewport is (0, 0, back buffer width, back buffer height, 0.0, 1.0) with the scissor rectangle
  the same area. Shaders and declarations the application holds stay valid ("Pixel shaders and vertex shaders
  survive IDirect3DDevice9::Reset calls", same page), unbound. The implicit swap chain object stays the same object
  (`GetSwapChain(0)` returns the pointer it returned before). [MS for the lost state and the shaders; WIN, Windows
  run 10, step B3, for the targets, the viewport and the swap chain's identity: `B3 after kind=9 hr=00000000 zfunc=4
  magfilter=1 world11=1 vp=0,0,320,240,0,1 scissor=0,0,320,240 tex0=0 fvf=00000000 vs=0 rt0_is_bb=1 rt1=88760866
  ds=88760866 sc_same=1`, all four. NEEDS-SOURCE still for the depth stencil with `EnableAutoDepthStencil` TRUE,
  which the step does not ask; retained: the new automatic one]
- NR-7. Direct3D 9Ex. "Unlike previous versions of DirectX, calling IDirect3DDevice9Ex::ResetEx does not cause
  surfaces, textures or state information to be lost" (MS "IDirect3DDevice9Ex::ResetEx"), and "calling Reset after a
  mode change does not cause texture memory surfaces, textures and state information to be lost" (MS "Feature
  Summary"). On a Direct3D 9Ex device, `Reset` and `ResetEx` skip NR-1 steps 1, 5 and 6: live default-pool resources
  and held implicit surfaces do not make them fail, an open recording goes on, and every state and binding is kept,
  with these exceptions: render target 0 becomes back buffer 0 of the new swap chain and the depth stencil the new
  automatic one or NULL; render targets 1 to 3 become NULL; the viewport's X, Y, Width and Height become (0, 0, back
  buffer width, back buffer height) while its MinZ and MaxZ stay; the scissor rectangle becomes the whole back
  buffer. A failure at step 4 or 7 leaves the device state as it was. [MS for what is kept; WIN, Windows run 10,
  steps B4, B5, B1 and A5, for the exceptions, all four: `B4 after kind=9ex call=reset rt1_set=00000000 hr=00000000
  zfunc=8 magfilter=2 world11=2 vp=0,0,320,240,0.25,0.75 scissor=0,0,320,240 tex0=0 fvf=00000142 vs=1 rt0_is_bb=1
  rt1=88760866 ds=88760866 sc_same=1` and the same line for `call=resetex`; `B5 rec kind=9ex case=good
  reset=00000000 end=00000000`; every 9Ex line of step B1 has reset=00000000; and for a failure at step 4, `B5 rec
  kind=9ex case=refused reset=8876086c end=00000000` with tcl=00000000 on every refused 9Ex line of step A5. The
  `tex0` key shows nothing, since a 9Ex device makes no managed texture (`B1 held kind=9ex obj=tex-managed
  create=8876086c reset=00000000 ...`). NEEDS-SOURCE still for the depth stencil with `EnableAutoDepthStencil` TRUE
  and for a failure at step 7, which no step asks; retained: as written]
- NR-7a. The display mode argument of `ResetEx` and `CreateDeviceEx` (added 12 Nov 2026, for the section N lane's
  question through the lead; NF-4 (4) is amended with it; rewritten the same day from Windows run 13, whose step C12
  is this rule. The text that stood here retained, for `CreateDeviceEx`, that the argument is not looked at and that
  all three cases below are created; the record replaces that, and Microsoft's sentence for the windowed case now
  stands). Both calls: with fullscreen parameters a NULL `pFullscreenDisplayMode` is refused, with windowed
  parameters a non-NULL one is refused, and with fullscreen parameters a mode whose `Width` or `Height` differs from
  `BackBufferWidth` or `BackBufferHeight` as the application passed them is refused, each with `D3DERR_INVALIDCALL`.
  A refused `ResetEx` changes nothing: the device stays operational and the display in its mode (NR-1c). A refused
  `CreateDeviceEx` creates nothing and leaves the display alone. Otherwise the display goes to the mode named: its
  size, the colour depth of its `Format` and its `RefreshRate` (NF-4 (4)). [MS "IDirect3DDevice9Ex::ResetEx": "This
  value must be provided for fullscreen applications, but can be NULL for windowed applications", and "If the new
  swap chain is full-screen, the adapter will be placed in the display mode that matches the new size"; MS
  "IDirect3D9Ex::CreateDeviceEx": "This parameter must be NULL for windowed mode". WIN, Windows run 13
  (docs/specs/probes/no/records/WIN-nprobe-r13-<runner>-<arch>.txt, cited until 13 Nov 2026 as the raw records in
  the lead's drive), step C12, all four records: `C12 modearg arr=9ex/split/0 call=resetex case=full-null
  hr=8876086c tcl=00000000 display=800x600`, `C12 modearg arr=9ex/split/0 call=resetex case=full-othersize
  hr=8876086c tcl=00000000 display=800x600`, `C12 modearg arr=9ex/split/0 call=resetex case=win-mode hr=8876086c
  tcl=00000000 display=800x600` (x64; arm64 has the same answers with `display=1024x768`, since its device never
  took the mode), and `C12 modearg arr=9ex/split/0 call=createdeviceex case=full-null hr=8876086c display=1024x768`,
  `C12 modearg arr=9ex/split/0 call=createdeviceex case=full-othersize hr=8876086c display=1024x768`, `C12 modearg
  arr=9ex/split/0 call=createdeviceex case=win-mode hr=8876086c display=1024x768`. The same calls with fullscreen
  parameters and a mode of the back buffer's size succeed throughout part C. NEEDS-SOURCE still: that the checks
  come before NS-3 fills a zero size, and what the display takes from a mode whose `Format` or `RefreshRate` differs
  from the parameters'; retained: as written]
- NR-8. A Direct3D 9Ex `Reset` or `ResetEx` that succeeds leaves the device operational even when it was lost
  (occluded, NL-2) and no reactivation has arrived: `Present` and `CheckDeviceState` answer as for an operational
  device afterwards. The same holds when the deactivation arrived during the call itself (NR-1a; added 12 Nov 2026).
  [WIN, Windows run 10, steps C4 and C10. On x64 the rule holds as written: `C4 reset-away arr=9ex/same/0
  hr=00000000` stands between `C4 state arr=9ex/same/0 at=sim-away tcl=00000000 present=08760878 ...` and `C4 state
  arr=9ex/same/0 at=sim-away-reset tcl=00000000 present=00000000 cds_null=08760878 cds_dev=00000000
  cds_other=08760878 ... mode=800x600`; for a deactivation during the call, NR-1a (3)'s lines, all four.
  NEEDS-SOURCE still for "answer as for an operational device" on arm64, where the same call succeeds and ends the
  occlusion but leaves NL-5a's answer and the desktop's mode: `C4 state arr=9ex/same/0 at=sim-away-reset
  tcl=00000000 present=08760877 cds_null=08760877 cds_dev=08760877 cds_other=08760877 ... mode=1024x768`. The two
  runners disagree, so neither answer is taken for the other; retained: as written. A further run would have to show
  an arm64 process that holds the foreground. Windows run 24
  (docs/specs/probes/no/records/WIN-nprobe-r24a-arm64-<arch>.txt and WIN-nprobe-r24b-x64-<arch>.txt, two oracle
  runs), step C17, x64 only: the same for a plain `Reset` from the occluded state in all three arrangements, both
  records, `C17 state arr=9ex/same/0 at=reset-away-reset tcl=00000000 present=00000000 cds_null=08760878
  cds_dev=00000000 cds_other=08760878` (added 13 Nov 2026; the text that stood here cited `ResetEx` calls only)]
- NR-9. NR-1 step 5 ends a recording as SB-17 of section A says (retained there). On a Direct3D 9 device a `Reset`
  refused at step 4 has ended the recording as well, since step 5 comes before the checks (NR-1c): `EndStateBlock`
  returns `D3DERR_INVALIDCALL` afterwards, as it does after a `Reset` that succeeds (amended 12 Nov 2026 from
  Windows run 10: the text that stood here said that a `Reset` refused at step 1, 2 or 4 leaves the recording open;
  the retained build answered so, and the record replaces it for step 4). A Direct3D 9Ex device keeps the recording
  open across a refused and across a successful `Reset` (NR-7). [refers to SB-17; WIN, Windows run 10, step B5, all
  four: `B5 rec kind=9 case=refused reset=8876086c end=8876086c` beside `B5 rec kind=9 case=good reset=00000000
  end=8876086c`, and `B5 rec kind=9ex case=refused reset=8876086c end=00000000`. NEEDS-SOURCE for a refusal at step
  1, a lost device's, which the step does not ask; by NR-1c the recording has ended there too. Step 2 is our own
  choice and leaves the recording open (NR-1)]
- NR-T. Tests: NR-T1, one case per resource kind of NR-3 held across `Reset` (fails, then succeeds after the
  release) and per kind that does not block (amended 12 Nov 2026, run 10: a state block and a query are kinds that
  block); NR-T2, a default-pool texture bound at stage 0 and released, and a render target bound at index 0 and
  released: `Reset` succeeds; NR-T3, after a `Reset` that failed for a held resource `TestCooperativeLevel` is
  `D3DERR_DEVICENOTRESET` and `Present` `D3DERR_INVALIDCALL` (amended 12 Nov 2026, run 10), and after the release
  and a new `Reset` both are `D3D_OK`; NR-T4, `Reset(NULL)` is `D3DERR_INVALIDCALL` and leaves the device
  operational (amended 12 Nov 2026, run 10: the test checks our own choice, NR-1 step 2; Windows does not survive
  the call); NR-T5 (Direct3D 9): `D3DRS_ZFUNC`, a sampler state, the world transform, a texture binding and a
  viewport with MinZ 0.25 set before `Reset` read back as defaults and NULL after it, and `GetSwapChain(0)` is the
  same pointer; NR-T6 (Direct3D 9Ex): the same values read back unchanged after `Reset` and after `ResetEx` with a
  live default-pool texture, render target 1 is NULL, the viewport is the new back buffer with MinZ 0.25, and the
  scissor rectangle is the new back buffer; NR-T7 (Direct3D 9Ex, with NL-T2's setup): `Reset` after `WM_ACTIVATEAPP`
  FALSE succeeds and `Present` then returns `S_OK`; NR-T8 (amended 12 Nov 2026, run 10): on a Direct3D 9 device a
  recording opened before a `Reset` refused for swap effect 0 has ended (`EndStateBlock` returns
  `D3DERR_INVALIDCALL`); on a Direct3D 9Ex device it is still open (`EndStateBlock` succeeds).
- NR-Ta. Tests added 12 Nov 2026. NR-T9 (NR-1a, with NL-T's setup and a separate device window whose procedure sends
  `WM_ACTIVATEAPP` FALSE to the focus window from the first message it receives during the call): (amended 12 Nov
  2026, run 10) a `Reset` from windowed to fullscreen returns `D3D_OK`, `TestCooperativeLevel` then returns
  `D3D_OK`, the display is in the fullscreen mode and the application's focus procedure has received no
  `WM_ACTIVATEAPP` during the call; a fullscreen device that is sent `WM_ACTIVATEAPP` FALSE, then TRUE, and is then
  reset to another fullscreen size with the same trigger returns `D3DERR_DEVICELOST`, `TestCooperativeLevel` then
  returns `D3DERR_DEVICENOTRESET` and the application's focus procedure has received the FALSE (the x64 records'
  answer, NR-1a (2)); a Direct3D 9Ex device is operational in both. NR-T10 (NR-5a): with a render target of the
  application's set at index 0 and held, `Reset` fails, and `GetRenderTarget(0)` and `GetDepthStencilSurface` then
  both return `D3DERR_INVALIDCALL` (amended 12 Nov 2026, run 10); after the release and a new `Reset`,
  `GetRenderTarget(0)` returns the back buffer. NR-T11 (NR-1b; added later on 12 Nov 2026, NR-T9's setup and
  trigger): a `Reset` from fullscreen to windowed during which the device window's procedure sends `WM_ACTIVATEAPP`
  FALSE to the focus window returns `D3DERR_DEVICELOST`, `TestCooperativeLevel` then returns
  `D3DERR_DEVICENOTRESET`, the device window is minimized and the display is in the desktop's mode, and a second
  `Reset` to windowed succeeds (amended 12 Nov 2026, run 13: the test first expected `D3D_OK` and an operational
  device); a Direct3D 9Ex device's call returns `D3D_OK` and `CheckDeviceState` does not fail afterwards, and its
  device window is not minimized (amended 13 Nov 2026, LIC-N-11). NR-T12 (NR-7a, a Direct3D 9Ex device with NL-T's
  setup): `ResetEx` with fullscreen parameters and a NULL mode, with windowed parameters and a mode, and with
  fullscreen parameters and a mode 16 pixels wider than the back buffer each return `D3DERR_INVALIDCALL` and leave
  the device as it was; `CreateDeviceEx` returns `D3DERR_INVALIDCALL` in the same three cases and gives no device
  (amended 12 Nov 2026, run 13: the test first expected the three to succeed). NR-T13 (NR-2 and NR-1c; added 12 Nov
  2026, run 10; NL-T's setup, Direct3D 9): after `WM_ACTIVATEAPP` FALSE, `Reset` returns `D3DERR_DEVICELOST`; then
  `TestCooperativeLevel` returns `D3DERR_DEVICENOTRESET`, `Present` `D3DERR_INVALIDCALL` and the focus window's
  `GWLP_WNDPROC` is the application's procedure; a `WM_ACTIVATEAPP` TRUE then changes neither these answers nor the
  display mode; a `Reset` after it succeeds and the display is in the fullscreen mode.
- NR-Tb. Tests added 13 Nov 2026 from Windows run 17 (NL-T's setup, Direct3D 9). NR-T14 (NR-1a (2), a separate
  device window, where the system grants the foreground): after `WM_ACTIVATEAPP` FALSE and then TRUE,
  `TestCooperativeLevel` returns `D3DERR_DEVICENOTRESET`, and a `Reset` with the same fullscreen parameters returns
  `D3D_OK`; from the same state, with the device window's procedure sending `WM_ACTIVATEAPP` FALSE to the focus
  window on its first `WM_STYLECHANGING` of the call, a `Reset` to other fullscreen parameters returns
  `D3DERR_DEVICELOST`. NR-T15 (NR-1c (a) and (e); a regression test, the old text gave the same answer): a `Reset`
  of an operational fullscreen device with swap effect 0 returns `D3DERR_INVALIDCALL`; `TestCooperativeLevel` then
  returns `D3DERR_DEVICENOTRESET`, the focus window's `GWLP_WNDPROC` is the application's procedure, the display is
  in the desktop's mode, and the device window is not minimized and keeps its rectangle. NR-T16 (NR-2; a regression
  test of the retained answer): after `WM_ACTIVATEAPP` FALSE, a `Reset` with swap effect 0 returns
  `D3DERR_DEVICELOST`, and the next `Reset` with good fullscreen parameters returns `D3D_OK` with no TRUE between.

### N.8 The device cursor

- NC-1. A new device has no cursor image and its cursor is hidden. `ShowCursor(TRUE)` before the first successful
  `SetCursorProperties` returns FALSE, shows nothing and leaves the cursor hidden, so that the next `ShowCursor`
  call returns FALSE again; the system cursor is not touched. [WIN, Windows run 10, step D1: `D1 show n=1 ret=0
  cur=same` and `D1 show n=2 ret=0 cur=same`, all four]
- NC-2. `SetCursorProperties(XHotSpot, YHotSpot, pCursorBitmap)`. The surface "must point to an 8888 ARGB surface
  (format D3DFMT_A8R8G8B8)", and "the dimensions of this surface must be less than the dimensions of the display
  mode, and must be a power of two in each direction, although not necessarily the same power of two"; a failure
  returns `D3DERR_INVALIDCALL` (MS "IDirect3DDevice9::SetCursorProperties"). The call returns `D3DERR_INVALIDCALL`
  when the surface is NULL, has another format, has a width or height that is not a power of two, is wider or higher
  than the current display mode (the fullscreen mode while fullscreen), is a surface of `CreateRenderTarget`,
  multisampled or not, or when the hot spot lies outside the image (X above width - 1 or Y above height - 1);
  otherwise `D3D_OK` (amended 12 Nov 2026 from Windows run 10: the text that stood here refused among render targets
  only a multisampled one, as a surface that cannot be read, and accepted a hot spot outside the image, taken as the
  nearest point inside it, X at most width - 1, Y at most height - 1; the retained build answered so, and the record
  replaces it). A surface exactly as wide as the display mode is accepted, which contradicts Microsoft's "less than"
  quoted above, and the record sides with the answer that was retained; one exactly as high is accepted too,
  retained. A hot spot of (width - 1, height - 1) is accepted. The image is copied: later changes to the surface, or
  its release, do not change the cursor. A texture level is a surface like any other. [MS for the format, the power
  of two and the HRESULT; WIN, Windows run 10, step D2, all four: `D2 props case=modew size=1024x32 hot=0,0
  hr=00000000`; `D2 props case=hot31 size=32x32 hot=31,31 hr=00000000` beside `D2 props case=hot32 size=32x32
  hot=32,32 hr=8876086c` and `D2 props case=hot1000 size=32x32 hot=1000,1000 hr=8876086c`; `D2 props case=rt
  size=32x32 hot=0,0 hr=8876086c` beside `D2 props case=texlevel size=32x32 hot=0,0 hr=00000000`. NEEDS-SOURCE
  still: a hot spot with only one coordinate outside the image, since the two refused cases have both outside
  (retained: refused; added 12 Nov 2026 after review); a height equal to the mode's, which the run skipped since 768
  is no power of two (`D2 props case=modeh size=32x768 hot=0,0 hr=na`; retained: accepted; a run in a mode whose
  height is a power of two decides); a level of a render-target texture, which the step does not ask (retained:
  accepted, as a texture level); and which condition is checked first when two fail (all give the same HRESULT)]
- NC-3. `ShowCursor(bShow)` returns "TRUE if the cursor was previously visible, or FALSE if the cursor was not
  previously visible" (MS "IDirect3DDevice9::ShowCursor"). Once an image is set, TRUE makes the device's cursor the
  thread's current cursor (what `GetCursor` returns) and FALSE, from visible, sets the current cursor to none. [MS
  for the return value; WIN, Windows run 10, step D3, for the effect on the thread's cursor: `D3 show arg=1 ret=0
  cur=new`, `D3 show arg=1 ret=1 cur=new`, `D3 show arg=0 ret=1 cur=null` and `D3 show arg=0 ret=0 cur=null`, all
  four]
- NC-4. A successful `SetCursorProperties` replaces the image; when the cursor is visible, the new image becomes the
  current cursor at once. A failed call keeps the old image and visibility. Neither the image nor the visibility
  survives a `Reset` that succeeds: after it the device has no image and its cursor is hidden, as on a new device
  (NC-1), so `ShowCursor(TRUE)` returns FALSE and shows nothing until `SetCursorProperties` is called again, and a
  device cursor that was visible has been taken down, the thread's current cursor being none (amended 12 Nov 2026
  from Windows run 10: the text that stood here said that the image and the visibility survive `Reset`, against
  Microsoft's sentence; the retained build answered so, and the record replaces it and agrees with that sentence:
  "The cursor does not survive when the device is lost. This method must be called after the device is reset",
  SetCursorProperties, remarks). On release, a visible device cursor that is still the thread's current cursor is
  taken down first. [OWN for the release; WIN, Windows run 10, step D3, for a failed call: `D3 failed-props
  hr=8876086c cur=same`, all four; step D4, for `Reset`: `D4 reset shown=1 hr=00000000 show_ret=0 cur=null
  show2_ret=0`, all four. NEEDS-SOURCE still: the thread's cursor after the `Reset` of a device whose cursor was
  hidden, where the runners disagree (`D4 reset shown=0 hr=00000000 show_ret=0 cur=same show2_ret=0` on x64,
  `cur=null` on arm64); retained: it is left alone; a further run would have to print the handle beside the
  baseline. Also NEEDS-SOURCE: a `Reset` that fails and a Direct3D 9Ex `Reset`, which the step does not ask;
  retained: the cursor survives both, as the build answers today]
- NC-5. `SetCursorPosition`: not specified here (today it does nothing).
- NC-T. Tests: NC-T1, `ShowCursor(TRUE)` twice on a new device returns FALSE both times; NC-T2, the refusals of NC-2
  one by one (NULL, `X8R8G8B8`, 48 x 32, 32 x 48, a surface larger than the mode in each direction) and the
  acceptances (32 x 32, 16 x 64, a side equal to the mode's when it is a power of two, hot spots (0, 0) and (31,
  31)), and (amended 12 Nov 2026, run 10) the hot spots (32, 32) and (1000, 1000) and a 32 x 32 `A8R8G8B8` render
  target are refused; NC-T3, after a 32 x 32 image, `ShowCursor(TRUE)` returns FALSE and `GetCursor` is not NULL,
  `ShowCursor(FALSE)` returns TRUE and `GetCursor` is NULL, `ShowCursor(FALSE)` again returns FALSE; NC-T4, a failed
  call while visible leaves `GetCursor` unchanged; NC-T5 (amended 12 Nov 2026, run 10): with an image set and shown,
  after `Reset` `ShowCursor(TRUE)` returns FALSE twice and `GetCursor` is NULL between the two calls.

### N.9 The back buffer after Present

- NM-1. After `Present` on a `D3DSWAPEFFECT_DISCARD` swap chain "an application ... cannot make any assumptions about
  the contents of a discarded back buffer and should therefore update an entire back buffer before invoking a
  Present operation that would display it" (MS "D3DSWAPEFFECT"). Our choice within that: the back buffer keeps the
  presented image, so an application that draws over part of it sees the rest unchanged. The one exception is a
  multisampled `DISCARD` back buffer with `VMMATE_D3D9_MSAA=2`: its contents after `Present` are undefined (the
  executor does not keep the samples). `VMMATE_D3D9_MSAA=1` and every other swap effect keep the image (`FLIP` and
  `COPY`: "the runtime will guarantee that an IDirect3DDevice9::Present operation will not affect the content of any
  of the back buffers", same page). [MS; OWN for the choice and the switch]
- NM-2. `Reset` to a multisampled back buffer follows MS-9 to MS-11 of section E (with `VMMATE_D3D9_MSAA` on): a
  supported type with a quality below its levels and `D3DSWAPEFFECT_DISCARD` succeeds, and the same parameters with
  `D3DPRESENTFLAG_LOCKABLE_BACKBUFFER` are refused (MS-11, retained there; Microsoft: "Multisampled back buffers and
  depth surfaces are never lockable", MS "IDirect3D9::CreateDevice"). After the successful `Reset` the chain
  presents and `GetFrontBufferData` returns the presented image. [refers to section E; OWN for the last sentence]
- NM-T. Tests: NM-T1, default switch, non-multisampled `DISCARD` chain: clear to a colour, `Present`, read the back
  buffer: the colour; NM-T2, with `VMMATE_D3D9_MSAA=2` and a multisampled back buffer, a full clear after `Present`
  gives the clear colour everywhere (no assertion on the contents before the clear); NM-T3, NM-2's two `Reset`
  calls and a `Present` between them.

### N.10 Open rules

In section F's columns; the lead folds this table into F at the merge. (12 Nov 2026, Windows run 10: the middle
column is the answer that was retained before the run, and the last column says what the record settled, by step,
and what is still open; the rules give the lines. NR-1c and NL-5a were added from the record and stand at the end.)

| Rule | What is retained until settled | Windows probe |
|---|---|---|
| NX-1 (entries with `Enable9On12` FALSE), NX-1b (NULL out pointer) | as `Direct3DCreate9Ex`; `D3DERR_INVALIDCALL` | NX-1 settled: WIN run 10, step A2. NX-1b: Windows does not survive the call (step A2); our answer stays as our own choice |
| NX-3, NX-4 (the two undocumented exports) | exported (by name; as ordinal 16 without a name), one 32-bit argument, return 0 | settled: WIN run 10, step A1, for the exports and the argument bytes; open: the return values (the records disagree and none is a defined value; run 13: x64 repeats its values, arm64 does not; run 17: each record repeats its own values in two processes, the shim returns 0 on three records, and the records still disagree); retained: 0, our own choice (OWN) |
| NQ-1, NQ-2 (Ex interface ids on base objects; a `CreateDevice` device of a 9Ex object) | `E_NOINTERFACE` and NULL; the 9Ex object's device is a 9Ex device | settled: WIN run 10, step A4; open: NQ-1 on the object's other interface pointers |
| NP-1 to NP-3 (HRESULTs; `OVERLAY`; the count left in the structure) | `D3DERR_INVALIDCALL`; `OVERLAY` refused on 9Ex (our decision of 12 Nov: the record replaces the retained "accepted"); unchanged | settled: WIN run 10, step A5; open: `OVERLAY` on an adapter with overlay hardware, a GPU record |
| NP-4 (`TWO` to `FOUR` windowed; the HRESULT) | accepted; `D3DERR_INVALIDCALL` | settled: WIN run 10, step A6: refused windowed, as Microsoft says; `D3DERR_INVALIDCALL` |
| NP-5 (order; a refused call changes nothing) | as written | settled: WIN run 10, step A5: a refused Direct3D 9 `Reset` leaves the device not reset (NR-1c) and a zero count unfilled; open: the order among the checks; zero sizes and `D3DFMT_UNKNOWN` after a refusal (retained: NP-5a's answer) |
| NP-6, NS-1, NS-3 (what `CreateAdditionalSwapChain` checks; fullscreen request; write-back on failure) | only the count above 30 and multisampling; refused; written back | NP-6 and NS-1 settled: WIN run 10, step A7 (NP-6: the checks of NP-1 to NP-4 apply; open: swap effects 4 and 5). NS-3: run 10: not answered, no failing case has a zero member; with a NULL pointer Windows does not survive the call, and our answer stays as our own choice |
| NS-2, NS-4 (additional chain on a fullscreen or a lost device) | refused; answered as when operational | NS-2 settled: WIN run 10, step C3. NS-4 settled for a fullscreen device that is not reset, step C5; open: a lost device, and a windowed device that is not reset |
| NL-2, NL-3 (trigger, mode, minimizing, placing, order) | as written | NL-2 settled for Direct3D 9: WIN run 10, steps C4 and C6; for 9Ex on a device that has had no `ResetEx` since it went fullscreen: WIN run 17, steps C4, C13 and C15, with the fullscreen mode coming back for a separate device window; open: 9Ex after a `ResetEx` (the records split), except a new device that a `ResetEx` took windowed and back to fullscreen, which does all four (WIN run 24, step C17, x64). NL-3 settled: WIN run 17, the noreset cases of steps C4 and C6 (x64, the focus window in the foreground): (1) to (4), the 9Ex mode and the order (6); (5), a minimized focus window swallows the TRUE (x64, Direct3D 9); open: z-order, a device in another state, when (2) and (3) happen against the messages, a separate focus window the application minimized, what brings back a device whose minimized focus window is restored; run 20: step C6's x64 split came from the probe not waiting (NL-2), a TRUE without the foreground is handled as FALSE (NL-3 (7)), (5) holds for 9Ex, and the runners disagree on z-order (`topmost`); run 24, step C17 (x64 only): a plain `Reset` on a 9Ex device takes `ResetEx`'s path; open: the same on arm64, the format and refresh rate of its mode, and NL-3's TRUE and NR-1a's message after a plain `Reset` (retained: `ResetEx`'s path) |
| NL-3a (a lost device whose focus window is destroyed; added 12 Nov) | the first `Reset` fails and leaves it not reset, the next succeeds (NR-2, NR-1c) | settled: WIN run 17, step C13 case (b), all four, as retained; the device window stays minimized through the later calls (NL-3a (a)) |
| NL-4 (`Present` on 9Ex and on additional chains) | `S_PRESENT_OCCLUDED`; the same check | settled: WIN run 10, step C4, for `Present` on 9Ex; a Direct3D 9 device that a failed `Reset` left not reset returns `D3DERR_INVALIDCALL`, and one that NL-3 made not reset `D3DERR_DEVICELOST` (run 17, step C4, x64); open: additional chains |
| NL-5 (`CheckDeviceState`, every case; (c) with NULL contradicts Microsoft) | the current build's answers (a) to (c) | settled: WIN run 10, steps A8, C1 and C4: (b) and (c) confirmed, (a) is `S_PRESENT_OCCLUDED` for a minimized window and for no window; run 17, steps C1, C4, C13 and C15: (b) follows NL-2 and the next `Reset` that succeeds, not the device state (NL-5 (b) amended), (c) confirmed; run 20, step C13: (c) is `S_OK` once the focus window is destroyed and a `ResetEx` takes the device fullscreen again (NL-5 (c) amended); open: (a) with a minimized window that is not the device window |
| NL-6 (a windowed device and activation) | never lost | settled: WIN run 10, step A8 |
| NL-7 (`D3DCREATE_NOWINDOWCHANGES` and focus changes) | state and mode change, window untouched, watch and foreground as without the flag | settled: WIN run 10, steps C1, C4 and C6; open: the foreground step at creation (NF-2) |
| NF-1 (visible window procedure; span of the watch) | as written | settled: WIN run 10, steps C1, C2, C4 and C8; the watch also ends at a failed Direct3D 9 `Reset` (NR-1c); open: a NULL `hFocusWindow`, and a `Reset` that moves the watch; a TRUE without the foreground goes on as FALSE (NL-3 (7): x64, run 20, a TRUE sent while another process's window is the foreground window; arm64, run 17, step C4 `sim-back`; run 20's arm64 TRUE cases are skipped) |
| NF-2 (foreground on going fullscreen; against FS-3a) | the focus window is made the foreground window | settled for a 9Ex `ResetEx` from fullscreen to fullscreen: WIN run 10, step C6 (x64), the foreground comes back; creation and going fullscreen from windowed: WIN run 17, step C14 (x64); open: against FS-3a, section B, WP-23 step 2 |
| NF-3, NF-4 (withheld messages; order) | as written | settled: WIN run 10, steps C1, C2 and C4: restyling, placing and minimizing are withheld and later position blocks arrive; NF-4's order is 1, 2, 3, 5, 4, and the style returns before the mode; open: a fullscreen to fullscreen `Reset`, default processing, NF-4 (1) and (3) |
| NF-4a (step (4) when NL-2 acted earlier in the same call; added 12 Nov, LIC-N-10) | 9Ex: done regardless; Direct3D 9: the call fails with `D3DERR_DEVICELOST` before (4) and the display stays in the desktop's mode | 9Ex settled for the return value, the state and the mode: WIN run 10, step C10 (x64), and run 17, step C13 case (a), all four; open: the window after the call (x64 restores it, arm64 leaves it minimized; retained: not minimized; where the device window is the focus window, retained: minimized, as NF-4 (5), no record); Direct3D 9 settled: WIN run 17, step C13 case (a), all four |
| NR-1 (order; a deactivation during `Reset`) | as written | settled: WIN run 10, steps A5, B1, B5 and C4: the order is 2, 5, 1, 3, 4, 6, 7, 8 (NR-1c), step 5 before step 1 being shown for the state and the watch only; Windows does not survive `Reset(NULL)`, and our answer stays as our own choice; step 1 before step 4: WIN run 17, step C4; open: step 1 against steps 3 and 6; step 7 |
| NR-3 (HRESULT; implicit surfaces; state blocks and queries) | `D3DERR_INVALIDCALL`; they block; they do not | settled: WIN run 10, step B1: `D3DERR_INVALIDCALL`; implicit surfaces, state blocks and queries all block |
| NR-4 (released but bound; held by a state block only) | does not block; not specified | settled: WIN run 10, step B2, for released but bound; held by a state block only: still not specified (`B2 sbheld` fails twice, the second time unexplained) |
| NR-5 (state after a failed `Reset`; contradicts Microsoft) | not reset (`D3DERR_DEVICENOTRESET`) | settled: WIN run 10, steps B1 and C4: not reset, `Present` returns `D3DERR_INVALIDCALL`, and a lost device becomes not reset |
| NR-6 (targets, viewport, swap chain identity after `Reset`) | as written | settled: WIN run 10, step B3; open: the depth stencil with `EnableAutoDepthStencil` TRUE |
| NR-7 (what a 9Ex `Reset` changes) | targets, viewport rectangle and scissor only | settled: WIN run 10, steps B4 and B5 |
| NR-8 (9Ex `Reset` while occluded) | ends operational | settled on x64: WIN run 10, steps C4 and C10, and for a plain `Reset` WIN run 24, step C17; open: arm64, which answers 0x08760877 (NL-5a), until an arm64 run holds the foreground |
| NC-1 (`ShowCursor` without an image) | FALSE, nothing shown, still hidden | settled: WIN run 10, step D1 |
| NC-2 (a side equal to the mode's, contradicts Microsoft; hot spot outside) | accepted; clamped | settled: WIN run 10, step D2: an equal width is accepted, a hot spot outside is refused, a render target is refused; open: a hot spot with one coordinate outside; an equal height (768 is no power of two); the order of the checks |
| NC-3 (effect on the thread's cursor) | as written | settled: WIN run 10, step D3 |
| NC-4 (the cursor across `Reset`; contradicts Microsoft) | survives | settled: WIN run 10, step D4: neither the image nor the visibility survives, as Microsoft says |
| NR-1a (a deactivation during `Reset`; added 12 Nov) | from windowed the FALSE is swallowed; from fullscreen an operational Direct3D 9 device's call fails with `D3DERR_DEVICELOST` after NL-2 acted; 9Ex ends operational | settled: WIN runs 10, 13 and 17, steps C10 and C13 (a), for a call from windowed, for 9Ex and for the Direct3D 9 calls to windowed and to another fullscreen size; the not-reset device's call fails through the message (run 17, by inference); open: a message later in the call (run 20, step C10 (d): x64 and arm64 record it in different windows, with different answers) |
| NR-1b (a deactivation during a `Reset` that ends windowed; added 12 Nov, rewritten from run 13) | Direct3D 9: the call fails with `D3DERR_DEVICELOST`, the device is not reset, a second `Reset` succeeds; 9Ex: `D3D_OK`, operational | settled: WIN run 13, step C10 case (c), all four, repeated in run 17; open: whether NL-2 acts for 9Ex (the x64 x86_64 record differs from the other three, as in step C6 of runs 13 and 17, which run 20 resolves, NL-2); retained: it does not, the watch having ended (LIC-N-11); run 20, case (e): after the watch has ended the call succeeds and changes nothing, all four; open: whether the application's procedure receives that message (the runners differ) |
| NR-7a (the display mode argument; added 12 Nov, rewritten from run 13) | `ResetEx` and `CreateDeviceEx` both refuse a missing mode, a mode with windowed parameters and another size | settled: WIN run 13, step C12, all four; open: the order against NS-3 and a mode whose format or rate differs |
| NR-5a (render target 0 after a refused `Reset`; added 12 Nov) | none until a `Reset` succeeds | settled: WIN run 10, step B2: `GetRenderTarget(0)` and `GetDepthStencilSurface` return `D3DERR_INVALIDCALL` |
| NL-2a (which minimizing; added 12 Nov) | as `SW_MINIMIZE`, asked again for a minimized window | settled: WIN run 10, step C4: minimized and still the active window; open: whether a minimized window is asked again (run 20, step C4 `sim-away-again`: nothing reaches it and nothing changes, all four) |
| NL-2b (which mode; added 12 Nov) | the registry mode, not an earlier temporary one | settled: WIN run 10, step C11 |
| NL-2c (the window steps for a device window of another thread; added 12 Nov) | the waiting requests, complete before the message goes on | run 10: not probed; WIN run 20, step C16: (a)'s result recorded for the minimizing (all four) and the placing (x64); open: which request, (b), (c), the late steps |
| NF-3a (`WM_ACTIVATEAPP` during a change, also with `D3DCREATE_NOWINDOWCHANGES`; added 12 Nov) | withheld and not acted on | settled for a separate focus window: WIN run 10, step C10 (NR-1a); open: the watched device window, where no second message arose in steps C4 and C6 |
| NF-3b (the restore on going windowed and on release; added 12 Nov) | the application's procedure receives its messages; withheld only while the window is still watched | settled: WIN run 10, step C2; open: the release and cases (1) to (3) |
| NF-5a (watching again under an application's procedure; added 12 Nov) | the procedure in the chain watches again, `GWLP_WNDPROC` unchanged | settled: WIN run 10, steps C8 and C9 |
| NP-5a (a refused `CreateDevice`; added 12 Nov) | the caller's structure is unchanged | settled: WIN run 10, step A5: sizes and count stay, the format is written as 22 |
| NR-1c (a Direct3D 9 `Reset` gives up the old state before it validates; added 12 Nov from run 10) | the retained build validated first and changed nothing when it refused | settled: WIN run 10, steps A5, A6, B1, B5 and C4; the watch, the mode and the window after a refused parameter on an operational fullscreen device, and the recording after a lost device's `Reset`: WIN run 17, steps C2 and B5; open: a held resource on a fullscreen device, `GetTexture(0)` after a lost device's failure |
| NL-5a (`S_PRESENT_MODE_CHANGED` after a `ResetEx` to windowed; added 12 Nov from run 10) | the retained build answers `S_OK` | settled: WIN run 10, step C2, and after a plain `Reset` WIN run 24, step C17 (x64); open: what ends the answer; in steps C2 to C6 arm64 keeps it across a `ResetEx` to fullscreen and x64 does not |

### N.11 What the clean lane must delete and write

Tier 1, rewritten from this section on the redacted branch (the redaction leaves stubs that
panic with `rewrite: d3d9-tables-n.md section N`):

- `com.rs`, the four exports after `Direct3DCreate9Ex`: write them from NX-1 to NX-4. The exported names of NX-1 to
  NX-3 are fixed by the export table; the function behind ordinal 16 gets a name of the lane's own (the `.def`
  entry is by ordinal). Added 12 Nov 2026: that `.def` line and the function's signature line are in
  `scripts/build-d3d.sh`, outside the crate, and follow the lane's name; and when the lane lifts the
  `D3D9_SECTION_N` guards in `tests/engine/d3dords.c`, the label of the ordinal 16 check names the ordinal only (the
  name printed there until now is the one the other project's export file gives it).
- `com.rs`, `check_device_state`: write it from NL-5, one named place per case (a) to (c), so that a record can
  change one case. (12 Nov 2026, Windows run 10: case (a) now depends on the argument, and NL-5a's answer after a
  mode change gets a named place of its own.)
- `com.rs`, `reset_with`: write it from NR-1 to NR-5 and NR-7 to NR-9, with the state a failed `Reset` ends in
  (NR-5) in one named place. (12 Nov 2026, Windows run 10: the order is the one NR-1's amendment note gives. The
  give-up of NR-1c comes before every check, and every failure ends in the one named state, not reset, with
  `Present`'s answer of NR-5, the two Get answers of NR-5a and the end of the watch; a NULL pointer is refused
  before anything is given up.)
- `fullscreen9.rs`: the module doc's focus paragraph, the three device states and their doc, the activation handler,
  the table of watched windows, the withheld-message set, the watching window procedure, the begin and end of the
  watch, and the focus part of going fullscreen (the order of NF-4): write them from NL-1 to NL-4, NL-7, NL-8 and
  NF-1 to NF-6. The parts of the file written from section B (the style module and the window steps) stay. The entry
  points `com.rs` uses stay by name; their behaviour is: the current state (NL-1); set the state without condition
  (NR-8); set the state a `Reset` ends in unless the device became lost meanwhile (NR-1a, NR-1b); the fullscreen
  device window, if any; apply new presentation parameters (NF-4); leave fullscreen. (12 Nov 2026, Windows run 10.
  Four things change here: the order of going fullscreen is NF-4's amended one, 1, 2, 3, 5, 4; the minimizing leaves
  the window active, NL-2a; a `WM_ACTIVATEAPP` FALSE that arrives while a `Reset` from windowed restyles the device
  window is dropped, NR-1a (1); and the entry point that sets the state a `Reset` ends in sets not reset and ends
  the watch for every Direct3D 9 failure, NR-1c, so its "unless the device became lost meanwhile" holds for a call
  that succeeds only.) (12 Nov 2026, after review: NL-3a and NF-4a, added the same day, belong to this item as
  well.)
- `mod.rs`, `msaa_discard`: the doc is rewritten from NM-1; the switch's meaning does not change.

Tier 2, code stays; the comments lose their citations of the other project's tests and name the rule instead:
`com.rs` (the default-pool counter: NR-3; the cursor type and its two methods: NC-1 to NC-4; the swap chain's
re-creation: NR-6, NR-7; `create_additional_swap_chain`: NS-1, NS-2; the Ex refusal: NQ-1), `fullscreen9.rs`
(`set_state`: NR-8), `msaa_tests.rs` (NM-2), `resource.rs` (`check_swap_chain`: NP-1 to NP-3;
`check_present_interval`: NP-4; the test: NP-T1). Where a record later changes a retained answer, the lane changes
the code and the test together and reports the board's `d3d9:device` and `d3d9:d3d9ex` results before and after, by
test name. (12 Nov 2026, Windows run 10: for four of these the record changes the code and its test, not only the
comments: `create_additional_swap_chain` applies NP-1 to NP-4, NP-6; `check_present_interval` takes `Windowed`,
NP-4; the default-pool counter also counts state blocks and queries, NR-3; and the cursor refuses a hot spot outside
the image and a render target, NC-2, and loses its image and visibility at `Reset`, NC-4.)
