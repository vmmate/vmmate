#!/usr/bin/env bash
# linux-pregate.sh: the checks a cloud lane (Linux x86_64, no Mac) runs before it pushes lane/<name>
# It catches on Linux what the M2 otherwise catches late: fmt, clippy (the
# Mac's own host gate, checked for aarch64-apple-darwin, plus the Windows targets), the static gates
# (patch series, compat database, guards, licences, generated files) and the portable crates' tests.
# It is not a merge gate: trains still run scripts/check.sh on the Mac.
#
#   scripts/linux-pregate.sh     ends "PREGATE PASS" or "PREGATE FAIL", with per-gate and per-stream times
#   PREGATE_STREAMS=mac scripts/linux-pregate.sh   only the mac stream: ends "PREGATE PARTIAL PASS" (exit 3), never a stamp
#
# Its "INFO  tests" line sums every test it ran by source (cargo test binaries, d3d under wine, wine-tests, a64-tests,
# ntmem-linux, x86-linux-jit: tally), and the mac stream names each workspace member whose tests it cannot run on
# x86_64 Linux, with the reason (SKIP lines, MACOS_ONLY). Every other member has a floor in PORTABLE_MIN: one whose tests
# vanish from "tests portable crates" (moved into MACOS_ONLY, behind a cfg) fails the run.
#
# Exit: 0 PREGATE PASS; 3 PREGATE PARTIAL PASS (PREGATE_STREAMS ran some streams only: not a pass of the tree, and no
# stamp); 1 PREGATE FAIL (a gate failed, or setup did); 69 PREGATE ENVIRONMENT: the
# machine, not the tree, failed (the preflight after setup, or a gate that failed on a full disk while the disk is still
# under the floors at the end; one line says which), and no stamp is written; 64 a bad PREGATE_PYTHON or
# PREGATE_STREAMS; 78 the environment scrub failed. The preflight (FLK2, 12 Nov: one pregate had 43 i686
# guest-crate failures from a disk another pregate on the machine had filled) checks: free space for target/ and for
# ${TMPDIR:-/tmp} (every Wine prefix lives there), the aarch64 binfmt registration and vm.overcommit_memory=1 (both
# set when sudo -n allows), wine with wine64 and wine32, a fresh Wine prefix running x86_64 and i686 programs, and no
# wineserver left serving a deleted prefix. The target/ floor is 16000 MB free before target/ is built and 4000 MB once
# target/debug and target/pregate-win exist (measured: see preflight); PREGATE_MIN_TARGET_MB=<MB> overrides it.
#
# Four streams run side by side (cargo serialises on a target dir's lock, so each cargo stream has its own):
#   static  scripts/check.sh --static (builds nothing)
#   mac     target/: the darwin stage, clippy for aarch64-apple-darwin (a check, no link, so every crate,
#           MACOS_ONLY included, type-checks on Linux with its tests; a named SKIP when the rustup target
#           is not installable), then clippy and tests of the crates that build for the Linux host (all but
#           MACOS_ONLY). The darwin stage alone on a project-size cloud machine (4 CPUs, 16 GB, 5 Nov
#           2026): 79 s cold (empty target dir), 18 s warm; 174 s cold inside a full run beside the other
#           streams. It fails on a type error in crates/vmmate (tested with a broken line, then reverted).
#   win     target/pregate-win: clippy for the Windows targets check.sh gates, the x86_64 links and the PE
#           import table check of those DLLs, and vmmate-d3d's lib tests under Wine on x86_64 and i686
#           (the GPU-executor ones skip, named; the rest must pass)
#   a64     target/pregate-a64: vmmate-ntmem's and vmmate-server's tests for aarch64 under qemu-aarch64 9+
#           (scripts/ntmem-linux-tests.py --quick; a named SKIP without qemu or the aarch64 cross tools)
#           import table check of those DLLs, and the aarch64 crates' tests under qemu-user
#           (scripts/a64-tests.py; a named SKIP without qemu-aarch64-static or the cross linker)
#           import table check of those DLLs, and the guest crates' own tests under Wine on x86_64 and
#           i686 (scripts/wine-tests.py)
#   scripts check.sh's run-phase script self-tests that Linux proves (scripts/pregate-stamp.py PROVES), as check.sh
#           runs them; the ones Linux cannot prove stay on the Mac (pregate-stamp.py's header and docs say why)
#   x86     target/pregate-x86: the x86 emulator's own tests under qemu-aarch64 (scripts/x86-linux-jit-tests.py), when
#           vmmate-x86 is affected since origin/main (PREGATE_X86=1 always, 0 never; a named SKIP otherwise). A
#           filter, not a proof: qemu is not an Apple core (no ESR record, no misaligned LDAR/LDXR fault, no FPCR
#           trap enables, no Rosetta oracle), so check.sh's emulator gates still run on the Mac
# The stamp: on PREGATE PASS from a clean checkout whose HEAD did not move, refs/pregate/<tree> records
# the tree, every PASS and named SKIP, the script hashes, the toolchain and the Python version (scripts/pregate-stamp.py).
# PREGATE_PUSH_STAMP=1 pushes it to origin (only this script pushes a stamp, never by hand, never
# forced): check.sh --fast, --precheck and --static on the Mac then skip the gates it proves for that exact tree, and
# print which and why. The merge gate never reads it. The Python gates are proven only for the Mac's Python
# major.minor: PREGATE_PYTHON=<python3> runs every gate with that interpreter (e.g. uv python install 3.15, then
# PREGATE_PYTHON=$(uv python find 3.15)).
# engine/patches-lane: when a lane branch has files there, check.sh --static runs with VMM_LANE_PATCHES=1
# (the patch series gate in build order, lane patches last) and says so.
# Setup (first run on a fresh machine; later runs reuse target/ and the caches): the rustup targets,
# mingw-w64 (apt-get, passwordless sudo), the pinned CrossOver source tarball and its pristine tree (the
# patch series and text tables gates read it), the windows crate sources the d3d generators read.
# The aarch64 binfmt registration (qemu-user for the self-spawning aarch64 tests) is checked before the streams start
# and re-registered when lost after a wake (scripts/binfmt-aarch64.sh; a FAIL names the command when sudo -n refuses).
# Mac only, never run here: every aarch64-apple-darwin link and check.sh's run phase (GPU, engine,
# emulator, lock and app tests); the i686 DLL links (Ubuntu's i686 mingw-w64 unwinds with DWARF, the Mac's
# Homebrew one with SJLJ, so the crates' own _Unwind_Resume stubs collide with libgcc_eh's; i686 test
# harnesses unwind and carry no stub, so stream_win links those); the
# llvm-mingw builds (aarch64, ARM64EC). PREGATE_JOBS (default: every CPU) is each cargo stream's job count.
set -uo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
source "$HOME/.cargo/env" 2>/dev/null || true
cd "$(dirname "$0")/.." || exit 1
# The agent host's secrets (CAPY_API_KEY, *_TOKEN, ...) never reach a gate: the test phase runs outside
# with-lock.sh, and test binaries spawn without the controller's main(). Fail-safe: exit 78.
# shellcheck source=scripts/envscrub-lib.sh
. scripts/envscrub-lib.sh && es_scrub || { echo "linux-pregate.sh: environment scrub failed: not run" >&2; exit 78; }
export CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=${PREGATE_JOBS:-$(nproc)}
T0=$(date +%s)
D=$(mktemp -d "${TMPDIR:-/tmp}/linux-pregate.XXXXXX") \
  || { echo "PREGATE ENVIRONMENT: cannot make a directory in ${TMPDIR:-/tmp} (exit 69, no stamp)"; exit 69; }
trap 'kill $(jobs -p) 2>/dev/null; rm -rf "$D"' EXIT
if [ -n "${PREGATE_PYTHON:-}" ]; then
  [ -x "$PREGATE_PYTHON" ] || { echo "linux-pregate.sh: PREGATE_PYTHON=$PREGATE_PYTHON is not an executable" >&2; exit 64; }
  mkdir -p "$D/pybin" && ln -s "$PREGATE_PYTHON" "$D/pybin/python3" && export PATH="$D/pybin:$PATH"
fi
# PREGATE_STREAMS="<stream> ...": a partial run of only those streams (setup and the preflight still run first), to
# check one stream's change quickly; it ends "PREGATE PARTIAL PASS" or "PREGATE FAIL" and never writes a stamp
STREAMS="static mac win a64 scripts x86" PARTIAL=
if [ -n "${PREGATE_STREAMS:-}" ]; then
  for s in $PREGATE_STREAMS; do
    case " $STREAMS " in *" $s "*) ;; *) echo "linux-pregate.sh: PREGATE_STREAMS: no stream $s (streams: $STREAMS)" >&2; exit 64 ;; esac
  done
  STREAMS=$PREGATE_STREAMS PARTIAL=1
