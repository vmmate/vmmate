# The Windows engine

The engine is Wine 11.0 with our patches. This folder holds the patches and the build scripts, not Wine's source: the build downloads the exact source archive named in [NOTICE](../NOTICE) and checks its SHA-256.

To build it, follow [BUILDING.md](../BUILDING.md). The engine is licensed under the LGPL, version 2.1 or later; see [LICENSING.md](../LICENSING.md) and [NOTICE](../NOTICE).

## What is where

| Path | What it holds |
|---|---|
| `build-public.sh` | The whole build, step by step. Start here |
| `fetch-source.sh`, `fetch-moltenvk.sh`, `install-deps.sh`, `install-llvm-mingw.sh` | Downloads, each checked against a fixed SHA-256 |
| `build-arm64.sh` | The configure, make and install steps for the ARM engine |
| `patches/` | The main patch series |
| `patches-arm64/` | Patches for running Wine natively on Apple Silicon |
| `patches-arm64ec/` | Patches for system DLLs that Intel programs can call |
| `patch-series.sh` | The one definition of which patches apply, and in what order |
| `arm64/` | Settings and signing for the engine's loader, and the ARM build helpers |
| `winemagic/` | The part that puts windows and graphics on the Mac's screen |
| `media/` | The FFmpeg build and the code that connects it to Wine |
| `user-copy/` | How to put your own engine build into the released app |

Much of what the engine runs is Rust code from `crates/`, which the build compiles and installs next to Wine's own files. [docs/ARCHITECTURE.md](../docs/ARCHITECTURE.md) explains how the parts fit together.

## Patch rules

- Patches are named `NNNN-name.patch` and apply in order: `patches`, then `patches-arm64`, then `patches-arm64ec`.
- Numbers in `patches` have no gaps, except those listed in `patches/RESERVED`. Number 0001 is already in the source archive. In the other two folders a dropped patch leaves its number unused.
- A wrong name, a number used twice or an unexplained gap stops the build.
- A new patch says at the top what it changes and why, and names the source and authors if it comes from somewhere else. Some older patches don't have this yet.
- We keep patches small. New behaviour goes into a Rust crate, and the patch only connects Wine to it.

## 32-bit DLLs and unwinding

Rust's standard library for 32-bit Windows expects an unwinding function that Homebrew's 32-bit mingw-w64 doesn't have. Our 32-bit DLLs stop on a panic and never unwind, so they define an unused stand-in for it. Test programs do unwind, so they get no stand-in: on a Mac the 32-bit test programs of these crates don't link, and on Ubuntu they do, because its compiler includes the function.
