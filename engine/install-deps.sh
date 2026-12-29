#!/usr/bin/env bash
# The engine's third-party dylibs (Gcenx's x86_64 MacPorts builds), pinned by engine/deps.sha256
# Called by engine/build-v2.sh; usable on its own.
#
# Usage: engine/install-deps.sh --verify <gcenx-lib>    the source dir holds exactly the pinned
#                                                       dylibs, each with its pinned sha256
#        engine/install-deps.sh <gcenx-lib> <prefix>    verify, then copy each pinned dylib into
#                                                       <prefix>/lib (symlinks dereferenced, as
#                                                       before), link it from lib/wine/x86_64-unix
#                                                       (Wine dlopen()s from the unix module dir;
#                                                       @loader_path deps resolve inside lib/) and
#                                                       verify the installed copies again.
# Fails on: a missing, extra or modified dylib; a destination file that already exists (the
# destination must not hold any of them yet); any copy or link error.
set -euo pipefail
MANIFEST="$(cd "$(dirname "$0")" && pwd)/deps.sha256"
VERIFY_ONLY=0
if [ "${1:-}" = "--verify" ]; then VERIFY_ONLY=1; shift; fi
SRC=${1:?usage: install-deps.sh [--verify] <gcenx-lib> [prefix]}
[ -d "$SRC" ] || { echo "no such dir: $SRC" >&2; exit 2; }
PINS=$(mktemp); trap 'rm -f "$PINS"' EXIT
grep -v '^#' "$MANIFEST" | grep . > "$PINS"

check() {  # <dir>: every pinned name present with its hash
  (cd "$1" && shasum -a 256 -c --quiet "$PINS") || { echo "dependency manifest check FAILED in $1" >&2; exit 1; }
}
check "$SRC"
extra=$(cd "$SRC" && for f in *.dylib; do grep -q "  $f\$" "$PINS" || echo "$f"; done)
[ -z "$extra" ] || { echo "dylibs not pinned in engine/deps.sha256 (add them deliberately, with a notices.tsv row):" >&2; echo "$extra" >&2; exit 1; }
n=$(wc -l < "$PINS" | tr -d ' ')
if [ "$VERIFY_ONLY" = 1 ]; then echo "verified $n pinned dylibs in $SRC"; exit 0; fi

PREFIX=${2:?prefix}
[ -d "$PREFIX/lib/wine/x86_64-unix" ] || { echo "no Wine install at $PREFIX (lib/wine/x86_64-unix missing)" >&2; exit 2; }
while read -r _ name; do
  for d in "$PREFIX/lib/$name" "$PREFIX/lib/wine/x86_64-unix/$name"; do
    if [ -e "$d" ] || [ -L "$d" ]; then echo "destination not empty: $d exists" >&2; exit 1; fi
  done
done < "$PINS"
while read -r _ name; do
  cp -L "$SRC/$name" "$PREFIX/lib/$name"
  ln -s "../../$name" "$PREFIX/lib/wine/x86_64-unix/$name"
done < "$PINS"
check "$PREFIX/lib"
check "$PREFIX/lib/wine/x86_64-unix"
echo "installed $n pinned dylibs into $PREFIX/lib"
