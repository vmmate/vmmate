#!/usr/bin/env bash
# fetch-source.sh: download, sha256-verify, and unpack CodeWeavers' crossover-sources-26.3.0 tarball.
#
#   engine/fetch-source.sh [<work dir>]   cache tarball, build pristine wine tree, and optionally unpack
#                                         sources/wine into <work dir>/cx/sources/wine
#   engine/fetch-source.sh --self-test    check that all tarball/sha256 pins agree and mismatch is refused
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/../scripts/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate

ENGINE_DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$ENGINE_DIR/.." && pwd)

URL=https://media.codeweavers.com/pub/crossover/source/crossover-sources-26.3.0.tar.gz
SHA=ac99c8ca4b3848f3e81784135f023df266b61c2345726ea55a50b3e030dd6872
TAR_NAME=crossover-sources-26.3.0.tar.gz

sha256_of() {
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  elif command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    echo "fetch-source.sh: neither shasum nor sha256sum found" >&2
    return 1
  fi
}

self_test() {
  local epc="$ROOT/scripts/engine-patch-check.sh"
  local lp="$ROOT/scripts/linux-pregate.sh"
  local bv2="$ROOT/engine/build-v2.sh"
  local epc_sha epc_url lp_sha lp_url bv2_sha bv2_url tmp bad_tar rc

  [ "${#SHA}" -eq 64 ] && case "$SHA" in *[!0-9a-f]*) false ;; esac \
    || { echo "FAIL: invalid SHA in engine/fetch-source.sh: $SHA" >&2; exit 1; }
  [ "${URL##*/}" = "$TAR_NAME" ] || { echo "FAIL: URL basename does not match $TAR_NAME" >&2; exit 1; }

  # Pin 2: scripts/engine-patch-check.sh
  epc_sha=$(sed -n 's/^SHA=//p' "$epc")
  epc_url=$(grep -Eo 'https://[^[:space:]"]+crossover-sources-[^[:space:]"]+\.tar\.gz' "$epc" | sort -u)
  [ "$epc_sha" = "$SHA" ] || { echo "FAIL: engine-patch-check.sh SHA ($epc_sha) != fetch-source.sh ($SHA)" >&2; exit 1; }
  [ "$epc_url" = "$URL" ] || { echo "FAIL: engine-patch-check.sh URL ($epc_url) != fetch-source.sh ($URL)" >&2; exit 1; }

  # Pin 3: scripts/linux-pregate.sh (either defines SHA= or reads it from scripts/engine-patch-check.sh)
  lp_sha=$(sed -n 's/^SHA=//p' "$lp")
  if [ -z "$lp_sha" ]; then
    grep -q "sed -n 's/\^SHA=//p' scripts/engine-patch-check.sh" "$lp" \
      || { echo "FAIL: linux-pregate.sh neither pins SHA nor reads scripts/engine-patch-check.sh" >&2; exit 1; }
    lp_sha=$epc_sha
  fi
  lp_url=$(grep -Eo 'https://[^[:space:]"]+crossover-sources-[^[:space:]"]+\.tar\.gz' "$lp" | sort -u)
  [ "$lp_sha" = "$SHA" ] || { echo "FAIL: linux-pregate.sh SHA ($lp_sha) != fetch-source.sh ($SHA)" >&2; exit 1; }
  [ "$lp_url" = "$URL" ] || { echo "FAIL: linux-pregate.sh URL ($lp_url) != fetch-source.sh ($URL)" >&2; exit 1; }

  # Also verify engine/build-v2.sh stays aligned when present.
  if [ -f "$bv2" ]; then
    bv2_sha=$(sed -n 's/^SRC_SHA=//p' "$bv2")
    bv2_url=$(sed -n 's/^SRC_URL=//p' "$bv2")
    [ "$bv2_sha" = "$SHA" ] || { echo "FAIL: build-v2.sh SRC_SHA ($bv2_sha) != fetch-source.sh ($SHA)" >&2; exit 1; }
    [ "$bv2_url" = "$URL" ] || { echo "FAIL: build-v2.sh SRC_URL ($bv2_url) != fetch-source.sh ($URL)" >&2; exit 1; }
  fi

  # Verify sha256_of works and existing mismatched tarball is refused without deleting it.
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/fetch-source-test.XXXXXX")
  trap 'rm -rf "$tmp"' EXIT
  bad_tar="$tmp/$TAR_NAME"
  printf 'not a real tarball\n' >"$bad_tar"
  rc=0
  HOME="$tmp/home" VMMATE_CX_TARBALL="$bad_tar" bash "$0" >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || { echo "FAIL: mismatched existing tarball was accepted" >&2; exit 1; }
  [ -f "$bad_tar" ] || { echo "FAIL: mismatched existing tarball was deleted" >&2; exit 1; }
  echo "ok engine source pin: $TAR_NAME ($SHA)"
  exit 0
}

