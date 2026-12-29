#!/usr/bin/env bash
# x86-difforacle-fuzz.sh: the long campaign of the x86 differential oracle (X86-DIFFORACLE,
# docs/designs/x86-difforacle.md): seeded random x86-64 and i386 programs with a real CFG run
# under the interpreter (the oracle) and every tier preset (tier 1 under the lever sets, the
# engine's configuration, tier-1 regions, DISPATCH2, tier 2), the state at every fault and at the
# end compared; mismatches are reported with a replay line and the run goes on.
#
# Usage: scripts/x86-difforacle-fuzz.sh [--secs N] [--seed S] [--count N] [--bits 64|32|both]
#          [--tiers LIST] [--family NAME] [--smc] [--strict] [--release] [--out DIR]
#   --secs     time limit of the campaign (default 3600); the whole job is cut at secs + 600
#   --seed     first seed (default: the epoch seconds times 1000, so runs cover new seeds)
#   --count    programs per bitness at most (default: until the time limit)
#   --bits     64, 32 or both (default both on Linux; macOS runs x64 only: no i386 window)
#   --tiers    tier presets (tests/difforacle/oracle.rs preset(); default all of them)
#   --family   a DEFAULT-ON AUDIT seed family (edge, rmw, granule, rep, mmx, mix; progen.rs
#              Opts::family) or all (the families in turn by seed); its default tiers are the
#              shipping translator's (allon, allon-t2) and engine, t2
#   --smc      guest self-modifying code and guest JIT in every program (default every 4th)
#   --strict   report the known differences (KNOWN in oracle.rs) as mismatches too
#   --release  an optimised build (default: debug, with overflow checks and debug assertions)
#   --out      directory for the log and mismatches.txt (default target/difforacle-fuzz)
# macOS: a native build (light-build lock), the run under scripts/nocrash.sh. Linux: the aarch64
# build under qemu-aarch64 (as scripts/x86-linux-jit-tests.py), qemu 9 or newer.
# Every seed is logged before it runs ("SEED <n> <bits>"), so a hang or a crash names its seed:
# replay it with VMMATE_X86_DIFFORACLE_SEED=<n> VMMATE_X86_DIFFORACLE_BITS=<bits> and the
# test 'replay' (--ignored --nocapture).
# Exit: 0 no mismatch, 1 mismatches (mismatches.txt), 2 build or usage error, 3 the run died or
# was cut (its last SEED line printed), 75 the light-build lock was busy or an FPS quiet window
# (~/.vmmate/locks/quiet, or under VMMATE_HOME) was up at the start or began during the run
# (the campaign stops at the next seed and names it).
set -uo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
ROOT=$(cd "$(dirname "$0")/.." && pwd)
SECS=3600 SEED= COUNT= BITS= TIERS= FAMILY= SMC=0 STRICT=0 PROFILE=() OUT=
usage() { echo "usage: see the header of $0" >&2; exit 2; }
while [ $# -gt 0 ]; do
  case $1 in
    --secs|--seed|--count|--bits|--tiers|--family|--out) [ $# -ge 2 ] || usage ;;
  esac
  case $1 in
    --secs) SECS=$2; shift ;;
    --seed) SEED=$2; shift ;;
    --count) COUNT=$2; shift ;;
    --bits) BITS=$2; shift ;;
    --tiers) TIERS=$2; shift ;;
    --family) FAMILY=$2; shift ;;
    --smc) SMC=1 ;;
    --strict) STRICT=1 ;;
    --release) PROFILE=(--release) ;;
    --out) OUT=$2; shift ;;
    *) usage ;;
  esac
  shift
done
for v in "$SECS" "$SEED" "$COUNT"; do
  case $v in *[!0-9]*) echo "--secs, --seed and --count take a number" >&2; exit 2 ;; esac
done
[ -n "$SECS" ] || usage
case $BITS in ''|64|32|both) ;; *) usage ;; esac
case $FAMILY in ''|edge|rmw|granule|rep|mmx|mix|all) ;; *) usage ;; esac
if [ "$(uname -s)" = Darwin ]; then
  [ "$BITS" = 32 ] && { echo "--bits 32: no i386 window on macOS" >&2; exit 2; }
  # (an FPS quiet window: no campaign starts; a queue-runner line retries on 75)
  QUIET=${VMMATE_HOME:-$HOME/.vmmate}/locks/quiet
  [ -e "$QUIET" ] && { echo "quiet window ($QUIET)" >&2; exit 75; }
