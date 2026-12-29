# engine/patch-series.sh: the one definition of which Wine patch files a build applies, in what order.
# Sourced (bash 3.2) by engine/build-arm64.sh, engine/build-v2.sh, scripts/engine-patch-check.sh and
# scripts/engine-source-drop.sh.
#
#   engine/patches/NNNN-name.patch          the main series, 0001-9999, gap-free: a hole is allowed only for
#                                           a number listed in engine/patches/RESERVED (first field of a line,
#                                           held by a lane in flight); 0001 is already in CodeWeavers' source
#   engine/patches-arm64/NNNN-name.patch    the native arm64 series (holes allowed: dropped patches keep
#   engine/patches-arm64ec/NNNN-name.patch  their numbers)
#   engine/patches-lane/NNNN-name.patch     a lane's patches before merge, arm64 only (vmm_series_kinds), after everything else and
#                                           only with VMM_LANE_PATCHES set (any non-empty value); an engine built with them is a lane
#                                           engine (never packaged, never in a source drop); the lead moves
#                                           them into engine/patches-arm64ec with the next free numbers at merge
#
# Anything else in these directories, a duplicate number, a gap in the main series, or lane patches
# without VMM_LANE_PATCHES=1 fails loudly: a patch outside a glob was once left out of a build silently.

# vmm_patch_series <engine-dir> <lane: 1 to include patches-lane, else empty>
# Prints "<kind> <path>" lines in apply order (kind: main, arm64, arm64ec, lane); returns 1 with a message
# on stderr when the directories break the rules above.
vmm_patch_series() {
  # LC_ALL=C: bash 3.2 matches [A-Za-z] by collation, so a UTF-8 locale would let é through
  local LC_ALL=C e=$1 lane=$2 d p b n last=0 reserved="" bad=0 kind seen
  [ -d "$e/patches" ] || { echo "patch-series: no $e/patches" >&2; return 1; }
  [ -f "$e/patches/RESERVED" ] && reserved=" $({ grep -oE '^[0-9]{4}' "$e/patches/RESERVED" || true; } | tr '\n' ' ')"
  for d in patches patches-arm64 patches-arm64ec patches-lane; do
    [ -d "$e/$d" ] || continue
    seen=" "
    for p in "$e/$d"/*; do
      [ -e "$p" ] || continue
      b=${p##*/}
      # names are data, never code: only these characters (a newline in a name once reached the
      # arithmetic below and ran a command, security review 2026-10-18)
      case "$b" in
        *[!A-Za-z0-9._+-]*) echo "patch-series: $d: a file name with characters outside [A-Za-z0-9._+-]" >&2; bad=1; continue ;;
      esac
      case "$d/$b" in
        patches/RESERVED) continue ;;
        */[0-9][0-9][0-9][0-9]-*.patch) ;;
        *) echo "patch-series: $p: not NNNN-name.patch (engine/patch-series.sh)" >&2; bad=1; continue ;;
      esac
      case "$seen" in *" ${b:0:4} "*) echo "patch-series: $p: number ${b:0:4} used twice in $d" >&2; bad=1 ;; esac
      seen="$seen${b:0:4} "
    done
  done
  # nothing below runs on a directory that broke the rules above
  [ "$bad" = 0 ] || return 1
  # the main series is 0001..last without holes, except numbers reserved for lanes in flight
  for p in "$e/patches"/[0-9][0-9][0-9][0-9]-*.patch; do
    [ -e "$p" ] || continue
    b=${p##*/}; n=$((10#${b:0:4}))  # four digits: the name was checked above
    [ "$n" -gt 0 ] || { echo "patch-series: $p: the series starts at 0001" >&2; bad=1; continue; }
    while [ $((last + 1)) -lt "$n" ]; do
      last=$((last + 1))
      case "$reserved" in
        *" $(printf '%04d' "$last") "*) ;;
        *) echo "patch-series: engine/patches: $(printf '%04d' "$last") is missing (the series is gap-free; list a held number in engine/patches/RESERVED)" >&2; bad=1 ;;
      esac
    done
    last=$n
  done
  if [ "$lane" != 1 ]; then
    for p in "$e/patches-lane"/*; do
      [ -e "$p" ] || continue
      echo "patch-series: engine/patches-lane has patches: build with VMM_LANE_PATCHES=1 (lane engine), or move them into engine/patches at merge" >&2
      bad=1
      break
    done
  fi
  [ "$bad" = 0 ] || return 1
  for d in patches:main patches-arm64:arm64 patches-arm64ec:arm64ec patches-lane:lane; do
    kind=${d#*:}; d=${d%%:*}
    [ "$kind" = lane ] && [ "$lane" != 1 ] && continue
    for p in "$e/$d"/[0-9][0-9][0-9][0-9]-*.patch; do
      [ -e "$p" ] && echo "$kind $p"
    done
  done
  return 0
}

# vmm_series_kinds <arm64|rosetta>: the kinds of vmm_patch_series lines that series applies, in that order.
# Lane glue (engine/patches-lane) is arm64-only: it is applied after patches-arm64ec on the native series and
# lands in patches-arm64ec (CON1); the Rosetta engines are frozen comparison baselines
# (CLAUDE.md, native only), so their series skips it. The builds and scripts/engine-patch-check.sh read this.
vmm_series_kinds() {
  case "$1" in
    arm64) echo "main arm64 arm64ec lane" ;;
    rosetta) echo "main" ;;
    *) echo "patch-series: unknown series $1" >&2; return 1 ;;
  esac
}

# vmm_lane_skip_note <arm64|rosetta> <vmm_patch_series output>: one line saying how many lane patches a series
# that skips them leaves out; nothing when there are none or the series takes them (never a silent skip).
vmm_lane_skip_note() {
  local kinds n
  kinds=$(vmm_series_kinds "$1") || return 1
  case " $kinds " in *" lane "*) return 0 ;; esac
  n=$(printf '%s\n' "$2" | grep -c '^lane ' || true)
  if [ "$n" -gt 0 ]; then
    echo "skip $1: $n lane patches (engine/patches-lane): lane glue is arm64-only and lands in patches-arm64ec at the train"
  fi
  return 0
}
