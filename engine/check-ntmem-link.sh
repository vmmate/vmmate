#!/usr/bin/env bash
# check-ntmem-link.sh: Wine's generated Makefile has no dependency on the Rust static library that
# patches 0014 and 0034 add to UNIX_LIBS (dlls/ntdll/libvmmate_ntmem.a, server/libvmmate_ntmem.a:
# vmmate-ntmem with vmmate-nt and vmmate-server's client), so `make` keeps an ntdll.so or wineserver
# linked against an older library and an engine ships without its Rust changes (ref-refresh9, 2026-10-24:
# batch an's vmmate-nt fix built, ntdll.so and wineserver left at the previous link).
#
# Content stamps, not mtimes (bash 3.2's -ot has one-second resolution): <output>.ntmem-sha256 holds the
# sha256 of the library the output was linked against.
#   engine/check-ntmem-link.sh <build> --fix      before make: every output whose stamp does not match its
#                                                 library is removed (make relinks it) and marked pending
#   engine/check-ntmem-link.sh <build> --record   after make (strict): a pending output that now exists gets
#                                                 its stamp; fails if a library, the Makefile or an output is
#                                                 missing, or an output has neither a matching stamp nor a
#                                                 pending mark (linked by a plain make, state unknown)
#   engine/check-ntmem-link.sh <build>            before install (strict): every output exists with a stamp
#                                                 equal to its library's sha256
#   engine/check-ntmem-link.sh --self-test        the rules on a scratch tree (check.sh gate)
# build-arm64.sh runs --fix in its rust step and before make, --record after make and the check before
# install. A tree driven by hand (make -j4 in <build>) runs --fix before make and --record after it; a
# tree built before these stamps existed is relinked once by its first --fix.
set -euo pipefail

PAIRS="dlls/ntdll/libvmmate_ntmem.a:dlls/ntdll/ntdll.so server/libvmmate_ntmem.a:server/wineserver"

sha() { shasum -a 256 "$1" | cut -d' ' -f1; }

run() {  # run <build> <fix|record|check>; prints one line per pair; returns 1 on any failure
  local b=$1 mode=$2 bad=0 lib out want
  [ -f "$b/Makefile" ] || { echo "FAIL: no $b/Makefile (not a configured Wine build tree)"; return 1; }
  for p in $PAIRS; do
    lib=$b/${p%%:*}; out=$b/${p#*:}
    if [ ! -f "$lib" ]; then
      echo "FAIL: no library ${p%%:*} (the rust step copies it)"; bad=1; continue
    fi
    want=$(sha "$lib")
    case $mode in
      fix)
        if [ -e "$out" ] && [ -f "$out.ntmem-sha256" ] && [ "$(cat "$out.ntmem-sha256")" = "$want" ]; then
          echo "ok: ${p#*:} linked against this ${p%%:*}"
        else
          if [ -e "$out" ]; then echo "removed ${p#*:} (no stamp or another ${p%%:*}): make relinks it"; fi
          rm -f "$out" "$out.ntmem-sha256"; echo "$want" > "$out.ntmem-pending"
        fi ;;
      record)
        if [ ! -e "$out" ]; then echo "FAIL: ${p#*:} missing after make"; bad=1
        elif [ -f "$out.ntmem-sha256" ] && [ "$(cat "$out.ntmem-sha256")" = "$want" ]; then
          rm -f "$out.ntmem-pending"; echo "ok: ${p#*:} linked against this ${p%%:*}"
        elif [ -f "$out.ntmem-pending" ] && [ "$(cat "$out.ntmem-pending")" = "$want" ]; then
          mv "$out.ntmem-pending" "$out.ntmem-sha256"; echo "recorded: ${p#*:} linked against ${want:0:16}"
        else
          echo "FAIL: ${p#*:} has no stamp for this ${p%%:*} (run $0 $b --fix, then make, then --record)"; bad=1
        fi ;;
      check)
        if [ ! -e "$out" ]; then echo "FAIL: ${p#*:} missing"; bad=1
        elif [ -f "$out.ntmem-sha256" ] && [ "$(cat "$out.ntmem-sha256")" = "$want" ]; then
          echo "ok: ${p#*:} linked against this ${p%%:*}"
        else
          echo "FAIL: ${p#*:} is not stamped with this ${p%%:*} (stale link or built by a plain make)"; bad=1
        fi ;;
    esac
  done
  return $bad
}

if [ "${1:-}" = --self-test ]; then
  t=$(mktemp -d); trap 'rm -rf "$t"' EXIT
  q() { run "$t" "$1" > /dev/null; }
  die() { echo "check-ntmem-link self-test: $*" >&2; exit 1; }
  mkdir -p "$t/dlls/ntdll" "$t/server"
  if q check; then die "a tree without a Makefile passes"; fi
  touch "$t/Makefile"
  if q fix; then die "a missing library passes --fix"; fi
  echo v1 > "$t/dlls/ntdll/libvmmate_ntmem.a"; echo v1 > "$t/server/libvmmate_ntmem.a"
  echo old > "$t/dlls/ntdll/ntdll.so"; echo old > "$t/server/wineserver"
  if q check; then die "unstamped outputs pass the check"; fi
  if q record; then die "a plain make's outputs (no stamp, no pending) pass --record"; fi
  q fix || die "--fix failed"
  [ ! -e "$t/dlls/ntdll/ntdll.so" ] && [ ! -e "$t/server/wineserver" ] || die "--fix kept unstamped outputs"
  if q record; then die "--record passes with outputs missing"; fi
  echo new > "$t/dlls/ntdll/ntdll.so"; echo new > "$t/server/wineserver"   # make relinked
  q record || die "--record after the relink failed"
  q check || die "stamped outputs fail the check"
  q fix || die "--fix on a fresh tree failed"
  [ "$(cat "$t/dlls/ntdll/ntdll.so")" = new ] && [ "$(cat "$t/server/wineserver")" = new ] || die "--fix on a fresh tree removed an output"
  # a new library with the same mtime as the output (same second): the content decides
  echo v2 > "$t/server/libvmmate_ntmem.a"; touch -r "$t/server/wineserver" "$t/server/libvmmate_ntmem.a"
  if q check; then die "a changed library with an equal mtime passes the check"; fi
  q fix || die "--fix failed"
  [ ! -e "$t/server/wineserver" ] && [ -e "$t/dlls/ntdll/ntdll.so" ] || die "--fix removed the wrong output"
  echo new2 > "$t/server/wineserver"; q record || die "--record failed"; q check || die "check after the relink failed"
  rm "$t/dlls/ntdll/libvmmate_ntmem.a"
  if q check; then die "a missing library passes the check"; fi
  if q record; then die "a missing library passes --record"; fi
  echo "check-ntmem-link self-test ok"
  exit 0
fi

B=${1:?usage: $0 <wine-build-dir> [--fix|--record] | --self-test}
[ -d "$B" ] || { echo "no build dir $B" >&2; exit 1; }
case "${2:-}" in
  --fix) run "$B" fix ;;
  --record) run "$B" record ;;
  "") run "$B" check ;;
  *) echo "unknown option $2" >&2; exit 2 ;;
esac
