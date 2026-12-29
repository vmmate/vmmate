#!/bin/bash
# Bounded fuzz pass over every target, $1 seconds each (default 1500).
# Logs in logs/<target>.log, crashing inputs in artifacts/<target>/, one "<target> exit N" line per
# target and ALLDONE in logs/done.txt.
#   run-fuzz.sh [secs]          Mac: the release builds in target/aarch64-apple-darwin, 3 at a time
#   run-fuzz.sh --cloud [secs]  Linux: builds with debug assertions
#                               (cargo +nightly fuzz build -a: -O wraps integer overflow silently),
#                               adds heif and b11's targets (deflate, enc, gif, ico,
#                               meta_ifd, meta_jpeg, meta_xmp, tiff; their corpora are seeded by
#                               gen-seeds.py), FUZZ_JOBS at a time (default nproc/2)
set -u
cd "$(dirname "$0")"
cloud=0
if [ "${1:-}" = --cloud ]; then
  cloud=1; shift
fi
secs=${1:-1500}
bin=target/aarch64-apple-darwin/release
if [ $cloud = 1 ]; then
  bin=target/x86_64-unknown-linux-gnu/release
  cargo +nightly fuzz build -a || exit 1
  python3 -I gen-seeds.py corpus || exit 1
fi
run() {
  local t=$1 maxlen=$2
  mkdir -p artifacts/$t logs corpus/$t
  $bin/$t corpus/$t -max_total_time=$secs -max_len=$maxlen \
    -rss_limit_mb=2048 -malloc_limit_mb=1100 -timeout=10 -artifact_prefix=artifacts/$t/ \
    -print_final_stats=1 > logs/$t.log 2>&1
  echo "$t exit $?" >> logs/done.txt
}
if [ $cloud = 0 ]; then
  run png 65536 & run jpeg 65536 & run convert 8192 & wait
  run bmp 8192 & run inflate 65536 & run png 400000 & wait
else
  jobs=${FUZZ_JOBS:-$(( $(nproc) / 2 > 0 ? $(nproc) / 2 : 1 ))}
  for tl in png:65536 jpeg:65536 convert:8192 bmp:8192 inflate:65536 heif:65536 deflate:65536 enc:4096 \
    gif:65536 ico:65536 meta_ifd:65536 meta_jpeg:65536 meta_xmp:65536 tiff:65536; do
    while [ "$(jobs -rp | wc -l)" -ge "$jobs" ]; do wait -n; done
    run "${tl%%:*}" "${tl#*:}" &
  done
  wait
fi
echo ALLDONE >> logs/done.txt
