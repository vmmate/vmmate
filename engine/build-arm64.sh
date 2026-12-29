#!/usr/bin/env bash
# Native arm64 Wine for macOS, phases 1-2 (lane A, docs/designs/arm64-wine.md): the unix side built
# for aarch64-apple-darwin with Apple clang, the PE side for aarch64-windows with Homebrew clang +
# lld-link, from crossover-sources-26.3.0 (Wine 11.0) + engine/patches 0002-0048 + engine/patches-arm64/*.patch.
# No Rosetta. A full build: source, tools, patch, configure, rust, make, install, deps, winemagic.
#
# Toolchain (nothing new installed): Apple clang (Xcode), Homebrew llvm (clang 20, for
# --target=aarch64-windows), Homebrew bison 3.8, verified isolated arm64 FreeType/libpng/GnuTLS
# originals prepared by `python3 -I engine/arm64/deps.py prepare` from
# `${VMM_ARM64_DEPS:-$HOME/.vmmate/cache/engine-deps-v2}` (populated manually via
# `python3 -I engine/arm64/deps.py fetch <cache>`), and the LLD that ships with the Rust toolchain
# (rust-lld 23, run as lld-link; it needs the toolchain's libLLVM.dylib at ../lib, so it is copied
# into <work>/tools/bin with lib/ beside it).
#
# Usage: engine/build-arm64.sh <work-dir> <step...>
#   <work-dir>/cx/sources/wine  Wine source (CodeWeavers' crossover-sources-26.3.0, 0001 applied)
#   steps: source | tools | patch | configure | rust | make [targets...] | install | deps | winemagic | media | hello
#          | gnutls-pins (standalone diagnostic: prints engine/deps-arm64.sha256 lines for live Homebrew GnuTLS)
#          | sign-wineserver (re-sign an engine installed before U4 the way install now does)
#          | carriers (write the shared-code carriers again, engine/arm64/carriers.sh: after a PE module is added to
#            lib/wine/aarch64-windows outside these steps, e.g. by crates/vmmate-xtajit/build.sh's vmmate_x64.dll)
# The engine goes to ~/.vmmate/engines/${ENGINE_NAME:-wine-arm64-dev}.
#
# VMM_ARM64EC=1 (phase 3, arm64-wine.md section 7) for configure/make/winemagic/hello: the PE side
# is built with --enable-archs=arm64ec,aarch64 by the pinned llvm-mingw (engine/install-llvm-mingw.sh),
# so every system DLL is ARM64X (native arm64 + ARM64EC halves) and x86-64 apps run with native
# system DLLs through the emulator DLL named by HKLM\Software\Microsoft\Wow64\amd64
# (vmmate_x64.dll from lane B; Wine's xtajit64.dll stub when that is absent). Default engine
# wine-arm64x-dev; use its own work dir (the build tree is configured for one engine).
#
# VMM_WOW64=1 (phase 5, arm64-wine.md section 10; implies VMM_ARM64EC): also the i386 PE side
# (--enable-archs=arm64ec,aarch64,i386, llvm-mingw's i686 clang), so 32-bit apps run through
# WoW64 with the x86-32 emulator DLL named by HKLM\Software\Microsoft\Wow64\x86 (xtajit.dll, the
# Windows name; lane B). i386 modules read KUSER_SHARED_DATA at its real address 0x7ffe0000, which only the
# entitled loader can map (engine/arm64/xarch-dev-sign.sh). Default engine wine-arm64x-wow-dev.
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/../scripts/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
ENGINE_DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$ENGINE_DIR/.." && pwd)
ES="$ENGINE_DIR/arm64/engine-stamp.py"
_raw_target="${CARGO_TARGET_DIR:-${CARGO_BUILD_TARGET_DIR:-$ROOT/target}}"
case "$_raw_target" in
  /*) TARGET="$_raw_target" ;;
  *) TARGET="$ROOT/$_raw_target" ;;
esac
TARGET=$(python3 -I -c 'import os, sys; print(os.path.abspath(sys.argv[1]))' "$TARGET")
export CARGO_TARGET_DIR="$TARGET"
unset CARGO_BUILD_TARGET_DIR
unset CPATH C_INCLUDE_PATH CPLUS_INCLUDE_PATH OBJC_INCLUDE_PATH OBJCPLUS_INCLUDE_PATH \
  LIBRARY_PATH COMPILER_PATH INCLUDE LIB CCC_OVERRIDE_OPTIONS \
  PKG_CONFIG PKG_CONFIG_PATH PKG_CONFIG_LIBDIR PKG_CONFIG_SYSROOT_DIR \
  PKG_CONFIG_PATH_FOR_BUILD PKG_CONFIG_LIBDIR_FOR_BUILD MINGW_PKG_CONFIG \
  FREETYPE_CONFIG FREETYPE2_CONFIG
export CONFIG_SITE=/dev/null
DROP_NATIVE=0
case "${VMM_DROP_NATIVE:-}" in
  ""|0) DROP_NATIVE=0 ;;
  1) DROP_NATIVE=1 ;;
  *) echo "VMM_DROP_NATIVE must be 0, 1, or unset (got '${VMM_DROP_NATIVE}')" >&2; exit 1 ;;
esac
if [ "$DROP_NATIVE" = 1 ]; then
  if [ ! -f "$ROOT/ENGINE-CRATES" ] || [ -L "$ROOT/ENGINE-CRATES" ]; then
    echo "VMM_DROP_NATIVE=1 is only allowed in an extracted standalone source drop (missing $ROOT/ENGINE-CRATES)" >&2
    exit 1
  fi
  if [ -e "$ROOT/crates/vmmate-ntlm/Cargo.toml" ] || [ -e "$ROOT/crates/vmmate-vkdrv/Cargo.toml" ]; then
    echo "VMM_DROP_NATIVE=1 refused: own crate manifests present in $ROOT" >&2
    exit 1
  fi
  python3 -I - "$ROOT" <<'PY' || exit 1
import os, re, sys
root = sys.argv[1]
crates_dir = os.path.join(root, "crates")
if not os.path.isdir(crates_dir) or os.path.islink(crates_dir):
    sys.stderr.write("VMM_DROP_NATIVE=1 refused: missing crates directory\n")
    sys.exit(1)
own_re = re.compile(r'^\s*class\s*=\s*"own"\s*(?:#.*)?$', re.M)
for name in sorted(os.listdir(crates_dir)):
    toml = os.path.join(crates_dir, name, "Cargo.toml")
    if not os.path.lexists(toml):
        continue
    if os.path.islink(toml) or not os.path.isfile(toml):
        sys.stderr.write("VMM_DROP_NATIVE=1 refused: invalid manifest crates/{}/Cargo.toml\n".format(name))
        sys.exit(1)
    with open(toml, "r", encoding="utf-8", errors="replace") as fh:
        if own_re.search(fh.read()):
            sys.stderr.write("VMM_DROP_NATIVE=1 refused: own crate manifest present: crates/{}/Cargo.toml\n".format(name))
            sys.exit(1)
PY
fi
[ "${2:-}" = source ] && mkdir -p "${1:?work dir}"
WORK=$(cd "${1:?work dir}" && pwd); shift
if [ -n "${VMM_WOW64:-}" ]; then VMM_ARM64EC=1; ENGINE_NAME=${ENGINE_NAME:-wine-arm64x-wow-dev}; fi
if [ -n "${VMM_ARM64EC:-}" ]; then ENGINE_NAME=${ENGINE_NAME:-wine-arm64x-dev}; else ENGINE_NAME=${ENGINE_NAME:-wine-arm64-dev}; fi
MINGW="$HOME/.vmmate/toolchains/llvm-mingw-20261006/bin"
DEST="$HOME/.vmmate/engines/$ENGINE_NAME"
PREFIX="$DEST/Wine.app/Contents/Resources/wine"
SRC="$WORK/cx/sources/wine"
BUILD="$WORK/build"
LLVM=/opt/homebrew/opt/llvm/bin
RUST_TC="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin"
export PATH="$WORK/tools/bin:/opt/homebrew/opt/bison/bin:$PATH:$LLVM"
# Every unix-side Mach-O is built for the macOS floor, not the running OS (release-v1 R0).
. "$ENGINE_DIR/macos-floor.sh"
. "$ENGINE_DIR/arm64/carriers.sh"
DEPS_CACHE="${VMM_ARM64_DEPS:-$HOME/.vmmate/cache/engine-deps-v2}"
JOBS=$(sysctl -n hw.ncpu)

macho_nonsystem_loads() {
  otool -L "$1" | awk 'NR > 2 && $1 !~ /^\/(usr\/lib|System\/Library)\// {print $1}'
}

# Transitive closure of <root_leaf> strictly inside <stage_lib_dir> (never reading /opt/homebrew).
# Every non-system load must be a Homebrew path (/opt/homebrew/...) whose basename exists as a
# regular non-symlink file in <stage_lib_dir>. Prints one leaf filename per line.
staged_closure() {
  local lib_dir=$1 root_leaf=$2
  local seen=" " todo=("$root_leaf") leaf src loads dep dep_leaf
  while [ ${#todo[@]} -gt 0 ]; do
    leaf=${todo[0]}
    todo=("${todo[@]:1}")
    case "$seen" in *" $leaf "*) continue ;; esac
    src="$lib_dir/$leaf"
    if [ ! -f "$src" ] || [ -L "$src" ]; then
      echo "deps: missing staged dylib in closure: $src" >&2
      return 1
    fi
    seen="$seen$leaf "
    printf '%s\n' "$leaf"
    loads=$(macho_nonsystem_loads "$src") || { echo "deps: otool failed on $src" >&2; return 1; }
    while IFS= read -r dep; do
      [ -n "$dep" ] || continue
      case "$dep" in
        /opt/homebrew/*) ;;
        *)
          echo "deps: unexpected non-system load in $leaf: $dep" >&2
          return 1
          ;;
      esac
      dep_leaf=$(basename "$dep")
      case "$seen" in *" $dep_leaf "*) continue ;; esac
      todo+=("$dep_leaf")
    done <<< "$loads"
  done
}

# Verify a staged closure against engine/<pin_name>, copy into $U, rewrite every /opt/homebrew/*
# link to @loader_path/<leaf> with library ID @rpath/<leaf>, check rewritten loads, ad-hoc sign,
# and append stamp entries to deps_files / tp_args.
bundle_staged_closure() {
  local lib_dir=$1 pin_name=$2 root_leaf=$3
  local pin_path="$ENGINE_DIR/$pin_name"
  local pins closure_leaves got_sorted want_sorted leaf src dst want pre_sha inst_sha loads dep
  local int_args
  pins=$(grep -v '^#' "$pin_path" | grep .)
  closure_leaves=$(staged_closure "$lib_dir" "$root_leaf") || return 1
  got_sorted=$(printf '%s\n' "$closure_leaves" | sort)
  want_sorted=$(printf '%s\n' "$pins" | awk '{print $2}' | sort)
  if [ "$got_sorted" != "$want_sorted" ]; then
    echo "deps: $root_leaf closure differs from engine/$pin_name" >&2
    echo "  got:  $(printf '%s' "$got_sorted" | tr '\n' ' ')" >&2
    echo "  want: $(printf '%s' "$want_sorted" | tr '\n' ' ')" >&2
    return 1
  fi
  while IFS= read -r leaf; do
    [ -n "$leaf" ] || continue
    src="$lib_dir/$leaf"
    dst="$U/$leaf"
    want=$(printf '%s\n' "$pins" | awk -v n="$leaf" '$2 == n {print $1}')
    pre_sha=$(shasum -a 256 < "$src" | cut -c1-64)
    # FreeType is compiled here from its pinned source: another Apple clang or SDK gives other bytes
    if [ "$leaf" = libfreetype.6.dylib ] && [ -n "$want" ] && [ "$pre_sha" != "$want" ]; then
      echo "deps: note: $leaf was built by another compiler than the one in engine/$pin_name" >&2
      want=$pre_sha
    fi
    if [ -z "$want" ] || [ "$pre_sha" != "$want" ]; then
      echo "deps: $src does not match its pin in engine/$pin_name" >&2
      return 1
    fi
    rm -f "$dst"
    install -m 644 "$src" "$dst" || return 1
    if [ ! -f "$dst" ] || [ -L "$dst" ]; then
      rm -f "$dst"
      echo "deps: installed copy $dst is not a regular file" >&2
      return 1
    fi
    inst_sha=$(shasum -a 256 < "$dst" | cut -c1-64)
    if [ "$inst_sha" != "$want" ]; then
      rm -f "$dst"
      echo "deps: installed copy $dst does not match its pin in engine/$pin_name" >&2
      return 1
    fi
    int_args=(-id "@rpath/$leaf")
    loads=$(macho_nonsystem_loads "$dst") || return 1
    while IFS= read -r dep; do
      [ -n "$dep" ] || continue
      int_args+=(-change "$dep" "@loader_path/$(basename "$dep")")
    done <<< "$loads"
    install_name_tool "${int_args[@]}" "$dst" 2>/dev/null
    [ "$(otool -D "$dst" | sed -n '2p')" = "@rpath/$leaf" ] || {
      echo "deps: could not set install name for $leaf" >&2; return 1;
    }
    codesign -s - -f "$dst"
    codesign -v --strict "$dst"
    deps_files+=("lib/wine/aarch64-unix/$leaf")
    tp_args+=(--third-party "$leaf=$pin_name:$inst_sha:$(dep_version "$leaf")")
  done <<< "$closure_leaves"
}

# The URL broker's strong pin (docs/designs/url-broker.md §14) admits a
# wineserver only under the hardened runtime (CS_RUNTIME: dyld ignores DYLD_INSERT_LIBRARIES), on
# dev engines too: ad hoc, --options runtime and no entitlements
# (disable-library-validation would let an ad hoc dylib load into it unseen), so
# library validation stays on and wineserver must link only system libraries (checked first).
# OPT-LAUNCH (docs/designs/opt-launch-shared-image.md, "Wiring"): the carriers of every native module installed in
# lib/wine/aarch64-windows, signed ad hoc and recorded in the manifest; the rust step builds the tool. Run again by
# every step that installs PE modules, since a carrier stands for one exact PE file.
# After every step that adds or replaces PE modules. wine.inf's time follows from the final set of
# modules too: `make install` gives it a new one in each build, and any new time makes Wine run a full
# prefix update in every existing base and environment.
write_carriers() {
  vmm_write_carriers "$PREFIX/lib/wine" "$TARGET/aarch64-apple-darwin/release/vmmate-carrier" \
    "$MACOS_FLOOR" "$BUILD/carriers.log" adhoc "$PREFIX/../vmmate-engine.json" || return 1
  python3 -I "$ENGINE_DIR/arm64/inf-time.py" set "$PREFIX"
}

record_carriers() {
  python3 -I "$ES" record "$DEST/Wine.app" --component carriers --root "$ENGINE_DIR/.." \
    --crate vmmate-carrier-tool --remove-missing lib/wine/aarch64-carriers
}

dep_version() {
  case "$1" in
    libfreetype.6.dylib) echo 2.15.0 ;;
    libpng16.16.dylib) echo 1.6.59 ;;
    libgnutls.30.dylib) echo 3.8.14 ;;
    libnettle.9.dylib|libhogweed.7.dylib) echo 4.0 ;;
    libgmp.10.dylib) echo 6.3.0 ;;
    libp11-kit.0.dylib) echo 0.26.6 ;;
    libidn2.0.dylib) echo 2.3.8 ;;
    libunistring.5.dylib) echo 1.5 ;;
    libtasn1.6.dylib) echo 4.21.0 ;;
    libintl.8.dylib) echo 1.0 ;;
    libMoltenVK.dylib) echo 1.4.0 ;;
    *) echo unknown ;;
  esac
}

sign_wineserver() {
  local libs
  libs=$(otool -L "$1") || { echo "otool -L $1 failed" >&2; return 1; }
  if printf '%s\n' "$libs" | tail -n +2 | awk '{print $1}' | grep -Ev '^/(usr/lib|System/Library)/'; then
    echo "$1 links a non-system library (above): library validation would refuse it" >&2
    return 1
  fi
  codesign -s - -f --options runtime "$1" \
    && codesign -v --strict "$1" \
    && codesign -dv "$1" 2>&1 | grep -E '^CodeDirectory .*flags=0x[0-9a-f]*\([a-z,-]*runtime' > /dev/null
}

step=${1:?step}; shift
case "$step" in
source)
  "$ENGINE_DIR/fetch-source.sh" "$WORK"
  ;;
tools)
  mkdir -p "$WORK/tools/bin" "$WORK/tools/lib"
  install -m 755 "$RUST_TC/lib/rustlib/aarch64-apple-darwin/bin/rust-lld" "$WORK/tools/bin/lld"
  ln -sfn "$RUST_TC/lib/libLLVM.dylib" "$WORK/tools/lib/libLLVM.dylib"
  for n in lld-link ld.lld; do ln -sfn lld "$WORK/tools/bin/$n"; done
  "$WORK/tools/bin/lld-link" --version
  ;;
patch)
  [ -d "$SRC" ] || { echo "patch: $SRC is missing (run the source step first)" >&2; exit 1; }
  # The Rosetta engine's series 0002-0048 (engine/patches; 0001 is already in CodeWeavers' source),
  # then the arm64 series. Every Rosetta patch applies unchanged on arm64: the x86-only ones (0006,
  # 0009: %gs = TEB) are compiled out by their own __x86_64__ guards, winemac's (0002, 0003) build
  # only where winemac.drv is enabled (VMM_WINEMAC, VMM_WOW64; patches-arm64/0009). Audit: docs/designs/arm64-wine.md section 5.
  # Idempotent through stamps in <work>/patched (a later patch can touch an earlier one's lines, so
  # a reverse dry run cannot tell what is applied); a stamp holds the applied patch's sha256.
  mkdir -p "$WORK/patched"
  apply() {
    local stamp="$WORK/patched/${2}-$(basename "$1")" sum; sum=$(shasum -a 256 < "$1" | cut -c1-64)
    if [ -f "$stamp" ]; then
      [ "$(cat "$stamp")" = "$sum" ] || { echo "$1 changed since it was applied: start from a fresh source tree" >&2; exit 1; }
      return 0
    fi
    # Trees that predate the stamps (VMM_STAMP_ONLY=1: everything is already applied).
    [ -n "${VMM_STAMP_ONLY:-}" ] || patch -p1 -s -f -d "$SRC" < "$1"
    echo "$sum" > "$stamp"
  }
  # The series and its rules (engine/patch-series.sh): engine/patches NNNN (gap-free; 0001 is in the
  # source), then patches-arm64, patches-arm64ec, and a lane's engine/patches-lane only with
  # VMM_LANE_PATCHES=1 (a lane engine: never packaged). Any other file fails the step. ARM64EC: every
  # hunk is under __arm64ec__, in the ARM64EC loader path or in the emulator fault hook, so that series
  # also applies to (and is inert in) a plain aarch64 build.
  . "$ENGINE_DIR/patch-series.sh"
  series=$(vmm_patch_series "$ENGINE_DIR" "${VMM_LANE_PATCHES:+1}") || exit 1
  kinds=" $(vmm_series_kinds arm64) "
  while read -r kind p; do
    [ -n "$p" ] || continue
    case "$kinds" in *" $kind "*) ;; *) continue ;; esac
    case "$kind/$(basename "$p")" in main/0001-*) continue ;; esac
    case "$kind" in main) apply "$p" rosetta ;; *) apply "$p" "$kind" ;; esac
  done <<EOS
$series
EOS
  # 0014/0034/0040/0046's C side includes these headers (ntdll and wineserver), 0059's vmmate_nt.h (ntdll).
  for d in dlls/ntdll server; do
    cp "$ENGINE_DIR/ntmem/vmmate_ntmem.h" "$ENGINE_DIR/server/vmmate_server.h" "$SRC/$d/"
  done
  cp "$ENGINE_DIR/nt/vmmate_nt.h" "$SRC/dlls/ntdll/"
  cp "$ENGINE_DIR/nt/vmmate_nt.h" "$SRC/server/"  # 0065: the handle mirror's writer
  # Windows ARM64 -> Apple arm64 argument layout per system call (patches-arm64/0002).
  python3 -I "$ENGINE_DIR/arm64/gen-syscall-abi.py" "$SRC" dlls/ntdll/ntsyscalls.h dlls/ntdll/unix/vmm_syscall_abi.h \
    include/winternl.h include/ddk/wdm.h include/ntsecapi.h dlls/ntdll/unix/file.c
  python3 -I "$ENGINE_DIR/arm64/gen-syscall-abi.py" "$SRC" dlls/win32u/win32syscalls.h dlls/win32u/vmm_syscall_abi.h \
    include/ntuser.h include/ntgdi.h include/ddk/d3dkmthk.h include/winternl.h | cut -c1-120
  ;;
configure)
  case "$WORK" in
    *[[:space:]]*)
      echo "configure: work dir must not contain whitespace: $WORK" >&2
      exit 1
      ;;
  esac
  # vmmate-dnsapi's unix-call tables cover every call this source's dnsapi.dll makes (ntdll indexes
  # them unchecked; crates/vmmate-dnsapi glue/check-unix-funcs.py)
  python3 -I "$ENGINE_DIR/../crates/vmmate-dnsapi/glue/check-unix-funcs.py" "$SRC/dlls/dnsapi/dnsapi.h"
  mkdir -p "$BUILD" && cd "$BUILD"
  rm -f "$BUILD/.vmmate-configure-receipt"
  # Prepare verified isolated original headers and dylibs (never live /opt/homebrew) into a fresh
  # stable directory under WORK so configure and subsequent make steps read only the pinned set.
  cfg_deps_parent=$(mktemp -d "$WORK/arm64-deps.XXXXXX")
  cfg_deps="$cfg_deps_parent/prepared"
  if ! python3 -I "$ENGINE_DIR/arm64/deps.py" prepare "$DEPS_CACHE" "$cfg_deps"; then
    rm -rf "$cfg_deps_parent"
    exit 1
  fi
  install -m 644 "$cfg_deps/lib/libfreetype.6.dylib" "$cfg_deps/lib/libfreetype.dylib"
  install -m 644 "$cfg_deps/lib/libgnutls.30.dylib" "$cfg_deps/lib/libgnutls.dylib"
  host_ft="$cfg_deps/lib/libfreetype.dylib"
  /usr/bin/install_name_tool -id "$host_ft" \
    -change /opt/homebrew/opt/libpng/lib/libpng16.16.dylib @loader_path/libpng16.16.dylib "$host_ft"
  /usr/bin/codesign -s - -f "$host_ft"
  /usr/bin/codesign -v --strict "$host_ft"
  cfg_deps_sha=$(python3 -I "$ES" dir-hash "$cfg_deps")
  # KUSER_SHARED_DATA cannot live at 0x7ffe0000 (nothing maps below 4 GB in a native arm64 macOS
  # process).
  KUSD="-DWINE_USER_SHARED_DATA_ADDR=0x7f7ffe0000"
  # The ARM PE compilers (ARM64EC, aarch64) target the M1 baseline by features only:
  # -march=armv8.4-a gives LSE atomics, LSE2 and dot product, which every M1 has, so Interlocked* and
  # critical sections stop being load-exclusive loops. +norcpc for v1: acquire loads stay LDAR,
  # because LDAPR does not order a release store before an acquire load of another variable; LDAPR is a
  # separate later switch with its own A/B. No -mcpu or -mtune: FEX reports a tuning flag breaking ARM64EC
  # unwind data, and rustc's apple-m1 tuning aborts on SEH unwind info. VMM_PE_MARCH= (empty) builds clang's
  # generic ARMv8.0 as before; after a change, ntdll:exception (arm64ec and aarch64), arm64ec_x64_raise.exe
  # and arm64ec_x64_seh.exe (the test step below), ntdll:sync, kernel32:sync and ntdll:threadpool must pass.
  PE_MARCH=${VMM_PE_MARCH-armv8.4-a+norcpc}
  PE_ARCH=${PE_MARCH:+-march=$PE_MARCH}
  # The PE side (aarch64 and ARM64EC) reads the TEB from x18, one register as on Windows,
  # instead of TSD slot 6 (mrs tpidrro_el0; and; ldr: patches-arm64/0001,
  # patches-arm64ec/0003). The loader's SDK 11 link already
  # makes XNU keep x18 across kernel entries (patches-arm64/0001) and the unix side sets it on every
  # entry to PE code. VMM_TEB_TSD=1 is the kill switch: the TSD reads as before.
  TEB_TSD=${VMM_TEB_TSD:+-DWINE_ARM64_TEB_TSD}
  # No build folder of this Mac in the engine: file names in messages and debug info start at wine/.
  PATHS="-ffile-prefix-map=$SRC=wine -ffile-prefix-map=$BUILD=wine-build"
  (
    if [ -n "${VMM_ARM64EC:-}" ]; then
      # One toolchain for the three PE compilers of an ARM64X build: llvm-mingw's clang/lld 23.
      # ARM64EC code takes the TEB as the aarch64 side does (TEB_TSD above, patches-arm64ec/0003).
      # x86_64: the few x64-only pieces Wine builds for ARM64EC (they run in the emulator).
      [ -x "$MINGW/arm64ec-w64-mingw32-clang" ] || { echo "llvm-mingw missing: engine/install-llvm-mingw.sh" >&2; exit 1; }
      archs=arm64ec,aarch64
      export PATH="$MINGW:$PATH" aarch64_CC="$MINGW/aarch64-w64-mingw32-clang" \
        arm64ec_CC="$MINGW/arm64ec-w64-mingw32-clang" arm64ec_CFLAGS="-g -O2 $PATHS $PE_ARCH $TEB_TSD $KUSD" \
        x86_64_CC="$MINGW/x86_64-w64-mingw32-clang" x86_64_CFLAGS="-g -O2 $PATHS $KUSD"
      if [ -n "${VMM_WOW64:-}" ]; then
        # i386 (WoW64): a 32-bit pointer cannot hold the moved KUSER_SHARED_DATA, so these modules
        # read it at 0x7ffe0000 (mapped there too in entitled processes, arm64-wine.md 10.2).
        archs=arm64ec,aarch64,i386
        export i386_CC="$MINGW/i686-w64-mingw32-clang" i386_CFLAGS="-g -O2 $PATHS"
      fi
    else
      archs=aarch64
      export aarch64_CC="$LLVM/clang"
    fi
    # winemac.drv (visible macOS windows: `display: "desktop"`, installers shown to the user) is
    # built for the WoW64 engine or with VMM_WINEMAC=1 (patches-arm64/0002 makes it compile on arm64);
    # otherwise VMMate draws only through winemagic (headless).
    winemac=--disable-winemac.drv
    if [ -n "${VMM_WINEMAC:-}${VMM_WOW64:-}" ]; then winemac=; fi
    # ARM64X winedevice.exe: configure.ac builds only a few programs for arm64ec;
    # an x86-64 kernel driver (.sys) loads only into a winedevice started as an x64 (ARM64EC)
    # process, which vmmate-svchost's SCM does for AMD64 driver images.
    wd=
    if [ -n "${VMM_ARM64EC:-}" ]; then wd=--enable-winedevice; fi
    CC=/usr/bin/clang CFLAGS="-g -O2 $PATHS $KUSD" CPPFLAGS= LDFLAGS= \
    aarch64_CFLAGS="-g -O2 $PATHS $PE_ARCH $TEB_TSD $KUSD" \
    PKG_CONFIG=false PKG_CONFIG_LIBDIR=/nonexistent MINGW_PKG_CONFIG=false \
    FREETYPE_CONFIG=false FREETYPE2_CONFIG=false \
    FREETYPE_CFLAGS="-I$cfg_deps/include/freetype2" FREETYPE_LIBS="-L$cfg_deps/lib -lfreetype" \
    GNUTLS_CFLAGS="-I$cfg_deps/include" GNUTLS_LIBS="-L$cfg_deps/lib -lgnutls" \
    "$SRC/configure" --prefix="$PREFIX" --enable-archs=$archs \
      --with-freetype --with-gnutls \
      --without-x --disable-tests $winemac $wd \
      --without-ffmpeg --without-fontconfig --without-gettextpo --without-gstreamer \
      --without-cups --without-gphoto --without-sane --without-krb5 --without-gssapi \
      --without-netapi --without-pcap --without-usb --without-v4l2 --without-wayland \
      --without-opencl --without-sdl --without-capi --without-dbus --without-pulse \
      --without-oss --without-alsa --without-inotify --without-hwloc --without-udev \
      --without-unwind > configure.log 2>&1 || { tail -40 configure.log; exit 1; }
  )
  grep -E "^configure: (WARNING|error)" configure.log || true
  # configure mis-parses otool output for sonames; pin the names Wine dlopen()s.
  pin() { grep -q "^#define $1 " include/config.h && sed -i '' "s|^#define $1 .*|#define $1 \"$2\"|" include/config.h || printf '\n#define %s "%s"\n' "$1" "$2" >> include/config.h; }
  for lib in FREETYPE GNUTLS; do
    grep -q "^#define SONAME_LIB$lib " include/config.h || { echo "configure: missing pinned $lib" >&2; exit 1; }
  done
  pin SONAME_LIBFREETYPE libfreetype.6.dylib   # bundled by the deps step
  pin SONAME_LIBGNUTLS @rpath/libgnutls.30.dylib   # bundled by the deps step
  pin SONAME_LIBVULKAN libMoltenVK.dylib   # bundled by the deps step (pinned universal build)
  for sym in \
    '#define HAVE_FT2BUILD_H 1' \
    '#define HAVE_GNUTLS_CIPHER_INIT 1' \
    '#define SONAME_LIBFREETYPE "libfreetype.6.dylib"' \
    '#define SONAME_LIBGNUTLS "@rpath/libgnutls.30.dylib"' \
    '#define SONAME_LIBVULKAN "libMoltenVK.dylib"'; do
    grep -qxF "$sym" include/config.h || { echo "configure: missing required define in include/config.h: $sym" >&2; exit 1; }
  done
  if grep -q '^#define HAVE_FFMPEG ' include/config.h; then
    echo "configure: unexpected HAVE_FFMPEG in include/config.h" >&2
    exit 1
  fi
  if grep -E '^(FREETYPE|GNUTLS)_(CFLAGS|LIBS)[[:space:]]*=.*(/opt/homebrew|/usr/local)' Makefile; then
    echo "configure: global Homebrew/local path leaked into Makefile" >&2
    exit 1
  fi
  cfg_winemac=
  if [ -n "${VMM_WINEMAC:-}${VMM_WOW64:-}" ]; then cfg_winemac=1; fi
  cc_ver=$(/usr/bin/clang --version 2>/dev/null | head -1 || echo unknown)
  if [ -n "${VMM_ARM64EC:-}" ]; then
    pe_cc_ver=$("$MINGW/aarch64-w64-mingw32-clang" --version 2>/dev/null | head -1 || echo unknown)
  else
    pe_cc_ver=$("$LLVM/clang" --version 2>/dev/null | head -1 || echo unknown)
  fi
  cfg_drop=
  if [ "$DROP_NATIVE" = 1 ]; then cfg_drop=1; fi
  python3 -I "$ES" receipt-write "$BUILD/.vmmate-configure-receipt" --root "$ROOT" \
    --meta "cc_version=$cc_ver" \
    --meta "pe_cc_version=$pe_cc_ver" \
    --meta "macos_floor=$MACOS_FLOOR" \
    --meta "deps_sha256=$cfg_deps_sha" \
    --flag "VMM_WOW64=${VMM_WOW64:+1}" \
    --flag "VMM_ARM64EC=${VMM_ARM64EC:+1}" \
    --flag "VMM_TEB_TSD=${VMM_TEB_TSD:+1}" \
    --flag "VMM_WINEMAC=$cfg_winemac" \
    --flag "VMM_PE_MARCH=$PE_MARCH" \
    --flag "VMM_DROP_NATIVE=$cfg_drop" \
    --hash "makefile=$BUILD/Makefile" \
    --hash "config_h=$BUILD/include/config.h"
  if ! python3 -I "$ES" configure-deps-check --work "$WORK" --build "$BUILD"; then
    rm -f "$BUILD/.vmmate-configure-receipt"
    exit 1
  fi
  ;;
rust)
  rm -f "$BUILD/.vmmate-rust-receipt"
  # vmmate-ntmem (+ vmmate-server's client/writer) as an aarch64-apple-darwin staticlib, linked
  # into ntdll.so and wineserver (0014, 0034, 0040, 0046), and the native vmmate-server binary
  # (0046) that the install step puts next to wineserver.
  (cd "$ROOT" && cargo rustc -q --release -p vmmate-ntmem --target aarch64-apple-darwin --crate-type staticlib \
    && cargo build -q --release -p vmmate-server --bin vmmate-server --target aarch64-apple-darwin \
    && cargo build -q --release -p vmmate-carrier-tool --bin vmmate-carrier --target aarch64-apple-darwin \
    && cargo rustc -q --release -p vmmate-dnsapi --target aarch64-apple-darwin --crate-type cdylib \
      -- -C link-arg=-Wl,-install_name,@rpath/libvmmate_dnsapi.dylib \
    && cargo rustc -q --release -p vmmate-gdi --target aarch64-apple-darwin --crate-type cdylib \
      -- -C link-arg=-Wl,-install_name,@rpath/libvmmate_gdi.dylib)
  if [ "$DROP_NATIVE" != 1 ]; then
    (cd "$ROOT" && cargo build -q --release -p vmmate-ntlm --bin vmmate-ntlm-auth --target aarch64-apple-darwin \
      && cargo rustc -q --release -p vmmate-vkdrv --target aarch64-apple-darwin --crate-type cdylib \
        -- -C link-arg=-Wl,-install_name,@rpath/libvmmate_vkdrv.dylib)
  fi
  mkdir -p "$BUILD/dlls/ntdll" "$BUILD/server"
  # Wine's Makefile has no dependency on this library: engine/check-ntmem-link.sh keeps a sha256 stamp
  # per output and removes ntdll.so/wineserver when their stamp is not this library's, so make relinks
  # them (ref-refresh9 near miss, 2026-10-24). Copied only when its content changed.
  for d in dlls/ntdll server; do
    cmp -s "$TARGET/aarch64-apple-darwin/release/libvmmate_ntmem.a" "$BUILD/$d/libvmmate_ntmem.a" \
      || cp "$TARGET/aarch64-apple-darwin/release/libvmmate_ntmem.a" "$BUILD/$d/"
  done
  if [ -f "$BUILD/Makefile" ]; then "$ENGINE_DIR/check-ntmem-link.sh" "$BUILD" --fix; fi
  # vmmate-rtlsync (crates/vmmate-rtlsync: ntdll's CS/SRW/CV/WaitOnAddress/RunOnce family, default on,
  # VMMATE_RTLSYNC=0 off) as one staticlib per ntdll face, once its routing patch is in the tree
  # (crates/vmmate-rtlsync/glue/mkpatch.py; dlls/ntdll/Makefile.in links dlls/ntdll/libvmmate_rtlsync-<face>.a).
  # The Makefile has no dependency on them: a changed library removes the built ntdll.dll so make relinks it.
  # ntdll.dll defines its own __chkstk; a Rust staticlib's compiler_builtins member that defines it too makes
  # the ARM64X link fail (ld.lld: duplicate symbol: __chkstk (native symbol)), so the aarch64 face's copy is
  # dropped before the library is compared and installed
  ntdll_rust_lib() { # <built lib> <installed name> <face>
    local tmp="$BUILD/dlls/ntdll/.$2.tmp" m
    cp "$1" "$tmp" || return 1
    if [ "$3" = aarch64 ]; then
      for m in $("$MINGW/llvm-nm" -A "$tmp" 2>/dev/null | awk '$NF == "__chkstk" && $(NF-1) == "T" { sub(/: *[0-9a-f]+ T __chkstk$/, ""); n = split($0, a, ":"); print a[n] }' | sort -u); do
        "$MINGW/llvm-ar" d "$tmp" "$m" || return 1
      done
    fi
    if cmp -s "$tmp" "$BUILD/dlls/ntdll/$2"; then rm -f "$tmp"; return 0; fi
    mv "$tmp" "$BUILD/dlls/ntdll/$2" && rm -f "$BUILD"/dlls/ntdll/*-windows/ntdll.dll
  }
  if [ -f "$SRC/dlls/ntdll/vmmate_rtlsync.c" ]; then
    mkdir -p "$BUILD/dlls/ntdll"
    faces="aarch64:aarch64-pc-windows-gnullvm:libvmmate_rtlsync.a"
    if [ -n "${VMM_ARM64EC:-}" ]; then faces="$faces arm64ec:arm64ec-pc-windows-msvc:vmmate_rtlsync.lib"; fi
    if [ -n "${VMM_WOW64:-}" ]; then faces="$faces i386:i686-pc-windows-gnu:libvmmate_rtlsync.a"; fi
    for f in $faces; do
      face=${f%%:*}; rest=${f#*:}; triple=${rest%%:*}; lib=${rest#*:}
      (cd "$ROOT" && cargo rustc -q -p vmmate-rtlsync --release --target "$triple"         --crate-type staticlib --features ntdll) || exit 1
      ntdll_rust_lib "$TARGET/$triple/release/$lib" "libvmmate_rtlsync-$face.a" "$face" || exit 1
    done
  fi
  # vmmate-vkrec (crates/vmmate-vkrec: VMMATE_VK_BATCH, default off) as an aarch64-apple-darwin staticlib
  # for winevulkan.so (UNIX_LIBS) and an arm64ec one for winevulkan.dll's ARM64X link
  # (arm64ec_EXTRADLLFLAGS), once its lane patch winevulkan-vmmate-vkrec is in the tree. The Makefile has no
  # dependency on them: a changed library removes the built winevulkan so make relinks it.
  if [ -f "$SRC/dlls/winevulkan/vmmate_vkrec.h" ]; then
    mkdir -p "$BUILD/dlls/winevulkan"
    (cd "$ROOT" && cargo rustc -q -p vmmate-vkrec --release --target aarch64-apple-darwin \
      --crate-type staticlib --features unix,panic-handler) || exit 1
    if ! cmp -s "$TARGET/aarch64-apple-darwin/release/libvmmate_vkrec.a" "$BUILD/dlls/winevulkan/libvmmate_vkrec-unix.a"; then
      cp "$TARGET/aarch64-apple-darwin/release/libvmmate_vkrec.a" "$BUILD/dlls/winevulkan/libvmmate_vkrec-unix.a" || exit 1
      rm -f "$BUILD"/dlls/winevulkan/winevulkan.so
    fi
    if [ -n "${VMM_ARM64EC:-}" ]; then
      (cd "$ROOT" && cargo rustc -q -p vmmate-vkrec --release --target arm64ec-pc-windows-msvc \
        --crate-type staticlib --features pe,panic-handler) || exit 1
      if ! cmp -s "$TARGET/arm64ec-pc-windows-msvc/release/vmmate_vkrec.lib" "$BUILD/dlls/winevulkan/libvmmate_vkrec-arm64ec.a"; then
        cp "$TARGET/arm64ec-pc-windows-msvc/release/vmmate_vkrec.lib" "$BUILD/dlls/winevulkan/libvmmate_vkrec-arm64ec.a" || exit 1
        rm -f "$BUILD"/dlls/winevulkan/*-windows/winevulkan.dll
      fi
    fi
  fi
  # vmmate-heap (crates/vmmate-heap, default on for 64-bit with VMMATE_HEAP=0 kill switch; 32-bit VMMATE_HEAP=1) as a PE staticlib per ntdll.dll face, once its
  # lane patch ntdll-vmmate-heap is in the tree (dlls/ntdll/Makefile.in links dlls/ntdll/libvmmate_heap-<face>.a).
  # The Makefile has no dependency on them: a changed library removes the built ntdll.dll so make relinks it.
  if [ -f "$SRC/dlls/ntdll/vmmate_heap.c" ]; then
    mkdir -p "$BUILD/dlls/ntdll"
    faces="aarch64:aarch64-pc-windows-gnullvm:libvmmate_heap.a"
    if [ -n "${VMM_ARM64EC:-}" ]; then faces="$faces arm64ec:arm64ec-pc-windows-msvc:vmmate_heap.lib"; fi
    if [ -n "${VMM_WOW64:-}" ]; then faces="$faces i386:i686-pc-windows-gnu:libvmmate_heap.a"; fi
    for f in $faces; do
      face=${f%%:*}; rest=${f#*:}; triple=${rest%%:*}; lib=${rest#*:}
      (cd "$ROOT" && cargo rustc -q -p vmmate-heap --release --target "$triple" --crate-type staticlib --features ntdll) || exit 1
      ntdll_rust_lib "$TARGET/$triple/release/$lib" "libvmmate_heap-$face.a" "$face" || exit 1
    done
  fi
  rustc_ver=$(rustc --version 2>/dev/null | head -1 || echo unknown)
  rust_drop=
  if [ "$DROP_NATIVE" = 1 ]; then rust_drop=1; fi
  rust_args=(
    --meta "rustc_version=$rustc_ver"
    --flag "VMM_WOW64=${VMM_WOW64:+1}"
    --flag "VMM_ARM64EC=${VMM_ARM64EC:+1}"
    --flag "VMM_TEB_TSD=${VMM_TEB_TSD:+1}"
    --flag "VMM_LANE_PATCHES=${VMM_LANE_PATCHES:+1}"
    --flag "VMM_DROP_NATIVE=$rust_drop"
    --hash "ntmem_ntdll=$BUILD/dlls/ntdll/libvmmate_ntmem.a"
    --hash "ntmem_server=$BUILD/server/libvmmate_ntmem.a"
    --hash "vmmate-server=$TARGET/aarch64-apple-darwin/release/vmmate-server"
    --hash "vmmate-carrier=$TARGET/aarch64-apple-darwin/release/vmmate-carrier"
    --hash "libvmmate_dnsapi.dylib=$TARGET/aarch64-apple-darwin/release/libvmmate_dnsapi.dylib"
    --hash "libvmmate_gdi.dylib=$TARGET/aarch64-apple-darwin/release/libvmmate_gdi.dylib"
  )
  if [ "$DROP_NATIVE" != 1 ]; then
    rust_args+=(
      --hash "vmmate-ntlm-auth=$TARGET/aarch64-apple-darwin/release/vmmate-ntlm-auth"
      --hash "libvmmate_vkdrv.dylib=$TARGET/aarch64-apple-darwin/release/libvmmate_vkdrv.dylib"
    )
  fi
  if [ -f "$SRC/dlls/ntdll/vmmate_rtlsync.c" ]; then
    rust_args+=(--hash "rtlsync-aarch64=$BUILD/dlls/ntdll/libvmmate_rtlsync-aarch64.a")
    if [ -n "${VMM_ARM64EC:-}" ]; then rust_args+=(--hash "rtlsync-arm64ec=$BUILD/dlls/ntdll/libvmmate_rtlsync-arm64ec.a"); fi
    if [ -n "${VMM_WOW64:-}" ]; then rust_args+=(--hash "rtlsync-i386=$BUILD/dlls/ntdll/libvmmate_rtlsync-i386.a"); fi
  fi
  if [ -f "$SRC/dlls/winevulkan/vmmate_vkrec.h" ]; then
    rust_args+=(--hash "vkrec-unix=$BUILD/dlls/winevulkan/libvmmate_vkrec-unix.a")
    if [ -n "${VMM_ARM64EC:-}" ]; then rust_args+=(--hash "vkrec-arm64ec=$BUILD/dlls/winevulkan/libvmmate_vkrec-arm64ec.a"); fi
  fi
  if [ -f "$SRC/dlls/ntdll/vmmate_heap.c" ]; then
    rust_args+=(--hash "heap-aarch64=$BUILD/dlls/ntdll/libvmmate_heap-aarch64.a")
    if [ -n "${VMM_ARM64EC:-}" ]; then rust_args+=(--hash "heap-arm64ec=$BUILD/dlls/ntdll/libvmmate_heap-arm64ec.a"); fi
    if [ -n "${VMM_WOW64:-}" ]; then rust_args+=(--hash "heap-i386=$BUILD/dlls/ntdll/libvmmate_heap-i386.a"); fi
  fi
  python3 -I "$ES" receipt-write "$BUILD/.vmmate-rust-receipt" --root "$ROOT" "${rust_args[@]}"
  ;;
make)
  if [ -n "${VMM_ARM64EC:-}" ]; then export PATH="$MINGW:$PATH"; fi
  cd "$BUILD"
  rm -f "$BUILD/.vmmate-make-receipt"
  python3 -I "$ES" configure-deps-check --work "$WORK" --build "$BUILD"
  make_mode=full
  if [ $# -gt 0 ]; then make_mode=partial; fi
  link_stamp_sig() { # <out> <lib...>
    local out=$1; shift
    local sig="" f
    [ -f "$out" ] || return 1
    sig=$(shasum -a 256 < "$out" | cut -c1-64)
    for f in "$@"; do
      [ -f "$f" ] || continue
      sig="$sig $(basename "$f"):$(shasum -a 256 < "$f" | cut -c1-64)"
    done
    printf '%s\n' "$sig"
  }
  check_or_clean_linked_out() { # <out> <lib...>
    local out=$1; shift
    local stamp="$out.vmm-link-stamp" cur
    [ -f "$out" ] || { rm -f "$stamp"; return 0; }
    cur=$(link_stamp_sig "$out" "$@") || { rm -f "$out" "$stamp"; return 0; }
    if [ ! -f "$stamp" ] || [ "$(cat "$stamp")" != "$cur" ]; then
      rm -f "$out" "$stamp"
    fi
  }
  write_linked_out_stamp() { # <out> <lib...>
    local out=$1; shift
    [ -f "$out" ] || return 0
    link_stamp_sig "$out" "$@" > "$out.vmm-link-stamp"
  }
  if [ "$make_mode" = full ]; then
    check_or_clean_linked_out dlls/ntdll/ntdll.so dlls/ntdll/libvmmate_ntmem.a
    check_or_clean_linked_out server/wineserver server/libvmmate_ntmem.a
    check_or_clean_linked_out dlls/ntdll/aarch64-windows/ntdll.dll \
      dlls/ntdll/libvmmate_rtlsync-aarch64.a dlls/ntdll/libvmmate_rtlsync-arm64ec.a \
      dlls/ntdll/libvmmate_heap-aarch64.a dlls/ntdll/libvmmate_heap-arm64ec.a
    check_or_clean_linked_out dlls/ntdll/i386-windows/ntdll.dll \
      dlls/ntdll/libvmmate_rtlsync-i386.a dlls/ntdll/libvmmate_heap-i386.a
    check_or_clean_linked_out dlls/winevulkan/winevulkan.so dlls/winevulkan/libvmmate_vkrec-unix.a
    check_or_clean_linked_out dlls/winevulkan/aarch64-windows/winevulkan.dll dlls/winevulkan/libvmmate_vkrec-arm64ec.a
    check_or_clean_linked_out loader/wine loader/main.o loader/wine_info.plist Makefile
  fi
  "$ENGINE_DIR/check-ntmem-link.sh" "$BUILD" --fix > /dev/null
  # the two outputs are always named, so a partial make (explicit targets) relinks them too after --fix
  make -j"$JOBS" "$@" ${1:+dlls/ntdll/ntdll.so server/wineserver} > make.log 2>&1 || { grep -E "error|Error" make.log | head -40; exit 1; }
  rec=$("$ENGINE_DIR/check-ntmem-link.sh" "$BUILD" --record) || { echo "$rec"; exit 1; }
  if [ "$make_mode" = full ]; then
    write_linked_out_stamp dlls/ntdll/ntdll.so dlls/ntdll/libvmmate_ntmem.a
    write_linked_out_stamp server/wineserver server/libvmmate_ntmem.a
    write_linked_out_stamp dlls/ntdll/aarch64-windows/ntdll.dll \
      dlls/ntdll/libvmmate_rtlsync-aarch64.a dlls/ntdll/libvmmate_rtlsync-arm64ec.a \
      dlls/ntdll/libvmmate_heap-aarch64.a dlls/ntdll/libvmmate_heap-arm64ec.a
    write_linked_out_stamp dlls/ntdll/i386-windows/ntdll.dll \
      dlls/ntdll/libvmmate_rtlsync-i386.a dlls/ntdll/libvmmate_heap-i386.a
    write_linked_out_stamp dlls/winevulkan/winevulkan.so dlls/winevulkan/libvmmate_vkrec-unix.a
    write_linked_out_stamp dlls/winevulkan/aarch64-windows/winevulkan.dll dlls/winevulkan/libvmmate_vkrec-arm64ec.a
  fi
  cc=$(sed -n 's/^CC = //p' Makefile); ldf=$(sed -n 's/^WINELOADER_LDFLAGS = //p' Makefile); lf=$(sed -n 's/^LDFLAGS = //p' Makefile)
  # The stage-1 loader runs with ASLR off at 4 GB, where the i386 displacement
  # fold needs its guard (vmmate-x86 jit::addr32_guard: [4 GB, 4 GB + 64 KiB) inaccessible). So stage 1
  # is linked again with every segment 64 KiB higher and a segment VMM_A32GUARD at 4 GB, 64 KiB of
  # zeros with maximum protection none, which nothing can map over before the emulator starts or make
  # accessible later. make's own link stays as loader/wine-base, the layout stage 2 is made from.
  if [ -f loader/wine ] && ! otool -l loader/wine | grep -q "segname VMM_A32GUARD"; then
    cp loader/wine loader/wine-base || exit 1
    segs=$(python3 -I "$ENGINE_DIR/arm64/pagezero.py" layout loader/wine-base 0x10000) || exit 1
    head -c 65536 /dev/zero > loader/a32guard.bin || exit 1
    # shellcheck disable=SC2086 # word-split flag lists
    $cc -o loader/wine.tmp loader/main.o $ldf $lf $segs -Wl,-sectcreate,VMM_A32GUARD,__guard,loader/a32guard.bin \
      -Wl,-segaddr,VMM_A32GUARD,0x100000000 -Wl,-segprot,VMM_A32GUARD,---,--- >> make.log 2>&1 || { echo "wine (a32 guard) link failed (make.log)"; exit 1; }
    { codesign -s - -f loader/wine.tmp 2>> make.log && mv loader/wine.tmp loader/wine; } || { echo "wine (a32 guard) sign failed (make.log)"; exit 1; }
  fi
  # K7e (docs/designs/k7e-two-stage-loader.md): the stage-2 loader, the same objects linked with every
  # segment 4 GB higher and an 8 GB __PAGEZERO (ld caps -pagezero_size at 4 GB: pagezero.py writes it),
  # entered from stage 1 with VMMATE_NT_ON=low_image. Ad hoc signed here; xarch-dev-sign.sh bundles it.
  if [ -f loader/wine ]; then
    base=loader/wine; [ -f loader/wine-base ] && base=loader/wine-base
    need_low=0
    if [ ! -f loader/wine-low ] || [ loader/wine -nt loader/wine-low ] || [ ! -f loader/wine-low.vmm-base-sha256 ]; then
      need_low=1
    else
      want_low_sig="$(shasum -a 256 < "$base" | cut -c1-64) $(shasum -a 256 < loader/wine-low | cut -c1-64)"
      [ "$(cat loader/wine-low.vmm-base-sha256)" = "$want_low_sig" ] || need_low=1
    fi
    if [ "$need_low" = 1 ]; then
      segs=$(python3 -I "$ENGINE_DIR/arm64/pagezero.py" layout "$base") || exit 1
      # shellcheck disable=SC2086 # word-split flag lists
      $cc -o loader/wine-low.tmp loader/main.o $ldf $lf $segs >> make.log 2>&1 || { echo "wine-low link failed (make.log)"; exit 1; }
      python3 -I "$ENGINE_DIR/arm64/pagezero.py" set loader/wine-low.tmp 0x200000000 >> make.log || exit 1
      { codesign -s - -f loader/wine-low.tmp 2>> make.log && mv loader/wine-low.tmp loader/wine-low; } || { echo "wine-low sign failed (make.log)"; exit 1; }
      printf '%s %s\n' "$(shasum -a 256 < "$base" | cut -c1-64)" "$(shasum -a 256 < loader/wine-low | cut -c1-64)" > loader/wine-low.vmm-base-sha256
    fi
    if [ "$make_mode" = full ]; then
      write_linked_out_stamp loader/wine loader/main.o loader/wine_info.plist Makefile
    fi
  fi
  make_args=(
    --meta "mode=$make_mode"
    --work "$WORK"
    --hash "makefile=$BUILD/Makefile"
    --hash "ntmem_ntdll=$BUILD/dlls/ntdll/libvmmate_ntmem.a"
    --hash "ntmem_server=$BUILD/server/libvmmate_ntmem.a"
  )
  if [ -f "$BUILD/include/config.h" ]; then make_args+=(--hash "config_h=$BUILD/include/config.h"); fi
  for pair in \
    "rtlsync-aarch64|$BUILD/dlls/ntdll/libvmmate_rtlsync-aarch64.a" \
    "rtlsync-arm64ec|$BUILD/dlls/ntdll/libvmmate_rtlsync-arm64ec.a" \
    "rtlsync-i386|$BUILD/dlls/ntdll/libvmmate_rtlsync-i386.a" \
    "heap-aarch64|$BUILD/dlls/ntdll/libvmmate_heap-aarch64.a" \
    "heap-arm64ec|$BUILD/dlls/ntdll/libvmmate_heap-arm64ec.a" \
    "heap-i386|$BUILD/dlls/ntdll/libvmmate_heap-i386.a" \
    "vkrec-unix|$BUILD/dlls/winevulkan/libvmmate_vkrec-unix.a" \
    "vkrec-arm64ec|$BUILD/dlls/winevulkan/libvmmate_vkrec-arm64ec.a"; do
    mk_k=${pair%%|*}; mk_p=${pair#*|}
    if [ -f "$mk_p" ]; then make_args+=(--hash "$mk_k=$mk_p"); fi
  done
  for pair in \
    "ntdll.so|$BUILD/dlls/ntdll/ntdll.so" \
    "ntdll.dll-aarch64|$BUILD/dlls/ntdll/aarch64-windows/ntdll.dll" \
    "ntdll.dll-i386|$BUILD/dlls/ntdll/i386-windows/ntdll.dll" \
    "winevulkan.so|$BUILD/dlls/winevulkan/winevulkan.so" \
    "winevulkan.dll-aarch64|$BUILD/dlls/winevulkan/aarch64-windows/winevulkan.dll" \
    "winevulkan.dll-i386|$BUILD/dlls/winevulkan/i386-windows/winevulkan.dll" \
    "wineserver|$BUILD/server/wineserver" \
    "loader-wine|$BUILD/loader/wine" \
    "loader-wine-low|$BUILD/loader/wine-low" \
    "dnsapi.so|$BUILD/dlls/dnsapi/dnsapi.so" \
    "dnsapi.dll-aarch64|$BUILD/dlls/dnsapi/aarch64-windows/dnsapi.dll" \
    "dnsapi.dll-i386|$BUILD/dlls/dnsapi/i386-windows/dnsapi.dll" \
    "winecoreaudio.so|$BUILD/dlls/winecoreaudio.drv/winecoreaudio.so" \
    "winecoreaudio.drv-aarch64|$BUILD/dlls/winecoreaudio.drv/aarch64-windows/winecoreaudio.drv" \
    "winecoreaudio.drv-i386|$BUILD/dlls/winecoreaudio.drv/i386-windows/winecoreaudio.drv" \
    "winedmo.so|$BUILD/dlls/winedmo/winedmo.so" \
    "winedmo.dll-aarch64|$BUILD/dlls/winedmo/aarch64-windows/winedmo.dll" \
    "winedmo.dll-i386|$BUILD/dlls/winedmo/i386-windows/winedmo.dll"; do
    mk_k=${pair%%|*}; mk_p=${pair#*|}
    if [ -f "$mk_p" ]; then make_args+=(--content-hash "$mk_k=$mk_p"); fi
  done
  python3 -I "$ES" configure-deps-check --work "$WORK" --build "$BUILD"
  python3 -I "$ES" receipt-write "$BUILD/.vmmate-make-receipt" --root "$ROOT" "${make_args[@]}"
  echo "make ok: ${*:-all}"
  ;;
install)
  python3 -I "$ES" configure-deps-check --work "$WORK" --build "$BUILD"
  # make install writes to configure's --prefix: the engine name is fixed at configure time.
  grep -qxF "prefix = $PREFIX" "$BUILD/Makefile" || { echo "$BUILD was configured for another engine: $(grep '^prefix = ' "$BUILD/Makefile")" >&2; exit 1; }
  { [ -e "$DEST" ] || [ -L "$DEST" ]; } && [ -z "${REINSTALL:-}" ] && { echo "destination exists: $DEST (REINSTALL=1 to replace)" >&2; exit 1; }
  if [ -n "${REINSTALL:-}" ]; then
    case "$DEST" in "$HOME"/.vmmate/engines/wine-arm64-*|"$HOME"/.vmmate/engines/wine-arm64x-*) rm -rf "$DEST" ;; *) exit 1 ;; esac
  fi
  dest_populated=0
  if [ -L "$DEST" ] || [ -L "$DEST/Wine.app" ] || [ -L "$PREFIX" ]; then
    dest_populated=1
  elif [ -e "$DEST" ]; then
    if [ ! -d "$DEST" ] || [ -n "$(ls -A "$DEST" 2>/dev/null)" ]; then
      dest_populated=1
    fi
  fi
  "$ENGINE_DIR/check-ntmem-link.sh" "$BUILD" > /dev/null || { "$ENGINE_DIR/check-ntmem-link.sh" "$BUILD"; exit 1; }
  cd "$BUILD" && make install > install.log 2>&1 || { tail -20 install.log; exit 1; }
  sign_wineserver "$PREFIX/bin/wineserver" || { echo "wineserver: hardened-runtime signing failed" >&2; exit 1; }
  install -m 755 "$TARGET/aarch64-apple-darwin/release/vmmate-server" "$PREFIX/bin/vmmate-server"
  dns="$TARGET/aarch64-apple-darwin/release/libvmmate_dnsapi.dylib"
  dns_u="$PREFIX/lib/wine/aarch64-unix"
  for f in "$dns" "$dns_u/dnsapi.so" "$PREFIX/lib/wine/aarch64-windows/dnsapi.dll" \
    ${VMM_WOW64:+"$PREFIX/lib/wine/i386-windows/dnsapi.dll"}; do
    [ -f "$f" ] && [ -s "$f" ] && [ ! -L "$f" ] || { echo "missing or invalid DNS product: $f" >&2; exit 1; }
  done
  if [ -e "$dns_u/dnsapi_wine.so" ] || [ -L "$dns_u/dnsapi_wine.so" ] || cmp -s "$dns" "$dns_u/dnsapi.so"; then
    echo "install: refusing to replace an existing DNS driver or fallback" >&2; exit 1
  fi
  dns_exports=$(nm -gU "$dns")
  for table in __wine_unix_call_funcs __wine_unix_call_wow64_funcs; do
    grep -q " _$table\$" <<<"$dns_exports" || { echo "dnsapi: missing $table" >&2; exit 1; }
  done
  dns_imports=$(nm -u "$dns")
  if grep -Eq '(^|[[:space:]])_+res(_|$)' <<<"$dns_imports"; then
    echo "dnsapi: Rust driver imports the C resolver" >&2; exit 1
  fi
  mv "$dns_u/dnsapi.so" "$dns_u/dnsapi_wine.so"
  install -m 755 "$dns" "$dns_u/dnsapi.so"
  codesign -v --strict "$dns_u/dnsapi.so"
  if [ "$DROP_NATIVE" != 1 ]; then
    # vmmate's NTLM helper, which msv1_0 starts from <prefix>/bin in place of Samba's ntlm_auth (crates/vmmate-ntlm)
    install -m 755 "$TARGET/aarch64-apple-darwin/release/vmmate-ntlm-auth" "$PREFIX/bin/vmmate-ntlm-auth"
  fi
  # vmmate's GDI engine (crates/vmmate-gdi, LGPL): win32u.so (engine/patches 0216/0217) dlopen()s
  # libvmmate_gdi.dylib from its own directory under VMMATE_GDI=1 / VMMATE_GDI_DC=1; without the file those
  # switches do nothing. Built by the rust step; ad-hoc linker-signed like the unix modules beside it.
  gdi_dylib="$TARGET/aarch64-apple-darwin/release/libvmmate_gdi.dylib"
  [ -f "$gdi_dylib" ] || { echo "no $gdi_dylib (run the rust step)" >&2; exit 1; }
  rm -f "$PREFIX/lib/wine/aarch64-unix/libvmmate_gdi.dylib"
  install -m 755 "$gdi_dylib" "$PREFIX/lib/wine/aarch64-unix/libvmmate_gdi.dylib"
  codesign -v --strict "$PREFIX/lib/wine/aarch64-unix/libvmmate_gdi.dylib" || exit 1
  if [ "$DROP_NATIVE" != 1 ]; then
    # vmmate's Vulkan driver interposer (crates/vmmate-vkdrv, licence class own; docs/designs/gl43-plan.md §5.1a):
    # win32u.so opens it in place of libMoltenVK.dylib when the controller sets CX_LIBVULKAN (every native launch
    # by default; VMMATE_VK_LAYER=0 off); it opens libMoltenVK.dylib from this same directory. Nothing in Wine changes.
    vkdrv_dylib="$TARGET/aarch64-apple-darwin/release/libvmmate_vkdrv.dylib"
    [ -f "$vkdrv_dylib" ] || { echo "no $vkdrv_dylib (run the rust step)" >&2; exit 1; }
    rm -f "$PREFIX/lib/wine/aarch64-unix/libvmmate_vkdrv.dylib"
    install -m 755 "$vkdrv_dylib" "$PREFIX/lib/wine/aarch64-unix/libvmmate_vkdrv.dylib"
    codesign -v --strict "$PREFIX/lib/wine/aarch64-unix/libvmmate_vkdrv.dylib" || exit 1
  fi
  # VMMATE_NT_FAULT=1: vmmate-nt's fault rules + dispatch are the default where
  # patches-arm64ec/0014-0015 are in; "VMMATE_NT_FAULT": "0" in the manifest opts back into Wine's C.
  # VMMATE_NT_SUSPEND=1, VMMATE_NT_CONTEXT=1 (K6g): the SIGUSR1/SIGQUIT order and the thread
  # context views in Rust (K6/K6d); winetest boards on/off equal (same crashes/timeouts, failure deltas are
  # timing flakes), verify board 0 mismatches. "0" in the manifest (or the environment) is Wine's C again.
  if grep -q '^PE_ARCHS = .*i386' "$BUILD/Makefile"; then
    cat > "$PREFIX/../vmmate-engine.json" <<JSON
{"name":"$ENGINE_NAME","arch":"arm64","pe_archs":["arm64ec","aarch64","i386"],"x86_64":"vmmate_x64.dll (Wow64\\\\amd64), else Wine's xtajit64.dll stub","i386":"xtajit.dll (Wow64\\\\x86); needs the entitled loader (low 4 GB)","source":"crossover-sources-26.3.0 (LGPL, Wine 11.0 + CodeWeavers patches) + vmmate patches + patches-arm64 + patches-arm64ec + vmmate-ntmem + vmmate-server, native aarch64-apple-darwin unix side + ARM64X (arm64ec+aarch64) + i386 (WoW64) PE side, built by vmmate (dev, phase 7)","env":{"WINEMSYNC":"1","VMMATE_PAGE_4K":"1","VMMATE_NT_FAULT":"1","VMMATE_NT_SUSPEND":"1","VMMATE_NT_CONTEXT":"1"}}
JSON
  elif grep -q '^PE_ARCHS = .*arm64ec' "$BUILD/Makefile"; then
    cat > "$PREFIX/../vmmate-engine.json" <<JSON
{"name":"$ENGINE_NAME","arch":"arm64","pe_archs":["arm64ec","aarch64"],"x86_64":"vmmate_x64.dll (Wow64\\\\amd64), else Wine's xtajit64.dll stub","source":"crossover-sources-26.3.0 (LGPL, Wine 11.0 + CodeWeavers patches) + vmmate patches 0002-0048 + patches-arm64 + patches-arm64ec + vmmate-ntmem + vmmate-server, native aarch64-apple-darwin unix side + ARM64X (arm64ec+aarch64) PE side, built by vmmate (dev, phase 3)","env":{"WINEMSYNC":"1","VMMATE_NT_FAULT":"1","VMMATE_NT_SUSPEND":"1","VMMATE_NT_CONTEXT":"1"}}
JSON
  else
    cat > "$PREFIX/../vmmate-engine.json" <<JSON
{"name":"$ENGINE_NAME","arch":"arm64","source":"crossover-sources-26.3.0 (LGPL, Wine 11.0 + CodeWeavers patches) + vmmate patches 0002-0048 + patches-arm64 + vmmate-ntmem + vmmate-server, native aarch64-apple-darwin unix side + aarch64-windows PE side, built by vmmate (dev, phase 2)","env":{"WINEMSYNC":"1"}}
JSON
  fi
  # The engine build number (docs/designs/no-bottles.md §3.2 A4): a monotonically increasing integer
  # in engine/BUILD (raise it whenever an engine change lands on main). Per-title profiles are scoped
  # to ranges of it (`engines`); the controller reads Contents/Resources/BUILD (absent: 0).
  build_no=$(tr -d '[:space:]' < "$ENGINE_DIR/BUILD" 2>/dev/null)
  case "$build_no" in ''|*[!0-9]*) echo "engine/BUILD must hold one decimal number" >&2; exit 1 ;; esac
  printf '%s\n' "$build_no" > "$PREFIX/../BUILD"
  # A lane engine (built with engine/patches-lane, VMM_LANE_PATCHES=1) carries a stamp that
  # scripts/package.sh refuses: lane engines are never packaged. The stamps in <work>/patched outlive a
  # merge that moves the lane patches into engine/patches: such a work tree needs a fresh tree to make a
  # packageable engine.
  rm -f "$PREFIX/../vmmate-lane-engine.txt"
  if ls "$WORK/patched"/lane-* >/dev/null 2>&1; then
    { echo "vmmate lane engine: built with lane patches (never packaged; scripts/package.sh refuses it)"
      (cd "$WORK/patched" && ls lane-*); } > "$PREFIX/../vmmate-lane-engine.txt"
  fi
  write_carriers || exit 1
  linked_args=(
    --linked "lib/wine/aarch64-unix/ntdll.so=$BUILD/dlls/ntdll/libvmmate_ntmem.a"
    --linked "bin/wineserver=$BUILD/server/libvmmate_ntmem.a"
  )
  for pair in \
    "lib/wine/aarch64-windows/ntdll.dll|$BUILD/dlls/ntdll/libvmmate_rtlsync-aarch64.a" \
    "lib/wine/aarch64-windows/ntdll.dll|$BUILD/dlls/ntdll/libvmmate_rtlsync-arm64ec.a" \
    "lib/wine/i386-windows/ntdll.dll|$BUILD/dlls/ntdll/libvmmate_rtlsync-i386.a" \
    "lib/wine/aarch64-windows/ntdll.dll|$BUILD/dlls/ntdll/libvmmate_heap-aarch64.a" \
    "lib/wine/aarch64-windows/ntdll.dll|$BUILD/dlls/ntdll/libvmmate_heap-arm64ec.a" \
    "lib/wine/i386-windows/ntdll.dll|$BUILD/dlls/ntdll/libvmmate_heap-i386.a" \
    "lib/wine/aarch64-unix/winevulkan.so|$BUILD/dlls/winevulkan/libvmmate_vkrec-unix.a" \
    "lib/wine/aarch64-windows/winevulkan.dll|$BUILD/dlls/winevulkan/libvmmate_vkrec-arm64ec.a"; do
    rel=${pair%%|*}; lib=${pair#*|}
    if [ -f "$PREFIX/$rel" ] && [ -f "$lib" ]; then
      linked_args+=(--linked "$rel=$lib")
    fi
  done
  inst_drop=
  if [ "$DROP_NATIVE" = 1 ]; then inst_drop=1; fi
  wi_flag_lines=$(python3 -I "$ES" receipt-check \
    --root "$ROOT" \
    --work "$WORK" \
    --src "$SRC" \
    --build "$BUILD" \
    --prefix "$PREFIX" \
    --target "$TARGET" \
    --dest-populated="$dest_populated" \
    --env-wow64="${VMM_WOW64:+1}" \
    --env-arm64ec="${VMM_ARM64EC:+1}" \
    --env-teb-tsd="${VMM_TEB_TSD:+1}" \
    --env-lane-patches="${VMM_LANE_PATCHES:+1}" \
    --env-winemac="${VMM_WINEMAC:+1}" \
    --env-pe-march="${VMM_PE_MARCH-armv8.4-a+norcpc}" \
    --env-drop-native="$inst_drop")
  wi_flags=()
  while IFS= read -r fl; do
    [ -n "$fl" ] && wi_flags+=(--flag "$fl")
  done <<< "$wi_flag_lines"
  wi_crates=(
    --crate vmmate-ntmem --crate vmmate-server --crate vmmate-carrier-tool
    --crate vmmate-gdi --crate vmmate-rtlsync --crate vmmate-vkrec --crate vmmate-heap --crate vmmate-dnsapi
  )
  if [ "$DROP_NATIVE" != 1 ]; then
    wi_crates+=(--crate vmmate-ntlm --crate vmmate-vkdrv)
  fi
  wi_products=()
  if [ -f "$BUILD/loader/wine-low" ]; then
    wi_products+=(--product "loader-wine-low=$BUILD/loader/wine-low")
  fi
  python3 -I "$ES" record "$DEST/Wine.app" --component wine-install --root "$ROOT" \
    --all --work "$WORK" \
    "${wi_crates[@]}" \
    "${linked_args[@]}" \
    ${wi_products[@]+"${wi_products[@]}"} \
    "${wi_flags[@]}"
  echo "installed at $DEST"
  ;;
deps)
  # Verified isolated arm64 FreeType, libpng, and GnuTLS closures next to the unix modules (the
  # sandbox cannot read /opt/homebrew; dyld finds leaf names through @loader_path rpaths). Prepared
  # independently via engine/arm64/deps.py from $DEPS_CACHE (never live /opt/homebrew), verified
  # against engine/deps-arm64-extra.sha256 and engine/deps-arm64.sha256, rewritten to @rpath IDs
  # and @loader_path links, ad-hoc signed, audited by check-loads.py, and stamped.
  if [ -n "${VMM_OWN_CRYPTO:-}" ]; then
    echo "deps: VMM_OWN_CRYPTO=1 is unsupported (unpinned local crypto builds are rejected)" >&2
    exit 1
  fi
  U="$PREFIX/lib/wine/aarch64-unix"
  for retired in libnettle.8.dylib libhogweed.6.dylib; do
    if [ -e "$U/$retired" ] || [ -L "$U/$retired" ]; then
      echo "deps: stale Nettle ABI at $U/$retired; install into a fresh engine first" >&2
      exit 1
    fi
  done
  if [ -z "${VMM_VULKAN:-}" ] && { [ -e "$U/libMoltenVK.dylib" ] || [ -L "$U/libMoltenVK.dylib" ]; }; then
    echo "deps: $U/libMoltenVK.dylib already exists without VMM_VULKAN=1 (refusing to remove it; rerun with VMM_VULKAN=1 or install fresh)" >&2
    exit 1
  fi
  deps_stage_parent=$(mktemp -d "$WORK/deps-stage.XXXXXX")
  trap 'rm -rf "$deps_stage_parent"' EXIT
  deps_stage="$deps_stage_parent/prepared"
  python3 -I "$ENGINE_DIR/arm64/deps.py" prepare "$DEPS_CACHE" "$deps_stage"
  deps_files=()
  tp_args=()
  bundle_staged_closure "$deps_stage/lib" deps-arm64-extra.sha256 libfreetype.6.dylib
  otool -L "$U/libfreetype.6.dylib" | grep -v /usr/lib
  bundle_staged_closure "$deps_stage/lib" deps-arm64.sha256 libgnutls.30.dylib
  echo "GnuTLS bundled: $(grep -v '^#' "$ENGINE_DIR/deps-arm64.sha256" | awk 'NF {print $2}' | tr '\n' ' ')"
  # Vulkan (VMM_VULKAN=1): the pinned universal libMoltenVK.dylib (engine/deps.sha256, Gcenx),
  # for winevulkan.so (SONAME_LIBVULKAN) and Wine's D3D11 on Vulkan. Its embedded signature is
  # invalid in both slices (modified after signing), which Rosetta tolerates but an arm64 process
  # does not: dyld's page validation SIGKILLs the (entitled) loader in vulkan_init_once
  # ("Code Signature Invalid ... Invalid Page", 2026-10-15). So: the arm64 slice only (lipo),
  # ad-hoc signed, checked with codesign --strict, installed under a new inode, and all before
  # xarch-dev-sign.sh, which re-signs it with the loader's identity when passed as an extra
  # argument (library validation in the entitled process). Source: the pinned file kept in
  # ~/.vmmate/cache/deps/libMoltenVK-<sha256 prefix>.dylib, or read from VMM_MOLTENVK when
  # its sha256 matches engine/deps.sha256 (no Rosetta engine fallback).
  if [ -n "${VMM_VULKAN:-}" ]; then
    pin=$(grep '  libMoltenVK.dylib$' "$ENGINE_DIR/deps.sha256" | cut -c1-64)
    [ -n "$pin" ] || { echo "deps: missing libMoltenVK.dylib pin in engine/deps.sha256" >&2; exit 1; }
    mvk="${VMM_MOLTENVK:-$HOME/.vmmate/cache/deps/libMoltenVK-${pin:0:16}.dylib}"
    mvk_snap="$deps_stage_parent/libMoltenVK.src.dylib"
    rm -f "$mvk_snap"
    if [ ! -f "$mvk" ] || [ -L "$mvk" ] || ! install -m 600 "$mvk" "$mvk_snap" \
      || [ "$(shasum -a 256 < "$mvk_snap" | cut -c1-64)" != "$pin" ]; then
      rm -f "$mvk_snap"
      echo "no libMoltenVK.dylib matching engine/deps.sha256 (put the pinned Gcenx build at $mvk or set VMM_MOLTENVK)" >&2
      exit 1
    fi
    tmp="$deps_stage_parent/libMoltenVK.arm64.dylib"
    rm -f "$tmp"; lipo "$mvk_snap" -thin arm64 -output "$tmp"; rm -f "$mvk_snap"
    install_name_tool -id @rpath/libMoltenVK.dylib "$tmp" 2>/dev/null
    mvk_id=$(otool -D "$tmp" | sed -n '2p')
    [ "$mvk_id" = "@rpath/libMoltenVK.dylib" ] || { echo "deps: libMoltenVK.dylib id is '$mvk_id', expected '@rpath/libMoltenVK.dylib'" >&2; exit 1; }
    codesign -s - -f "$tmp"
    codesign -v --strict "$tmp"
    rm -f "$U/libMoltenVK.dylib"; install -m 644 "$tmp" "$U/libMoltenVK.dylib"; rm -f "$tmp"
    codesign -v --strict "$U/libMoltenVK.dylib"
    deps_files+=(lib/wine/aarch64-unix/libMoltenVK.dylib)
    tp_args+=(--third-party "libMoltenVK.dylib=deps.sha256:$pin:$(dep_version libMoltenVK.dylib)")
    echo "libMoltenVK.dylib (arm64 slice of pinned ${pin:0:16}, ad-hoc signed) installed"
  fi
  python3 -I "$ENGINE_DIR/arm64/check-loads.py" "$DEST/Wine.app"
  python3 -I "$ES" record "$DEST/Wine.app" --component deps --root "$ROOT" \
    --flag "VMM_OWN_CRYPTO=" --flag "VMM_VULKAN=${VMM_VULKAN:+1}" \
    "${tp_args[@]}" "${deps_files[@]}"
  ;;
gnutls-pins)
  # Standalone diagnostic: prints engine/deps-arm64.sha256 lines for what live Homebrew currently
  # has installed (never called by configure or deps).
  seen=" "
  todo=("$(cd /opt/homebrew/opt/gnutls/lib && pwd -P)/libgnutls.30.dylib")
  while [ ${#todo[@]} -gt 0 ]; do
    f=${todo[0]}; todo=("${todo[@]:1}")
    case "$seen" in *" $f "*) continue ;; esac
    seen="$seen$f "
    echo "$(shasum -a 256 < "$f" | cut -c1-64)  $(basename "$f")"
    while IFS= read -r d; do
      [ -n "$d" ] || continue
      case "$d" in
        /opt/homebrew/*) todo+=("$(cd "$(dirname "$d")" && pwd -P)/$(basename "$d")") ;;
      esac
    done <<< "$(macho_nonsystem_loads "$f")"
  done
  ;;
winemagic)
  # VMMate's display driver, native: aarch64-unix/winemagic.so (LGPL glue) + libvmmate_display.dylib (the core it loads) + aarch64-windows/winemagic.drv
  # (ARM64X on the ARM64EC engine, so emulated x86-64 GUI processes load it as well).
  if grep -q '^PE_ARCHS = .*arm64ec' "$BUILD/Makefile"; then wm_arch=arm64x; else wm_arch=arm64; fi
  WINEMAGIC_ARCH=$wm_arch WINEMAGIC_CFLAGS="-DWINE_USER_SHARED_DATA_ADDR=0x7f7ffe0000" \
  WINEMAGIC_PE_CFLAGS="${VMM_TEB_TSD:+-DWINE_ARM64_TEB_TSD }-DWINE_USER_SHARED_DATA_ADDR=0x7f7ffe0000" \
    "$ENGINE_DIR/winemagic/build.sh" "$BUILD" "$SRC" "$DEST/Wine.app"
  # with the TSD reads (VMM_TEB_TSD=1) our PE modules must not touch x18 at all
  if [ -n "${VMM_TEB_TSD:-}" ]; then
    "$ENGINE_DIR/../scripts/arm64-x18-audit.sh" "$PREFIX/lib/wine/aarch64-windows/winemagic.drv"
  fi
  write_carriers || exit 1
  record_carriers || exit 1
  python3 -I "$ENGINE_DIR/arm64/check-loads.py" "$DEST/Wine.app"
  ;;
media)
  # vmmate's Media Foundation codec layer (docs/designs/mfplat-rust.md): the vmmmedia call gate
  # (aarch64-unix/vmmmedia.so + ARM64X/i386 vmmmedia.dll) in the engine, and vmmate_media.dll for
  # the PE targets in target/<triple>/release, which the controller installs into environments.
  [ -n "${VMM_WOW64:-}" ] || { echo "media needs the WoW64 engine (VMM_WOW64=1)" >&2; exit 1; }
  "$ENGINE_DIR/media/build.sh" "$BUILD" "$SRC" "$DEST/Wine.app"
  write_carriers || exit 1
  record_carriers || exit 1
  python3 -I "$ENGINE_DIR/arm64/check-loads.py" "$DEST/Wine.app"
  ;;
hello)
  # tests/engine/arm64_{hello,x18}.c -> <work>/*.exe: plain Windows ARM64 binaries (no CRT, 64K
  # section alignment: see the 16K-page blocker), linked against this build's kernel32 import library.
  # emu_fault_hook.exe + emu_fault_hook_host.dylib: the emulator fault hook (patches-arm64ec/0005),
  # run as DYLD_INSERT_LIBRARIES=<work>/emu_fault_hook_host.dylib wine <work>/emu_fault_hook.exe.
  for t in arm64_hello arm64_x18 emu_fault_hook arm64_low_layout; do
    "$LLVM/clang" --target=aarch64-windows -O2 -nostdlib -fuse-ld=lld --no-default-config \
      -Wl,-entry:entry -Wl,-subsystem:console -Wl,-align:0x10000,-driver -o "$WORK/$t.exe" \
      "$ENGINE_DIR/../tests/engine/$t.c" -I"$BUILD/include" -I"$SRC/include" -I"$SRC/include/msvcrt" \
      "$BUILD/dlls/kernel32/aarch64-windows/libkernel32.a"
    echo "built $WORK/$t.exe"
  done
  /usr/bin/clang -arch arm64 -O2 -dynamiclib -o "$WORK/emu_fault_hook_host.dylib" "$ENGINE_DIR/../tests/engine/emu_fault_hook_host.c"
  echo "built $WORK/emu_fault_hook_host.dylib"
  if [ -n "${VMM_ARM64EC:-}" ]; then
    # The x86-64 milestone: an ordinary mingw (UCRT) console program; its code runs in the emulator.
    "$MINGW/x86_64-w64-mingw32-clang" -O2 -D_WIN32_WINNT=0x0a00 -o "$WORK/arm64ec_x64_hello.exe" "$ENGINE_DIR/../tests/engine/arm64ec_x64_hello.c"
    # Phase 4: RaiseException from x64 code continued by a VEH (patches-arm64ec/0006), and an x64
    # GUI round trip (x64 window procedure <- native controls; --stay keeps it open).
    "$MINGW/x86_64-w64-mingw32-clang" -O2 -o "$WORK/arm64ec_x64_raise.exe" "$ENGINE_DIR/../tests/engine/arm64ec_x64_raise.c"
    "$MINGW/x86_64-w64-mingw32-clang" -O2 -o "$WORK/arm64ec_x64_gui.exe" "$ENGINE_DIR/../tests/engine/arm64ec_x64_gui.c" -luser32 -lgdi32
    # Phase 5: frame-based SEH through x64 frames (OutputDebugString, a C++ throw; patches-arm64ec/0009).
    "$MINGW/x86_64-w64-mingw32-clang++" -O1 -static -o "$WORK/arm64ec_x64_seh.exe" "$ENGINE_DIR/../tests/engine/arm64ec_x64_seh.cpp"
    echo "built $WORK/arm64ec_x64_hello.exe arm64ec_x64_raise.exe arm64ec_x64_gui.exe arm64ec_x64_seh.exe"
  fi
  if [ -n "${VMM_WOW64:-}" ]; then
    # Phase 5: a 32-bit console program (WoW64 through the x86-32 emulator DLL).
    "$MINGW/i686-w64-mingw32-clang" -O2 -D_WIN32_WINNT=0x0a00 -o "$WORK/arm64_wow64_hello.exe" "$ENGINE_DIR/../tests/engine/arm64_wow64_hello.c"
    echo "built $WORK/arm64_wow64_hello.exe"
  fi
  ;;
carriers)
  [ -d "$PREFIX/lib/wine/aarch64-windows" ] || { echo "no engine at $DEST" >&2; exit 1; }
  write_carriers || exit 1
  record_carriers || exit 1
  python3 -I "$ENGINE_DIR/arm64/check-loads.py" "$DEST/Wine.app"
  ;;
sign-wineserver)
  [ -f "$PREFIX/bin/wineserver" ] || { echo "no engine at $DEST" >&2; exit 1; }
  sign_wineserver "$PREFIX/bin/wineserver" || { echo "wineserver: hardened-runtime signing failed" >&2; exit 1; }
  # Recorded under its own re-sign component so wine-install's metadata and linked-library records stay intact.
  python3 -I "$ES" record "$DEST/Wine.app" --component wine-install-sign --root "$ENGINE_DIR/.." bin/wineserver
  echo "signed $PREFIX/bin/wineserver (adhoc, runtime)"
  ;;
*) echo "unknown step $step" >&2; exit 1 ;;
esac
