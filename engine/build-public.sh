#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Build a native Apple Silicon WoW64 engine from a clean public copy of the repository by running
# the project's own build scripts in order, with resumable input-hashed step markers.
#
# Usage:
#   engine/build-public.sh [--check] [--from <step>] [--work <dir>] [--name <engine name>]
#
# Steps (in order):
#   toolchain, deps-fetch, moltenvk,
#   source, tools, patch, configure, rust, make, install, deps, winemagic, media,
#   audio, ffmpeg, ffmpeg-glue, xtajit, own-libs, carriers
#
# A finished step runs again only when a file it uses changed; every step after it then runs too.
#
# Never uses sudo and never installs Homebrew packages or Rust toolchains itself.
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/../scripts/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate

ENGINE_DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$ENGINE_DIR/.." && pwd)

DEFAULT_WORK="$HOME/.vmmate/work/engine-build"
DEFAULT_NAME="wine-arm64x-wow-dev"
DEFAULT_DEPS_CACHE="$HOME/.vmmate/cache/engine-deps-v2"

# Estimate only: Wine source + build tree + Rust target/ across 5 targets + FFmpeg + toolchains
# and caches + installed engine typically need ~45-60 GiB during a fresh build.
REQUIRED_DISK_GIB=60

STEPS=(
  toolchain
  deps-fetch
  moltenvk
  source
  tools
  patch
  configure
  rust
  make
  install
  deps
  winemagic
  media
  audio
  ffmpeg
  ffmpeg-glue
  xtajit
  own-libs
  carriers
)

CHECK_ONLY=0
FROM_STEP=""
WORK="$DEFAULT_WORK"
ENGINE_NAME="$DEFAULT_NAME"

redact_home() {
  local s=$1 h=${HOME:-}
  if [ -n "$h" ] && [ "$h" != "/" ]; then
    h="${h%/}"
    s="${s//$h/~}"
  fi
  printf '%s' "$s"
}

die() {
  printf 'build-public.sh: %s\n' "$(redact_home "$*")" >&2
  exit 1
}

usage() {
  cat <<'EOF'
Usage:
  engine/build-public.sh [--check] [--from <step>] [--work <dir>] [--name <engine name>]

Options:
  --check              Verify prerequisites only; make no changes.
  --from <step>        Start at <step> and re-run it and all later steps (ignoring markers).
  --work <dir>         Build work directory (default: ~/.vmmate/work/engine-build).
  --name <engine name> Destination engine name under ~/.vmmate/engines/, wine-arm64x-<something>
                       (default: wine-arm64x-wow-dev, discovered automatically by the controller).
  -h, --help           Show this help.

Steps:
  toolchain, deps-fetch, moltenvk, source, tools, patch, configure, rust,
  make, install, deps, winemagic, media, audio, ffmpeg, ffmpeg-glue, xtajit, own-libs, carriers
EOF
}

is_valid_step() {
  local want=$1 s
  for s in "${STEPS[@]}"; do
    [ "$s" = "$want" ] && return 0
  done
  return 1
}

