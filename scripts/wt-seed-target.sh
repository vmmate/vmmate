#!/bin/bash
# Seed a fresh worktree's cargo target directory from another worktree by APFS clone (infra1, 2026-11-02):
#   scripts/wt-seed-target.sh <src-worktree> <dst-worktree> [<subdir>...]
# Copies <src>/target to <dst>/target with `cp -c -R` (clonefile(2): no data is copied, the clone shares
# the source's blocks until either side rewrites a file), only when <dst>/target does not exist yet.
# With <subdir>s (e.g. `release`) only those parts of target/ are cloned.
#
# Why it is safe: this is not a shared CARGO_TARGET_DIR: the two trees are
# independent after the clone, so the source lane's later builds never touch ours. Cargo's
# fingerprints of workspace crates hash their absolute source path, so every workspace crate of <dst>
# is rebuilt from <dst>'s sources (none is taken over from <src>); what the clone saves is the
# third-party crates (crates.io and git deps: same package id, same flags, so "Fresh") and their build
# scripts. Use a source on the same toolchain and the same Cargo.lock for the most reuse; a different
# one is still correct (cargo rebuilds what differs) and only saves less.
# Exit 0 seeded, 3 skipped (dst/target exists), 2 usage or not a directory, 1 clone failed (the
# partial copy is removed).
set -u
[ $# -ge 2 ] || { echo "usage: $0 <src-worktree> <dst-worktree> [<target subdir>...]" >&2; exit 2; }
src=$1 dst=$2
shift 2
[ -d "$src/target" ] && [ ! -L "$src/target" ] || { echo "wt-seed-target: $src/target is not a directory" >&2; exit 2; }
[ -d "$dst" ] || { echo "wt-seed-target: $dst is not a directory" >&2; exit 2; }
[ "$(cd "$src" && pwd -P)" != "$(cd "$dst" && pwd -P)" ] || { echo "wt-seed-target: source and destination are the same" >&2; exit 2; }
if [ -e "$dst/target" ] || [ -L "$dst/target" ]; then
  echo "wt-seed-target: $dst/target exists: not seeded" >&2
  exit 3
fi
tmp="$dst/.target.seed.$$"
rm -rf "$tmp"
t0=$(date +%s)
ok=1
if [ $# -eq 0 ]; then
  cp -c -p -R "$src/target" "$tmp" || ok=0
else
  mkdir "$tmp" || ok=0
  for s in "$@"; do
    case $s in */*|.*|'') echo "wt-seed-target: bad subdir '$s'" >&2; ok=0; break ;; esac
    [ -d "$src/target/$s" ] || { echo "wt-seed-target: no $src/target/$s" >&2; ok=0; break; }
    cp -c -p -R "$src/target/$s" "$tmp/$s" || { ok=0; break; }
  done
  [ -f "$src/target/CACHEDIR.TAG" ] && [ "$ok" = 1 ] && cp -c "$src/target/CACHEDIR.TAG" "$tmp/"
fi
# a lane's lock dirs or temp files never come along: only cargo's output
rm -rf "$tmp/tmp" 2>/dev/null
if [ "$ok" != 1 ] || ! mv "$tmp" "$dst/target"; then
  rm -rf "$tmp"
  echo "wt-seed-target: clone failed; nothing seeded" >&2
  exit 1
fi
echo "wt-seed-target: $dst/target cloned from $src/target in $(( $(date +%s) - t0 )) s"
