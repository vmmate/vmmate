# vmmate-dnsapi glue

No Wine C change: the Rust library serves dnsapi.dll's unix-call interface as Wine 11.18 defines it
(dlls/dnsapi/dnsapi.h), so dnsapi.dll is unchanged. Patch number: none needed.

## Install rule (engine build, Mac)

For each unix directory of the engine (`lib/wine/aarch64-unix`; an x86_64 Rosetta engine would use
`x86_64-unix`, frozen and not targeted):

1. Build: `cargo rustc --release -p vmmate-dnsapi --target aarch64-apple-darwin --crate-type cdylib`
   (output `target/aarch64-apple-darwin/release/libvmmate_dnsapi.dylib`).
2. Rename Wine's own `dnsapi.so` to `dnsapi_wine.so` in the same directory (only if
   `dnsapi_wine.so` does not exist yet, so a reinstall never overwrites Wine's copy with ours).
3. Copy the cdylib there as `dnsapi.so` (dlopen ignores the extension). Keep a backup of the old
   `dnsapi.so` per the merge loop (install engine changes into the reference engine with a backup).
4. Check: `nm -gU dnsapi.so | grep __wine_unix_call` lists both tables; `nm -u dnsapi.so` lists no
   `res_`/`_res` symbol (the library never loads libresolv).

The same rule works on Linux Wine (`lib/wine/x86_64-unix` or `lib64/wine/x86_64-unix`) with
`--target x86_64-unknown-linux-gnu`; scripts in this lane's report ran Wine's dnsapi tests that way.

## Switches

- `VMMATE_DNSAPI`: default on (unset or any value but `0`): all four calls are served in Rust.
  `VMMATE_DNSAPI=0` is the kill switch: every call goes to dnsapi_wine.so unchanged. Engines built
  before it went on by default (ref1) read only `=1` as on.
- `VMMATE_DNSAPI_STATS=1`: one counter line on stderr at process exit.
- Controller pass-through: both are in `crates/vmmate/src/policy.rs` `passes_through` (exact names).
- `VMMATE_DNSAPI_WINE_SO`, `VMMATE_DNSAPI_RESOLV_CONF`: test overrides, read only in a build with the `test-overrides` cargo feature, never forwarded
  (scripts/switch-allow.txt).

## Interaction with the C lock patch

The lock patch (engine/patches-lane/0001-dnsapi-serialize-global-res.patch) changes dnsapi.dll too:
`struct query_params` gains a trailing `servers` pointer and DnsQuery_UTF8 stops calling
`set_serverlist`. Under that dnsapi.dll this library still works (it reads the struct's prefix and
the wow64 block's first five fields), but pExtra's servers are ignored when `VMMATE_DNSAPI=1`. So:

- if the lock trains as the stopgap, train only its libresolv.c hunks (the lock itself), or accept that
  pExtra is ignored on the Rust path until the lock is dropped;
- once `VMMATE_DNSAPI=1` is the default and the Obsidian A/B is clean, drop the lock patch.

The A/B arms (`VMMATE_DNSAPI=1`, off) can share one engine: `dnsapi_wine.so` (Wine's C side) is
loaded only when the switch is off.

## Unix-call count check

ntdll.so indexes `__wine_unix_call_funcs` without a bounds check. `glue/check-unix-funcs.py <dnsapi.h>`
fails unless the engine source's `enum unix_funcs` is, in order, a prefix of `unix.rs` `FUNC_NAMES`
(11.18's four calls, then 11.20's `unix_get_hostinfo`, which is always forwarded to dnsapi_wine.so).
It runs in engine/build-arm64.sh's configure step and in linux-pregate's dnsapi stage (against the
pinned CrossOver tree). A new upstream call needs a slot in both tables before the rebase builds.

## Engine probe: dnsrace (SEH1)

`glue/dnsrace.c` calls DnsQuery_A from 8 threads at once; `python3 -I glue/dnsrace-ab.py <exe dir> [rounds]` runs its
ARM64 and x64 builds in one fresh environment under two arms (off, `VMMATE_DNSAPI=1`), with
`vmmate call` in-process so each arm's switch reaches the run. Take `scripts/with-lock.sh apps`
first, and start it under `scripts/nocrash.sh`. On ref1 (2026-11-11,
dnsapi.so = this crate, dnsapi_wine.so = Wine's C side without the lock), 3 rounds: off 6/6 exit
0x80000101 with "invalid frame" and "Exception frame is not in stack limits"; `VMMATE_DNSAPI=1` 0/6,
exit 0.