fi
# The workspace members that do not build for the Linux host, each with the error that stops it: the portable clippy
# and test runs exclude exactly these (only the aarch64-apple-darwin clippy checks them here), and the mac stream
# prints a SKIP line for each, so every member the pregate does not test on x86_64 Linux is named with its reason.
# Every other member's tests run in "tests portable crates", vmmate-gpu and vmmate-d3d9 whole too (check.sh tests
# those two in its GPU section, one GPU user at a time; Linux has no GPU and their Metal tests are cfg(macos)), and
# vmmate-nt's and vmmate-ntlm's (both build and pass on Linux: crates/vmmate-nt/src/host, scripts/nt-linux-tests.py).
declare -A MACOS_ONLY=()
MACOS_ONLY_FILE=scripts/macos-only-crates.txt
if [ ! -f "$MACOS_ONLY_FILE" ]; then
  echo "FAIL  setup: missing $MACOS_ONLY_FILE"
  echo "PREGATE FAIL (wall $(( $(date +%s) - T0 )) s)"
  exit 1
fi
while IFS=$'\t' read -r _c _why || [ -n "${_c:-}" ]; do
  case "$_c" in ''|[[:space:]]*|'#'*) continue ;; esac
  MACOS_ONLY[$_c]=$_why
done <"$MACOS_ONLY_FILE"
if [ "${#MACOS_ONLY[@]}" = 0 ]; then
  echo "FAIL  setup: $MACOS_ONLY_FILE is empty"
  echo "PREGATE FAIL (wall $(( $(date +%s) - T0 )) s)"
  exit 1
fi
EX=()
for c in "${!MACOS_ONLY[@]}"; do EX+=(--exclude "$c"); done
# PORTABLE_MIN: every other member's floor of passed tests in "tests portable crates" (portable_mins), 90 % of its count
# in the FLK2 run of 13 Nov 2026 (tree fd217781a8eb, 3835 passed), at least 1 where it had tests, 0 where it had none.
# A crate that drops under its floor, moves into MACOS_ONLY or runs without a line here fails the run: one that gains or
# loses tests on purpose changes its line.
declare -A PORTABLE_MIN=(
  [vmmate-7z]=40 [vmmate-air]=28 [vmmate-capture]=2 [vmmate-d3d]=308 [vmmate-d3d-ndll]=259 [vmmate-d3d-w64abi]=8 [vmmate-d3d12]=119 [vmmate-d3d9]=96 [vmmate-desktop]=26
  [vmmate-dxbc]=56 [vmmate-dxil]=76 [vmmate-fixture]=7 [vmmate-gpu]=22 [vmmate-gpucmd]=179 [vmmate-helper]=36
  [vmmate-media]=135 [vmmate-ndll-wine]=3 [vmmate-nt]=593 [vmmate-ntmem]=62 [vmmate-pe]=33
  [vmmate-server]=108 [vmmate-svchost]=85 [vmmate-upscale]=16 [vmmate-warm]=0 [vmmate-x86-funcdisc]=10
  [vmmate-xlate]=19 [vmmate-appx]=4 [vmmate-audio]=18 [vmmate-authenticode]=13 [vmmate-bcrypt]=8 [vmmate-brand]=11
  [vmmate-bstats]=17 [vmmate-cabinet]=19 [vmmate-comdlg32]=18 [vmmate-compatdb]=107 [vmmate-coremsg]=9
  [vmmate-cosec]=6 [vmmate-cputopo]=11 [vmmate-crashsig]=18 [vmmate-crt]=81 [vmmate-crypto]=31 [vmmate-d2dfx]=24
  [vmmate-d2dgeom]=34 [vmmate-d3dcompiler]=54 [vmmate-dcomp]=7 [vmmate-difffuzz]=4 [vmmate-dnsapi]=26
  [vmmate-dockicon]=25 [vmmate-dsmix]=18 [vmmate-faudio]=1 [vmmate-dsound]=12 [vmmate-envscrub]=5 [vmmate-filepanel]=0
  [vmmate-filewire]=12 [vmmate-fontidx]=40 [vmmate-fontmetrics]=20 [vmmate-fscopy]=9 [vmmate-gamemode]=14 [vmmate-gdi]=27 [vmmate-gdi32]=19 [vmmate-gpuclear]=7 [vmmate-gpulock]=1 [vmmate-gpuso]=36 [vmmate-gpuwait]=14 [vmmate-hostcaps]=3
  [vmmate-iccvid]=0 [vmmate-iconsheet]=9 [vmmate-input]=1 [vmmate-inputpane]=3 [vmmate-kbdus]=4 [vmmate-key]=14 [vmmate-lz32]=0 [vmmate-macsteam]=45
  [vmmate-marta]=1 [vmmate-mci]=34 [vmmate-mcplaunch]=15 [vmmate-modrt]=8 [vmmate-msiref]=20 [vmmate-msvcr1x0]=1
  [vmmate-msvcrt]=0 [vmmate-ndrtl]=5 [vmmate-ntlm]=24 [vmmate-offreg]=11 [vmmate-omaha]=9
  [vmmate-padtable]=8 [vmmate-peimage]=6 [vmmate-perfmode]=2 [vmmate-playinput]=9 [vmmate-presentlink]=21
  [vmmate-regf]=11 [vmmate-regscan]=25 [vmmate-rtlsync]=17 [vmmate-snmpapi]=0 [vmmate-speech]=7 [vmmate-sppc]=18 [vmmate-store]=12
  [vmmate-storeguard]=31 [vmmate-storestate]=10 [vmmate-switches]=13 [vmmate-text]=79 [vmmate-ucrtbase]=0 [vmmate-uianimation]=26
  [vmmate-update]=36 [vmmate-urlbroker]=77 [vmmate-version]=3 [vmmate-vkdrv]=45 [vmmate-vkrec]=24 [vmmate-vorbishdr]=1 [vmmate-wic]=99 [vmmate-winclasses]=9
  [vmmate-xinput]=9 [vmmate-xvol]=9
)
WIN=target/pregate-win
# wine-tests.py's limit per test executable (its own default is 600 s): about 3x the slowest one, so a hung executable
# fails with its TIMEOUT line in minutes, not 10 (FLAKE-WINE-HANG). Slowest on 13 Nov 2026 (tree fd217781a8eb, 4
# executables at once): codec_robustness 103.5 s on i686, 84.3 s on x86_64 (libtest's "finished in")
WINE_TESTS_TIMEOUT=320

# A failed gate whose log says the disk was full (the host's ENOSPC, os error 28, or Windows' ERROR_DISK_FULL under Wine,
# os error 112) while the disk is still under a run's floor at the end (disk_short) is the machine's failure: the run ends
# with exit 69 and names those gates. A test that only mentions StorageFull (vmmate-fscopy asserts that kind) is not.
NOSPACE='No space left on device|os error 28|os error 112|code: 112,'
nospace() { grep -qE "$NOSPACE" "$2" && echo "$1" >>"$D/nospace"; return 0; }

# g <name> <cmd...>: one gate; its result line (and its log's tail when it fails) on stdout
# tally <log> <command...>: a gate's test counts into $D/test-results, passed or failed alike, one line
# "source|passed|failed|ignored|test binaries" per libtest summary of a cargo test gate (its command, or a function in
# LIBTEST_FUNCS that prints cargo test's output) and per runner total: wine-tests.py, a64-tests.py and
# ntmem-linux-tests.py print one INFO line per arch, x86-linux-jit-tests.py its RESULT line, and their per-test
# output stays in their own logs. Other gates' output is not read: a selftest may print a recorded summary
# (flaky-retry.py --selftest does). The INFO  tests line at the end sums them by source.
LIBTEST_FUNCS="gdi_oracle dnsapi_checks"
tally() {
  local log=$1 libtest=; shift
  case " $* " in *" cargo test "*) libtest=1 ;; esac
  case " $LIBTEST_FUNCS " in *" $1 "*) libtest=1 ;; esac
  [ -z "$libtest" ] || sed -nE 's/^test result: [A-Za-z]+\. ([0-9]+) passed; ([0-9]+) failed; ([0-9]+) ignored.*/cargo test|\1|\2|\3|1/p' \
    "$log" >>"$D/test-results"
  sed -nE -e 's/^INFO  (wine-tests [a-z0-9_]+|a64-tests|ntmem-linux [a-z0-9_]+): ([0-9]+) passed, ([0-9]+) failed, ([0-9]+) ignored.*/\1|\2|\3|\4|0/p' \
    -e 's/^RESULT (x86-linux-jit) [A-Z]+: [0-9]+ executables, ([0-9]+) passed, ([0-9]+) failed, ([0-9]+) ignored.*/\1|\2|\3|\4|0/p' \
    "$log" >>"$D/test-results"
}
g() {
  local name=$1 t0=$SECONDS log=$D/gate.$BASHPID.log; shift
  GATE_LOG=$log
  if ! "$@" >"$log" 2>&1; then
    tally "$log" "$@"
    echo "FAIL  $name ($((SECONDS - t0)) s)"
    # the failed tests by name, each with its panic message (the lines after the header): a workspace run's tail is
    # the doc-tests' and cargo's summary, and $D, the gate log with it, is gone when the run ends
    grep -A3 -E "^thread '.*' (\([0-9]+\) )?panicked at " "$log" | grep -vE '^(--|---- .* ----|failures:|)$|^note: run with ' \
      | head -40 | sed 's/^/      /'
    grep -E '^TIMEOUT ' "$log" | head -10 | sed 's/^/      /'
    tail -25 "$log"; echo 1 >"$D/fail"; nospace "$name" "$log"; return 0
  fi
  tally "$log" "$@"
  case " $* " in
    *" cargo test "*)
      if ! python3 -I scripts/test-summaries.py "$log" >"$log.sum" 2>&1; then
        echo "FAIL  $name ($((SECONDS - t0)) s; a test binary ended without its summary)"; cat "$log.sum"; echo 1 >"$D/fail"; nospace "$name" "$log"; return 0
      fi ;;
  esac
  echo "PASS  $name ($((SECONDS - t0)) s)"
}

