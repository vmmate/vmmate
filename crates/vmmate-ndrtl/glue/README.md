# vmmate-ndrtl and vmmate-marta glue

Two Rust modules reached from Wine DLLs by GetProcAddress (the d2dgeom pattern, engine patch 0224), for Chrome's
enterprise MSI and any installer whose COM server needs the same (docs/designs/com-install-compat.md):

| module | Wine DLL and lane patch | switch (glue: `1` in the process; controller: on unless `=0`) | C ABI |
|---|---|---|---|
| `vmmate_ndrtl.dll` (crates/vmmate-ndrtl) | rpcrt4, `engine/patches/0266-rpcrt4-typelib-strings-through-vmmate-ndrtl.patch` | `VMMATE_NDRTL` | version 2: `vmmate_ndrtl_{version,tfs,deref,param}` (asked only for a parameter itself) |
| `vmmate_marta.dll` (crates/vmmate-marta) | advapi32, `engine/patches/0265-advapi32-key-security-reopen-through-vmmate-marta.patch` | `VMMATE_MARTA` | version 1: `vmmate_marta_{version,set_key_security}` |

The glue reads its switch once per process (`1` exactly turns it on), loads the module with
`LOAD_LIBRARY_SEARCH_SYSTEM32` and checks `*_version()` against the version above; otherwise every call takes Wine's path, so unsetting
the switch or removing the DLL is the kill switch. Both switches pass the controller under either prefix with a
digits-only value (crates/vmmate/src/policy.rs `PASS_THROUGH_DIGITS`). Now
(docs/designs/ch3-browsers-default.md) the controller turns both on by default: it installs the modules into every new or
reset environment and sets `VMMATE_<switch>=1` in every engine process (policy.rs child_env); `VMMATE_<switch>=0` in
the controller's environment is the kill switch (no module installed, `=0` in every process). The glue itself is
unchanged: a process started outside the controller still needs `=1`.

## Build and install (per face)

`scripts/build-module.py vmmate_ndrtl --beside-helpers` (and `vmmate_marta`) builds each crate on
every face with `vmmate_modrt::exports!` (no Wine fallback: `[package.metadata.vmmate-module] fallback = false`) and
puts the set beside the helpers (scripts/package.sh `WIN_A64`, `WIN_X86`, `GLUE_MODULES`). The controller installs it
(crates/vmmate/src/comcompat.rs) into a win64 environment of a native arm64 engine created or reset with the module's
switch on (the default), and takes our files out again with it `0`: system32 gets the ARM64X front `vmmate_ndrtl.dll`, forwarding its
aarch64 view to `vmmate_ndrtl_arm64.dll` and its ARM64EC view to `vmmate_ndrtl_ec.dll`; syswow64 gets the i386 front
`vmmate_ndrtl.dll` and `vmmate_ndrtl_x86.dll`. The glue's names and ABI versions are unchanged. Per process:

| process | target | directory |
|---|---|---|
| arm64 (native) | aarch64-pc-windows-gnullvm (llvm-mingw, Mac) | system32 |
| x64 (ARM64EC rpcrt4/advapi32) | arm64ec-pc-windows-msvc (scripts/arm64ec-link.sh, Mac) or x86_64-pc-windows-gnu (emulated) | system32 |
| i386 (WoW64) | i686-pc-windows-gnu | syswow64 |

All four faces link on
Linux with the repo's pinned llvm-mingw 20261006 (its ubuntu-22.04-x86_64 build): aarch64-gnullvm (ARM64) and
arm64ec through scripts/arm64ec-link.sh (ARM64EC, CHPE metadata), exports as in the table above; only the x86_64 and
i686 faces have run (stock Wine 9).

## Linux check (stock Wine 9, no engine)

Wine 9.0's combase with 0192, rpcrt4 and advapi32 with these two patches, built from the 9.0 source for x86_64 and
i386 and loaded as native overrides (`native,builtin`, builtin marker cleared), plus the two Rust DLLs in system32 and
syswow64 (Google Updater is a 32-bit process). Two harness-only adaptations to 9.0: the glue sits after `WRITE_INT`
(9.0 has no `ROUND_SIZE`), and 9.0's i386 `get_stack_size` gives a string a pointer slot as CrossOver 26.3's already
does. `msiexec /i googlechromestandaloneenterprise64.msi /qn` (sha256 55edacd3...) returns 0 and `chrome.exe
--version` prints `Google Chrome 157.0.8103.39` with both switches on; with them off it returns 91 as before.
vmmate-ndrtl's on/off format-string test fails against the first glue (cf79e4d0) and passes against this one with the
glue active. The patches as written apply to the CrossOver 26.3 tree (-F0).
