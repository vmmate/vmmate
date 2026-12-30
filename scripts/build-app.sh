#!/usr/bin/env bash
# Build everything the vmmate command needs beside an engine, the way a release builds it
# (scripts/package.sh, build step): the controller and its helper programs for the Mac, the Windows
# helpers and Direct3D files, our replacements of Windows modules, the font set and ICU.
#
# Usage:
#   scripts/build-app.sh [--engine <Wine.app>]   default: ~/.vmmate/engines/wine-arm64x-wow-dev/Wine.app
#   scripts/build-app.sh --self-test             the build list here is the release's list
#
# Everything goes into the Cargo target folder, except the fonts (~/.vmmate/fonts/vmmate-1, downloaded
# and checked by scripts/fetch-fonts.py) and ICU (~/.vmmate/icu/78.3, fetched and built by
# scripts/fetch-icu.py). engine/build-public.sh --check names the tools it needs.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
PKG="$ROOT/scripts/package.sh"
HOST=aarch64-apple-darwin
A64=aarch64-pc-windows-gnullvm
X64=x86_64-pc-windows-gnu
X86=i686-pc-windows-gnu
ENGINE="$HOME/.vmmate/engines/wine-arm64x-wow-dev/Wine.app"

say() { printf '==> %s\n' "$*"; }
die() { printf 'build-app.sh: %s\n' "$*" >&2; exit 1; }
# a list package.sh ships (WIN_A64, WIN_X64, WIN_X86, GLUE_MODULES), read from its text
shipped() {
  local v
  v=$(sed -n "s/^$1=\"\([^\"]*\)\".*/\1/p" "$PKG")
  [ -n "$v" ] || die "no $1 in scripts/package.sh"
  printf '%s\n' "$v"
}

self_test() {
  python3 -I - "$ROOT" <<'PY'
import os, re, sys
root = sys.argv[1]
read = lambda p: open(os.path.join(root, p), encoding="utf-8").read()
m = re.search(r"^step_build\(\) \{\n(.*?)^\}\n", read("scripts/package.sh"), re.S | re.M)
if not m:
    sys.exit("build-app.sh: no step_build in scripts/package.sh")
def parts(text):
    text = "\n".join(l for l in text.splitlines() if not l.lstrip().startswith("#"))
    return set(re.findall(r"(?<!\S)-p ([a-z][\w-]*)", text)) | set(re.findall(r"build-[a-z0-9-]+\.(?:sh|py)", text))
# only a release needs these: its test app, the update-key test, the menu bar app, the engine step's own tool
release_only = {"vmmate-fixture", "vmmate-update", "vmmate-statusbar", "vmmate-carrier-tool"}
engine = read("engine/build-public.sh")
in_engine = {c for l in re.findall(r"for crate in ([^;]*);", engine) for c in l.split()}
missing = parts(m.group(1)) - parts(read("scripts/build-app.sh")) - in_engine - release_only
if missing:
    sys.exit("build-app.sh: the release also builds: " + ", ".join(sorted(missing)))
print("ok public build list = release build list")
PY
}

while [ $# -gt 0 ]; do
  case "$1" in
    --engine) [ $# -ge 2 ] || die "--engine needs a path"; ENGINE=$2; shift 2 ;;
    --self-test) self_test; exit ;;
    -h|--help) sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown option: $1 (try --help)" ;;
  esac
done

[ -d "$ENGINE/Contents/Resources/wine/lib/wine/aarch64-windows" ] \
  || die "no engine at $ENGINE (build it first with engine/build-public.sh, or pass --engine <Wine.app>)"
ENGINE=$(cd "$ENGINE" && pwd)
LLVM_MINGW=$("$ROOT/engine/install-llvm-mingw.sh" --verify 2>/dev/null) \
  || die "no llvm-mingw compiler (engine/build-public.sh installs it)"
cd "$ROOT"
TARGET=${CARGO_TARGET_DIR:-$ROOT/target}
case "$TARGET" in /*) ;; *) TARGET="$ROOT/$TARGET" ;; esac
export CARGO_TARGET_DIR="$TARGET"
. "$ROOT/engine/macos-floor.sh"
[ -z "${MACOS_FLOOR:-}" ] || export MACOSX_DEPLOYMENT_TARGET="$MACOS_FLOOR"

say "Mac programs"
cargo build --release --target "$HOST" -p vmmate -p vmmate-present
cargo build --release --target "$HOST" -p vmmate-input --bin vmmate-pads
cargo build --release --target "$HOST" -p vmmate-filepanel
cargo build --release --target "$HOST" -p vmmate-fontmetrics
cargo build --release --target "$HOST" -p vmmate-warm

say "Windows helpers"
for t in "$X64" "$X86"; do
  cargo build --release -p vmmate-helper --target "$t"
  cargo rustc --release -p vmmate-capture --target "$t" --crate-type cdylib
  cargo rustc --release -p vmmate-media --target "$t" --crate-type cdylib
  cargo rustc --release -p vmmate-mci --target "$t" --crate-type cdylib
done
cargo rustc --release -p vmmate-coremsg --target "$X64" --crate-type cdylib
cargo rustc --release -p vmmate-uianimation --target "$X64" --crate-type cdylib
cargo rustc --release -p vmmate-dcomp --target "$X64" --crate-type cdylib
engine/media/build-forwarders.sh "$TARGET/$X64/release" "$TARGET/$X86/release"
PATH="$LLVM_MINGW:$PATH" cargo build --release --target "$A64" -p vmmate-helper
PATH="$LLVM_MINGW:$PATH" cargo rustc --release --target "$A64" -p vmmate-capture --crate-type cdylib
VMM_LLVM_MINGW_BIN="$LLVM_MINGW" scripts/build-engine-services.sh

say "Direct3D"
scripts/build-d3d.sh x86_64
scripts/build-d3d.sh i686
scripts/build-d3d.sh aarch64

say "Windows modules"
while IFS=$'\t' read -r m crate faces _; do
  case "$m" in ''|'#'*) continue ;; esac
  python3 -I scripts/build-module.py "$m" --crate "$crate" --faces "$faces" --engine "$ENGINE" \
    --out "$TARGET/$HOST/modules/$m" | tail -1
done < scripts/rust-modules.tsv
for m in $(shipped GLUE_MODULES); do
  python3 -I scripts/build-module.py "$m" --engine "$ENGINE" --out "$TARGET/glue-modules/$m" --beside-helpers | tail -1
done

say "fonts"
python3 -I scripts/fetch-fonts.py

say "ICU"
python3 -I scripts/fetch-icu.py

missing=0
for spec in "$A64:WIN_A64" "$X64:WIN_X64" "$X86:WIN_X86"; do
  for f in $(shipped "${spec#*:}"); do
    [ -f "$TARGET/${spec%%:*}/release/$f" ] || { echo "missing: ${spec%%:*}/release/$f" >&2; missing=1; }
  done
done
[ "$missing" = 0 ] || die "a Windows part was not built"
echo "Done. The command is $TARGET/$HOST/release/vmmate"
