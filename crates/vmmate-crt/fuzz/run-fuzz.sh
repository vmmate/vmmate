#!/bin/bash
# Bounded fuzz passes over vmmate-crt's parsers. Corpora, artifacts and logs go to
# $FUZZ_WORK (default ${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/crt2-i386/fuzz), never into the repo. Every process has a hard
# timeout; the script waits on its own children's pids.
#   run-fuzz.sh build                 libFuzzer targets (x86_64 ASan, i686 Linux), host and wine32 drivers
#   run-fuzz.sh seeds                 seed corpora from src/lib.rs seeds()
#   run-fuzz.sh x86 <secs> [t...]     x86_64 libFuzzer, debug assertions (cargo fuzz -a), corpus/<t>
#   run-fuzz.sh i686 <secs> [t...]    i686 Linux libFuzzer (-a, no ASan: none on i686), corpus32/<t>
#   run-fuzz.sh wine <secs> [t...]    i686-pc-windows-gnu driver under 32-bit Wine: replays corpus/<t>
#                                     (the x86_64 corpus), then mutates; restarts after a finding
set -u
cd "$(dirname "$0")"
W=${FUZZ_WORK:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/crt2-i386/fuzz}
ALL="scanf printf_s num time sort"
maxlen() { case $1 in sort) echo 4096;; num|time) echo 256;; *) echo 512;; esac; }
mode=${1:-}; shift || true
case $mode in
build)
  cargo +nightly fuzz build -a || exit 1
  cargo +nightly fuzz build -a -s none --target i686-unknown-linux-gnu || exit 1
  cargo build --release --features driver --bin wine_fuzz --target-dir target/host || exit 1
  RUSTFLAGS='-C debug-assertions -C overflow-checks -C link-arg=-Wl,--allow-multiple-definition' \
    cargo build --release --features driver --target i686-pc-windows-gnu --bin wine_fuzz \
    --target-dir target/wine32 || exit 1 ;;
seeds)
  for t in $ALL; do
    target/host/release/wine_fuzz seeds $t "$W/corpus/$t"
    target/host/release/wine_fuzz seeds $t "$W/corpus32/$t"
  done ;;
x86|i686)
  secs=${1:?secs}; shift; ts=${*:-$ALL}
  if [ $mode = x86 ]; then bin=target/x86_64-unknown-linux-gnu/release; c=corpus; else bin=target/i686-unknown-linux-gnu/release; c=corpus32; fi
  mkdir -p "$W/logs"
  pids=()
  for t in $ts; do
    mkdir -p "$W/artifacts-$mode/$t" "$W/$c/$t"
    timeout -k 30 $((secs + 600)) $bin/$t "$W/$c/$t" -max_total_time=$secs -max_len=$(maxlen $t) \
      -rss_limit_mb=2048 -timeout=10 -artifact_prefix="$W/artifacts-$mode/$t/" -print_final_stats=1 \
      > "$W/logs/$mode-$t.log" 2>&1 &
    pids+=($!); echo "$mode $t pid $!"
  done
  for p in "${pids[@]}"; do wait $p; echo "pid $p exit $?"; done ;;
wine)
  secs=${1:?secs}; shift; ts=${*:-$ALL}
  export WINEPREFIX=${WINEPREFIX:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/crt2-i386/wineprefix} WINEDEBUG=-all
  exe=target/wine32/i686-pc-windows-gnu/release/wine_fuzz.exe
  mkdir -p "$W/logs"
  one() {
    local t=$1 end=$(( $(date +%s) + secs )) flag=""
    while [ $(( end - $(date +%s) )) -gt 5 ]; do
      local left=$(( end - $(date +%s) ))
      timeout -k 30 $((left + 120)) wine $exe run $t "$W/corpus/$t" "$W/artifacts-wine/$t" $left $flag
      echo "EXIT $?"; flag=--no-replay
    done
  }
  pids=()
  for t in $ts; do one $t > "$W/logs/wine-$t.log" 2>&1 & pids+=($!); echo "wine $t pid $!"; done
  for p in "${pids[@]}"; do wait $p; echo "pid $p exit $?"; done ;;
*) sed -n 2,12p "$0"; exit 2 ;;
esac
