#!/bin/bash
# Bounded fuzz pass over vmmate-update's targets: $1 seconds each (default 600).
# Seeds are copied into corpus/<target> first. Logs in logs/<target>.log, crashing inputs in
# artifacts/<target>/, one "<target> exit N" line per target and ALLDONE in logs/done.txt.
# On Linux update_zip runs src/zip.rs on the stand-in sys (miniz_oxide); run it on the Mac once
# for the libcompression path.
#   run-fuzz.sh [secs]          Mac: the release builds in target/aarch64-apple-darwin, 2 at a time
#   run-fuzz.sh --cloud [secs]  Linux: builds with debug assertions (cargo +nightly fuzz build -a: -O
#                               wraps integer overflow silently), FUZZ_JOBS at a time
#                               (default nproc/2)
set -u
cd "$(dirname "$0")"
cloud=0
if [ "${1:-}" = --cloud ]; then
  cloud=1; shift
fi
secs=${1:-600}
bin=target/aarch64-apple-darwin/release
if [ $cloud = 1 ]; then
  bin=target/x86_64-unknown-linux-gnu/release
  cargo +nightly fuzz build -a || exit 1
fi
run() {
  local t=$1 maxlen=$2
  mkdir -p artifacts/$t logs corpus/$t
  cp seeds/${3:-$t}/* corpus/$t/
  $bin/$t corpus/$t -max_total_time=$secs -max_len=$maxlen \
    -rss_limit_mb=2048 -timeout=10 -artifact_prefix=artifacts/$t/ \
    -print_final_stats=1 > logs/$t.log 2>&1
  echo "$t exit $?" >> logs/done.txt
}
jobs=${FUZZ_JOBS:-$(( $(nproc) / 2 > 0 ? $(nproc) / 2 : 1 ))}
[ $cloud = 0 ] && jobs=2
for tl in update_feed:16384 update_zip:65536; do
  while [ "$(jobs -rp | wc -l)" -ge "$jobs" ]; do wait -n; done
  IFS=: read -r t maxlen seeds <<< "$tl"
  run "$t" "$maxlen" "$seeds" &
done
wait
echo ALLDONE >> logs/done.txt
