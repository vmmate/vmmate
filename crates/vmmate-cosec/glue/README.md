# vmmate-cosec glue

`vmmate_cosec.dll` (crates/vmmate-cosec) is reached from combase by GetProcAddress (the d2dgeom/ndrtl/marta pattern) for
`IClientSecurity` on COM proxies (docs/designs/proxy-client-security.md):

| module | Wine DLL and lane patch | switch (glue: `1` in the process; controller: on unless `=0`) | C ABI |
|---|---|---|---|
| `vmmate_cosec.dll` | combase `marshal.c`, `engine/patches/0267-combase-proxy-client-security-through-vmmate-cosec.patch` | `VMMATE_COSEC` | version 1: `vmmate_cosec_{version,query,set,copy,forget}` |
| `vmmate_cosec.dll` (OPT-LAUNCH comreg, docs/designs/opt-launch-com-regevent.md) | combase `rpc.c`, `engine/patches/0276-combase-local-server-registration-event.patch` | `VMMATE_COM_REGEVENT` (read by the crate: on unless `=0`; the glue loads the module whenever it is there, and without it runs patch 0208's poll) | `vmmate_comreg_activate(ctx, clsid, ask, start, out)` (0: not handled), `vmmate_comreg_registered(clsid)` |

The glue reads the switch once per process (`1` exactly), loads the module with `LOAD_LIBRARY_SEARCH_SYSTEM32` and
checks `vmmate_cosec_version() == 1` and all four entry points; otherwise the Wine stubs run, so unsetting the switch
or removing the DLL is the kill switch. The switch passes the controller under either prefix with a digits-only
value (crates/vmmate/src/policy.rs `PASS_THROUGH_DIGITS`). Every process that holds a COM proxy loads combase, so the
switch must reach the client process (for Edge: MicrosoftEdgeUpdate.exe /handoff, a child of msiexec's custom action).
The controller turns it on by default (docs/designs/ch3-browsers-default.md): it installs the module into
every new or reset environment and sets `VMMATE_COSEC=1` in every engine process (policy.rs child_env);
`VMMATE_COSEC=0` in the controller's environment is the kill switch. The glue is unchanged.

## Build and install (per face)

`scripts/build-module.py vmmate_cosec --beside-helpers` (as vmmate_marta and vmmate_ndrtl) builds the crate on
every face with `vmmate_modrt::exports!` (no Wine fallback: `[package.metadata.vmmate-module] fallback = false`) and
puts the set beside the helpers (scripts/package.sh `WIN_A64`, `WIN_X86`, `GLUE_MODULES`). The controller installs it
(crates/vmmate/src/comcompat.rs) into a win64 environment of a native arm64 engine created or reset with
`VMMATE_COSEC` on (the default), and takes our files out again with `VMMATE_COSEC=0`: system32 gets the ARM64X front `vmmate_cosec.dll`,
forwarding its aarch64 view to `vmmate_cosec_arm64.dll` and its ARM64EC view to `vmmate_cosec_ec.dll`; syswow64 gets
the i386 front `vmmate_cosec.dll` and `vmmate_cosec_x86.dll`. The glue's names and ABI version are unchanged. Per
process:

| process | target | directory |
|---|---|---|
| arm64 (native) | aarch64-pc-windows-gnullvm (llvm-mingw) | system32 |
| x64 (ARM64EC combase) | arm64ec-pc-windows-msvc (scripts/arm64ec-link.sh) or x86_64-pc-windows-gnu (emulated) | system32 |
| i386 (WoW64) | i686-pc-windows-gnu | syswow64 |

MicrosoftEdgeUpdate is a 32-bit process, so the syswow64 face is the one Edge's install needs. The i686
`_Unwind_Resume` stub is vmmate-modrt's (only for an SJLJ libgcc_eh), so the i386 DLL links on Linux and the Mac
without flags. All four faces link on Linux with the repo's pinned llvm-mingw 20261006 (its ubuntu-22.04-x86_64
build); only the x86_64 and i686 faces have run (Wine on Linux).

## Linux check (stock WineHQ 11.21, no engine)

WineHQ 11.21's combase rebuilt from its own source with the glue (x86_64 and i386 builtins replaced in a scratch
copy of the WineHQ packages, wow64 mode) and the Rust DLL in system32/syswow64. The crate's proxy test
(`win::tests::a_real_proxy_answers_as_windows_with_the_switch_on`) then checks every Windows answer on both faces.
The patch applies to the CrossOver 26.3 tree with no offset and to WineHQ 11.21 with an offset of 8 lines.
