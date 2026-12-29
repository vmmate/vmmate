#!/bin/bash
# SPDX-License-Identifier: LGPL-2.1-or-later (licenses/COPYING.LGPLv2.1)
# Bounded fuzz pass over vmmate-audio's targets, $1 seconds each (default 600).
# Builds with debug assertions (cargo +nightly fuzz build -a: -O wraps integer overflow silently),
# writes the seed corpus from the host test (fuzz_bodies write_seeds), then runs FUZZ_JOBS
# targets at a time (default nproc/2). Logs in logs/<target>.log, crashing inputs in
# artifacts/<target>/, one "<target> exit N seeds=S" line per target and ALLDONE in logs/done.txt.
# A 64-bit pass only: this is host code (or, for x86_64-only DLLs, never built for i686).
#   run-fuzz.sh [secs]
set -u
cd "$(dirname "$0")"
secs=${1:-600}
targets="audio_format:8192 audio_resample:4096"
host=$(rustc -vV | sed -n 's/^host: //p')
bin=target/$host/release
cargo +nightly fuzz build -a || exit 1
VMMATE_FUZZ_SEEDS=$PWD/corpus cargo test -q --manifest-path ../Cargo.toml --test fuzz_bodies write_seeds \
  > /dev/null || exit 1
mkdir -p logs
: > logs/done.txt
run() {
  local t=$1 maxlen=$2
  mkdir -p artifacts/$t corpus/$t
  local seeds
  seeds=$(ls corpus/$t | wc -l)
  $bin/$t corpus/$t -max_total_time=$secs -max_len=$maxlen -rss_limit_mb=2048 -malloc_limit_mb=1100 \
    -timeout=10 -artifact_prefix=artifacts/$t/ -print_final_stats=1 > logs/$t.log 2>&1
  echo "$t exit $? seeds=$seeds" >> logs/done.txt
}
jobs=${FUZZ_JOBS:-$(( $(nproc) / 2 > 0 ? $(nproc) / 2 : 1 ))}
for tl in $targets; do
  while [ "$(jobs -rp | wc -l)" -ge "$jobs" ]; do wait -n; done
  run "${tl%%:*}" "${tl#*:}" &
done
wait
echo ALLDONE >> logs/done.txt