setup() {
  local t have miss=() v src reg
  have=$(rustup target list --installed)
  for t in i686-pc-windows-gnu x86_64-pc-windows-gnu aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc; do
    grep -qx "$t" <<<"$have" || miss+=("$t")
  done
  [ ${#miss[@]} = 0 ] || rustup target add "${miss[@]}" || return 1
  # the darwin stage's target is optional: without it stream_mac prints a named SKIP instead
  grep -qx aarch64-apple-darwin <<<"$have" || rustup target add aarch64-apple-darwin \
    || echo "aarch64-apple-darwin not installable: the darwin stage will SKIP"
  # the qemu aarch64 suites' target is optional too: rust-toolchain.toml pins 1.99.0 without a targets
  # list, so a fresh pinned toolchain has only the host std; without it those suites print their named SKIP
  grep -qx aarch64-unknown-linux-gnu <<<"$have" || rustup target add aarch64-unknown-linux-gnu \
    || echo "aarch64-unknown-linux-gnu not installable: the qemu aarch64 suites will SKIP"
  if ! command -v x86_64-w64-mingw32-gcc >/dev/null || ! command -v i686-w64-mingw32-gcc >/dev/null; then
    { sudo -n apt-get update -q && sudo -n env DEBIAN_FRONTEND=noninteractive apt-get install -y -q gcc-mingw-w64-x86-64 gcc-mingw-w64-i686; } \
      || { echo "mingw-w64 missing and not installable (apt-get needs passwordless sudo)"; return 1; }
  fi
  # Wine with its 32-bit side, for vmmate-d3d's lib tests on both arches (d3d_wine)
  if ! command -v wine >/dev/null || ! dpkg -s wine32:i386 >/dev/null 2>&1; then
    { sudo -n dpkg --add-architecture i386 && sudo -n apt-get update -q \
      && sudo -n env DEBIAN_FRONTEND=noninteractive apt-get install -y -q wine wine64 wine32:i386; } \
      || { echo "wine and wine32 missing and not installable (apt-get needs passwordless sudo)"; return 1; }
  fi
  # the tarball, its sha256 and the pristine tree are scripts/engine-patch-check.sh's
  local tar=${VMMATE_CX_TARBALL:-$HOME/.vmmate/cache/crossover-sources-26.3.0.tar.gz} pristine=$HOME/.vmmate/cache/cx-sources-26.3.0-pristine
  local sha; sha=$(sed -n 's/^SHA=//p' scripts/engine-patch-check.sh)
  if [ ! -d "$pristine/wine" ]; then
    if [ ! -f "$tar" ]; then
      mkdir -p "$(dirname "$tar")" && curl -fsSL -o "$tar.part" \
        https://media.codeweavers.com/pub/crossover/source/crossover-sources-26.3.0.tar.gz && mv "$tar.part" "$tar" || return 1
    fi
    echo "$sha  $tar" | shasum -a 256 -c - >/dev/null || { echo "$tar: sha256 mismatch"; return 1; }
    rm -rf "$pristine.tmp" && mkdir -p "$pristine.tmp" && tar -xzf "$tar" -C "$pristine.tmp" sources/wine \
      && mv "$pristine.tmp/sources/wine" "$pristine.tmp/wine" && rmdir "$pristine.tmp/sources" && mv "$pristine.tmp" "$pristine" || return 1
  fi
  # engine-patch-check.sh skips (and passes) without this tree: never let the patch series pass unchecked
  [ -d "$pristine/wine" ] || { echo "no pristine CrossOver tree at $pristine/wine"; return 1; }
  # the d3d generators read the windows crate's sources from the cargo registry, which cargo unpacks only
  # when a Windows target builds: unpack them here, so the static stream need not wait for the win stream
  cargo fetch -q || return 1
  for v in $(grep -ho 'windows-[0-9][0-9.]*[0-9]' scripts/gen-d3d-impls.py scripts/gen-retval-guards.py scripts/gen-d3d9-impls.py | sort -u); do
    src=$(ls "$HOME"/.cargo/registry/cache/*/"$v.crate" 2>/dev/null | head -1)
    [ -n "$src" ] || { echo "no $v.crate in the cargo registry cache"; return 1; }
    reg=$(dirname "${src/\/registry\/cache\///registry/src/}")
    [ -d "$reg/$v" ] || { mkdir -p "$reg" && tar -xzf "$src" -C "$reg"; } || return 1
  done
}

# env_fail <why>: the machine cannot run the gates (or could not, partway through): one line, exit 69, no stamp
env_fail() { echo "PREGATE ENVIRONMENT: $* (exit 69, no stamp; wall $(( $(date +%s) - T0 )) s)"; exit 69; }

# preflight: the environment the gates need, checked before any of them starts (header: Exit). Disk floors, measured
# (FLK2, 12-13 Nov 2026, 4 CPUs, Ubuntu 24.04, Wine 9.0): a run from an almost cold target/ grew it to 13.1 GB, so 16000 MB
# when target/ is not built yet; a warm run (target/debug and target/pregate-win there) added 1 MB net (13173 -> 13174 MB),
# so 4000 MB then; PREGATE_MIN_TARGET_MB overrides both. The Wine prefixes (1.25 GB each: $D's and wine-tests.py's)
# peaked at 4.3 GB (MIN_TMP_MB). On one filesystem a run needs both.
MIN_TARGET_MB=16000 MIN_TMP_MB=6000
[ -d target/debug ] && [ -d target/pregate-win ] && MIN_TARGET_MB=4000
MIN_TARGET_MB=${PREGATE_MIN_TARGET_MB:-$MIN_TARGET_MB}
# disk_short: why the free space for target/ or for the Wine prefixes is under those floors, or nothing
disk_short() {
  local t f need
  mkdir -p target && f=$(df -Pm target | awk 'NR == 2 {print $4}')
  [ "$f" -ge "$MIN_TARGET_MB" ] || { echo "$f MB free for target/, under the $MIN_TARGET_MB MB a run needs"; return; }
  # $D's prefixes go to ${TMPDIR:-/tmp}, wine-tests.py's to Python's temporary directory (TMPDIR, TEMP or TMP)
  for t in "${TMPDIR:-/tmp}" "$(python3 -Ic 'import tempfile; print(tempfile.gettempdir())')"; do
    f=$(df -Pm "$t" | awk 'NR == 2 {print $4}') need=$MIN_TMP_MB
    [ "$(stat -c %d "$t")" = "$(stat -c %d target)" ] && need=$((MIN_TARGET_MB + MIN_TMP_MB))
    [ "$f" -ge $need ] || { echo "$f MB free in $t (the Wine prefixes), under the $need MB a run needs"; return; }
  done
}
preflight() {
  local f pid pfx stale= out p=$D/wine-preflight
  f=$(disk_short); [ -z "$f" ] || env_fail "$f"
  command -v wine >/dev/null || env_fail "no wine on PATH"
  [ -x /usr/lib/wine/wine64 ] || command -v wine64 >/dev/null || env_fail "no wine64 (apt-get install wine64)"
  [ -e /usr/lib/i386-linux-gnu/wine/i386-windows/kernel32.dll ] || env_fail "no wine32: the i386 side is missing (apt-get install wine32:i386)"
  # a wineserver whose prefix was deleted (an earlier run that died before its wineserver -k): named, never killed here
  for pid in $(ps -u "$(id -u)" -o pid=,comm= | awk '$2 ~ /^wineserver/ {print $1}'); do
    pfx=$(tr '\0' '\n' <"/proc/$pid/environ" 2>/dev/null | sed -n 's/^WINEPREFIX=//p')
    [ -n "$pfx" ] && [ ! -d "$pfx" ] && stale="$stale pid $pid ($pfx)"
  done
  [ -z "$stale" ] || env_fail "a stale wineserver serves a deleted prefix:$stale; stop it (kill <pid>, if you started it)"
  # a fresh prefix runs a program on each arch (about 6 s); removed at once
  WINEPREFIX=$p WINEDEBUG=-all WINEDLLOVERRIDES="mscoree,mshtml=" timeout 120 wine wineboot -i >"$D/preflight.log" 2>&1
  out=$(WINEPREFIX=$p WINEDEBUG=-all timeout 60 wine cmd /c echo pregate-x86_64 2>>"$D/preflight.log"
        WINEPREFIX=$p WINEDEBUG=-all timeout 60 wine 'C:\windows\syswow64\cmd.exe' /c echo pregate-i686 2>>"$D/preflight.log")
  WINEPREFIX=$p wineserver -k 2>/dev/null; rm -rf "$p"
  for f in x86_64 i686; do
    grep -q "pregate-$f" <<<"$out" || env_fail "a fresh Wine prefix does not run $f programs ($(grep -v '^$' "$D/preflight.log" | tail -1))${TMPDIR:+; TMPDIR is set, and the Wine 9.0 of Ubuntu 24.04 aborts whenever it is (free(): invalid pointer): unset it}"
  done
}

stream_static() {
  local lane=()
  # a lane branch carrying engine/patches-lane checks its series in build order, as build-arm64.sh
  # with VMM_LANE_PATCHES=1 applies it (without it the patch series gate refuses lane patches)
  if compgen -G 'engine/patches-lane/*' >/dev/null; then
    lane=(VMM_LANE_PATCHES=1)
    echo "INFO  engine/patches-lane has $(find engine/patches-lane -mindepth 1 -maxdepth 1 | wc -l) files: check.sh --static runs with VMM_LANE_PATCHES=1"
  fi
  g "check.sh --static" env VMMATE_CHECK_TIMES= VMMATE_PREGATE_STAMP=0 "${lane[@]}" scripts/check.sh --static
  cp "$GATE_LOG" "$D/static-check.log"  # the stamp's per-gate record (pregate-stamp.py write)
  grep -E '^(FAIL|SKIP) ' "$GATE_LOG" | sed 's/^/      /'
  g "switch plumbing (every engine-side switch forwarded, set, allowed or a known miss)" \
    python3 -I scripts/switch-plumbing.py gate
  g "agent catalogs (every listing generated, current and valid offline; AC1)" python3 -I scripts/agent-catalogs.py --selftest
  return 0
}

# the darwin stage: check.sh's clippy gates of the Mac host, as check.sh runs them, for the Mac's target.
# clippy runs rustc's check, so --all-targets type-checks every crate (MACOS_ONLY included) and its
# tests; nothing links.
stream_darwin() {
  local M=(--target aarch64-apple-darwin)
  g "clippy host (aarch64-apple-darwin)" cargo clippy --workspace --all-targets "${M[@]}" -- -D warnings
  g "clippy controller dev features (aarch64-apple-darwin)" cargo clippy -p vmmate --features steam-login --all-targets "${M[@]}" -- -D warnings
  g "clippy display gpu (aarch64-apple-darwin)" cargo clippy -p vmmate-display --features gpu --all-targets "${M[@]}" -- -D warnings
  g "clippy present test-hooks (aarch64-apple-darwin)" cargo clippy -p vmmate-present --features test-hooks --all-targets "${M[@]}" -- -D warnings
  g "clippy statusbar (aarch64-apple-darwin)" cargo clippy -p vmmate-statusbar --all-targets "${M[@]}" -- -D warnings
}

# portable_mins <log>: every PORTABLE_MIN crate's passed tests in that "tests portable crates" log at or above its floor,
# and no crate tested without one (scripts/portable-mins.py; cargo's --no-run artifact list maps binaries to crates)
portable_mins() {
  local c args=()
  for c in "${!PORTABLE_MIN[@]}"; do args+=("$c=${PORTABLE_MIN[$c]}"); done
  for c in "${!MACOS_ONLY[@]}"; do args+=(--skip "$c=${MACOS_ONLY[$c]}"); done
  cargo test --workspace "${EX[@]}" --no-run --message-format=json >"$D/portable-map.json" 2>"$D/portable-map.err" \
    || { tail -5 "$D/portable-map.err"; return 1; }
  python3 -I scripts/portable-mins.py --log "$1" --map "$D/portable-map.json" "${args[@]}"
}
stream_mac() {
  if rustup target list --installed | grep -qx aarch64-apple-darwin; then
    stream_darwin
  else
    echo "SKIP  darwin stage: rustup target aarch64-apple-darwin is not installed, so the MACOS_ONLY crates got no compile check"
  fi
  # the Linux host: the code behind cfg(not(target_os = "macos")), and the portable crates' tests
  g "clippy portable crates (x86_64-linux)" cargo clippy --workspace "${EX[@]}" --all-targets -- -D warnings
  # vmmate-pe's mingw tests run in full: where ld leaves the PE Delay Import Directory empty (binutils
  # < 2.45, Ubuntu 24.04's 2.41) they skip only their delay-import assertions and print why
  g "tests portable crates" cargo test --workspace "${EX[@]}" --no-fail-fast
  cp "$GATE_LOG" "$D/portable-tests.log"
  g "tests portable crates: per-crate minimums (PORTABLE_MIN)" portable_mins "$D/portable-tests.log"
  grep -hE '^INFO ' "$GATE_LOG" | sed 's/^/      /'
  for c in $(printf '%s\n' "${!MACOS_ONLY[@]}" | sort); do echo "SKIP  $c tests (x86_64-linux): ${MACOS_ONLY[$c]}"; done
  cargo test -q -p vmmate-pe --test mingw -- --nocapture --test-threads=1 2>&1 | grep -o 'SKIP .*' | sort -u | sed 's/^SKIP /SKIP  vmmate-pe: /'
  # the shader translation pool, task and cache on aarch64 (the Mac's arch, under qemu-user: weak memory
  # ordering for the task and queue code; docs/designs/shader-xlate.md 6)
  if [ -e /proc/sys/fs/binfmt_misc/qemu-aarch64 ] && command -v aarch64-linux-gnu-gcc >/dev/null \
    && rustup target list --installed | grep -qx aarch64-unknown-linux-gnu; then
    g "tests xlate aarch64 (qemu)" env CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
      QEMU_LD_PREFIX=/usr/aarch64-linux-gnu cargo test -p vmmate-xlate --target aarch64-unknown-linux-gnu --no-fail-fast
  else
    echo "SKIP  tests xlate aarch64: qemu-aarch64 binfmt, aarch64-linux-gnu-gcc or the rustup target is missing"
  fi
  g "tests mcplaunch exec (test-hooks feature; AC1)" cargo test -p vmmate-mcplaunch --features test-hooks
  g "tests vmmate-gdi oracle vs CrossOver 26.3 primitives.c ($(gdi_oracle_plan))" gdi_oracle
  g "clippy gdi oracle tests (x86_64-linux)" gdi_oracle_clippy
  grep -h 'no FMA' "$D"/gdi-*.log 2>/dev/null | sort -u | sed 's/^.*warning: /WARN  vmmate-gdi oracle: /'
  g "dnsapi unix side (no C resolver import; tests on aarch64 under qemu)" dnsapi_checks
  # vmmate-vkrec (VMMATE_VK_BATCH): its struct layouts against Wine's own headers (mingw), the glue patch
  # regenerated, make_vulkan's output and the patched C compiled, and the tests with both C ABIs
  g "vkrec layouts vs Wine headers, winevulkan glue (make_vulkan, cc), tests pe+unix" sh -c \
    'python3 -I scripts/gen-vkrec.py --c-check && python3 -I crates/vmmate-vkrec/glue/mkpatch.py --verify --cc --check && cargo test -p vmmate-vkrec --features pe,unix'
  grep -h '^SKIP ' "$GATE_LOG" | sed 's/^/      /'
}

# vmmate-dnsapi: the engine's dnsapi.so reads network data on the Mac host. The engine
# source's dnsapi.h (the pinned CrossOver tree) must declare no unix call our tables lack. Its cdylib
# must import no C resolver symbol (res_*, _res: shared state), and its tests run again on aarch64
# under qemu (the x86_64 run is in "tests portable crates"); a named SKIP without qemu or the cross linker
dnsapi_checks() {
  local und def
  # the engine's unix-call enum must be a prefix of our tables (ntdll indexes them unchecked)
  python3 -I crates/vmmate-dnsapi/glue/check-unix-funcs.py --selftest || return 1
  python3 -I crates/vmmate-dnsapi/glue/check-unix-funcs.py "$HOME/.vmmate/cache/cx-sources-26.3.0-pristine/wine/dlls/dnsapi/dnsapi.h" || return 1
  cargo rustc -q --release -p vmmate-dnsapi --crate-type cdylib || return 1
  local so=${CARGO_TARGET_DIR:-target}/release/libvmmate_dnsapi.so  # cargo writes where an exported CARGO_TARGET_DIR says
  und=$(nm -D --undefined-only "$so") && def=$(nm -D --defined-only "$so") || return 1
  if grep -E ' (__)?res_|_res$' <<<"$und"; then echo "libvmmate_dnsapi.so imports the C resolver"; return 1; fi
  for t in __wine_unix_call_funcs __wine_unix_call_wow64_funcs; do
    grep -q " $t$" <<<"$def" || { echo "libvmmate_dnsapi.so does not export $t"; return 1; }
  done
  if [ ! -e /proc/sys/fs/binfmt_misc/qemu-aarch64 ] || ! command -v aarch64-linux-gnu-gcc >/dev/null \
    || ! rustup target list --installed | grep -qx aarch64-unknown-linux-gnu; then
    echo "SKIP  vmmate-dnsapi aarch64 tests: no qemu-aarch64 binfmt, aarch64-linux-gnu-gcc or rustup target"; return 0
  fi
  QEMU_LD_PREFIX=/usr/aarch64-linux-gnu CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    cargo test -p vmmate-dnsapi --target aarch64-unknown-linux-gnu
}

# gdi_oracle: vmmate-gdi's tests/oracle.rs against Wine's own dibdrv/primitives.c from the pristine
# CrossOver 26.3 tree (the ref1 engine's source; upstream 11.18 rewrote HALFTONE in fixed point), on
# x86_64 and on aarch64 under qemu-user, where the NEON paths run. Its own target dir:
# the oracle's build.rs output differs from the plain test build's. Each arch must pass at least 21 tests
# (a run that compiled without the tree skips them all, so a count is the proof that it ran).
GDI_SRC=$HOME/.vmmate/cache/cx-sources-26.3.0-pristine/wine
gdi_a64() { command -v qemu-aarch64 >/dev/null && command -v aarch64-linux-gnu-gcc >/dev/null \
  && rustup target list --installed | grep -qx aarch64-unknown-linux-gnu; }
gdi_oracle_plan() {
  if gdi_a64; then echo "x86_64, aarch64"
  elif [ "${GDI_ORACLE_A64:-1}" = 0 ]; then echo "x86_64; aarch64 SKIP: GDI_ORACLE_A64=0"
  else echo "x86_64; aarch64 missing: no qemu-aarch64, aarch64-linux-gnu-gcc or rustup target (GDI_ORACLE_A64=0 skips)"; fi
}
gdi_ran() { awk '/^test result: ok\./ {n = $4} END {exit !(n >= 21)}' "$1" || { echo "$2: the oracle ran fewer than 21 tests"; return 1; }; }
# clippy host on the Mac lints tests/oracle.rs (cfg(wine_oracle)); the pregate's cross clippy for aarch64-apple-darwin
# cannot (the cfg needs host == target), so the stamp proves clippy host only with this one too
gdi_oracle_clippy() (
  [ -f "$GDI_SRC/dlls/win32u/dibdrv/primitives.c" ] || { echo "no $GDI_SRC"; return 1; }
  export VMMATE_GDI_WINE_SRC=$GDI_SRC CARGO_TARGET_DIR=target/pregate-gdi
  cargo clippy -p vmmate-gdi --tests -- -D warnings
)
gdi_oracle() (
  [ -f "$GDI_SRC/dlls/win32u/dibdrv/primitives.c" ] || { echo "no $GDI_SRC"; return 1; }
  export VMMATE_GDI_WINE_SRC=$GDI_SRC CARGO_TARGET_DIR=target/pregate-gdi
  timeout 1200 cargo test -p vmmate-gdi --release --test oracle >"$D/gdi-x86_64.log" 2>&1; local rc=$?
  cat "$D/gdi-x86_64.log"; [ $rc = 0 ] && gdi_ran "$D/gdi-x86_64.log" x86_64 || return 1
  if ! gdi_a64; then
    [ "${GDI_ORACLE_A64:-1}" = 0 ] && return 0
    echo "aarch64: no qemu-aarch64, aarch64-linux-gnu-gcc or rustup target aarch64-unknown-linux-gnu (GDI_ORACLE_A64=0 skips)"; return 1
  fi
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER="qemu-aarch64 -L /usr/aarch64-linux-gnu" \
    timeout 1200 cargo test -p vmmate-gdi --release --target aarch64-unknown-linux-gnu --test oracle >"$D/gdi-aarch64.log" 2>&1; rc=$?
  cat "$D/gdi-aarch64.log"; [ $rc = 0 ] && gdi_ran "$D/gdi-aarch64.log" aarch64
)

# d3d_wine <prefix>: vmmate-d3d's lib tests under this machine's Wine, x86_64 then i686, one test at a time
# (they make their own threads). The tests that need winemagic's GPU executor skip at run time (a line
# each, com::executor_or_skip); the ones that read no GPU result run on the stand-in executor (a line each,
# com::executor_or_stand_in); every other test must pass on each arch: 0 failed, at least 540 ran. A test
# that reaches the route decision of an executor-dependent switch without pinning it fails the stage (a line
# each, com::EXECUTOR_SWITCHES): plain Wine takes the CPU route whatever the switch says, the engine may not.
d3d_wine() {
  local a exe log res pass fail skip stand unpinned rc=0
  for a in x86_64 i686; do
    exe=$(cargo test --no-run -p vmmate-d3d --lib --target "$a-pc-windows-gnu" --message-format=json \
      | python3 -Ic 'import json, sys
for l in sys.stdin:
    try:
        m = json.loads(l)
    except ValueError:
        continue
    if m.get("profile", {}).get("test") and m.get("executable"):
        print(m["executable"])') && [ -n "$exe" ] || { echo "$a: no test executable built"; return 1; }
    log=$1.$a.log
    WINEPREFIX=$1 WINEDEBUG=-all timeout 900 wine "$exe" --test-threads=1 --nocapture >"$log" 2>&1; res=$?
    echo "$a: wine exit $res"
    [ $res = 124 ] && echo "TIMEOUT d3d under wine $a: $(basename "$exe") killed at its 900 s timeout; last test started:" \
      "$(grep -oE '^test [^ ]+ \.\.\. ' "$log" | tail -1 | cut -d' ' -f2)"
    res=$(grep -h '^test result:' "$log") || { echo "$a: no test summary"; tail -20 "$log"; rc=1; continue; }
    sed -nE "s/.* ([0-9]+) passed; ([0-9]+) failed; ([0-9]+) ignored.*/d3d under wine $a|\1|\2|\3|1/p" <<<"$res" >>"$D/test-results"
    pass=$(sed -E 's/.* ([0-9]+) passed.*/\1/' <<<"$res") fail=$(sed -E 's/.* ([0-9]+) failed.*/\1/' <<<"$res")
    skip=$(grep -c ': skipped: no GPU executor' "$log") stand=$(grep -c ': stand-in executor (no GPU' "$log")
    echo "INFO  d3d under wine $a: $((pass - skip)) passed ($stand on the stand-in executor), $fail failed, $skip skipped (no GPU executor)"
    sed -n '/^failures:$/,/^test result:/p' "$log" | grep -E '^    [a-z_0-9:]+$' | sort -u
    grep -m1 -E "$NOSPACE" "$log"
    unpinned=$(grep -o '[^ ]*: unpinned executor switch [A-Z0-9_]*' "$log" | sort -u)
    [ -z "$unpinned" ] || { echo "$a: tests reach an executor-dependent route without pinning its switch:"; echo "$unpinned"; rc=1; }
    [ "$fail" = 0 ] && [ $((pass - skip)) -ge 540 ] || rc=1
  done
  WINEPREFIX=$1 wineserver -k 2>/dev/null
  return $rc
}

# cabinet_wine <dir>: Wine's cabinet:fdi and cabinet:extract tests (the pristine CrossOver tree's) against
# the cabinet face (crates/vmmate-cabinet/winetest/run.sh), x86_64 and i686, face off and on: every run
# passes with 0 failures, each test runs as many checks on as off, and the face served FDICopy when on.
cabinet_wine() {
  local out a t rc=0 off on
  out=$(crates/vmmate-cabinet/winetest/run.sh "$HOME/.vmmate/cache/cx-sources-26.3.0-pristine/wine" "$1" 2>&1) || rc=1
  echo "$out" | grep '^winetest '
  grep -m1 -E "$NOSPACE" <<<"$out"
  for a in x86_64 i686; do
    for t in extract fdi; do
      off=$(grep "^winetest $a off $t: .* tests executed (.* 0 failures)" <<<"$out" | grep -o '[0-9]* tests executed')
      on=$(grep "^winetest $a on $t: .* tests executed (.* 0 failures)" <<<"$out" | grep -o '[0-9]* tests executed')
      [ -n "$off" ] && [ "$off" = "$on" ] || { echo "$a $t: off '$off', on '$on'"; rc=1; }
    done
    grep -q "^winetest $a on fdi: .* | [1-9][0-9]* face copies" <<<"$out" || { echo "$a: the face served no FDICopy"; rc=1; }
  done
  return $rc
}

stream_win() {
  local t pkg R=(--release) A64="-p vmmate-helper -p vmmate-fixture -p vmmate-capture -p vmmate-gpucmd -p vmmate-svchost -p vmmate-desktop"
  export CARGO_TARGET_DIR=$WIN
  # check.sh's Windows-target gates; links for x86_64 only (the header says why)
  for t in x86_64-pc-windows-gnu i686-pc-windows-gnu; do
    g "clippy $t" cargo clippy -p vmmate-helper -p vmmate-fixture -p vmmate-capture -p vmmate-gpucmd --target "$t" "${R[@]}" -- -D warnings
    g "clippy mci $t" cargo clippy -p vmmate-mci --target "$t" "${R[@]}" -- -D warnings
  done
  g "build x86_64-pc-windows-gnu" cargo build -p vmmate-helper -p vmmate-fixture -p vmmate-gpucmd --target x86_64-pc-windows-gnu "${R[@]}"
  g "build capture x86_64-pc-windows-gnu" cargo rustc -q "${R[@]}" -p vmmate-capture --target x86_64-pc-windows-gnu --crate-type cdylib
  g "build mci x86_64-pc-windows-gnu" cargo rustc -q "${R[@]}" -p vmmate-mci --target x86_64-pc-windows-gnu --crate-type cdylib
  for pkg in vmmate-svchost vmmate-playinput vmmate-desktop; do
    g "clippy $pkg" cargo clippy -p "$pkg" --target x86_64-pc-windows-gnu "${R[@]}" -- -D warnings
    g "build $pkg" cargo build -p "$pkg" --target x86_64-pc-windows-gnu "${R[@]}"
  done
  for pkg in vmmate-coremsg vmmate-uianimation vmmate-dcomp; do
    g "clippy $pkg" cargo clippy -p "$pkg" --target x86_64-pc-windows-gnu "${R[@]}" -- -D warnings
    g "build $pkg" cargo rustc -q "${R[@]}" -p "$pkg" --target x86_64-pc-windows-gnu --crate-type cdylib
  done
  # vmmate-coremsg's Windows-target tests (its DispatcherQueue fixes) under this machine's Wine
  g "tests coremsg lib under wine (x86_64)" env WINEPREFIX="$D/wine-coremsg" WINEDEBUG=-all \
    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUNNER=wine timeout 600 cargo test -p vmmate-coremsg --target x86_64-pc-windows-gnu \
    --lib -- --test-threads=1
  g "clippy d3d" cargo clippy -p vmmate-d3d --target x86_64-pc-windows-gnu "${R[@]}" -- -D warnings
  g "build d3d" scripts/build-d3d.sh
  g "d3d exports by ordinal under wine (x86_64)" scripts/d3d-exports-test.sh
  g "clippy d3d i686" cargo clippy -p vmmate-d3d --target i686-pc-windows-gnu "${R[@]}" -- -D warnings
  g "test build d3d i686" cargo test --no-run -p vmmate-d3d --lib --target i686-pc-windows-gnu
  g "tests d3d under wine (x86_64, i686)" d3d_wine "$D/wine-d3d"
  grep -h '^INFO  d3d under wine' "$GATE_LOG" | sed 's/^/      /'
  # i686 test harnesses link here: their _Unwind_Resume stubs are cfg(panic = "abort"), and tests
  # unwind, so libgcc_eh's DWARF unwinder supplies the symbol
  g "test build wic+media i686" cargo test --no-run -p vmmate-wic -p vmmate-media --target i686-pc-windows-gnu
  g "test build d3d9+dxbc+d2dgeom i686" cargo test --no-run -p vmmate-d3d9 -p vmmate-dxbc -p vmmate-d2dgeom --target i686-pc-windows-gnu
  g "test build text+mci+dsound i686" cargo test --no-run -p vmmate-text -p vmmate-mci -p vmmate-dsound --target i686-pc-windows-gnu
  # the shipped arch's own paths (NEON halftone, the CRT's NEON loops, the crypto kernels): the aarch64
  # crates' tests under qemu-aarch64-static (A64; the crates and minimums: scripts/a64-tests.py TABLE).
  # Without qemu or the cross toolchain the gate's own name says so, e.g. "(aarch64 SKIP: no ...)".
  g "tests aarch64 crates ($(python3 -I scripts/a64-tests.py --plan))" sh -c \
    'python3 -I scripts/a64-tests.py --selftest && python3 -I scripts/a64-tests.py'
  # the guest crates' own tests under this machine's Wine, x86_64 and i686 (WT1; the crates and each
  # one's minimum per arch: scripts/wine-tests.py TABLE). i686 test harnesses link here: their
  # _Unwind_Resume stubs are cfg(panic = "abort"), and tests unwind, so libgcc_eh's DWARF unwinder
  # supplies the symbol. Without wine32 (or wine) the test builds still run and
  # the gate's own name says which arch's tests were skipped, e.g. "(x86_64; i686 SKIP: no wine32)".
  g "wine-tests self-test" python3 -I scripts/wine-tests.py --selftest
  g "tests guest crates under wine ($(python3 -I scripts/wine-tests.py --plan))" python3 -I scripts/wine-tests.py \
    --timeout "$WINE_TESTS_TIMEOUT"
  grep -hE '^(INFO|SKIP) ' "$GATE_LOG" | sed 's/^/      /'
  g "PE import tables self-test" python3 -I scripts/check-pe-imports.py --self-test
  g "PE import tables (x86_64 GNU ld builds)" python3 -I scripts/check-pe-imports.py "$WIN/x86_64-pc-windows-gnu/release"
  g "clippy aarch64-pc-windows-gnullvm" cargo clippy $A64 --target aarch64-pc-windows-gnullvm "${R[@]}" -- -D warnings
  g "clippy d3d aarch64" cargo clippy -p vmmate-d3d --target aarch64-pc-windows-gnullvm "${R[@]}" -- -D warnings
  g "clippy d3d arm64ec" cargo clippy -p vmmate-d3d --target arm64ec-pc-windows-msvc "${R[@]}" -- -D warnings
  # winevulkan.dll's recorder as engine/build-arm64.sh builds it (lane patch winevulkan-vmmate-vkrec)
  g "clippy vkrec arm64ec" cargo clippy -p vmmate-vkrec --target arm64ec-pc-windows-msvc --features pe,panic-handler "${R[@]}" -- -D warnings
  for t in aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc i686-pc-windows-gnu; do
    g "clippy modrt+version $t" cargo clippy -p vmmate-modrt -p vmmate-version --target "$t" "${R[@]}" -- -D warnings
    g "clippy dsound+dsmix $t" cargo clippy -p vmmate-dsound -p vmmate-dsmix --target "$t" "${R[@]}" -- -D warnings
    g "clippy text+gdi32 $t" cargo clippy -p vmmate-text -p vmmate-gdi32 --target "$t" "${R[@]}" -- -D warnings
    g "clippy marta+ndrtl+msiref+cosec $t" cargo clippy -p vmmate-marta -p vmmate-ndrtl -p vmmate-msiref -p vmmate-cosec --target "$t" "${R[@]}" -- -D warnings
    g "clippy inputpane+speech $t" cargo clippy -p vmmate-inputpane -p vmmate-speech --target "$t" "${R[@]}" -- -D warnings
    g "clippy kbdus $t" cargo clippy -p vmmate-kbdus --target "$t" "${R[@]}" -- -D warnings
    g "clippy faudio $t" cargo clippy -p vmmate-faudio --target "$t" "${R[@]}" -- -D warnings
  done
  # check.sh's other module clippy gates, as it runs them (the stamp proves them; Mac only: the module links)
  for t in aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc i686-pc-windows-gnu; do
    g "clippy sppc $t" cargo clippy -p vmmate-sppc --target "$t" "${R[@]}" -- -D warnings
    g "clippy appx $t" cargo clippy -p vmmate-appx --target "$t" "${R[@]}" -- -D warnings
  done
  for t in aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc i686-pc-windows-gnu x86_64-pc-windows-gnu; do
    g "clippy offreg $t" cargo clippy -p vmmate-offreg -p vmmate-regf --target "$t" "${R[@]}" -- -D warnings
  done
  for t in aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc; do
    g "clippy crt+ucrtbase+msvcrt $t" cargo clippy -p vmmate-crt -p vmmate-ucrtbase -p vmmate-msvcrt --target "$t" "${R[@]}" -- -D warnings
  done
  # cabinet.dll's face: clippy on every face target, Wine's cabinet tests with it
  for t in x86_64-pc-windows-gnu i686-pc-windows-gnu aarch64-pc-windows-gnullvm arm64ec-pc-windows-msvc; do
    g "clippy cabinet $t" cargo clippy -p vmmate-cabinet --target "$t" "${R[@]}" -- -D warnings
  done
  g "cabinet face under wine (cabinet:fdi, cabinet:extract; x86_64, i686; off and on)" cabinet_wine "$D/wine-cabinet"
  echo "SKIP  i686 links, aarch64 and ARM64EC builds (Mac only: see the header)"
  # face parity: Wine 11.18's own tests against the Rust
  # faces on both arches (windowscodecs, bcrypt; msvcrt, ucrtbase, usp10 and gdi32 against the gdi32 set,
  # dsound), when scripts/wine-linux-build.sh has built Wine on this machine (about 35 min, once). Only the
  # families whose face crate (or a local dependency such as vmmate-modrt) or harness script changed since
  # origin/main run; any other diff runs the selftests alone. The faces link here with build-module.py
  # --linux (i686 included). The bcrypt tests also run as the serve-x86 test build (AES cases left out).
  g "face parity selftests (build-module, face-wine-tests)" \
    sh -c 'python3 -I scripts/build-module.py --selftest && python3 -I scripts/face-wine-tests.py --selftest'
  g "test vmmate-bcrypt serve-x86 (x86_64 host)" cargo test -p vmmate-bcrypt --features serve-x86 --target-dir "$WIN"
  if [ -x "$(scripts/wine-linux-build.sh --print-dir)/wine" ]; then
    # map4 FP1c adds uianimation and coremessaging (x86_64 faces) and secur32 against the NTLM
    # helper with Samba's ntlm_auth as the second reference (only where Ubuntu's winbind package is installed)
    fm=windowscodecs,bcrypt,msvcrt,ucrtbase,usp10,gdi32,dsound,uianimation,coremessaging
    if command -v ntlm_auth >/dev/null; then fm=$fm,secur32; else echo "SKIP  face parity secur32: no ntlm_auth (apt install winbind)"; fi
    g "face parity: changed faces (x86_64, i386; Linux Wine)" \
      python3 -I scripts/face-wine-tests.py --modules "$fm" --changed-since origin/main --out "$D/face-tests"
    grep -E '^(face-wine-tests:|  OPEN)' "$GATE_LOG" | sed 's/^/      /'
  else
    echo "SKIP  face parity: optional, no Wine build on this machine (scripts/wine-linux-build.sh, ~35 min once)"
  fi
  # gdi parity: gdi32's dib and bitmap units against vmmate-gdi in three arms
  # (off, VMMATE_GDI=1, +VMMATE_GDI_DC=1) on both arches, when scripts/gdi-wine-tests.py has built its patched
  # Wine on this machine (about an hour, once; a named SKIP otherwise, and when the glue changed since: --no-build
  # never builds Wine here).
  g "gdi parity selftest (gdi-wine-tests)" python3 -I scripts/gdi-wine-tests.py --selftest
  if [ -x "$(python3 -I scripts/gdi-wine-tests.py --print-dir)/wine" ]; then
    g "gdi parity dib+bitmap (x86_64, i386; Linux Wine + glue)" timeout -k 120 3600 python3 -I scripts/gdi-wine-tests.py --no-build --units dib,bitmap --out "$D/gdi-tests"
    grep -E '^(gdi-wine-tests:|  OPEN|SKIP )' "$GATE_LOG" | sed 's/^/      /'
  else
    echo "SKIP  gdi parity dib+bitmap: no patched Wine build (scripts/gdi-wine-tests.py)"
  fi
}

# aarch64 under qemu-user: vmmate-ntmem's and vmmate-server's tests (scripts/ntmem-linux-tests.py; its own
# target dir, so it never waits on the mac stream's lock); --quick skips the four tests that take over a minute
# each under qemu, which the mac stream runs natively; a named SKIP without qemu 9+ or the aarch64 cross tools
stream_a64() {
  export CARGO_TARGET_DIR=target/pregate-a64
  g "ntmem+server tests aarch64 (qemu)" python3 -I scripts/ntmem-linux-tests.py --arch aarch64 --quick
  grep -hE '^(PASS|SKIP|FAIL|NOTE)  ntmem-linux' "$GATE_LOG" | sed 's/^/      /'
}

# check.sh's run-phase script self-tests that Linux proves, as check.sh runs them (names and commands are check.sh's,
# so the stamp maps each PASS to its gate: scripts/pregate-stamp.py PROVES). Not here, Mac only: the host lock
# protocol, jobs-selftest.sh, the queue runner and env scrub (lock-lib.sh's BSD stat, date and sysctl branches),
# unit run markers (boot session, swap), hotspots and games-v1/v2 (libproc), guestio (the Mac's file system rules),
# the tzcache selftest (the host's tz database), diff-fuzz (its djpeg cases), customer-path (runs a Rust binary),
# winetest boards and compat-v1 suite bases (the Mac's boards and bases)
stream_scripts() {
  g "test-par selftest (deadline, process groups, watchdog)" python3 -I scripts/test-par.py --selftest
  g "portable-mins selftest (per-crate floors of the portable run)" python3 -I scripts/portable-mins.py --selftest
  g "flaky-retry selftest (quarantine: one retry alone, never a skip)" python3 -I scripts/flaky-retry.py --selftest
  g "mac crash reports selftest" python3 -I scripts/mac-crashes.py --selftest
  g "gpudump selftest (frame dump arm, collect without links, D3D12 vs D3D11 pass diff)" python3 -I scripts/gpudump.py selftest
  g "d3d_evidence selftest (nyi, refusal classes, hostile logs, internal table)" python3 -I scripts/d3d_evidence.py selftest
  g "cpu-bench selftest" python3 -I scripts/cpu-bench.py --selftest
  g "base-pro selftest" python3 -I scripts/base-pro.py --selftest
  g "launchers selftest (classifier, PNG decode, results redaction)" python3 -I scripts/launchers.py selftest
  g "wine-share selftest (module ownership, blocked-thread rules)" python3 -I scripts/wine-share.py --selftest
  g "mem-floor selftest" python3 -I scripts/mem-floor.py --selftest
  g "scoreboard selftest (frame files)" python3 -I scripts/scoreboard.py --selftest
  g "job registry (jobs.py: lock slots, deadlines, reap)" python3 -I scripts/jobs.py --selftest
  g "build-module selftest" python3 -I scripts/build-module.py --selftest
}

# vmmate-x86 under qemu-aarch64 (lane X86L's scripts/x86-linux-jit-tests.py, its own target dir): a first filter
# for the emulator, which check.sh tests on the Mac (its x86 emulator gates stay there: see the header)
# x86_run <jobs>: passes only on the script's own RESULT PASS line (a named skip, e.g. qemu < 9, proves nothing);
# --max-wall ends the runs itself (the outer timeout is a backstop that would orphan qemu); it scales with the jobs:
# the five passes are about 12,900 s of qemu test time, so 3 jobs on a 4-CPU runner get 5900 s
# and 7 or more jobs (8 CPUs) keep 4500 s (2435 s measured there)
x86_run() {
  local wall=$(( 15000 / $1 + 900 ))
  [ "$wall" -lt 4500 ] && wall=4500
  timeout -k 60 $(( wall + 900 )) python3 -I scripts/x86-linux-jit-tests.py --jobs "$1" --max-wall "$wall" || return 1
  grep -q '^RESULT x86-linux-jit PASS' "$GATE_LOG" || { echo "no 'RESULT x86-linux-jit PASS' line: the tests did not run"; return 1; }
}
stream_x86() {
  local a why=
  export CARGO_TARGET_DIR=target/pregate-x86
  case ${PREGATE_X86:-auto} in
    0) why="PREGATE_X86=0" ;;
    1) ;;
    *) a=$(python3 -I scripts/affected.py --base origin/main 2>/dev/null) || a=ALL
       case " $a " in
         " ALL "|*" vmmate-x86 "*) ;;
         *) python3 -I scripts/affected.py --base origin/main --files 2>/dev/null | grep -qE '^scripts/x86-(linux-jit-tests\.py|tier3-)' \
              || why="vmmate-x86 not affected since origin/main; PREGATE_X86=1 runs it" ;;
       esac ;;
  esac
  if [ -n "$why" ]; then echo "SKIP  x86 emulator under qemu-aarch64: $why"; return 0; fi
  local j m
  m=$(awk '/^MemTotal:/ {print int($2 / 4194304)}' /proc/meminfo)  # a job per 4 GB beside the cargo streams
  j=$(( $(nproc) > 2 ? $(nproc) - 1 : 1 )); [ "$m" -lt "$j" ] && j=$m; [ "$j" -lt 1 ] && j=1
  g "x86 emulator under qemu-aarch64 (x86-linux-jit-tests.py; a filter, the Mac's emulator gates still run)" x86_run "$j"
  grep -hE '^(SKIP|FAIL|RESULT) ' "$GATE_LOG" | sed 's/^/      /'
  g "x86 tier-3 kernel bench (x86-tier3-bench.py --pregate: host instructions per iteration, digests per arm)" \
    x86_tier3_bench "$j"
  grep -hE '^(SKIP|FAIL|NOTE|RESULT) |^\| ' "$GATE_LOG" | sed 's/^/      /'
}
# x86_tier3_bench <jobs>: TIER3 WP-G's counts (plans/tier3-function-translation.md 3.3 G; its RESULT line gives the
# wall time, 900 s at most); passes only on the script's RESULT PASS line (every arm's result digest equal to the
# interpreter's, the func arm present); the summary rows are printed after the gate
x86_tier3_bench() {
  timeout -k 30 900 python3 -I scripts/x86-tier3-bench.py --pregate --markdown --jobs "$1" || return 1
  grep -q '^RESULT x86-tier3-bench PASS' "$GATE_LOG" || { echo "no 'RESULT x86-tier3-bench PASS' line: the bench did not run"; return 1; }
}

