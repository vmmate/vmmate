#!/usr/bin/env bash
# Pinned llvm-mingw (mstorsjo/llvm-mingw, official GitHub release) for the arm64 engine and VMMate's
# aarch64-windows Rust programs (docs/designs/arm64-wine.md; approved
# 2026-10-15). Unpacked under ~/.vmmate/toolchains/llvm-mingw-<ver>; no system install, no sudo.
# It provides the aarch64/arm64ec mingw CRT, libunwind and the aarch64-w64-mingw32-clang linker
# driver that rustc's aarch64-pc-windows-gnullvm target needs.
#
# Usage: engine/install-llvm-mingw.sh            download (if missing), verify, unpack
#        engine/install-llvm-mingw.sh --verify   verify the unpacked toolchain's marker only
# Prints the toolchain's bin directory on success.
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/../scripts/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
VER=20261006
NAME=llvm-mingw-$VER-ucrt-macos-universal
URL=https://github.com/mstorsjo/llvm-mingw/releases/download/$VER/$NAME.tar.xz
# Computed locally with shasum -a 256 on 2026-10-15 (matches GitHub's asset digest).
SHA=a7a19b11048e89372637d26279cdb7c430ed3cf8c1e224310421312bf986ebf6
ROOT="$HOME/.vmmate/toolchains"
DEST="$ROOT/llvm-mingw-$VER"
MARK="$DEST/.vmmate-sha256"

if [ "${1:-}" = --verify ]; then
  [ "$(cat "$MARK" 2>/dev/null)" = "$SHA" ] && [ -x "$DEST/bin/aarch64-w64-mingw32-clang" ] \
    || { echo "llvm-mingw $VER missing or not verified at $DEST (run engine/install-llvm-mingw.sh)" >&2; exit 1; }
  echo "$DEST/bin"; exit 0
fi
if [ "$(cat "$MARK" 2>/dev/null)" = "$SHA" ]; then echo "$DEST/bin"; exit 0; fi

mkdir -p "$ROOT"
DL=$(mktemp -d "$ROOT/.dl.XXXXXX")
trap 'rm -rf "$DL"' EXIT
curl -fsSL -o "$DL/$NAME.tar.xz" "$URL"
echo "$SHA  $DL/$NAME.tar.xz" | shasum -a 256 -c - >/dev/null
mkdir "$DL/x"
tar -xJf "$DL/$NAME.tar.xz" -C "$DL/x"
[ -d "$DL/x/$NAME/bin" ] || { echo "unexpected archive layout" >&2; exit 1; }
rm -rf "$DEST"
mv "$DL/x/$NAME" "$DEST"
# Downloaded with curl: no quarantine attribute, but clear it in case the tarball came another way.
xattr -dr com.apple.quarantine "$DEST" 2>/dev/null || true
echo "$SHA" > "$MARK"
"$DEST/bin/aarch64-w64-mingw32-clang" --version | head -1 >&2
echo "$DEST/bin"
