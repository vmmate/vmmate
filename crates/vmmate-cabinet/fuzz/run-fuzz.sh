#!/bin/bash
# Bounded fuzz pass over every target, $1 seconds each (default 600), with debug
# assertions (cargo fuzz build -a: -O wraps integer overflow silently). Linux or Mac.
# Seeds from gen-seeds.py (CABS="a.cab b.cab" adds real cabinets' frames). Logs in logs/<target>.log,
# crashing inputs in artifacts/<target>/, one "<target> exit N" line per target in logs/done.txt.
#   run-fuzz.sh [secs]       FUZZ_TARGET_TRIPLE=aarch64-unknown-linux-gnu for the qemu build (LeakSanitizer
#                            cannot run under qemu: leak checks are off for a non-host triple)
set -u
cd "$(dirname "$0")"
secs=${1:-600}
triple=${FUZZ_TARGET_TRIPLE:-$(rustc -vV | sed -n 's/^host: //p')}
if [ "$triple" = aarch64-unknown-linux-gnu ] && [ "$(uname -m)" != aarch64 ]; then
  # the qemu build: cross gcc/g++ (libFuzzer is C++) and qemu's library prefix
  export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++ QEMU_LD_PREFIX=${QEMU_LD_PREFIX:-/usr/aarch64-linux-gnu}
fi
cargo +nightly fuzz build -a --target "$triple" || exit 1
python3 -I gen-seeds.py corpus ${CABS:-} || exit 1
bin=${CARGO_TARGET_DIR:-target}/$triple/release
leaks=()
[ "$triple" = "$(rustc -vV | sed -n "s/^host: //p")" ] || { leaks=(-detect_leaks=0); export ASAN_OPTIONS=detect_leaks=0; }
mkdir -p logs
: > logs/done.txt
for t in lzx mszip qtm fdi; do
  mkdir -p artifacts/$t corpus/$t
  $bin/$t corpus/$t -max_total_time=$secs -max_len=200000 -rss_limit_mb=2048 -malloc_limit_mb=1100 \
    -timeout=10 ${leaks[@]+"${leaks[@]}"} -artifact_prefix=artifacts/$t/ -print_final_stats=1 > logs/$t.log 2>&1
  echo "$t exit $?" >> logs/done.txt
done
echo ALLDONE >> logs/done.txt