echo "INFO  linux-pregate on $(git rev-parse --abbrev-ref HEAD)@$(git rev-parse --short HEAD): $(nproc) CPUs, CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS per cargo stream"
# the tree this run checks: the stamp is written only if the checkout is still clean and on it at the end
ST_TREE=$(git rev-parse 'HEAD^{tree}') ST_COMMIT=$(git rev-parse HEAD) ST_CLEAN=1
[ -z "$(git status --porcelain)" ] || { ST_CLEAN=; echo "INFO  the working tree has uncommitted changes: the gates run on them, and no stamp is written"; }
ts=$SECONDS
if ! setup >"$D/setup.log" 2>&1; then
  grep -qE "$NOSPACE|missing and not installable" "$D/setup.log" \
    && env_fail "setup: $(grep -m1 -E "$NOSPACE|missing and not installable" "$D/setup.log")"
  echo "FAIL  setup ($((SECONDS - ts)) s)"; tail -25 "$D/setup.log"; echo "PREGATE FAIL (wall $(( $(date +%s) - T0 )) s)"; exit 1
fi
echo "PASS  setup ($((SECONDS - ts)) s)"
# aarch64 under qemu-user needs the binfmt registration the Setup's startup entry makes at boot; a wake can lose it,
# and then the aarch64 gates skip or their self-spawning tests fail. Re-registered here when sudo -n allows, else a
# FAIL naming the command to run (a machine without qemu-aarch64-static: a SKIP, the aarch64 gates say so too)
b64=$(scripts/binfmt-aarch64.sh); b64rc=$?; case $b64rc in
  0) echo "PASS  $b64" ;;
  2) echo "SKIP  $b64" ;;
  *) env_fail "$b64" ;;
