#!/usr/bin/env bash
# patch-series-selftest.sh: engine/patch-series.sh's series kinds on a fake engine directory, with and without
# lane patches: lane glue is arm64-only (after patches-arm64ec), the Rosetta series skips it and says how many,
# and the builds and scripts/engine-patch-check.sh all take their order from vmm_series_kinds.
set -euo pipefail
R=$(cd "$(dirname "$0")/.." && pwd)
. "$R/engine/patch-series.sh"
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
e=$T/engine
mkdir -p "$e/patches" "$e/patches-arm64" "$e/patches-arm64ec" "$e/patches-lane"
for f in patches/0001-a patches/0002-b patches-arm64/0001-c patches-arm64ec/0053-d; do : > "$e/$f.patch"; done
fail=0
expect() {  # <label> <want> <got>
  if [ "$2" = "$3" ]; then echo "ok   $1"; else printf 'FAIL %s\n  want: %s\n  got:  %s\n' "$1" "$2" "$3"; fail=1; fi
}
pick() {  # <series> <vmm_patch_series output>: the base names that series applies, space-separated
  local kinds=" $(vmm_series_kinds "$1") " kind p out=""
  while read -r kind p; do
    [ -n "$p" ] || continue
    case "$kinds" in *" $kind "*) out="$out $(basename "$p" .patch)" ;; esac
  done <<EOS
$2
EOS
  echo "${out# }"
}
s=$(vmm_patch_series "$e" 1)
expect "no lane patches: arm64" "0001-a 0002-b 0001-c 0053-d" "$(pick arm64 "$s")"
expect "no lane patches: rosetta" "0001-a 0002-b" "$(pick rosetta "$s")"
expect "no lane patches: no note" "" "$(vmm_lane_skip_note rosetta "$s")"
: > "$e/patches-lane/0002-e.patch"; : > "$e/patches-lane/0003-f.patch"
s=$(vmm_patch_series "$e" 1)
expect "lane patches: arm64 takes them after patches-arm64ec" "0001-a 0002-b 0001-c 0053-d 0002-e 0003-f" "$(pick arm64 "$s")"
expect "lane patches: rosetta skips them" "0001-a 0002-b" "$(pick rosetta "$s")"
expect "lane patches: rosetta says so" \
  "skip rosetta: 2 lane patches (engine/patches-lane): lane glue is arm64-only and lands in patches-arm64ec at the train" \
  "$(vmm_lane_skip_note rosetta "$s")"
expect "lane patches: arm64 has no note" "" "$(vmm_lane_skip_note arm64 "$s")"
expect "without VMM_LANE_PATCHES lane patches fail the series" "refused" \
  "$(vmm_patch_series "$e" "" >/dev/null 2>&1 && echo taken || echo refused)"
# the check and the builds agree: each takes its order from vmm_series_kinds
for f in scripts/engine-patch-check.sh:arm64 scripts/engine-patch-check.sh:rosetta engine/build-arm64.sh:arm64 engine/build-v2.sh:rosetta; do
  expect "${f%%:*} reads vmm_series_kinds ${f#*:}" yes \
    "$(grep -q "vmm_series_kinds ${f#*:}" "$R/${f%%:*}" && echo yes || echo no)"
done
for f in scripts/engine-patch-check.sh engine/build-v2.sh; do
  expect "$f prints the rosetta skip note" yes "$(grep -q 'vmm_lane_skip_note rosetta' "$R/$f" && echo yes || echo no)"
done
[ "$fail" = 0 ] && echo "patch-series selftest: PASS" || echo "patch-series selftest: FAIL"
exit $fail