if [ "${1:-}" = --self-test ]; then
  [ $# -eq 1 ] || { echo "usage: engine/fetch-source.sh [--self-test | <work dir>]" >&2; exit 64; }
  self_test
fi
if [ $# -gt 1 ]; then
  echo "usage: engine/fetch-source.sh [<work dir>]" >&2
  exit 64
fi
WORK=${1:-}
case "$WORK" in
  -*) echo "usage: engine/fetch-source.sh [<work dir>]" >&2; exit 64 ;;
esac

TAR=${VMMATE_CX_TARBALL:-$HOME/.vmmate/cache/$TAR_NAME}
PRISTINE=$HOME/.vmmate/cache/cx-sources-26.3.0-pristine

if [ -f "$TAR" ]; then
  got=$(sha256_of "$TAR")
  if [ "$got" != "$SHA" ]; then
    echo "fetch-source.sh: $TAR sha256 mismatch (got $got, expected $SHA); refusing existing file" >&2
    exit 1
  fi
else
  mkdir -p "$(dirname "$TAR")"
  part="$TAR.part"
  rm -f "$part"
  if ! curl -fL --proto '=https' -o "$part" "$URL"; then
    rm -f "$part"
    echo "fetch-source.sh: download failed: $URL" >&2
    exit 1
  fi
  got=$(sha256_of "$part")
  if [ "$got" != "$SHA" ]; then
    rm -f "$part"
    echo "fetch-source.sh: downloaded $URL sha256 mismatch (got $got, expected $SHA); removed $part" >&2
    exit 1
  fi
  mv "$part" "$TAR"
fi

if [ ! -d "$PRISTINE/wine" ]; then
  mkdir -p "$(dirname "$PRISTINE")"
  rm -rf "$PRISTINE.tmp" && mkdir -p "$PRISTINE.tmp"
  if ! tar -xzf "$TAR" -C "$PRISTINE.tmp" sources/wine; then
    rm -rf "$PRISTINE.tmp"
    exit 1
  fi
  mv "$PRISTINE.tmp/sources/wine" "$PRISTINE.tmp/wine" && rmdir "$PRISTINE.tmp/sources"
  rmdir "$PRISTINE" 2>/dev/null || true
  mv "$PRISTINE.tmp" "$PRISTINE"
fi

if [ -n "$WORK" ]; then
  mkdir -p "$WORK"
  WORK=$(cd "$WORK" && pwd)
  if [ -d "$WORK/cx/sources/wine" ]; then
    echo "INFO  $WORK/cx/sources/wine already exists; leaving it alone"
  else
    mkdir -p "$WORK/cx/sources"
    unpack_tmp="$WORK/cx/.wine-unpack.$$"
    rm -rf "$unpack_tmp" && mkdir -p "$unpack_tmp"
    if ! tar -xzf "$TAR" -C "$unpack_tmp" sources/wine; then
      rm -rf "$unpack_tmp"
      exit 1
    fi
    mv "$unpack_tmp/sources/wine" "$WORK/cx/sources/wine"
    rm -rf "$unpack_tmp"
  fi
fi
