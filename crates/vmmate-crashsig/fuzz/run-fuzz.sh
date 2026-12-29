#!/bin/bash
# Bounded fuzz pass over the crash report parser: $1 seconds (default 600), 2
# workers, debug assertions on (-a: overflow panics instead of wrapping). Seeds: the crate's corpus
# shapes (VMMATE_CRASHSIG_EMIT). TARGET=aarch64-unknown-linux-gnu builds for aarch64 and runs under
# qemu-aarch64 (binfmt_misc; no sanitizer there: qemu-user does not map ASan's shadow; the crate
# forbids unsafe). Logs in logs/parse.log, crashing inputs in artifacts/parse/.
set -u
cd "$(dirname "$0")"
secs=${1:-600}
mkdir -p corpus/parse artifacts/parse logs
(cd .. && VMMATE_CRASHSIG_EMIT="$PWD/fuzz/corpus/parse" cargo test -q --lib tests::emit_seeds >/dev/null)
args=(-max_total_time=$secs -max_len=65536 -rss_limit_mb=2048 -timeout=10 -artifact_prefix=artifacts/parse/
  -print_final_stats=1)
if [ -n "${TARGET:-}" ]; then
  [ -e /proc/sys/fs/binfmt_misc/qemu-aarch64 ] || { echo "no qemu-aarch64 binfmt"; exit 2; }
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    cargo +nightly fuzz build -a -s none --target "$TARGET" parse || exit 1
  QEMU_LD_PREFIX=/usr/aarch64-linux-gnu "target/$TARGET/release/parse" corpus/parse "${args[@]}" > logs/parse-$TARGET.log 2>&1
  echo "parse $TARGET exit $?" >> logs/done.txt
  exit 0
fi
cargo +nightly fuzz run -a parse corpus/parse -- "${args[@]}" -fork=2 > logs/parse.log 2>&1
echo "parse exit $?" >> logs/done.txt
