#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# The licence gate of vmmate's FFmpeg subset (docs/designs/mfplat-rust.md §9.3): a configured and
# built FFmpeg tree must be LGPL v2.1+ only.
#   engine/media/ffmpeg/licence-gate.sh <build-dir> <source-dir>
# Fails unless config.h has CONFIG_GPL, CONFIG_NONFREE, CONFIG_VERSION3 and CONFIG_GPLV3 all 0, and
# no file LICENSE.md names as a GPL part has an object in the build (path for path; bare filter
# names are matched under libavfilter/). `--self-test` runs it on scratch trees.
set -euo pipefail
gate() {
  local b=$1 s=$2 v bad=0 f o
  for v in CONFIG_GPL CONFIG_NONFREE CONFIG_VERSION3 CONFIG_GPLV3; do
    grep -qx "#define $v 0" "$b/config.h" || { echo "licence gate: $v is not 0 in $b/config.h" >&2; bad=1; }
  done
  # the GPL parts, as LICENSE.md lists them (backquoted paths after "the GPL parts of FFmpeg are")
  # the list runs from the heading to the first blank line after its items
  local list; list=$(awk '/the GPL parts of FFmpeg are/{f=1; next} f && /^$/ {if (++b == 2) exit; next} f' "$s/LICENSE.md" | grep -oE '`[^`]+`' | tr -d '`' || true)
  [ "$(echo "$list" | wc -l | tr -d ' ')" -ge 20 ] || { echo "licence gate: cannot read the GPL list in $s/LICENSE.md" >&2; return 1; }
  while IFS= read -r f; do
    case "$f" in
      *\**) o=$(ls "$b/${f%%\**}"*.o 2>/dev/null | head -1 || true) ;;
      */*) o="$b/${f%.*}.o"; [ -e "$o" ] || o="" ;;
      *) o="$b/libavfilter/${f%.*}.o"; [ -e "$o" ] || o="" ;;
    esac
    [ -z "$o" ] || { echo "licence gate: GPL part compiled: $f" >&2; bad=1; }
  done <<< "$list"
  # libpostproc and libavfilter are GPL-heavy: nothing of them at all
  [ -z "$(find "$b/libpostproc" "$b/libavfilter" -name '*.o' 2>/dev/null | head -1)" ] || { echo "licence gate: libpostproc/libavfilter objects present" >&2; bad=1; }
  [ "$bad" = 0 ] && echo "licence gate ok: LGPL v2.1+ only ($(echo "$list" | wc -l | tr -d ' ') GPL parts absent)"
  return $bad
}
self_test() {
  local t; t=$(mktemp -d); trap 'rm -rf "$t"' RETURN
  mkdir -p "$t/s" "$t/b/libavcodec/x86" "$t/b/libavfilter"
  { echo "Specifically, the GPL parts of FFmpeg are:"; echo; for i in $(seq 1 25); do echo "    - \`libavfilter/vf_x$i.c\`"; done
    echo "    - \`libavcodec/x86/flac_dsp_gpl.asm\`"; echo "    - \`tests/checkasm/*\`"; echo "    - \`vf_bare.c\`"; echo
    echo "the configure parameter \`--enable-version3\` is not a file"; } > "$t/s/LICENSE.md"
  printf '#define CONFIG_GPL 0\n#define CONFIG_NONFREE 0\n#define CONFIG_VERSION3 0\n#define CONFIG_GPLV3 0\n' > "$t/b/config.h"
  gate "$t/b" "$t/s" > /dev/null || { echo "self-test: a clean tree failed" >&2; exit 1; }
  sed 's/CONFIG_GPL 0/CONFIG_GPL 1/' "$t/b/config.h" > "$t/c" && mv "$t/c" "$t/b/config.h"
  gate "$t/b" "$t/s" 2>/dev/null && { echo "self-test: CONFIG_GPL 1 passed" >&2; exit 1; }
  sed 's/CONFIG_GPL 1/CONFIG_GPL 0/' "$t/b/config.h" > "$t/c" && mv "$t/c" "$t/b/config.h"
  touch "$t/b/libavcodec/x86/flac_dsp_gpl.o"
  gate "$t/b" "$t/s" 2>/dev/null && { echo "self-test: a GPL object passed" >&2; exit 1; }
  rm "$t/b/libavcodec/x86/flac_dsp_gpl.o"; touch "$t/b/libavfilter/vf_bare.o"
  gate "$t/b" "$t/s" 2>/dev/null && { echo "self-test: a GPL filter object passed" >&2; exit 1; }
  [ "$(gate "$t/b" "$t/s" 2>&1 | grep -c "GPL part compiled")" = 1 ] || { echo "self-test: the bare filter name was not matched once" >&2; exit 1; }
  echo "licence gate self-test ok"
}
if [ "${1:-}" = --self-test ]; then self_test; exit 0; fi
gate "${1:?build dir}" "${2:?source dir}"
