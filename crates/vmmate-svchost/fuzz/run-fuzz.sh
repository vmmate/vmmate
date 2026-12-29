#!/bin/bash
# Bounded fuzz pass over every vmmate-svchost target, $1 seconds each
# (default 600), built with debug assertions and AddressSanitizer (cargo fuzz build -a: -O alone
# wraps integer overflow silently). FUZZ_JOBS targets at a time (default nproc - 1). The
# corpus starts from seeds/<target>; logs in logs/<target>.log, crashing inputs in
# artifacts/<target>/, one "<target> exit N" line per target and ALLDONE in logs/done.txt.
#   run-fuzz.sh [--cloud] [secs] [target...]
# --cloud is accepted for the other crates' callers and changes nothing: the build is always for
# the host triple. No i686 pass: the service host ships x86_64 and aarch64 only (package.sh); its
# tests run on i686 Wine through wine-tests.py.
set -u
cd "$(dirname "$0")"
[ "${1:-}" = --cloud ] && shift
secs=${1:-600}
shift || true
targets=${*:-pdu ndr scm_svcctl rpcss devproto boot}
triple=$(rustc -vV | sed -n 's/^host: //p')
bin=target/$triple/release
cargo +nightly fuzz build -a || exit 1
mkdir -p logs
: > logs/done.txt
run() {
  local t=$1
  mkdir -p artifacts/$t corpus/$t
  cp -n seeds/$t/* corpus/$t/ 2>/dev/null
  $bin/$t corpus/$t -max_total_time=$secs -max_len=16384 -rss_limit_mb=2048 -malloc_limit_mb=1100 \
    -timeout=10 -artifact_prefix=artifacts/$t/ -print_final_stats=1 > logs/$t.log 2>&1
  echo "$t exit $?" >> logs/done.txt
}
jobs=${FUZZ_JOBS:-$(( $(nproc) > 1 ? $(nproc) - 1 : 1 ))}
for t in $targets; do
  while [ "$(jobs -rp | wc -l)" -ge "$jobs" ]; do wait -n; done
  run "$t" &
done
wait
echo ALLDONE >> logs/done.txt
