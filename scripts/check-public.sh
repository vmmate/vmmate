#!/usr/bin/env bash
# check-public.sh: contributor and public CI checks (macOS bash 3.2 and Linux).
# No host locks. Starts no program from outside this copy except the build tools; writes and downloads
# only into the Cargo home (the crates), the Cargo target dir and temp.
#
#   scripts/check-public.sh [--static | --lint | --test | --all]   (default: --all)
set -uo pipefail
source "$HOME/.cargo/env" 2>/dev/null || true
cd "$(dirname "$0")/.." || exit 1

MODE=all
if [ $# -gt 1 ]; then
  echo "usage: scripts/check-public.sh [--static | --lint | --test | --all]" >&2
  exit 64
fi
if [ $# -eq 1 ]; then
  case "$1" in
    --static) MODE=static ;;
    --lint) MODE=lint ;;
    --test) MODE=test ;;
    --all) MODE=all ;;
    *) echo "usage: scripts/check-public.sh [--static | --lint | --test | --all]" >&2; exit 64 ;;
  esac
fi

TMP_LOG=
trap 'rm -f "${TMP_LOG:-}"' EXIT

OS=$(uname -s)
MACOS_EX=()
if [ "$OS" != Darwin ]; then
  MACOS_FILE=scripts/macos-only-crates.txt
  if [ ! -f "$MACOS_FILE" ]; then
    echo "check-public.sh: missing $MACOS_FILE" >&2
    exit 1
  fi
  while IFS=$'\t' read -r crate _why || [ -n "${crate:-}" ]; do
    case "$crate" in ''|[[:space:]]*|'#'*) continue ;; esac
    MACOS_EX+=(--exclude "$crate")
  done <"$MACOS_FILE"
  if [ ${#MACOS_EX[@]} -eq 0 ]; then
    echo "check-public.sh: $MACOS_FILE has no entries" >&2
    exit 1
  fi
fi

# no crash handler from an installed or older VMMate (scripts/nocrash.sh), no download into the home folder
export VMMATE_NOCRASH=0 VMMATE_FLAKY_LOG=
if [ -z "${VMMATE_SCRIPT_CACHE:-}" ]; then
  VMMATE_SCRIPT_CACHE=${CARGO_TARGET_DIR:-$PWD/target}
  case "$VMMATE_SCRIPT_CACHE" in /*) ;; *) VMMATE_SCRIPT_CACHE=$PWD/$VMMATE_SCRIPT_CACHE ;; esac
  export VMMATE_SCRIPT_CACHE=$VMMATE_SCRIPT_CACHE/check-cache
fi

PRISTINE=${VMMATE_CX_PRISTINE:-$HOME/.vmmate/cache/cx-sources-26.3.0-pristine/wine}

# on_external_disk <path>: true when it is not on the startup disk (macOS), or can't be checked.
on_external_disk() {
  local p=$1 at
  while [ ! -e "$p" ] && [ "$p" != / ] && [ "$p" != . ]; do p=$(dirname "$p"); done
  at=$(df -P "$p" 2>/dev/null | sed -n '2s/^.*[0-9]% *//p')
  case "$at" in /|/System/Volumes/*) return 1 ;; esac
  return 0
}

run_static() {
  # the licence check reads every crate without the network
  if ! cargo fetch --locked; then
    echo "check-public.sh: could not download the crates (cargo fetch --locked). The static checks need them: connect to the internet and try again." >&2
    return 1
  fi
  (
    export VMMATE_CHECK_TIMES= VMMATE_CHECK_LOGS= VMMATE_CHECK_SLOT=0
    export VMMATE_PREGATE_STAMP=0 VMMATE_CHECK_KEEP_GOING=1
    [ -d "$PRISTINE" ] || export VMMATE_CHECK_NO_WINE_SOURCE=1
    scripts/check.sh --static
  )
}

run_lint() {
  local allow=()
  # Code only macOS uses looks unused on Linux, and some casts and returns only macOS needs look needless there.
  [ "$OS" = Darwin ] || allow=(-A dead-code -A clippy::unnecessary-cast -A clippy::needless-return)
  cargo clippy --workspace --all-targets --locked ${MACOS_EX[@]+"${MACOS_EX[@]}"} -- -D warnings ${allow[@]+"${allow[@]}"}
}

run_test() {
  local test_ex=() rc=0
  test_ex=(${MACOS_EX[@]+"${MACOS_EX[@]}"})
  if [ "$OS" = Darwin ]; then
    test_ex+=(--exclude vmmate-gpu --exclude vmmate-metal --exclude vmmate-d3d9)
    echo "INFO  excluding vmmate-gpu, vmmate-metal, vmmate-d3d9 (they open the graphics chip; run one at a time: cargo test -p <crate> -- --test-threads=1)"
    local target external=
    target=$(cargo metadata --no-deps --offline --format-version 1 2>/dev/null \
      | python3 -I -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])' 2>/dev/null) || target=
    if on_external_disk "$PWD" || [ -z "$target" ] || on_external_disk "$target" \
      || on_external_disk "${TMPDIR:-/tmp}"; then
      external=1
      test_ex+=(--exclude vmmate-xvol)
      echo "INFO  excluding vmmate-xvol: this copy, its build folder or TMPDIR is on an external disk, where these tests make macOS open a permission window. To run them, keep all three on the startup disk."
    fi
    if [ -n "$external" ] && [ "${VMMATE_CHECK_APP:-0}" = 1 ]; then
      echo "INFO  VMMATE_CHECK_APP=1 has no effect from an external disk, for the same reason"
    fi
    if [ "${VMMATE_CHECK_APP:-0}" != 1 ] || [ -n "$external" ]; then
      test_ex+=(--exclude vmmate --exclude vmmate-statusbar --exclude vmmate-present)
      echo "INFO  excluding vmmate, vmmate-statusbar, vmmate-present (their tests start the app's own processes; set VMMATE_CHECK_APP=1 to run them)"
    fi
  fi
  if [ ! -d "$PRISTINE" ] && [ -z "${VMMATE_WINE_SRC:-}" ]; then
    export VMMATE_CHECK_NO_WINE_SOURCE=1
    echo "INFO  no Wine source: the test that compares our exports with it is skipped (engine/fetch-source.sh fetches it)"
  fi
  TMP_LOG=$(mktemp "${TMPDIR:-/tmp}/vmmate-check-public.XXXXXX") || return 1
  local set name sets=() skip=()
  if [ "$OS" != Darwin ]; then
    # Its tests need about 12 GB in one run. In three parts none needs more than 6, so GitHub's machines are large enough.
    test_ex+=(--exclude vmmate-d3d-ndll)
    sets=("ctx:: d3d9" "abi dispatch dynpool recorder swapchain" "")
  fi
  cargo test --workspace --no-fail-fast --locked ${test_ex[@]+"${test_ex[@]}"} 2>&1 | tee "$TMP_LOG" || rc=$?
  for set in ${sets[@]+"${sets[@]}"}; do
    # shellcheck disable=SC2086
    cargo test -p vmmate-d3d-ndll --no-fail-fast --locked -- $set ${skip[@]+"${skip[@]}"} 2>&1 | tee -a "$TMP_LOG" || rc=$?
    for name in $set; do skip+=(--skip "$name"); done
  done
  if [ "$rc" = 0 ]; then
    if ! python3 -I scripts/test-summaries.py "$TMP_LOG"; then
      echo "FAIL  test (a test binary ended without its summary)"
      rc=1
    fi
  fi
  rm -f "$TMP_LOG"
  TMP_LOG=
  return "$rc"
}

FAILED=()
run_step() {
  local name=$1 fn=$2
  echo "=== $name ==="
  if "$fn"; then
    echo "PASS  $name"
  else
    echo "FAIL  $name"
    FAILED+=("$name")
  fi
}

case "$MODE" in
  static) run_step static run_static ;;
  lint)   run_step lint run_lint ;;
  test)   run_step test run_test ;;
  all)    run_step static run_static
          run_step lint run_lint
          run_step test run_test ;;
esac

if [ ${#FAILED[@]} -eq 0 ]; then
  echo "PUBLIC CHECKS PASS"
  exit 0
fi
echo "PUBLIC CHECKS FAILED: ${FAILED[*]}"
exit 1
