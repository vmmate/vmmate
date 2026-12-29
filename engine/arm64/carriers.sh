# OPT-LAUNCH step 3 (docs/designs/opt-launch-shared-image.md, "Wiring"): the shared-code carriers of an
# engine's native PE modules, <lib/wine>/aarch64-carriers/<PE file name>.vmmcar, from which patches-arm64/0011's glue
# maps native code sections under the hardened runtime (vmmate-ntmem carrier.rs, Step 2's lookup rule).
# Sourced by engine/build-arm64.sh (its install, winemagic, media and carriers steps) and by scripts/package.sh's
# stage step, which writes them again after it trims and strips the PE modules (a stripped PE no longer matches
# a carrier written from the unstripped one) and leaves the signing to step_sign.
#
# vmm_write_carriers <lib/wine> <vmmate-carrier> <minos> <log> <adhoc|unsigned> [<vmmate-engine.json>] [release-inventory]
#   Replaces <lib/wine>/aarch64-carriers with one carrier per module that engine/arm64/carrier-modules.txt lists (the
#   core set, derived from the engine's probe programs by scripts/carrier-modules.py; never an app or game list) and
#   that is a regular (non-symlink) PE file in <lib/wine>/aarch64-windows that `vmmate-carrier write` accepts. Every
#   other module keeps the loader's one-copy fill. A listed module that is missing is logged and skipped (an engine
#   without it is not broken); a malformed list entry fails. Its exit codes: 0 written; 2 not a carrier
#   candidate (not native code, no executable section) and 3 native but a shape the format refuses, both skipped
#   (the loader copies those modules as before; the tool's reason goes to <log>); anything else fails.
#   adhoc: each carrier is signed ad hoc with 16 KiB CodeDirectory pages, codesign's default for arm64 and so
#   what package.sh's Developer ID signature gets too. P1 mapped and executed a 16 KiB-page carrier in 16 KiB- and
#   4 KiB-page processes alike (the shipped loader runs at 4 KiB pages, VMMATE_PAGE_4K=1), and the writer ends
#   __TEXT on a 16 KiB boundary, so no signature page straddles the code. Then `vmmate-carrier check` runs on the
#   signed file (signature at the end of __TEXT, 4 KiB or 16 KiB CodeDirectory pages, every section byte equal to
#   the PE's). Library validation refuses an ad hoc carrier (P1), so one serves only a hardened process without it;
#   dev loaders are not hardened at all (xarch-dev-sign.sh signs without --options runtime), so they never reach
#   the carrier path and its counters stay 0.
#   unsigned: written and left for the caller's signing step.
#   With a manifest, its "carriers" key records the directory and the number of carriers written.
#   With optional 7th arg "release-inventory", records the exact comma-separated lowercase "<name>.vmmcar" names
#   written (empty on 0) into caller-local VMM_WRITTEN_CARRIERS via Bash dynamic scoping; untouched otherwise.
VMM_CARRIER_MODULES="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/carrier-modules.txt"
vmm_write_carriers() {
  local lib=${1:?lib/wine} tool=${2:?vmmate-carrier} minos=${3:?minos} log=${4:?log} sign=${5:?adhoc|unsigned}
  local manifest=${6:-} inv_mode=${7:-} src="$1/aarch64-windows" out="$1/aarch64-carriers" pe name car rc line n=0 skipped=0 refused=0
  local missing=0 names=() written_list=""
  case "$sign" in adhoc|unsigned) ;; *) echo "carriers: sign mode '$sign' (want adhoc or unsigned)" >&2; return 1 ;; esac
  case "$inv_mode" in ""|release-inventory) ;; *) echo "carriers: inventory mode '$inv_mode' (want empty or release-inventory)" >&2; return 1 ;; esac
  if [ "$inv_mode" = release-inventory ]; then
    VMM_WRITTEN_CARRIERS=""
  fi
  [ -d "$src" ] || { echo "carriers: no $src" >&2; return 1; }
  [ -x "$tool" ] || { echo "carriers: no $tool (cargo build --release -p vmmate-carrier)" >&2; return 1; }
  [ -f "$VMM_CARRIER_MODULES" ] || { echo "carriers: no $VMM_CARRIER_MODULES" >&2; return 1; }
  while IFS= read -r line || [ -n "$line" ]; do
    line=${line%%#*}; line=${line//[[:space:]]/}
    [ -n "$line" ] || continue
    [[ $line =~ ^[a-z0-9_][a-z0-9_.-]*$ && $line != *[[:upper:]]* ]] || { echo "carriers: bad entry '$line' in $VMM_CARRIER_MODULES (must be lowercase)" >&2; return 1; }
    names+=("$line")
  done < "$VMM_CARRIER_MODULES"
  [ ${#names[@]} -gt 0 ] || { echo "carriers: $VMM_CARRIER_MODULES lists no module" >&2; return 1; }
  rm -rf "$out" && mkdir "$out" && : > "$log" || return 1
  for name in "${names[@]}"; do
    pe="$src/$name"; car="$out/$name.vmmcar"
    if [ ! -f "$pe" ] || [ -L "$pe" ] || [ "$(head -c 2 "$pe")" != MZ ]; then
      missing=$((missing + 1)); echo "carriers: listed module $name is not a PE file in $src, skipped" | tee -a "$log"; continue
    fi
    rc=0; "$tool" write --minos "$minos" "$pe" "$car" 2>> "$log" || rc=$?
    case $rc in
      0) ;;
      2) skipped=$((skipped + 1)); continue ;;
      3) refused=$((refused + 1)); echo "carriers: $name is native but refused, skipped (the loader copies it; $log)"; continue ;;
      *) echo "carriers: vmmate-carrier write failed on $name (exit $rc): $(tail -1 "$log")" >&2; return 1 ;;
    esac
    if [ "$sign" = adhoc ]; then
      { codesign -s - -f --pagesize 16384 "$car" && codesign -v --strict "$car" && "$tool" check "$car" "$pe"; } >> "$log" 2>&1 \
        || { echo "carriers: signing or checking $name.vmmcar failed: $(tail -1 "$log")" >&2; return 1; }
    fi
    n=$((n + 1))
    if [ "$inv_mode" = release-inventory ]; then
      written_list="${written_list:+$written_list,}$name.vmmcar"
    fi
  done
  if [ -n "$manifest" ]; then
    python3 -I - "$manifest" "$n" <<'PY' || return 1
import json, sys
p, n = sys.argv[1], int(sys.argv[2])
m = json.load(open(p))
m["carriers"] = {"dir": "lib/wine/aarch64-carriers", "count": n}
json.dump(m, open(p, "w"))
PY
  fi
  if [ "$inv_mode" = release-inventory ]; then
    VMM_WRITTEN_CARRIERS=$written_list
  fi
  echo "carriers: $n in $out ($sign) of ${#names[@]} listed, $missing missing, $skipped not native, $refused refused (log $log)"
}
