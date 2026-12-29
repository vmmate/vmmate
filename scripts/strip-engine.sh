#!/usr/bin/env bash
# Strip the DWARF debug sections from an engine's Windows (PE) modules, and replace the
# copies of those modules in a base prefix with the stripped ones.
#
# Wine builds its PE modules with -g and installs them unstripped: vmm4's x86_64-windows +
# i386-windows are 1.44 GB (CrossOver 26.3, same source: 278 MB). The .debug_* sections are
# part of the mapped image, and apps that hash their loaded modules read every byte:
# Firefox's untrusted-modules check SHA-256s each unsigned module (every Wine builtin) about
# 8 s and 24 s after launch, ~3 CPU-s under Rosetta with the debug info, most of the
# "idle" CPU the compat suite saw. Nothing in VMMate reads Wine's DWARF (no winedbg
# symbolisation in gap reports). `wineboot` copies the builtins into the prefix
# (C:\windows\system32, syswow64), and apps open those copies by module path, so a base made
# before stripping needs its copies replaced too (only files byte-identical to the engine's
# unstripped module are touched; Mono, Gecko, ICU and app files are left alone).
#
# Usage: scripts/strip-engine.sh <Wine.app> [<original Wine.app> <base dir>]
#   Strips <Wine.app> in place (run it on a fresh build, or on a `cp -c` copy of an
#   installed engine, never on an engine other environments use). With the original engine
#   and a base directory (a `cp -c` copy of an existing base), the base's copies of the
#   original's modules are replaced by clones of the stripped ones.
# Needs Homebrew mingw-w64 (x86_64-w64-mingw32-strip / i686-w64-mingw32-strip), which the
# helper build already requires.
set -euo pipefail
APP=${1:?Wine.app to strip}; ORIG=${2:-}; BASE=${3:-}
LIB="$APP/Contents/Resources/wine/lib/wine"
[ -d "$LIB/x86_64-windows" ] || { echo "not a Wine.app: $APP" >&2; exit 1; }
is_pe() { [ "$(head -c 2 "$1")" = "MZ" ]; }

strip_dir() { # dir strip-tool
  local n=0 before after f
  before=$(du -sk "$1" | cut -f1)
  while IFS= read -r -d '' f; do
    is_pe "$f" || continue
    # Rewrite through a temp file; keep the original if strip rejects it.
    if "$2" --strip-debug -o "$f.strip.$$" "$f" 2>/dev/null; then
      chmod "$(stat -f %Lp "$f")" "$f.strip.$$" && mv "$f.strip.$$" "$f"; n=$((n + 1))
    else
      rm -f "$f.strip.$$"
    fi
  done < <(find "$1" -type f ! -name '*.a' -print0)
  after=$(du -sk "$1" | cut -f1)
  echo "$(basename "$1"): stripped $n modules, $((before / 1024)) -> $((after / 1024)) MB"
}
strip_dir "$LIB/x86_64-windows" x86_64-w64-mingw32-strip
strip_dir "$LIB/i386-windows" i686-w64-mingw32-strip

[ -n "$BASE" ] || exit 0
OLIB="$ORIG/Contents/Resources/wine/lib/wine"
[ -d "$OLIB/x86_64-windows" ] && [ -d "$BASE/drive_c/windows" ] || { echo "need <original Wine.app> <base dir>" >&2; exit 1; }
for pair in system32:x86_64-windows syswow64:i386-windows; do
  dir="$BASE/drive_c/windows/${pair%%:*}"; arch=${pair#*:}; n=0
  [ -d "$dir" ] || continue
  while IFS= read -r -d '' f; do
    name=$(basename "$f")
    # The engine module of that name (APFS lookups are case-insensitive, like Windows).
    o="$OLIB/$arch/$name"
    [ -f "$o" ] && cmp -s "$f" "$o" || continue
    rm -f "$f" && cp -c "$LIB/$arch/$name" "$f"; n=$((n + 1))
  done < <(find "$dir" -type f -print0)
  echo "base ${pair%%:*}: replaced $n module copies"
done
du -sh "$BASE/drive_c/windows/system32" "$BASE/drive_c/windows/syswow64" 2>/dev/null || true
