#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Run the x86-to-ARM64 translator's mutation test and explain the final summary in plain words.
#
# Usage:
#   scripts/mutation-demo.sh [--survivors]
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$SCRIPT_DIR/.." && pwd)

SURVIVORS=0
EXPLAIN_ONLY=0
EXPLAIN_LINE=""

usage() {
  cat <<'EOF'
Usage:
  scripts/mutation-demo.sh [--survivors]

Options:
  --survivors   Set VMMATE_X86_MUTATION_SURVIVORS=1 to print every surviving mutant.
  -h, --help    Show this help.
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --survivors)
      SURVIVORS=1
      shift
      ;;
    --explain-line)
      [ $# -ge 2 ] || { printf 'mutation-demo.sh: --explain-line requires an argument\n' >&2; exit 64; }
      EXPLAIN_ONLY=1
      EXPLAIN_LINE=$2
      shift 2
      ;;
    --explain-line=*)
      EXPLAIN_ONLY=1
      EXPLAIN_LINE=${1#--explain-line=}
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      printf 'mutation-demo.sh: unknown option: %s\n' "$1" >&2
      usage >&2
      exit 64
      ;;
  esac
done

# Format from crates/vmmate-x86/tests/mutation.rs:
#   mutation: {all} mutants over {forms} forms: {wrong} wrong, {slower} only slower, {lived} survive
explain_mutation_line() {
  local line=$1
  local re='^mutation: ([0-9]+) mutants over ([0-9]+) forms: ([0-9]+) wrong, ([0-9]+) only slower, ([0-9]+) survive$'
  local total forms wrong slower survived

  # Strip trailing CR if present.
  line=${line%$'\r'}

  if [[ ! $line =~ $re ]]; then
    printf 'mutation-demo.sh: malformed or missing summary line (got: %s)\n' "$line" >&2
    return 1
  fi

  total=${BASH_REMATCH[1]}
  forms=${BASH_REMATCH[2]}
  wrong=${BASH_REMATCH[3]}
  slower=${BASH_REMATCH[4]}
  survived=${BASH_REMATCH[5]}

  # Defensive arithmetic checks (force base 10 via 10# to avoid octal misparsing).
  if [ "$((10#$forms))" -le 0 ] || [ "$((10#$total))" -le 0 ]; then
    printf 'mutation-demo.sh: unexpected zero count in summary line: %s\n' "$line" >&2
    return 1
  fi
  if [ "$((10#$wrong + 10#$slower + 10#$survived))" -ne "$((10#$total))" ]; then
    printf 'mutation-demo.sh: counts do not add up (%s + %s + %s != %s) in: %s\n' \
      "$wrong" "$slower" "$survived" "$total" "$line" >&2
    return 1
  fi

  printf '\nPlain-English summary (%s broken translations across %s x86 instruction forms):\n' "$total" "$forms"
  printf '  %s broken and noticed  (wrong registers/flags/memory, crash, or hang caught)\n' "$wrong"
  printf '  %s only slower         (still correct, but fell back to the interpreter more often)\n' "$slower"
  printf '  %s not noticed         (each form has a fixed limit; the test fails above it)\n' "$survived"
  if [ "$SURVIVORS" -eq 0 ] && [ "$((10#$survived))" -gt 0 ]; then
    printf '  (Re-run with --survivors to list each surviving mutant and its ARM64 word.)\n'
  fi
  return 0
}

if [ "$EXPLAIN_ONLY" -eq 1 ]; then
  explain_mutation_line "$EXPLAIN_LINE"
  exit $?
fi

# At most 12 short lines explaining what is about to happen.
cat <<'EOF'
What is about to happen:
  1. For each x86 instruction form, we check the JIT's ARM64 output against
     our reference interpreter across many starting register and flag states.
  2. Then we deliberately break the translator's emitted ARM64 output one
     instruction at a time (replace with NOP, invert branch, swap register).
  3. Each mutant runs in an isolated child process on the same states to
     verify that our tests actually notice the breakage.
  4. At the end, every mutant is tallied as broken and noticed, only slower
     (fell back to the interpreter more often), or not noticed (bounded).

EOF

LOG=$(mktemp "${TMPDIR:-/tmp}/mutation-demo.XXXXXX")
trap 'rm -f "$LOG"' EXIT

rc=0
set +e
if [ "$SURVIVORS" -eq 1 ]; then
  (cd "$ROOT" && VMMATE_X86_MUTATION_SURVIVORS=1 \
    cargo test --release -p vmmate-x86 --test mutation -- --nocapture) 2>&1 | tee "$LOG"
  rc=${PIPESTATUS[0]}
else
  (cd "$ROOT" && \
    cargo test --release -p vmmate-x86 --test mutation -- --nocapture) 2>&1 | tee "$LOG"
  rc=${PIPESTATUS[0]}
fi
set -e

# Find the final summary line (skipping any earlier "mutation: N forms stalled under load..." line).
summary_line=$(grep -E '^mutation: [0-9]+ mutants over [0-9]+ forms: [0-9]+ wrong, [0-9]+ only slower, [0-9]+ survive$' "$LOG" | tail -n 1 || true)

if [ -z "$summary_line" ]; then
  printf '\nmutation-demo.sh: could not find the final "mutation:" summary line in test output.\n' >&2
  if [ "$rc" -ne 0 ]; then
    exit "$rc"
  fi
  exit 1
fi

if ! explain_mutation_line "$summary_line"; then
  if [ "$rc" -ne 0 ]; then
    exit "$rc"
  fi
  exit 1
fi

exit "$rc"