esac
# vm.overcommit_memory=1 for the ntmem aarch64 gate (FLK2, 13 Nov 2026, 8 GB machine, no swap).
# vmmate-ntmem's fswatch::tests::names_renames_modifications_and_subtrees maps ~1024 watch regions of 14 MB
# (fswatch.rs alloc_watch: private, accountable, only MADV_FREEd on removal), one ~14 GB VMA, and qemu-user runs std's
# posix_spawn vfork as a real fork that charges it. The test unmaps them once its root-budget case is done (FLK2 t69:
# before, they stayed mapped for the rest of the process, 14.8 GB VmSize after the test against 108 MB now), but a
# fork inside that case's window is still charged. With 0 the kernel's heuristic refuses that
# 14 GB against 8 GB, so tz::tests::host_id_follows_tz and tz::tests::window_ends_before_changes, which re-run the
# test binary with another TZ (tz.rs in_child), panic at tz.rs "run the test binary: ... OutOfMemory" (ENOMEM) and
# the gate fails 2 tests; with 1 all pass (alone, the tz tests pass with 0 too). Set here when sudo -n allows and
# left set (machine-wide, as the binfmt registration above), else stop before any gate starts
if [ "$b64rc" = 2 ]; then
  echo "SKIP  vm.overcommit_memory: no qemu-aarch64-static, the aarch64 gates skip"