while [ $# -gt 0 ]; do
  case "$1" in
    --check)
      CHECK_ONLY=1
      shift
      ;;
    --from)
      [ $# -ge 2 ] || die "--from requires a step name"
      FROM_STEP=$2
      shift 2
      ;;
    --from=*)
      FROM_STEP=${1#--from=}
      shift
      ;;
    --work)
      [ $# -ge 2 ] || die "--work requires a directory"
      WORK=$2
      shift 2
      ;;
    --work=*)
      WORK=${1#--work=}
      shift
      ;;
    --name)
      [ $# -ge 2 ] || die "--name requires an engine name"
      ENGINE_NAME=$2
      shift 2
      ;;
    --name=*)
      ENGINE_NAME=${1#--name=}
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown option: $1 (try --help)"
      ;;
  esac
done

if [ -n "$FROM_STEP" ] && ! is_valid_step "$FROM_STEP"; then
  die "unknown step '$FROM_STEP' (valid: ${STEPS[*]})"
fi

case "$ENGINE_NAME" in
  ""|.|..|*/*|*[[:space:]]*)
    die "invalid --name '$ENGINE_NAME' (must be a single directory name without slashes or whitespace)"
    ;;
  wine-arm64x-?*) ;;
  *)
    die "invalid --name '$ENGINE_NAME' (must start with wine-arm64x-)"
    ;;
esac

# Read MACOS_FLOOR from engine/macos-floor.sh without mutating anything.
read_macos_floor() {
  local floor
  floor=$(
    # shellcheck disable=SC1091
    . "$ENGINE_DIR/macos-floor.sh"
    printf '%s\n' "${MACOS_FLOOR:-}"
  )
  [ -n "$floor" ] || die "could not read MACOS_FLOOR from engine/macos-floor.sh"
  printf '%s\n' "$floor"
}

# Read pinned Rust channel from rust-toolchain.toml.
read_rust_channel() {
  local ch=""
  if [ -f "$ROOT/rust-toolchain.toml" ]; then
    ch=$(sed -n 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$ROOT/rust-toolchain.toml" | head -n 1)
  fi
  printf '%s\n' "${ch:-stable}"
}

# Compare dotted numeric versions: returns 0 if $1 >= $2.
ver_ge() {
  local a=$1 b=$2 a1 a2 a3 b1 b2 b3
  IFS=. read -r a1 a2 a3 <<< "$a"
  IFS=. read -r b1 b2 b3 <<< "$b"
  a1=${a1:-0}; a2=${a2:-0}; a3=${a3:-0}
  b1=${b1:-0}; b2=${b2:-0}; b3=${b3:-0}
  case "$a1$a2$a3$b1$b2$b3" in
    *[!0-9]*) return 1 ;;
  esac
  if [ "$a1" -ne "$b1" ]; then [ "$a1" -gt "$b1" ]; return $?; fi
  if [ "$a2" -ne "$b2" ]; then [ "$a2" -gt "$b2" ]; return $?; fi
  [ "$a3" -ge "$b3" ]
}

# Find nearest existing ancestor of a path (so --check never creates directories).
existing_ancestor() {
  local p=$1 parent
  case "$p" in
    /*) ;;
    *) p="$(pwd)/$p" ;;
  esac
  while [ ! -e "$p" ]; do
    parent=$(dirname "$p")
    [ "$parent" != "$p" ] || break
    p=$parent
  done
  printf '%s\n' "$p"
}

check_prereqs() {
  local missing=0
  local floor rust_ch os_name os_arch mac_ver
  local clang_line sdk_ver bison_ver llvm_ver gpg_ver py_ver py_path
  local rust_targets_out target disk_dir free_kib free_gib need_kib
  local mingw_x64 mingw_i686 stable_lld stable_llvm

  ok_line() { printf 'OK       %s\n' "$1"; }
  miss_line() { printf 'MISSING  %s — fix: %s\n' "$1" "$2"; missing=$((missing + 1)); }

  floor=$(read_macos_floor)
  rust_ch=$(read_rust_channel)

  # 1. Apple Silicon
  os_name=$(uname -s 2>/dev/null || echo unknown)
  os_arch=$(uname -m 2>/dev/null || echo unknown)
  if [ "$os_name" = "Darwin" ] && [ "$os_arch" = "arm64" ]; then
    ok_line "Apple Silicon ($os_arch $os_name)"
  else
    miss_line "Apple Silicon (found $os_arch $os_name)" "run on an Apple Silicon Mac (M1 or newer)"
  fi

  # 2. macOS version >= engine/macos-floor.sh MACOS_FLOOR
  mac_ver=$(sw_vers -productVersion 2>/dev/null || echo 0.0)
  if ver_ge "$mac_ver" "$floor"; then
    ok_line "macOS version ($mac_ver >= floor $floor)"
  else
    miss_line "macOS version ($mac_ver < floor $floor)" "upgrade macOS to $floor or newer"
  fi

  # 3. Xcode Command Line Tools (full Xcode.app is NOT required for the engine build: no step calls
  #    xcodebuild, actool, xcrun metal, or notarytool; only /usr/bin/clang, make, flex, otool, lipo,
  #    install_name_tool, nm, codesign, and the macOS SDK headers/frameworks are used).
  if xcode-select -p >/dev/null 2>&1 \
    && [ -x /usr/bin/clang ] \
    && clang_line=$(/usr/bin/clang --version 2>/dev/null | head -n 1) \
    && sdk_ver=$(xcrun --show-sdk-version 2>/dev/null) \
    && [ -n "$sdk_ver" ]; then
    ok_line "Xcode Command Line Tools ($clang_line, macOS SDK $sdk_ver)"
  else
    miss_line "Xcode Command Line Tools (full Xcode not required)" "xcode-select --install"
  fi

  # 4. Homebrew bison 3.x (keg-only at /opt/homebrew/opt/bison/bin; engine/build-arm64.sh:101)
  if [ -x /opt/homebrew/opt/bison/bin/bison ]; then
    bison_ver=$(/opt/homebrew/opt/bison/bin/bison --version 2>/dev/null | head -n 1 | awk '{print $NF}')
    if ver_ge "${bison_ver:-0.0}" "3.0"; then
      ok_line "Homebrew bison 3.x ($bison_ver at /opt/homebrew/opt/bison/bin/bison)"
    else
      miss_line "Homebrew bison 3.x (found ${bison_ver:-unknown})" "brew upgrade bison"
    fi
  else
    miss_line "Homebrew bison 3.x (/opt/homebrew/opt/bison/bin/bison)" "brew install bison"
  fi

  # 5. Homebrew llvm (keg-only at /opt/homebrew/opt/llvm/bin; engine/winemagic/build.sh:50,70 & engine/media/build.sh:27,59)
  if [ -x /opt/homebrew/opt/llvm/bin/llvm-strip ] && [ -x /opt/homebrew/opt/llvm/bin/clang ]; then
    llvm_ver=$(/opt/homebrew/opt/llvm/bin/clang --version 2>/dev/null | head -n 1)
    ok_line "Homebrew llvm ($llvm_ver at /opt/homebrew/opt/llvm/bin)"
  else
    miss_line "Homebrew llvm (/opt/homebrew/opt/llvm/bin)" "brew install llvm"
  fi

  # 6. Homebrew gpg (engine/media/ffmpeg/build.sh:38,40 verifies ffmpeg-7.1.6.tar.xz.asc)
  if command -v gpg >/dev/null 2>&1; then
    gpg_ver=$(gpg --version 2>/dev/null | head -n 1)
    ok_line "gpg ($gpg_ver)"
  elif [ -x /opt/homebrew/bin/gpg ]; then
    miss_line "gpg (installed in /opt/homebrew/bin but not on PATH)" 'eval "$(/opt/homebrew/bin/brew shellenv)"'
  else
    miss_line "gpg" "brew install gnupg"
  fi

  # 7. Homebrew mingw-w64 (engine/media/build.sh:68-69, engine/media/build-forwarders.sh:28, .cargo/config.toml:1-2,10-11)
  mingw_x64=$(command -v x86_64-w64-mingw32-gcc 2>/dev/null || true)
  mingw_i686=$(command -v i686-w64-mingw32-gcc 2>/dev/null || true)
  if [ -n "$mingw_x64" ] && [ -n "$mingw_i686" ]; then
    ok_line "Homebrew mingw-w64 (x86_64/i686-w64-mingw32-gcc)"
  elif [ -x /opt/homebrew/bin/x86_64-w64-mingw32-gcc ] && [ -x /opt/homebrew/bin/i686-w64-mingw32-gcc ]; then
    miss_line "Homebrew mingw-w64 (installed in /opt/homebrew/bin but not on PATH)" 'eval "$(/opt/homebrew/bin/brew shellenv)"'
  else
    miss_line "Homebrew mingw-w64 (x86_64/i686-w64-mingw32-gcc)" "brew install mingw-w64"
  fi

  # 8. python3 >= 3.11 (deps.py uses 3.9+, but crates/vmmate-xtajit/build.sh:303,320,327,385 calls
  #    scripts/check-build-flags.py whose line 55 unconditionally imports stdlib tomllib from 3.11+)
  py_path=$(command -v python3 2>/dev/null || true)
  if [ -n "$py_path" ]; then
    py_ver=$(python3 -I -c 'import sys; print("{}.{}.{}".format(*sys.version_info[:3]))' 2>/dev/null || echo 0.0.0)
    if ver_ge "$py_ver" "3.11" && python3 -I -c 'import tomllib' >/dev/null 2>&1; then
      ok_line "python3 >= 3.11 ($py_ver at $py_path, tomllib ok)"
    else
      miss_line "python3 >= 3.11 with tomllib (found $py_ver at $py_path; scripts/check-build-flags.py imports tomllib)" \
        'brew install python && eval "$(/opt/homebrew/bin/brew shellenv)"'
    fi
  else
    miss_line "python3 >= 3.11" "brew install python"
  fi

  # 9. Rustup + ~/.cargo/bin/cargo (hardcoded in build-audio.sh, winemagic/build.sh, media/build.sh, xtajit/build.sh, pgo.sh)
  if command -v rustup >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
    ok_line "rustup and ~/.cargo/bin/cargo"
  else
    miss_line "rustup and ~/.cargo/bin/cargo" "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
  fi

  # 10. Pinned Rust toolchain from rust-toolchain.toml (no nightly and no rust-src are used by the engine build)
  if command -v rustup >/dev/null 2>&1 \
    && rustup toolchain list 2>/dev/null | grep -qE "^${rust_ch}(-| |$)"; then
    ok_line "Rust toolchain $rust_ch (from rust-toolchain.toml)"
  else
    miss_line "Rust toolchain $rust_ch (from rust-toolchain.toml)" \
      "rustup toolchain install $rust_ch --component clippy --component rustfmt"
  fi

  # 11. Rust stable toolchain for engine/build-arm64.sh tools (lines 99, 226-227 hardcode stable-aarch64-apple-darwin)
  stable_lld="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/lib/rustlib/aarch64-apple-darwin/bin/rust-lld"
  stable_llvm="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/lib/libLLVM.dylib"
  if [ -x "$stable_lld" ] && [ -f "$stable_llvm" ]; then
    ok_line "Rust stable toolchain (rust-lld for engine/build-arm64.sh tools)"
  else
    miss_line "Rust stable toolchain (rust-lld for engine/build-arm64.sh tools)" "rustup toolchain install stable"
  fi

  # 12. Rust targets used by the engine build scripts (all on the pinned toolchain):
  #   aarch64-apple-darwin        : build-arm64.sh rust, winemagic, media, build-audio.sh, xtajit
  #   aarch64-pc-windows-gnullvm  : build-arm64.sh rust (vmmate-rtlsync, vmmate-heap), media (vmmate-media)
  #   arm64ec-pc-windows-msvc     : build-arm64.sh rust (vmmate-rtlsync, vmmate-vkrec, vmmate-heap)
  #   i686-pc-windows-gnu         : build-arm64.sh rust (vmmate-rtlsync, vmmate-heap), media (vmmate-media)
  #   x86_64-pc-windows-gnu       : media (vmmate-media)
  rust_targets_out=""
  if command -v rustup >/dev/null 2>&1; then
    rust_targets_out=$(rustup target list --toolchain "$rust_ch" --installed 2>/dev/null || true)
  fi
  for target in \
    aarch64-apple-darwin \
    aarch64-pc-windows-gnullvm \
    arm64ec-pc-windows-msvc \
    i686-pc-windows-gnu \
    x86_64-pc-windows-gnu; do
    if printf '%s\n' "$rust_targets_out" | grep -qx "$target"; then
      ok_line "Rust target $target (toolchain $rust_ch)"
    else
      miss_line "Rust target $target (toolchain $rust_ch)" \
        "rustup target add --toolchain $rust_ch $target"
    fi
  done

  # 13. Free disk space (>= 60 GiB estimate on the volume holding --work)
  disk_dir=$(existing_ancestor "$WORK")
  free_kib=$(df -Pk "$disk_dir" 2>/dev/null | awk 'NR == 2 { print $4 }')
  need_kib=$((REQUIRED_DISK_GIB * 1024 * 1024))
  if [ -n "$free_kib" ] && [ "$free_kib" -ge "$need_kib" ]; then
    free_gib=$((free_kib / 1024 / 1024))
    ok_line "free disk space (${free_gib} GiB free >= ${REQUIRED_DISK_GIB} GiB estimate on $(redact_home "$disk_dir"))"
  else
    free_gib=$(( ${free_kib:-0} / 1024 / 1024 ))
    miss_line "free disk space (${free_gib} GiB free < ${REQUIRED_DISK_GIB} GiB estimate on $(redact_home "$disk_dir"))" \
      "free at least ${REQUIRED_DISK_GIB} GiB on $(redact_home "$disk_dir") or pass --work <dir on a volume with >= ${REQUIRED_DISK_GIB} GiB free>"
  fi

  return "$missing"
}

# The files a step uses, relative to the repository. Documents (*.md) never count.
step_inputs() {
  case "$1" in
    toolchain) echo engine/install-llvm-mingw.sh ;;
    deps-fetch) echo engine/arm64/deps.py ;;
    moltenvk) echo engine/fetch-moltenvk.sh engine/deps.sha256 ;;
    source|patch) echo engine/fetch-source.sh engine/patch-series.sh engine/patches engine/patches-arm64 engine/patches-arm64ec ;;
    tools) echo engine/build-arm64.sh ;;
    *) echo engine crates scripts third_party profiles .cargo Cargo.toml Cargo.lock rust-toolchain.toml ;;
  esac
}

# SHA-256 over the paths and contents of the given files and folders.
hash_inputs() {
  python3 -I - "$ROOT" "$@" <<'PY'
import hashlib, os, sys

root = sys.argv[1]
files = []
for rel in sys.argv[2:]:
    top = os.path.join(root, rel)
    if os.path.isfile(top):
        files.append(top)
    for d, dirs, names in os.walk(top):
        dirs[:] = [x for x in dirs if x not in ("target", "__pycache__", ".git")]
        files += [os.path.join(d, n) for n in names if not n.endswith((".md", ".pyc", ".DS_Store"))]
h = hashlib.sha256()
for p in sorted(files):
    h.update(os.path.relpath(p, root).encode("utf-8", "surrogateescape") + b"\0")
    if os.path.islink(p):
        h.update(b"link:" + os.readlink(p).encode("utf-8", "surrogateescape"))
    else:
        with open(p, "rb") as f:
            h.update(hashlib.sha256(f.read()).digest())
print(h.hexdigest())
PY
}

# Read FFmpeg VERSION and SHA256 directly from engine/media/ffmpeg/build.sh.
read_ffmpeg_pin() {
  local ff_script="$ENGINE_DIR/media/ffmpeg/build.sh"
  FF_VERSION=$(sed -n 's/^VERSION=//p' "$ff_script" | head -n 1)
  FF_SHA256=$(sed -n 's/^SHA256=//p' "$ff_script" | head -n 1)
  [ -n "$FF_VERSION" ] && [ -n "$FF_SHA256" ] || die "could not read VERSION/SHA256 from engine/media/ffmpeg/build.sh"
}

download_verified_ffmpeg() {
  local cache_dir="$HOME/.vmmate/cache"
  local tar_name="ffmpeg-${FF_VERSION}.tar.xz"
  local tar_path="$cache_dir/$tar_name"
  local asc_path="${tar_path}.asc"
  local base_url="https://ffmpeg.org/releases"
  local part got

  mkdir -p "$cache_dir"

  if [ -f "$tar_path" ] && [ ! -L "$tar_path" ]; then
    got=$(shasum -a 256 < "$tar_path" | awk '{print $1}')
    [ "$got" = "$FF_SHA256" ] || die "existing $tar_path sha256 mismatch (got $got, expected $FF_SHA256); remove or fix it first"
  else
    [ ! -L "$tar_path" ] || die "refusing symlink at $tar_path"
    part="$tar_path.part.$$"
    rm -f "$part"
    if ! curl -fsSL --proto '=https' --proto-redir '=https' -o "$part" "$base_url/$tar_name"; then
      rm -f "$part"
      die "failed to download $base_url/$tar_name"
    fi
    got=$(shasum -a 256 < "$part" | awk '{print $1}')
    if [ "$got" != "$FF_SHA256" ]; then
      rm -f "$part"
      die "downloaded $tar_name sha256 mismatch (got $got, expected $FF_SHA256)"
    fi
    mv "$part" "$tar_path"
  fi

  if [ ! -f "$asc_path" ] || [ ! -s "$asc_path" ]; then
    [ ! -L "$asc_path" ] || die "refusing symlink at $asc_path"
    part="$asc_path.part.$$"
    rm -f "$part"
    if ! curl -fsSL --proto '=https' --proto-redir '=https' -o "$part" "$base_url/${tar_name}.asc"; then
      rm -f "$part"
      die "failed to download $base_url/${tar_name}.asc"
    fi
    mv "$part" "$asc_path"
  fi
}

if [ "$CHECK_ONLY" -eq 1 ]; then
  if check_prereqs; then
    exit 0
  else
    exit 1
  fi
fi

# Full build: run --check first and stop on any MISSING requirement.
if ! check_prereqs; then
  die "missing prerequisites above; install them and re-run"
fi

# engine/build-arm64.sh:295 refuses whitespace in $WORK (autoconf/make also breaks on spaces in build paths).
case "$WORK" in
  *[[:space:]]*)
    die "--work path must not contain whitespace (engine/build-arm64.sh configure rejects it): $WORK"
    ;;
esac

mkdir -p "$WORK"
WORK=$(cd "$WORK" && pwd)
DEPS_CACHE="${VMM_ARM64_DEPS:-$DEFAULT_DEPS_CACHE}"
DEST="$HOME/.vmmate/engines/$ENGINE_NAME"
PREFIX="$DEST/Wine.app/Contents/Resources/wine"
MINGW_BIN="$HOME/.vmmate/toolchains/llvm-mingw-$(sed -n 's/^VER=//p' "$ENGINE_DIR/install-llvm-mingw.sh")/bin"
MARKER_DIR="$WORK/.public-build-markers"
mkdir -p "$MARKER_DIR"

MACOS_FLOOR=$(read_macos_floor)
HASHED_INPUTS="" HASHED_VALUE=""
ORIG_PATH="$PATH"
BUILD_PATH="$MINGW_BIN:$WORK/tools/bin:/opt/homebrew/opt/bison/bin:$ORIG_PATH:/opt/homebrew/opt/llvm/bin"

step_hash() {
  local step=$1 inputs
  inputs=$(step_inputs "$step")
  if [ "$inputs" != "$HASHED_INPUTS" ]; then
    # shellcheck disable=SC2086
    HASHED_VALUE=$(hash_inputs $inputs)
    HASHED_INPUTS=$inputs
  fi
  printf 'step=%s\ninputs=%s\nengine=%s\nwork=%s\ndeps_cache=%s\nmacos_floor=%s\n' \
    "$step" "$HASHED_VALUE" "$ENGINE_NAME" "$WORK" "$DEPS_CACHE" "$MACOS_FLOOR" \
    | shasum -a 256 | awk '{print $1}'
}

marker_matches() {
  local step=$1 mf="$MARKER_DIR/$1.sha256" want
  [ -f "$mf" ] || return 1
  # an engine that was moved or deleted is installed again
  [ "$step" != install ] || [ -d "$DEST/Wine.app" ] || return 1
  want=$(step_hash "$step")
  [ "$(cat "$mf" 2>/dev/null)" = "$want" ]
}

write_marker() {
  local step=$1 mf="$MARKER_DIR/$1.sha256" tmp="$MARKER_DIR/.$1.sha256.$$"
  step_hash "$step" > "$tmp"
  mv "$tmp" "$mf"
}

# Forget <step> and everything after it, so that a build stopped half-way never skips a later step
# that was finished with older files.
drop_markers_from() {
  local s seen=0
  for s in "${STEPS[@]}"; do
    [ "$s" != "$1" ] || seen=1
    [ "$seen" = 0 ] || rm -f "$MARKER_DIR/$s.sha256"
  done
}

series_digest() { python3 -I "$ENGINE_DIR/arm64/engine-stamp.py" series-digest "$@"; }

# A Wine tree takes each patch once and in order. When a patch changed, or patching stopped half-way,
# remove the tree and its build folder; both are this script's own. Returns 0 when it removed them.
remove_outdated_source() {
  local want got=""
  [ -d "$WORK/patched" ] && [ -n "$(ls -A "$WORK/patched")" ] || return 1
  want=$(series_digest --engine-dir "$ENGINE_DIR") || die "could not read the patch series"
  got=$(series_digest --patched "$WORK/patched" 2>/dev/null) || got=""
  [ "$want" != "$got" ] || return 1
  [ -f "$MARKER_DIR/source.started" ] \
    || die "$WORK holds a Wine tree this script did not make; pass another --work folder"
  printf 'info     the Wine patches changed or were applied only in part: starting from fresh source\n'
  rm -rf "$WORK/cx" "$WORK/patched" "$WORK/build"
}

run_arm64_step() {
  local sub=$1 use_build_path=${2:-0} reinstall=${3:-0}
  local path_val="$ORIG_PATH"
  if [ "$use_build_path" -eq 1 ]; then
    path_val="$BUILD_PATH"
  fi
  if [ "$reinstall" -eq 1 ]; then
    PATH="$path_val" VMM_ARM64EC=1 VMM_WOW64=1 VMM_VULKAN=1 \
      VMM_ARM64_DEPS="$DEPS_CACHE" ENGINE_NAME="$ENGINE_NAME" REINSTALL=1 \
      "$ENGINE_DIR/build-arm64.sh" "$WORK" "$sub"
  else
    PATH="$path_val" VMM_ARM64EC=1 VMM_WOW64=1 VMM_VULKAN=1 \
      VMM_ARM64_DEPS="$DEPS_CACHE" ENGINE_NAME="$ENGINE_NAME" \
      "$ENGINE_DIR/build-arm64.sh" "$WORK" "$sub"
  fi
}

run_step() {
  local step=$1 do_reinstall=0 pgo_line
  case "$step" in
    toolchain)
      "$ENGINE_DIR/install-llvm-mingw.sh" >/dev/null
      ;;
    deps-fetch)
      python3 -I "$ENGINE_DIR/arm64/deps.py" fetch "$DEPS_CACHE"
      ;;
    moltenvk)
      "$ENGINE_DIR/fetch-moltenvk.sh"
      ;;
    source)
      remove_outdated_source || true
      [ -f "$MARKER_DIR/source.started" ] || [ ! -d "$WORK/cx" ] \
        || die "$WORK/cx was not made by this script; pass another --work folder"
      : > "$MARKER_DIR/source.started"
      run_arm64_step source 0 0
      ;;
    patch)
      if remove_outdated_source; then run_arm64_step source 0 0; fi
      run_arm64_step patch 0 0
      ;;
    tools|configure|rust|deps|media|carriers)
      run_arm64_step "$step" 0 0
      ;;
    make|winemagic)
      run_arm64_step "$step" 1 0
      ;;
    install)
      if [ -e "$DEST" ] || [ -L "$DEST" ]; then
        if [ -n "$FROM_STEP" ] || [ "$(cat "$MARKER_DIR/install.dest" 2>/dev/null)" = "$DEST" ]; then
          do_reinstall=1
        else
          die "$DEST exists and was not built from this work folder. Replace it with --from install, or pass another --name"
        fi
      fi
      printf '%s\n' "$DEST" > "$MARKER_DIR/install.dest"
      run_arm64_step install 1 "$do_reinstall"
      ;;
    audio)
      "$ROOT/scripts/build-audio.sh" "$DEST/Wine.app"
      ;;
    ffmpeg)
      read_ffmpeg_pin
      download_verified_ffmpeg
      MAKE_JOBS="${MAKE_JOBS:-$(sysctl -n hw.ncpu)}" \
        "$ENGINE_DIR/media/ffmpeg/build.sh" \
        "$HOME/.vmmate/cache/ffmpeg-${FF_VERSION}.tar.xz" \
        "$WORK/ffmpeg-out" "$DEST/Wine.app"
      ;;
    ffmpeg-glue)
      "$ENGINE_DIR/media/build-ffmpeg-glue.sh" \
        "$WORK/build" "$WORK/cx/sources/wine" "$WORK/ffmpeg-out" "$DEST/Wine.app"
      ;;
    xtajit)
      # Leave VMMATE_PGO at scripts/pgo.sh's default unless the caller explicitly set it:
      # default uses profiles/pgo/vmmate.profdata automatically when present and matching
      # rustc's LLVM version, and falls back to non-PGO with a warning instead of failing
      # if the profile is absent or rustc's LLVM differs.
      pgo_line=$("$ROOT/scripts/pgo.sh" line 2>/dev/null || echo "unknown")
      printf 'info     xtajit PGO: %s\n' "$pgo_line"
      "$ROOT/crates/vmmate-xtajit/build.sh" "$WORK/build" "$WORK/cx/sources/wine" "$PREFIX/lib/wine"
      "$ROOT/crates/vmmate-xtajit/build.sh" wow "$WORK/build" "$WORK/cx/sources/wine" "$PREFIX/lib/wine"
      ;;
    own-libs)
      # What scripts/package.sh puts into the engine it ships: our GDI library, which win32u.so loads from
      # its own folder, and the Vulkan driver layer beside MoltenVK.
      local crate lib target
      target=${CARGO_TARGET_DIR:-$ROOT/target}
      case "$target" in /*) ;; *) target="$ROOT/$target" ;; esac
      for crate in vmmate-gdi vmmate-vkdrv; do
        lib="lib$(printf '%s' "$crate" | tr - _).dylib"
        (cd "$ROOT" && MACOSX_DEPLOYMENT_TARGET="$MACOS_FLOOR" "$HOME/.cargo/bin/cargo" rustc --release -p "$crate" \
          --target aarch64-apple-darwin --crate-type cdylib -- -C "link-arg=-Wl,-install_name,@rpath/$lib")
        rm -f "$PREFIX/lib/wine/aarch64-unix/$lib"
        install -m 755 "$target/aarch64-apple-darwin/release/$lib" "$PREFIX/lib/wine/aarch64-unix/$lib"
      done
      ;;
    *)
      die "internal error: unhandled step $step"
      ;;
  esac
}

forcing=0
if [ -n "$FROM_STEP" ]; then
  seen_from=0
else
  seen_from=1
fi

for step in "${STEPS[@]}"; do
  if [ "$seen_from" -eq 0 ]; then
    if [ "$step" = "$FROM_STEP" ]; then
      seen_from=1
      forcing=1
    else
      printf 'skip     %s (before --from %s)\n' "$step" "$FROM_STEP"
      continue
    fi
  fi

  if [ "$forcing" -eq 0 ] && marker_matches "$step"; then
    printf 'skip     %s (up to date)\n' "$step"
    continue
  fi

  printf '==> step %s\n' "$step"
  drop_markers_from "$step"
  forcing=1
  run_step "$step"
  write_marker "$step"
done

cat <<EOF

Engine build complete: $(redact_home "$DEST")

What this engine can run as built:
- Ad-hoc signed, 64-bit Windows programs (x86-64 and ARM64) only.
- 32-bit Windows programs (WoW64) require Apple's cross-architecture entitlement
  so the loader can map KUSER_SHARED_DATA below 4 GB. See BUILDING.md for how to
  sign the loader for 32-bit support.
EOF
if [ "$ENGINE_NAME" = "$DEFAULT_NAME" ]; then
  printf -- '- Engine name "%s" is found automatically by the controller.\n' "$ENGINE_NAME"
else
  printf -- '- Select this engine with VMMATE_WINE_APP="%s/Wine.app".\n' "$(redact_home "$DEST")"
fi
printf '\nNext: scripts/build-app.sh builds the vmmate command and its Windows parts.\n'
