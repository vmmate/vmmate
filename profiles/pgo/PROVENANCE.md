# PGO profile: provenance

`vmmate.profdata` is the profile that default engine builds of the x86 emulator (vmmate-xtajit, which contains vmmate-x86) and of the D3D provider (vmmate-d3d-ndll) use (scripts/pgo.sh; `VMMATE_PGO=0` turns it off). `scripts/pgo.sh verify` checks this file's sha256 and LLVM version against the lines below.

- sha256: f01f0582c447904d763fa5b733be1197e812f6d0deccb4f535637893a4d82ac1
- LLVM: 23.1.1
- rustc: 1.99.0 (b940084d7 2026-09-28)
- Merged: 2026-11-30 03:31 by queue line PGO-MERGE7 b3e64cb2d7 (pgo-merge5.sh: `scripts/pgo.sh merge 74:<d3d_ndll valley> 4:<xtajit valley> 488:<xtajit x64>`), 5806 functions
- Trained on: engine wine-arm64x-wow-lane-pgogen10-ff7cbe22 (`scripts/pgo.sh engine`, whose crates equal main 4b0bc9fd69, with `-C metadata` pinned by scripts/pgo-rustc.sh, on an APFS clone of the r89a engine keep90-7b1ec331), controller snapshot main-7b1ec3310-dev, M2 MacBook Air, 2026-11-30 01:19-01:28 (queue line PGO-TRAIN10C 7e968f1640, pgo-train10.sh)
- Match (d4a196060c): xtajit 100.0%, vmmate_x86 100.0%, d3d_ndll 100.0% of the profile's counts
- The match line gives the share of counts whose function (name and CFG hash) still exists in the code at that commit (scripts/pgo.sh match). check.sh prints it per image, with the commits to that image's crates since. Under 80% for xtajit or vmmate_x86 means retrain.
- Raw profiles (sha256): d3d_ndll Valley 51bd2c80e7737f152c5ea1d6af601e67c98fb4f34f5be7d9b99d90313298ebbe, xtajit Valley c82a60d53de36d25bcf86da55ba4a039be3f2e24b54838e9cc3f9bd54ef05732, xtajit x64 6492b63db2c81b635e6701fc7d4fec61d1129ca9b38888fdbd4af1e73779b2bd (kept in ~/.vmmate/pgo/used/train8-ff7cbe22/)

## Workloads and weights

| workload | how it ran | image | raw total count | weight | weighted total |
|---|---|---|---|---|---|
| Unigine Valley, 900p (one 240 s take) | games-v2 vmmate, x64 D3D11 | xtajit | 7.89e10 | 4 | 3.16e11 |
| x264-t1 + Octane (one round each) | xperf panel, x64 CPU | xtajit | 6.47e8 | 488 | 3.16e11 |
| Unigine Valley (same take) | | d3d_ndll | 8.5e9 | 74 | 6.29e11 |

