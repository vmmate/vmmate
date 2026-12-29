#!/usr/bin/env bash
# engine-patch-check.sh: apply the engine's Wine patch series to a fresh copy of
# crossover-sources-26.3.0 in the build scripts' order, so drift between patches that edit the
# same file is caught at merge (patches-arm64/0016 was generated against a tree that
# already had patches-arm64ec/0005 and was rejected by the real build):
#   arm64:   engine/patches 0002-NNNN, then patches-arm64, patches-arm64ec, then a lane's patches-lane
#            (build-arm64.sh with VMM_LANE_PATCHES=1; moved into patches-arm64ec at merge)
#   rosetta: engine/patches 0002-NNNN (build-v2.sh); lane patches are arm64-only, so this series skips them
#            and says how many (engine/patch-series.sh vmm_series_kinds, vmm_lane_skip_note)
# The series and its rules (gap-free, no stray files) come from engine/patch-series.sh.
# 0001 is already in the CodeWeavers source. Each patch is applied as the build scripts apply it
# (patch -p1 -f, default fuzz): a rejected hunk fails the check. A patch that applies only with
# fuzz fails the check too (strict by default; VMM_PATCH_STRICT=0 only warns).
#
# The pristine tree is cached once (APFS clones per run): VMMATE_CX_TARBALL or
# ~/.vmmate/cache/crossover-sources-26.3.0.tar.gz, sha256-checked. Without it the check skips:
#   curl -fsSL -o ~/.vmmate/cache/crossover-sources-26.3.0.tar.gz \
#     https://media.codeweavers.com/pub/crossover/source/crossover-sources-26.3.0.tar.gz
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
R=$(cd "$(dirname "$0")/.." && pwd)
TAR=${VMMATE_CX_TARBALL:-$HOME/.vmmate/cache/crossover-sources-26.3.0.tar.gz}
SHA=ac99c8ca4b3848f3e81784135f023df266b61c2345726ea55a50b3e030dd6872
PRISTINE=$HOME/.vmmate/cache/cx-sources-26.3.0-pristine
if [ ! -d "$PRISTINE/wine" ]; then
  if [ ! -f "$TAR" ]; then
    echo "SKIP engine patch series: no $TAR (see the header of $0)"
    exit 0
  fi
  echo "$SHA  $TAR" | shasum -a 256 -c - >/dev/null
  rm -rf "$PRISTINE.tmp" && mkdir -p "$PRISTINE.tmp"
  tar -xzf "$TAR" -C "$PRISTINE.tmp" sources/wine
  mv "$PRISTINE.tmp/sources/wine" "$PRISTINE.tmp/wine" && rmdir "$PRISTINE.tmp/sources"
  mv "$PRISTINE.tmp" "$PRISTINE"
fi
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
fail=0
. "$R/engine/patch-series.sh"
# lane patches (engine/patches-lane) are checked in build order only with VMM_LANE_PATCHES=1, as the
# builds take them; without it a tree carrying any fails here, as it would fail the build
all=$(vmm_patch_series "$R/engine" "${VMM_LANE_PATCHES:+1}") || exit 1
# fuzz0 <tree> <patch>: the patch applies with exact context (offsets allowed). GNU patch (Linux:
# scripts/linux-pregate.sh) also anchors a hunk whose leading and trailing context differ in length to the
# file's start or end, so its -F0 rejects such a hunk at any other line where BSD patch (the Mac's) takes it;
# there git apply --check, exact context without that rule, decides.
if patch --version 2>/dev/null | grep -q 'GNU patch'; then
  fuzz0() { (cd "$1" && GIT_CEILING_DIRECTORIES=$1 git apply --check -p1 "$2"); }
else
  fuzz0() { patch -p1 -f -F0 --dry-run -d "$1" -i "$2"; }
fi
series() {  # <name> <kinds...>: apply the series' patches of these kinds in order on a fresh clone
  local name=$1 tree="$T/$1" kinds=" ${*:2} " kind p n=0 fuzzy="" out label
  cp -cR "$PRISTINE/wine" "$tree" 2>/dev/null || cp -R "$PRISTINE/wine" "$tree"
  while read -r kind p; do
    [ -n "$p" ] || continue
    case "$kinds" in *" $kind "*) ;; *) continue ;; esac
    case "$kind/$(basename "$p")" in main/0001-*) continue ;; esac
    label="$(basename "$(dirname "$p")")/$(basename "$p" | cut -c1-4)"
    if ! fuzz0 "$tree" "$p" >/dev/null 2>&1; then
      fuzzy="$fuzzy $label"
    fi
    if ! out=$(patch -p1 -f -d "$tree" -i "$p" 2>&1); then
      echo "FAIL $name: $(basename "$(dirname "$p")")/$(basename "$p") does not apply after the earlier patches:"
      echo "$out" | grep -iE "fail|rej" | head -5 | sed 's/^/     /'
      fail=1
      return
    fi
    n=$((n + 1))
  done <<EOS
$all
EOS
  if [ -n "$fuzzy" ]; then
    echo "warn $name: applies only with fuzz:$fuzzy"
    [ "${VMM_PATCH_STRICT:-1}" = 0 ] || fail=1
  fi
  echo "ok   $name: $n patches apply in order"
}
# shellcheck disable=SC2046
series arm64 $(vmm_series_kinds arm64)
# TOK1: every token mutator of the patched native server bumps the token counters
# (keyed on the glue's content, so a rename or renumber at merge keeps the gate)
if [ "$fail" = 0 ] && grep -lqs 'vmm_tokopen_close' "$R"/engine/patches*/[0-9][0-9][0-9][0-9]-*.patch; then
  python3 -I "$R/scripts/tok1-token-mutators.py" "$T/arm64" || fail=1
  python3 -I "$R/scripts/tok1-token-mutators.py" --selftest "$T/arm64" || fail=1
fi
vmm_lane_skip_note rosetta "$all"
# shellcheck disable=SC2046
series rosetta $(vmm_series_kinds rosetta)
exit $fail
