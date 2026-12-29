#!/usr/bin/env bash
# scripts/pgo.sh: profile-guided optimisation of the hot native Rust,
# the x86 emulator (vmmate-xtajit, with vmmate-x86 inside it) and the D3D provider
# (vmmate-d3d-ndll), both aarch64-apple-darwin dylibs inside the engine. docs/designs/
# sota-apple-silicon.md section 3.6 and row 14: PGO on top of the release profile's fat LTO and
# codegen-units = 1 (BOLT does not do Mach-O).
#
#   scripts/pgo.sh cargo <cargo args...>  cargo with this build's profile flags and target dir; the
#                                         engine build (crates/vmmate-xtajit/build.sh) builds both
#                                         dylibs through it
#   scripts/pgo.sh dir                    that target dir
#   scripts/pgo.sh line                   one line: "use <profile sha12> (LLVM <v>)" or "off (<why>)"
#   scripts/pgo.sh verify                 the shipped profile matches its sha256 in profiles/pgo/PROVENANCE.md
#   scripts/pgo.sh engine <base> <name>   build both dylibs instrumented and install them into
#                                         ~/.vmmate/engines/<name>, an APFS clone of engine <base> (take heavy-build:
#                                         scripts/with-lock.sh heavy-build scripts/pgo.sh engine ...)
#   scripts/pgo.sh merge [<weight>:<raw>...]
#                                         merge raw profiles (default: every raw/*.profraw, weight 1) into
#                                         ~/.vmmate/pgo/profiles/<stamp>.profdata (+ .llvm), its own file
#   scripts/pgo.sh ship <profdata>        copy a merged profile into profiles/pgo/ (then update PROVENANCE.md)
#   scripts/pgo.sh match [<min %>]        how much of the profile still applies: builds both images instrumented,
#                                         loads each once to dump its (function, CFG hash) table and compares
#                                         (scripts/pgo-match.py); exit 1 under <min %> for xtajit or vmmate_x86
#   scripts/pgo.sh drift                  the share last measured (PROVENANCE.md) and the commits to the
#                                         profiled crates since
#   scripts/pgo.sh status                 the mode a build takes now, and the profile it would use
#
# Modes (VMMATE_PGO). Default (unset): PGO on with the profile checked in at profiles/pgo/vmmate.profdata
# (Optimizer 29 Nov, option A, under the 2026-11-27 rule that correct optimisations default on; this replaces
# the earlier opt-in: the switch is now this versioned file, never a file left in ~/.vmmate).
# When that profile was made by another LLVM than rustc's, or is missing, a default build warns loudly
# and builds without PGO. VMMATE_PGO=use is the strict form (scripts/package.sh builds take it through
# the engine's vmmate-pgo.txt): it fails instead; VMMATE_PGO_PROFILE=<file> uses another merged
# profile (its <file>.llvm names its LLVM). VMMATE_PGO=0 is the kill switch; gen builds instrumented.
# A build reads its profile by path, so a later merge never changes the profile under a running build.
# Each mode has its own target dir (the target dir, and pgo-use-<pin> or pgo-gen-<pin> inside it; CARGO_TARGET_DIR is
# honoured): different rustflags would otherwise rebuild every crate at each switch. A stale profile is
# safe: functions whose code changed since the training lose their counts and are optimised as without
# PGO (no-pgo-warn-mismatch).
#
# Training writes one raw per image and process, <raw>/<image file>-<pid>.profraw, with that process's
# cumulative counts. Wine processes end in _exit or are killed, which skips the runtime's exit write, so gen
# builds (--cfg vmmate_pgo_gen) carry a dump thread that rewrites it every 10 s (temporary file, then rename),
# and xtajit's ProcessTerm rewrites both images once more (crates/vmmate-xtajit/src/pgodump.rs). Merge mode
# (default_%m) is not usable: it reads the file back and the sandbox grants the raw dir for writing only.
# rustc's baked default_%m.profraw only names the dir. Continuous mode (%c, used until 30 Nov) kept the block counts of
# killed processes but recorded no value profiles, so use builds got no indirect-call promotion and no
# memcpy size specialisation. Wine processes never see LLVM_PROFILE_FILE (the controller passes
# only allowlisted engine env), so the pattern is baked. The raw dir (VMMATE_PGO_RAW, default
# /Users/Shared/vmmate-pgo/raw) must be one the environment's sandbox may write: deny-by-default, it
# grants a folder only through VMMATE_X86_HELPER_PROFILE in the controller's environment (policy.rs
# emulator_profile_dir: not a dot folder of the home, not Library, ours, not group-writable), so a
# training run sets VMMATE_X86_HELPER_PROFILE=<raw dir> (~/.vmmate/pgo/raw left no file).
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
if [ -n "${VMMATE_PGO_PROFILE:-}" ]; then
  case "$VMMATE_PGO_PROFILE" in
    /*) ;;
    *) _pgo_cwd=${PWD:-$(pwd)}; VMMATE_PGO_PROFILE="${_pgo_cwd%/}/$VMMATE_PGO_PROFILE" ;;
  esac
  export VMMATE_PGO_PROFILE
fi
ROOT=$(cd "$(dirname "$0")/.." && pwd)
ES="$ROOT/engine/arm64/engine-stamp.py"
TARGET="${CARGO_TARGET_DIR:-${CARGO_BUILD_TARGET_DIR:-$ROOT/target}}"
case "$TARGET" in
  /*) ;;
  *) TARGET="$ROOT/$TARGET" ;;
esac
while [ "$TARGET" != "/" ] && [ "${TARGET%/}" != "$TARGET" ]; do TARGET="${TARGET%/}"; done
export CARGO_TARGET_DIR="$TARGET"
CARGO="$HOME/.cargo/bin/cargo"
PGO=$HOME/.vmmate/pgo
RAW=${VMMATE_PGO_RAW:-/Users/Shared/vmmate-pgo/raw}
SHIPPED=$ROOT/profiles/pgo/vmmate.profdata
TOOLS=$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin
# the LLVM that reads and writes the profiles must be rustc's own (rustup component llvm-tools)
llvm_version() { rustc -vV | sed -n 's/^LLVM version: //p'; }
UNIX=Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix

profile() { echo "${VMMATE_PGO_PROFILE:-$SHIPPED}"; }
# why the profile cannot be used, empty when it can
unusable() {
  local p; p=$(profile)
  [ -f "$p" ] || { echo "no profile $p"; return; }
  [ "$(cat "$p.llvm" 2>/dev/null)" = "$(llvm_version)" ] ||
    echo "$p was made with LLVM $(cat "$p.llvm" 2>/dev/null || echo unknown), rustc's is $(llvm_version): retrain"
}

mode() {
  case "${VMMATE_PGO:-}" in
    gen) echo gen ;;
    0) echo off ;;
    "") if [ -z "$(unusable)" ]; then echo use; else echo off; fi ;;
    use) local why; why=$(unusable)
         [ -z "$why" ] || { echo "VMMATE_PGO=use: $why" >&2; exit 1; }
         echo use ;;
    *) echo "VMMATE_PGO=${VMMATE_PGO}: use, gen, 0 or unset" >&2; exit 2 ;;
  esac
}

line() {
  case "$(mode)" in
    use) local p; p=$(profile); case $p in "$ROOT"/*) p=${p#"$ROOT"/} ;; *) p=$(basename "$p") ;; esac
         echo "use $(shasum -a 256 "$(profile)" | cut -c1-12) (LLVM $(llvm_version), $p)" ;;
    gen) echo "gen (instrumented, raw dir $RAW)" ;;
    off) if [ "${VMMATE_PGO:-}" = 0 ]; then echo "off (VMMATE_PGO=0)"; else echo "off (stale: $(unusable))"; fi ;;
    *) echo "error (VMMATE_PGO=${VMMATE_PGO:-}: $(unusable))" ;;
  esac
}

# cargo's fingerprints do not cover RUSTC_WRAPPER, so a target built before scripts/pgo-rustc.sh (or an
# older version of it) would stay fresh with unpinned crates: the gen and use dirs carry the wrapper's hash.
# The use dir also carries the profile's: cargo fingerprints the -Cprofile-use flag, not the file, so a
# retrained profile at the same path would leave objects optimised with the old one fresh
pin() { shasum -a 256 "$ROOT/scripts/pgo-rustc.sh" | cut -c1-8; }

dir() {
  local m
  m=$(mode)
  case "$m" in
    gen) echo "$TARGET/pgo-gen-$(pin)" ;;
    use) echo "$TARGET/pgo-use-$(pin)-$(shasum -a 256 "$(profile)" | cut -c1-12)" ;;
    off) echo "$TARGET" ;;
  esac
}

canonical_profile() {
  python3 -I -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "$(profile)"
}

toml_string() {
  python3 -I -c 'import json, sys; print(json.dumps(sys.argv[1]))' "$1"
}

# rustflags for aarch64-apple-darwin only: build scripts and proc macros (host, no --target) and the
# Windows targets keep theirs
config() {
  local m p
  m=$(mode)
  case "$m" in
    gen) printf 'target.aarch64-apple-darwin.rustflags=[%s,"--cfg=vmmate_pgo_gen"]' "$(toml_string "-Cprofile-generate=$RAW")" ;;
    use)
      p=$(canonical_profile)
      printf 'target.aarch64-apple-darwin.rustflags=[%s,"-Cllvm-args=-no-pgo-warn-mismatch"]' "$(toml_string "-Cprofile-use=$p")"
      ;;
    off) ;;
  esac
}

check_pgo_env() {
  local m=$1
  [ -z "${CARGO_ENCODED_RUSTFLAGS+x}" ] || { echo "pgo: CARGO_ENCODED_RUSTFLAGS is set; refusing to override required PGO flags (mode=$m)" >&2; exit 2; }
  [ -z "${RUSTFLAGS+x}" ] || { echo "pgo: RUSTFLAGS is set; refusing to override required PGO flags (mode=$m)" >&2; exit 2; }
  [ -z "${CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS+x}" ] || { echo "pgo: CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS is set; refusing to override required PGO flags (mode=$m)" >&2; exit 2; }
  [ -z "${CARGO_BUILD_RUSTFLAGS+x}" ] || { echo "pgo: CARGO_BUILD_RUSTFLAGS is set; refusing to override required PGO flags (mode=$m)" >&2; exit 2; }
  [ -z "${RUSTC:-}" ] || { echo "pgo: RUSTC=$RUSTC is set; PGO builds disallow rustc overrides" >&2; exit 2; }
  [ -z "${CARGO_BUILD_RUSTC:-}" ] || { echo "pgo: CARGO_BUILD_RUSTC=$CARGO_BUILD_RUSTC is set; PGO builds disallow rustc overrides" >&2; exit 2; }
  [ -z "${RUSTC_WRAPPER:-}" ] || { echo "pgo: RUSTC_WRAPPER=$RUSTC_WRAPPER is set; PGO builds use scripts/pgo-rustc.sh" >&2; exit 2; }
  [ -z "${CARGO_BUILD_RUSTC_WRAPPER:-}" ] || { echo "pgo: CARGO_BUILD_RUSTC_WRAPPER=$CARGO_BUILD_RUSTC_WRAPPER is set; PGO builds use scripts/pgo-rustc.sh" >&2; exit 2; }
  [ -z "${RUSTC_WORKSPACE_WRAPPER:-}" ] || { echo "pgo: RUSTC_WORKSPACE_WRAPPER=$RUSTC_WORKSPACE_WRAPPER is set; PGO builds disallow workspace wrappers" >&2; exit 2; }
  [ -z "${CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER:-}" ] || { echo "pgo: CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER=$CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER is set; PGO builds disallow workspace wrappers" >&2; exit 2; }
}

check_pgo_cargo_args() {
  local arg
  for arg in "$@"; do
    case "$arg" in
      --) break ;;
      --config|--config=*)
        echo "pgo: refusing $arg in PGO build" >&2
        exit 2
        ;;
      --target-dir|--target-dir=*)
        echo "pgo: refusing $arg in PGO build (use CARGO_TARGET_DIR)" >&2
        exit 2
        ;;
    esac
  done
}

# gen and use builds pin our crates' -C metadata and verify targeted rustc flags (scripts/pgo-rustc.sh),
# so a new dependency does not rename every symbol and no Cargo override can drop PGO
run_cargo() {
  local m c tdir p
  m=$(mode)
  tdir=$(dir)
  if [ "$m" = off ]; then
    (
      export CARGO_TARGET_DIR="$tdir"
      exec "$CARGO" "$@"
    )
  else
    check_pgo_env "$m"
    check_pgo_cargo_args "$@"
    c=$(config)
    [ -x "$ROOT/scripts/pgo-rustc.sh" ] || { echo "pgo: missing executable $ROOT/scripts/pgo-rustc.sh" >&2; exit 1; }
    # pgo-rustc.sh's collision log covers one cargo run; clear it so it neither grows nor gets rescanned
    find "$tdir" -maxdepth 3 -name pgo-pins.log -delete 2>/dev/null || true
    (
      unset RUSTC CARGO_BUILD_RUSTC CARGO_BUILD_RUSTC_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER \
        VMMATE_PGO_EXPECT_PROFILE VMMATE_PGO_EXPECT_RAW
      export CARGO_TARGET_DIR="$tdir"
      export RUSTC_WRAPPER="$ROOT/scripts/pgo-rustc.sh"
      export RUSTC_WORKSPACE_WRAPPER=""
      export VMMATE_PGO_EXPECT_MODE="$m"
      export VMMATE_PGO_EXPECT_TARGET="aarch64-apple-darwin"
      if [ "$m" = use ]; then
        p=$(canonical_profile)
        export VMMATE_PGO_EXPECT_PROFILE="$p"
      else
        export VMMATE_PGO_EXPECT_RAW="$RAW"
      fi
      exec "$CARGO" --config "$c" "$@"
    )
  fi
}

case "${1:-}" in
cargo)
  shift
  # say which profile a build takes (the train's engine log shows whether PGO was in it); a default
  # build that falls back to no PGO says so loudly
  l=$(line)
  case "$l" in
    "off (stale:"*) printf '\npgo: WARNING: PGO is OFF for this build: %s\npgo: (VMMATE_PGO=use makes this an error; scripts/package.sh refuses such an engine)\n\n' "$(unusable)" >&2 ;;
    *) echo "pgo: $l" >&2 ;;
  esac
  run_cargo "$@"
  ;;
dir)
  dir
  ;;
line)
  line
  ;;
verify)
  [ -f "$SHIPPED" ] || { echo "no $SHIPPED" >&2; exit 1; }
  sum=$(shasum -a 256 "$SHIPPED" | cut -d' ' -f1)
  grep -q "$sum" "$ROOT/profiles/pgo/PROVENANCE.md" || { echo "$SHIPPED (sha256 $sum) is not the one profiles/pgo/PROVENANCE.md records" >&2; exit 1; }
  [ "$(cat "$SHIPPED.llvm")" = "$(sed -n 's/^- LLVM: //p' "$ROOT/profiles/pgo/PROVENANCE.md")" ] ||
    { echo "$SHIPPED.llvm and PROVENANCE.md name different LLVMs" >&2; exit 1; }
  echo "profiles/pgo/vmmate.profdata: sha256 $sum, LLVM $(cat "$SHIPPED.llvm"); PGO: $(line)"
  ;;
engine)
  base=${2:?base engine name}; name=${3:?new engine name}
  src=$HOME/.vmmate/engines/$base; dst=$HOME/.vmmate/engines/$name
  [ -d "$src/$UNIX" ] || { echo "no engine $src" >&2; exit 1; }
  [ -e "$dst" ] && { echo "$dst exists" >&2; exit 1; }
  # the workspace, wherever this is run from (a queue job's dir has no Cargo.toml)
  cd "$ROOT" || exit 1
  export VMMATE_PGO=gen
  run_cargo rustc -q --release -p vmmate-xtajit --target aarch64-apple-darwin --crate-type cdylib \
    -- -C link-arg=-Wl,-install_name,@rpath/xtajit.so
  run_cargo rustc -q --release -p vmmate-d3d-ndll --target aarch64-apple-darwin --crate-type cdylib \
    -- -C link-arg=-Wl,-install_name,@rpath/libvmmate_d3d_ndll.dylib
  out=$(dir)/aarch64-apple-darwin/release
  for f in libvmmate_xtajit.dylib libvmmate_d3d_ndll.dylib; do
    # the release profile strips symbols, so look for the counter section, not ___llvm_profile_runtime
    otool -l "$out/$f" | grep -q __llvm_prf_cnts || { echo "$out/$f is not instrumented" >&2; exit 1; }
  done
  mkdir -p -m 755 "$RAW"
  cp -c -Rp "$src" "$dst"
  pgo_files=()
  # xtajit.so serves both i386 (WoW64) and x86-64 (vmmate_x64.so)
  for so in xtajit.so vmmate_x64.so; do
    if [ ! -L "$dst/$UNIX/$so" ]; then
      install -m 755 "$out/libvmmate_xtajit.dylib" "$dst/$UNIX/$so"
      pgo_files+=("lib/wine/aarch64-unix/$so")
    fi
  done
  install -m 755 "$out/libvmmate_d3d_ndll.dylib" "$dst/$UNIX/libvmmate_d3d_ndll.dylib"
  pgo_files+=(lib/wine/aarch64-unix/libvmmate_d3d_ndll.dylib)
  python3 -I - "$dst/Wine.app/Contents/Resources/vmmate-engine.json" "$name" <<'EOF'
import json, sys
path, name = sys.argv[1:3]
m = json.load(open(path))
m["name"] = name
json.dump(m, open(path, "w"))
EOF
  python3 -I "$ES" record "$dst/Wine.app" --component pgo-gen --root "$ROOT" --pgo gen \
    --flag "VMMATE_PGO=gen" --crate vmmate-xtajit --crate vmmate-d3d-ndll --path scripts/pgo.sh \
    "${pgo_files[@]}"
  echo "instrumented engine $dst: train it with VMMATE_X86_HELPER_PROFILE=$RAW in the controller's environment, then scripts/pgo.sh merge"
  ;;
merge)
  shift
  [ -x "$TOOLS/llvm-profdata" ] || { echo "no llvm-profdata of rustc's LLVM: rustup component add llvm-tools" >&2; exit 1; }
  if [ $# -eq 0 ]; then
    ls "$RAW"/*.profraw >/dev/null 2>&1 || { echo "no raw profiles in $RAW" >&2; exit 1; }
    for f in "$RAW"/*.profraw; do set -- "$@" "1:$f"; done
    move=1
  fi
  in=()
  for a in "$@"; do
    w=${a%%:*}; f=${a#*:}
    [[ $w =~ ^[1-9][0-9]*$ ]] && [ -f "$f" ] || { echo "merge: $a is not <weight>:<raw profile>" >&2; exit 2; }
    in+=("--weighted-input=$w,$f")
  done
  stamp=$(date +%Y%m%d-%H%M%S)
  mkdir -p "$PGO/profiles"
  out=$PGO/profiles/$stamp.profdata
  "$TOOLS/llvm-profdata" merge -o "$out" "${in[@]}"
  llvm_version > "$out.llvm"
  if [ -n "${move:-}" ]; then mkdir -p "$PGO/used/$stamp"; mv "$RAW"/*.profraw "$PGO/used/$stamp/"; fi
  "$TOOLS/llvm-profdata" show "$out" | sed -n '1,4p'
  echo "merged $out (sha256 $(shasum -a 256 "$out" | cut -c1-12)): VMMATE_PGO_PROFILE=$out builds take it; scripts/pgo.sh ship $out puts it into the repo"
  ;;
ship)
  p=${2:?merged profile}
  [ -f "$p" ] && [ -f "$p.llvm" ] || { echo "ship: $p or $p.llvm missing" >&2; exit 1; }
  mkdir -p "$ROOT/profiles/pgo"
  install -m 644 "$p" "$SHIPPED"
  install -m 644 "$p.llvm" "$SHIPPED.llvm"
  echo "shipped $p as profiles/pgo/vmmate.profdata (sha256 $(shasum -a 256 "$SHIPPED" | cut -d' ' -f1)): record it in profiles/pgo/PROVENANCE.md"
  ;;
match)
  cd "$ROOT" || exit 1
  [ -f "$(profile)" ] || { echo "no profile $(profile)" >&2; exit 1; }
  export VMMATE_PGO=gen
  run_cargo rustc -q --release -p vmmate-xtajit --target aarch64-apple-darwin --crate-type cdylib \
    -- -C link-arg=-Wl,-install_name,@rpath/xtajit.so
  run_cargo rustc -q --release -p vmmate-d3d-ndll --target aarch64-apple-darwin --crate-type cdylib \
    -- -C link-arg=-Wl,-install_name,@rpath/libvmmate_d3d_ndll.dylib
  out=$(dir)/aarch64-apple-darwin/release
  t=$(mktemp -d)
  # a plain process, not an environment: LLVM_PROFILE_FILE overrides the baked pattern, and the file is
  # written at exit with every counter zero but every (name, hash) of the image
  for img in xtajit:libvmmate_xtajit.dylib d3d_ndll:libvmmate_d3d_ndll.dylib; do
    LLVM_PROFILE_FILE="$t/${img%%:*}.profraw" python3 -I -c 'import ctypes, sys; ctypes.CDLL(sys.argv[1])' "$out/${img#*:}"
  done
  rc=0
  python3 -I "$ROOT/scripts/pgo-match.py" --profdata "$TOOLS/llvm-profdata" --profile "$(profile)" \
    --image "xtajit=$t/xtajit.profraw" --image "d3d_ndll=$t/d3d_ndll.profraw" ${2:+--min "$2"} || rc=$?
  echo "PGO-MATCH at $(git -C "$ROOT" rev-parse --short=10 HEAD)$(git -C "$ROOT" diff --quiet HEAD -- crates || echo ' (+ uncommitted changes)'), profile $(shasum -a 256 "$(profile)" | cut -c1-12)"
  rm -rf "$t"
  exit $rc
  ;;
drift)
  m=$(sed -n 's/^- Match (\([0-9a-f]*\)): //p' "$ROOT/profiles/pgo/PROVENANCE.md")
  at=$(sed -n 's/^- Match (\([0-9a-f]*\)): .*/\1/p' "$ROOT/profiles/pgo/PROVENANCE.md")
  [ -n "$at" ] || { echo "never measured (scripts/pgo.sh match)"; exit 0; }
  # one line per image: its share at the measured commit and the commits to its own crates since
  for img in "xtajit:vmmate-xtajit" "vmmate_x86:vmmate-x86 vmmate-x86-funcdisc" "d3d_ndll:vmmate-d3d-ndll vmmate-gpucmd vmmate-dxbc"; do
    i=${img%%:*}; s=$(echo "$m" | grep -oE "(^|, )$i [0-9.]+%" | sed 's/^, //') || true
    set -f; d=(); for c in ${img#*:}; do d+=("crates/$c"); done; set +f
    n=$(git -C "$ROOT" rev-list --count "$at..HEAD" -- "${d[@]}" 2>/dev/null || echo "?")
    echo "${s:-$i not measured} at $at; $n commits to ${img#*:} since"
  done
  ;;
status)
  echo "mode $(mode) (VMMATE_PGO=${VMMATE_PGO:-}), target dir $(dir)"
  echo "PGO: $(line)"
  exit 0
  ;;
*)
  sed -n '2,46p' "$0"; exit 2
  ;;
esac