fi
SEED=${SEED:-$(( $(date +%s) * 1000 ))}
TD=${CARGO_TARGET_DIR:-$ROOT/target}
OUT=${OUT:-$TD/difforacle-fuzz}
case $OUT in /*) ;; *) OUT=$PWD/$OUT ;; esac
mkdir -p "$OUT" || exit 2
LOG=$OUT/fuzz-$(date +%Y%m%d-%H%M%S)-$SEED.log
export VMMATE_X86_DIFFORACLE_SEED=$SEED VMMATE_X86_DIFFORACLE_SECS=$SECS \
  VMMATE_X86_DIFFORACLE_OUT=$OUT/mismatches.txt RUST_BACKTRACE=1
[ -n "$COUNT" ] && export VMMATE_X86_DIFFORACLE_COUNT=$COUNT
[ -n "$BITS" ] && export VMMATE_X86_DIFFORACLE_BITS=$BITS
[ -n "$TIERS" ] && export VMMATE_X86_DIFFORACLE_TIERS=$TIERS
[ -n "$FAMILY" ] && export VMMATE_X86_DIFFORACLE_FAMILY=$FAMILY
[ "$SMC" = 1 ] && export VMMATE_X86_DIFFORACLE_SMC=1
[ "$STRICT" = 1 ] && export VMMATE_X86_DIFFORACLE_STRICT=1
cd "$ROOT" || exit 2
echo "x86-difforacle-fuzz: first seed $SEED, ${SECS}s, log $LOG"
if [ "$(uname -s)" = Darwin ]; then
  build() { scripts/with-lock.sh light-build cargo test -p vmmate-x86 ${PROFILE[@]+"${PROFILE[@]}"} --test difforacle --no-run --message-format=json; }
  RUN=("$ROOT/scripts/nocrash.sh")
else
  export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER:-aarch64-linux-gnu-gcc}
  export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS=${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS:-"-Ctarget-cpu=apple-m1 -Ctarget-feature=-sb,-ssbs,-frintts"}
  build() { cargo test -p vmmate-x86 ${PROFILE[@]+"${PROFILE[@]}"} --target aarch64-unknown-linux-gnu --test difforacle --no-run --message-format=json; }
  Q=${QEMU_AARCH64:-$(command -v qemu-aarch64-static || command -v qemu-aarch64)} || { echo "no qemu-aarch64" >&2; exit 2; }
  [ -e /proc/sys/fs/binfmt_misc/qemu-aarch64 ] || echo "warning: qemu-aarch64 binfmt is not registered" >&2
  RUN=("$Q" -cpu neoverse-v1,sve=off -L /usr/aarch64-linux-gnu)
  export QEMU_CPU=neoverse-v1,sve=off QEMU_LD_PREFIX=/usr/aarch64-linux-gnu
fi
BIN=$(build 2>"$OUT/build.log" | python3 -I -c '
import json, sys
for line in sys.stdin:
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if m.get("reason") == "compiler-artifact" and m.get("target", {}).get("name") == "difforacle" and m.get("executable"):
        print(m["executable"])
')
rc=$?
if [ -z "$BIN" ]; then
  grep -q "exit 75\|LK_MAX_WAIT" "$OUT/build.log" && exit 75
  tail -n 20 "$OUT/build.log"; echo "build failed (rc $rc)"; exit 2
fi
cd "$ROOT/crates/vmmate-x86" || exit 2
[ -n "${QUIET:-}" ] && [ -e "$QUIET" ] && { echo "quiet window ($QUIET)" >&2; exit 75; }
timeout -k 30 $(( 10#$SECS + 600 )) "${RUN[@]}" "$BIN" fuzz --ignored --nocapture --test-threads=1 >"$LOG" 2>&1
rc=$?
grep -E '^FUZZ' "$LOG" | tail -n 1
if grep -q '^QUIET' "$LOG" && [ $rc = 0 ]; then
  echo "x86-difforacle-fuzz: stopped for an FPS quiet window; resume from $(grep '^QUIET' "$LOG" | grep -o 'seed [0-9]*')"
  exit 75
fi
if grep -q '^FUZZ' "$LOG"; then
  if [ $rc = 0 ]; then echo "x86-difforacle-fuzz: no mismatch"; exit 0; fi
  echo "x86-difforacle-fuzz: $(grep -c '^MISMATCH' "$LOG") mismatches, reports in $OUT/mismatches.txt"
  exit 1
fi
grep -q "unknown tier" "$LOG" && { grep -m1 "unknown tier" "$LOG" >&2; exit 2; }
echo "x86-difforacle-fuzz: the run ended without its summary (rc $rc); last seed: $(grep '^SEED' "$LOG" | tail -n 1)"
exit 3
