#!/bin/bash
# Bounded fuzz pass over the regf reader: $1 seconds (default 900), 2 workers.
# Seeds: the crate's emitted samples (VMMATE_OFFREG_EMIT), copied to corpus/parse. Logs in
# logs/parse.log, crashing inputs in artifacts/parse/.
set -u
cd "$(dirname "$0")"
secs=${1:-900}
mkdir -p corpus/parse artifacts/parse logs
target/aarch64-apple-darwin/release/parse corpus/parse -max_total_time=$secs -max_len=131072 \
  -rss_limit_mb=2048 -malloc_limit_mb=1024 -timeout=10 -fork=2 -artifact_prefix=artifacts/parse/ \
  -print_final_stats=1 > logs/parse.log 2>&1
echo "parse exit $?" >> logs/done.txt
