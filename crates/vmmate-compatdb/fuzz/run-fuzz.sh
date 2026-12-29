#!/bin/bash
# Bounded fuzz pass over the MSI summary reader: $1 seconds (default 600), 2 workers,
# debug assertions on (-a: overflow panics instead of wrapping). Seeds: the crate's synthetic
# compound files (VMMATE_MSI_EMIT) and any MSI in $MSI_SEEDS (whole up to 2 MiB, else its first
# 1 MiB). Logs in logs/msi.log, crashing inputs in artifacts/msi/.
set -u
cd "$(dirname "$0")"
secs=${1:-600}
mkdir -p corpus/msi artifacts/msi logs
(cd .. && VMMATE_MSI_EMIT="$PWD/fuzz/corpus/msi" cargo test -q --lib tests_msi::emit_seeds >/dev/null)
for f in ${MSI_SEEDS:-}/*.msi; do
  [ -f "$f" ] && head -c 2097152 "$f" > "corpus/msi/real-$(basename "$f")"
done
cargo +nightly fuzz run -a msi corpus/msi -- -max_total_time=$secs -max_len=2097152 \
  -rss_limit_mb=2048 -malloc_limit_mb=1024 -timeout=10 -fork=2 -artifact_prefix=artifacts/msi/ \
  -print_final_stats=1 > logs/msi.log 2>&1
echo "msi exit $?" >> logs/done.txt