else
  oc=$(cat /proc/sys/vm/overcommit_memory)
  if [ "$oc" = 1 ]; then echo "PASS  vm.overcommit_memory=1"
  else
    sudo -n sysctl -qw vm.overcommit_memory=1 >/dev/null 2>&1
    [ "$(cat /proc/sys/vm/overcommit_memory)" = 1 ] \
      || env_fail "vm.overcommit_memory is $oc and sudo -n could not set it to 1, which the aarch64 ntmem tz self-spawn tests need under qemu; run: sudo sysctl -w vm.overcommit_memory=1"
    echo "PASS  vm.overcommit_memory: was $oc, set to 1"
  fi
fi
ts=$SECONDS
preflight
echo "PASS  environment preflight: disk, wine, wine32, x86_64 and i686 prefix, no stale wineserver ($((SECONDS - ts)) s)"
declare -A PID
[ -z "$PARTIAL" ] || echo "INFO  PREGATE_STREAMS: only the $STREAMS stream(s); a partial run writes no stamp"
for s in $STREAMS; do
  ( t0=$SECONDS; "stream_$s"; echo "INFO  stream $s: $((SECONDS - t0)) s" ) >"$D/$s.out" 2>&1 &
  PID[$s]=$!
done
# a stream passes only when its shell exits 0 after its last line: a stream that died between gates
# (killed, out of memory) leaves no completion line and fails the run
for s in $STREAMS; do
  wait "${PID[$s]}"; rc=$?
  echo "--- $s"; cat "$D/$s.out"
  if [ "$rc" != 0 ] || ! grep -q "^INFO  stream $s: " "$D/$s.out"; then
    echo "FAIL  stream $s ended early (exit $rc, no completion line)"; echo 1 >"$D/fail"
  fi
