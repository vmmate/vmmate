# vmmate-msiref Linux probe

What it shows, on stock Wine 9.0 (Ubuntu 24.04, x86_64, no vmmate engine): Wine's msi deletes a file another
installed product still owns, and the glue plus vmmate-msiref keeps it.

Two pairs of x64 products put one file into system32 under components with **different GUIDs**: install the
first, install the second (it overwrites the file), uninstall the first, then the second.

| pair | components | Wine 9 msi (stock, or glue with `VMMATE_MSIREF` unset) | glue + `VMMATE_MSIREF=1` |
|---|---|---|---|
| a, b | no SharedDllRefCount (the Visual C++ redists' case) | uninstall a: `RefCount=4294967295 Clients=0`, `removing L"FA"`, file **gone** | uninstall a: `vmmate msiref: keeping ... (reason 2)` (another owner), file kept; uninstall b removes it |
| c, d | SharedDllRefCount (attributes 264) | uninstall c: `RefCount=1 Clients=0` (Wine computes the count) and still `removing L"FC"`, file **gone** | uninstall c: `(reason 1)` (SharedDLLs count), file kept; uninstall d removes it |

The first row is the trace of The Alters' first launch reproduced with two synthetic MSIs.

## Run

```sh
crates/vmmate-msiref/winetest/build.sh                       # Wine 9.0 msi.dll + glue, the x86_64 module, the MSIs
crates/vmmate-msiref/winetest/run.sh stock /tmp/msiref-stock # Wine's own msi
crates/vmmate-msiref/winetest/run.sh off /tmp/msiref-off     # the glue, switch unset: as stock
crates/vmmate-msiref/winetest/run.sh on /tmp/msiref-on       # the glue, VMMATE_MSIREF=1
crates/vmmate-msiref/winetest/run.sh on /tmp/msiref-c c d vmm_probe_counted.dll
```

Timed uninstall: `timed.sh off|on <out dir>` installs big.msi (big.py: 19 252 versioned
files, one product) and prints the uninstall's wall time. Measured 2026-11-09 (3 reps, 4 vCPUs, load under 1):
off 13.70 / 12.26 / 13.03 s, on 12.97 / 12.98 / 14.38 s, so no difference is visible beyond the ~1 s spread.

build.sh needs the Wine build deps (mingw-w64, flex, bison), msitools and wixl, and takes about 10 minutes cold
(configure plus the tools msi.dll needs). Work dir: `$MSIREF_PROBE` (default `${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/msiref-probe`).

## Not covered here

- The i386 face end to end (a 32-bit msiexec, as Burn's engine is): building Wine's i386 side needs
  gcc-multilib, which conflicts with the cloud image's aarch64 cross compiler. The i686 module itself passes its
  tests under 32-bit Wine (scripts/wine-tests.py), including the 64-bit registry view from a 32-bit process.
- ARM64X / ARM64EC faces and the CrossOver 26.3 msi (the lane patch applies there, `VMM_LANE_PATCHES=1
  scripts/engine-patch-check.sh`, but has not been built): the Mac verify in docs/designs/msi-refcount.md.
