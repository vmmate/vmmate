#!/bin/bash
# After a reference-engine install (the train's install or post stage, before e2e): bring the default bases to
# the installed engine's PE copies with the controller's checked, atomic in-place refresh
# (vmmate setup bases --only, crates/vmmate/src/baserefresh.rs). A ref1 install that changes the i386 ntdll
# (or any PE module) otherwise leaves the default bases stale until someone refreshes them by hand
# (a stale syswow64 ntdll against a newer engine failed ntdll:virtual i386).
# Only the bases named here (plus any listed in the optional private file $home/ref-bases-extra.txt when no
# base argument is given: one name per line, # comments and blank lines ignored, matching ^[A-Za-z0-9_-]{1,64}$)
# are touched, never an account or store base. A base that is already this engine's
# is left alone (no boot); one with an app running in one of its environments waits up to 15 min.
#   scripts/ref-bases-refresh.sh <controller binary> [base ...]
# Exit 0: every named base is this engine's; 1: a base failed or waited out (it stays as it was; the JSON
# result names it and why); 75: another base refresh holds the lock (retry); 2: usage or invalid/unreadable
# ref-bases-extra.txt. The engine is the controller's default (VMMATE_WINE_APP to change it).
set -u
ctl=${1:-}
[ -x "$ctl" ] || { echo "usage: $0 <controller binary> [base ...]" >&2; exit 2; }
shift
home=${VMMATE_HOME:-$HOME/.vmmate}
if [ $# -gt 0 ]; then
  bases=("$@")
else
  bases=(win64-ref1-full win64-ref1 win64-ref1-full-co1 win64-ref1-full-nocrash win64-ref1-full-vcrun)
  extra="$home/ref-bases-extra.txt"
  if [ -e "$extra" ] || [ -L "$extra" ]; then
    if [ ! -f "$extra" ] || [ ! -r "$extra" ]; then
      echo "ref-bases-refresh: cannot read $extra" >&2
      exit 2
    fi
    lineno=0
    line=""
    while IFS= read -r line || [ -n "$line" ]; do
      lineno=$((lineno + 1))
      line=${line%%[[:blank:]]#*}
      while [ -n "$line" ]; do
        case $line in
          [[:blank:]]*) line=${line#?} ;;
          *[[:blank:]]) line=${line%?} ;;
          *) break ;;
        esac
      done
      case $line in ''|'#'*) continue ;; esac
      case $line in
        *[!abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-]*)
          echo "ref-bases-refresh: $extra:$lineno: invalid base name '$line' (must match ^[A-Za-z0-9_-]{1,64}$)" >&2
          exit 2
          ;;
      esac
      if [ "${#line}" -gt 64 ]; then
        echo "ref-bases-refresh: $extra:$lineno: base name '$line' exceeds 64 characters" >&2
        exit 2
      fi
      bases+=("$line")
    done < "$extra" || { echo "ref-bases-refresh: cannot read $extra" >&2; exit 2; }
  fi
fi
present=()
for b in "${bases[@]}"; do
  if [ -f "$home/bases/$b/system.reg" ]; then present+=("$b"); else echo "ref-bases-refresh: no base $b in $home/bases (skipped)" >&2; fi
done
[ ${#present[@]} -gt 0 ] || exit 0
list=$(IFS=,; echo "${present[*]}")
echo "ref-bases-refresh: $list" >&2
out=$(VMMATE_BASE_AUTOREFRESH=1 "$ctl" setup bases --only "$list" --json); rc=$?
printf '%s\n' "$out"
case $out in *'another base refresh runs'*) echo "ref-bases-refresh: another base refresh holds the lock: retry (75)" >&2; exit 75;; esac
exit $rc
