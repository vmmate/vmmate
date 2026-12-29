#!/usr/bin/env bash
# arm64-x18-audit.sh <dir-or-files...>: list every instruction in aarch64-windows PE modules that
# reads or writes x18/w18 (docs/designs/arm64-wine.md, blocker "x18"). XNU zeroes x18 on every
# return to user mode, so a native arm64 Windows module that touches x18 cannot run on macOS:
# VMMate's own PE modules must report none. Prints "<module>: <count>" per module with uses
# and the first uses; exits 1 if any module uses x18.
set -euo pipefail
OBJDUMP=${OBJDUMP:-/opt/homebrew/opt/llvm/bin/llvm-objdump}
files=()
for a in "$@"; do
  if [ -d "$a" ]; then
    while IFS= read -r f; do files+=("$f"); done < <(find "$a" -type f \( -name '*.dll' -o -name '*.exe' -o -name '*.drv' -o -name '*.sys' -o -name '*.ocx' -o -name '*.acm' -o -name '*.cpl' \))
  else files+=("$a"); fi
done
bad=0
for f in "${files[@]}"; do
  hits=$("$OBJDUMP" -d --no-show-raw-insn "$f" 2>/dev/null | grep -E '[ ,[{]([xw]18)([],}]|$|[ ,])' || true)
  [ -z "$hits" ] && continue
  n=$(printf '%s\n' "$hits" | wc -l | tr -d ' ')
  echo "$f: $n"
  printf '%s\n' "$hits" | head -3 | sed 's/^/    /'
  bad=1
done
echo "modules checked: ${#files[@]}"
exit $bad
