# Build VMMate from source

You can build three things, from easy to hard:

| What | Needs | Runs Windows programs? |
|---|---|---|
| [The Rust code and its tests](#1-the-rust-code) | Rust and a few packages | No |
| [The Windows engine](#2-the-windows-engine) | The above, Apple's command line tools, Homebrew packages, about 60 GB of free disk | Yes, 64-bit programs |
| [The same engine with 32-bit support](#3-32-bit-programs) | Your own paid Apple developer account | Yes, 32-bit programs too |

You never need our signing key.

## 1. The Rust code

You need an Apple silicon Mac with macOS 27 or later and [rustup](https://rustup.rs). The repository's `rust-toolchain.toml` picks the Rust version.

```sh
git clone https://github.com/vmmate/vmmate && cd vmmate
brew install mingw-w64 python
rustup target add i686-pc-windows-gnu x86_64-pc-windows-gnu aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc
scripts/check-public.sh
```

`check-public.sh` runs the static checks, clippy and the tests. `--static`, `--lint` and `--test` run one part. Two groups are left out unless you ask, and it says so when it runs:

- tests that use the graphics chip. Run them one crate at a time, with `-- --test-threads=1`. Several at once can hang the graphics driver and restart the Mac.
- tests that start the app's own processes.

On Linux, the crates that need Apple's frameworks are skipped (`scripts/macos-only-crates.txt`).

## 2. The Windows engine

The engine is Wine with our changes. Wine's source is not in this repository. The build downloads the pinned Wine source archive ([NOTICE](NOTICE) names it), checks its SHA-256 and applies the patches in `engine/patches*`.

You need Apple's command line tools (`xcode-select --install`, full Xcode isn't needed), [Homebrew](https://brew.sh) with `bison`, `llvm`, `gnupg`, `mingw-w64` and `python`, and a few more Rust targets. This command says what is missing on your Mac and how to get it. It changes nothing:

```sh
engine/build-public.sh --check
```

Then build. It needs no administrator rights. If it stops, the same command continues where it was, and a step runs again only when a file it uses changed. FreeType is built from pinned source, so your Apple compiler may give a file that differs from ours. The build prints a note and goes on. If your disk is small, `--work` puts the build folder on another disk; its path can't contain spaces.

```sh
engine/build-public.sh
```

It downloads, each checked against a fixed SHA-256: the pinned Wine source archive, the llvm-mingw compiler, FreeType, GnuTLS and its libraries from Homebrew, MoltenVK from Gcenx's Wine build, and FFmpeg.

Now build the app's own parts and make a first Windows environment:

```sh
scripts/build-app.sh
target/aarch64-apple-darwin/release/vmmate setup windows
```

`build-app.sh` builds the `vmmate` command, not the menu bar app, whose source is in `crates/vmmate-statusbar`. It also builds what the command needs at run time: the Windows helper programs, Direct3D, our replacements of Windows modules, and the fonts and ICU, which it downloads and checks. It doesn't fetch Wine Mono, so programs that need .NET Framework don't start in an environment you set up with your own build. `cargo build --release` alone doesn't build these, and then `setup` stops and names the missing helper. `setup` prepares Windows, checks the sandbox and ends with `"passed":true`.

Then start a Windows program. This one is built with the compiler you already installed:

```sh
cat > hello.c <<'EOF'
#include <stdio.h>
int main(void) { puts("Hello from Windows"); return 0; }
EOF
x86_64-w64-mingw32-gcc -o hello.exe hello.c
target/aarch64-apple-darwin/release/vmmate call run_windows_program "{\"path\":\"$PWD/hello.exe\"}"
```

The answer contains `"output": "Hello from Windows\n"` and `"exit_code": 0`. Programs with windows start the same way; add `"show":true` to see them on your Mac.

We followed these steps on 25 December 2026 with an empty home folder on an Apple silicon Mac that already had the tools. The engine took 31 minutes and `build-app.sh` 19 minutes.

If you gave the engine another name, pass its path to `build-app.sh --engine` and set `VMMATE_WINE_APP` to it before you run `vmmate`.

This engine is signed for your Mac only, without Apple's special permission. What that means:

- **64-bit Windows programs run.**
- **32-bit Windows programs don't start.** They end at once with an error code. The reason, the missing permission, is in the engine log that `vmmate call run_log` shows.
- **It may be slower.** Without the permission, the translator keeps memory in the right order with extra instructions instead of the chip's own mode.
- **Some programs that depend on small memory pages may fail.** Windows uses 4 KB pages. Without the permission, the engine has to use the Mac's 16 KB pages and imitate the smaller ones.

### Why 32-bit programs need permission

A 32-bit Windows program lives in the first 4 GB of memory, and Windows keeps data there at a fixed address. macOS closes that area to normal programs. A program can use it only if it is signed with Apple's cross-architecture permission. We know no safe way around that, so the engine stops the program at its start instead of letting it fail later.

## 3. 32-bit programs

Apple gives the permission `com.apple.developer.cross-architecture-support` to an app identifier of your own. A paid Apple Developer Program membership is needed. We've done this with one account and can't promise that Apple gives it to every account.

1. At [developer.apple.com](https://developer.apple.com/account/resources/identifiers/list), add an identifier of your own, such as `com.example.vmmate.xarch`, and switch on the cross-architecture capability.
2. Create a development certificate and a provisioning profile for that identifier and your Mac, and download the profile.
3. Sign the engine's loader with them:

```sh
VMM_LOADER_APP_ID=com.example.vmmate.xarch engine/arm64/xarch-dev-sign.sh \
  <engine folder> <loader> "Apple Development: Your Name (ID)" <profile file>
```

The header of `engine/arm64/xarch-dev-sign.sh` explains each argument. The profile must stay on your Mac: don't commit it.

Apple also has a version for free accounts, `com.apple.developer.cross-architecture-support-unmanaged`. Another project marks it as experimental and untested, and so do we.

## Replace one library in the released app

The LGPL gives you the right to use your own build of the engine with our app. `engine/user-copy/README.txt` explains how.

## What you can't build

- **Our signed app.** It needs our Apple identity. Your build must use its own name, identifier and update address (see [TRADEMARK.md](TRADEMARK.md)).
- **Our automatic updates.** They need our private key.
