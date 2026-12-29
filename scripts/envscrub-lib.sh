# shellcheck shell=bash
# envscrub-lib.sh: es_scrub removes the secret variables crates/vmmate-envscrub/denylist.txt names from this
# shell's environment before it starts a job (sourced by detach.sh and with-lock.sh).
# Exact names keep through VMMATE_ENV_ALLOW=NAME[,NAME...]. Fail-safe: returns 78 (EX_CONFIG) without a
# usable list, or when a listed variable is still exported after the scrub; the caller must not start the
# job then. Bash 3.2 (macOS /bin/bash): no ${v^^}, nocasematch for the case-insensitive compare.
es_list() { printf '%s' "${BASH_SOURCE[0]%/*}/../crates/vmmate-envscrub/denylist.txt"; }
es_scrub() {
  local f e n p hit pats=() keep=() allow=() nocase=0 bad=
  f=$(es_list)
  if [ ! -r "$f" ]; then echo "envscrub: cannot read the denylist $f" >&2; return 78; fi
  while IFS= read -r e || [ -n "$e" ]; do
    e=${e%%#*}; e=${e//[[:space:]]/}
    [ -n "$e" ] || continue
    case ${e#!} in ''|*[!A-Za-z0-9_*]*) echo "envscrub: bad denylist entry '$e' in $f" >&2; return 78 ;; esac
    case $e in '!'*) keep+=("${e#!}") ;; *) pats+=("$e") ;; esac
  done <"$f"
  if [ ${#pats[@]} -eq 0 ]; then echo "envscrub: the denylist $f holds no entry" >&2; return 78; fi
  # no compgen (a bash without programmable completion) would list nothing and remove nothing
  compgen -e >/dev/null 2>&1 || { echo "envscrub: compgen -e failed" >&2; return 78; }
  # exact names (no globbing), compared with [ = ]: nocasematch changes only case and [[ ]]
  IFS=$', \t\n' read -r -a allow <<<"${VMMATE_ENV_ALLOW:-}"
  shopt -q nocasematch && nocase=1
  shopt -s nocasematch
  for n in $(compgen -e); do
    hit=0
    for p in ${allow[@]+"${allow[@]}"}; do [ "$n" = "$p" ] && hit=2 && break; done
    [ $hit = 0 ] || continue
    for p in "${pats[@]}"; do
      # shellcheck disable=SC2254
      case $n in $p) hit=1; break ;; esac
    done
    [ $hit = 1 ] || continue
    for p in ${keep[@]+"${keep[@]}"}; do
      case $n in "$p") hit=0; break ;; esac
    done
    [ $hit = 1 ] || continue
    unset -v "$n" 2>/dev/null
    case " $(compgen -e | tr '\n' ' ') " in *" $n "*) bad="$bad $n" ;; esac
  done
  [ $nocase = 1 ] || shopt -u nocasematch
  if [ -n "$bad" ]; then echo "envscrub: could not remove$bad (read-only?)" >&2; return 78; fi
  return 0
}