done
[ -s "$D/test-results" ] && awk -F'|' '!($1 in s) {o[++k] = $1} {p += $2; f += $3; i += $4; s[$1] += $2; n[$1] += $5}
  END {printf "INFO  tests: %d passed, %d failed, %d ignored:", p, f, i
       for (j = 1; j <= k; j++) printf "%s %s %d passed%s", (j > 1 ? ";" : ""), o[j], s[o[j]], (n[o[j]] ? " in " n[o[j]] " test binaries" : "")
       print ""}' <(sort -s -t'|' -k1,1 "$D/test-results")
short=; [ -e "$D/fail" ] && [ -s "$D/nospace" ] && short=$(disk_short)
if [ -n "$short" ]; then
  env_fail "no space left on device during the run (in: $(sort -u "$D/nospace" | paste -sd ';' - | sed 's/;/; /g'); at the end, $short): the failures above are the full disk's, not the tree's"
fi
if [ -e "$D/fail" ]; then echo "PREGATE FAIL (wall $(( $(date +%s) - T0 )) s)"; exit 1; fi
[ -n "$PARTIAL" ] && { echo "PREGATE PARTIAL PASS: streams $STREAMS only (wall $(( $(date +%s) - T0 )) s; exit 3, no stamp)"; exit 3; }
echo "PREGATE PASS (wall $(( $(date +%s) - T0 )) s)"
st_push=; [ "${PREGATE_PUSH_STAMP:-0}" = 1 ] && st_push=--push
[ -n "$ST_CLEAN" ] || { echo "INFO  no stamp: the working tree was not clean when the run started"; exit 0; }
python3 -I scripts/pregate-stamp.py write --tree "$ST_TREE" --commit "$ST_COMMIT" --static-log "$D/static-check.log" \
  --wall $(( $(date +%s) - T0 )) $st_push "$D"/*.out || echo "INFO  no stamp: scripts/pregate-stamp.py write failed"