Derivation (pgo-merge5.sh, table in its run dir's WEIGHTS): an image's k workloads each get 1/k of a common target, and every image gets the same total, so weight = round(4G / (kT)), where T is the raw file's total count (llvm-profdata --detailed-summary) and G is the largest k*T. Valley and x64 then each add 3.16e11 to xtajit, and both images total about 6.3e11. The profile has one summary for the whole file, so LLVM's hot threshold comes from both images. Unweighted, Valley's counts would push the x264 and Octane paths below that threshold. Weights are integers (llvm-profdata --weighted-input). The x64 workloads do not use the D3D provider, so d3d_ndll has Valley only.

## Why d3d_ndll matched 2.1% on main, and the pin

A profile name is the function's symbol (and, for a local function, its CGU name as a prefix), and both carry the crate's StableCrateId, which rustc derives from cargo's `-C metadata`. Cargo hashes into that value the package id, features, profile, target and every dependency's `-C metadata`, not the source. Between 3db73d54d and 4b0bc9fd69 vmmate-d3d-ndll gained the dependencies vmmate-d3d12 and vmmate-d3d9, and vmmate-gpucmd gained libc. That renamed every function of both crates (CGU prefix vmmate_d3d_ndll.adc0ba8879d7d91d became .a95fa228875136f9, vmmate_gpucmd.24fae4c30c7f94db became .8b3432d9e5dc9b74), so 97.9% of d3d_ndll's counts had no function left to land on. vmmate_dxbc, whose dependencies did not change, kept its prefix (a9f32b0a23f467f3), and so did every xtajit crate: xtajit's 64.4% and vmmate_x86's 57.9% are real code changes. The PGO flags are not part of the hash: gen, use and off builds of d3d_ndll all pass `-C metadata=e537571c1ca620b7`.

Fix: gen and use builds run rustc through `scripts/pgo-rustc.sh`, which replaces cargo's `-C metadata` of each crate built from crates/<name>/ with `vmmate-pgo-<crate>-<hash of target, crate types and sorted features>` (registry crates keep cargo's value). A function's profile name now changes only when its crate is renamed, changes its crate types or features, or rustc changes, and LLVM's CFG hash still drops the counts of each function whose code changed. Checked on a two-crate workspace: adding a dependency renamed `a::foo` from `_RNvCsbonXcYpVZCj_1a3foo` to `_RNvCsUtbvM8n3i6_1a3foo` unpinned and left it unchanged pinned. Two units of one crate in a cargo run (a build-dependency and a normal dependency with different features, host = target) get different keys; the wrapper logs every pin to <target>/<triple>/release/pgo-pins.log with cargo's pid and start time and fails the build when one key shows up with two of cargo's own `-C metadata` values in one run (checked with a forced duplicate). The 3db73d54d profile was taken before the pin and matched no pinned build. The current profile was trained on a pinned gen engine.

Not trained: i386 titles, D3D9/D3D12 titles, launch paths, other x64 apps. Functions changed since ff7cbe2200 lose their counts and build as without PGO (no-pgo-warn-mismatch), so the profile goes stale gradually; retrain when rustc's LLVM changes (default builds then fall back to no PGO with a warning, and package.sh refuses the engine) or when the emulator's hot paths are rewritten.

## In git

`vmmate.profdata` is the one binary over 1 MB allowed in the repo. It is replaced in place, and only on a retrain, which happens when `scripts/pgo.sh match` drops below 80% for xtajit or vmmate_x86, or when rustc's LLVM changes. Its sha256 is recorded above. It stays uncompressed in the tree because git already stores it zlib-compressed: 1991928 bytes, about 335 KB compressed, so each retrain adds about that much to history. A .gz in the tree would save nothing in history and would need an unpack step in every build.

## Licence split

The profile holds counts for instrumented Rust only: rustc instrumented the two cdylibs; Wine's C objects were never built with instrumentation. Function names by crate: vmmate_x86, vmmate_x86_funcdisc, vmmate_xtajit, vmmate_d3d_ndll, vmmate_gpucmd, vmmate_dxbc, vmmate_pe, vmmate_brand, vmmate_nls, vmmate_hostcaps, vmmate_bstats and vmmate_dsmix (both LGPL-2.1-or-later, ours), the vmm_ndll_* exports, and generic code from std, core, alloc and hashbrown instantiated in those crates. No Wine function and no other LGPL crate (vmmate-ndll-wine is a separate dylib built without PGO).

## Retrain

1. `scripts/with-lock.sh heavy-build scripts/pgo.sh engine <lane clone of the engine> <name>` (instrumented; bakes VMMATE_PGO_RAW, default /Users/Shared/vmmate-pgo/raw).
2. Run the workloads above on it with `VMMATE_X86_HELPER_PROFILE=<raw dir>` in the controller's environment (the environment's sandbox grants that folder only through it).
3. `scripts/pgo.sh merge <weight>:<raw> ...` with weights from the raw totals (`llvm-profdata show --detailed-summary`), `scripts/pgo.sh ship <merged>`, then update this file.

On 23 December 2026 the product was renamed. The profile was not trained again: the rename tool re-encoded the crate and function names in it. Every record and count is the same, and the reverse conversion gives the earlier file. The match share and raw profile sums above are from before that.
