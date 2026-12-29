#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# The decoder gate of vmmate's FFmpeg subset (docs/designs/mfplat-rust.md §9.3): a built
# libavcodec.61.dylib must register only the allowed decoders (wmv1, wmv2, wmav1, wmav2, wmapro,
# wmalossless, mpeg4, plus h263 pulled in by mpeg4), no WMV3/VC-1/MSS2 decoder, and no VC-1
# parser; with a build dir, no VC-1 decoder/parser object may exist under libavcodec/.
#   engine/media/ffmpeg/decoder-gate.sh <dir-with-libavcodec.61.dylib> [<build-dir>]
# `--self-test` builds tiny fake dylibs with clang and checks pass/fail cases.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/../../macos-floor.sh"  # compiles with /usr/bin/clang
CC=(/usr/bin/clang -arch "$(uname -m)" -Wall -Wextra -Werror -O1)

compile_helper() {
  local out=$1
  "${CC[@]}" -o "$out" "$HERE/decoder_gate.c"
}

check_build_dir() {
  local b=$1 bad=0 f o
  local forbidden=(
    vc1.o vc1dec.o vc1_block.o vc1_loopfilter.o vc1_mc.o
    vc1_pred.o vc1data.o vc1dsp.o vc1_parser.o
  )
  [ -d "$b/libavcodec" ] || { echo "decoder gate: missing $b/libavcodec" >&2; return 1; }
  for f in "${forbidden[@]}"; do
    if [ -e "$b/libavcodec/$f" ]; then
      echo "decoder gate: forbidden VC-1 object present: libavcodec/$f" >&2
      bad=1
    fi
  done
  for o in "$b"/libavcodec/aarch64/vc1dsp*.o; do
    if [ -e "$o" ]; then
      echo "decoder gate: forbidden VC-1 object present: libavcodec/aarch64/$(basename "$o")" >&2
      bad=1
    fi
  done
  return $bad
}

gate() {
  local dir=$1 build=${2:-} helper=$3
  local dylib="$dir/libavcodec.61.dylib" out
  if [ ! -f "$dylib" ]; then
    echo "decoder gate: missing $dylib" >&2
    return 1
  fi
  out=$("$helper" "$dylib") || return 1
  if [ -n "$build" ]; then
    check_build_dir "$build" || return 1
  fi
  printf '%s\n' "$out"
}

make_fake_dylib() {
  # make_fake_dylib <out-dir> <extra-cflags...>
  local d=$1; shift
  mkdir -p "$d"
  cat > "$d/fake.c" <<'EOF'
#include <stddef.h>
#include <string.h>

struct AVCodec { const char *name; int id; int is_dec; };
struct AVCodecDescriptor { int id; const char *name; };

static const struct AVCodecDescriptor descs[] = {
    { 1, "wmv1" }, { 2, "wmv2" }, { 3, "wmv3" }, { 4, "vc1" },
    { 5, "wmv3image" }, { 6, "vc1image" }, { 7, "mss2" },
    { 8, "wmav1" }, { 9, "wmav2" }, { 10, "wmapro" }, { 11, "wmalossless" },
    { 12, "mpeg4" }, { 13, "h263" },
};

static const struct AVCodec codecs[] = {
    { "wmv1", 1, 1 },
#ifndef DROP_WMV2
    { "wmv2", 2, 1 },
#endif
#ifdef ADD_WMV3
    { "wmv3", 3, 1 },
#endif
#ifdef ADD_VC1
    { "vc1", 4, 1 },
#endif
    { "wmav1", 8, 1 },
    { "wmav2", 9, 1 },
    { "wmapro", 10, 1 },
    { "wmalossless", 11, 1 },
    { "mpeg4", 12, 1 },
    { "h263", 13, 1 },
    { "dummy_encoder", 99, 0 },
};

#define EXPORT __attribute__((visibility("default")))

EXPORT const struct AVCodec *av_codec_iterate(void **opaque)
{
    size_t idx = (size_t)(*opaque);
    if (idx >= sizeof(codecs) / sizeof(codecs[0]))
        return NULL;
    *opaque = (void *)(idx + 1);
    return &codecs[idx];
}

EXPORT int av_codec_is_decoder(const struct AVCodec *c)
{
    return c ? c->is_dec : 0;
}

EXPORT const struct AVCodec *avcodec_find_decoder_by_name(const char *name)
{
    size_t i;
    for (i = 0; i < sizeof(codecs) / sizeof(codecs[0]); i++) {
        if (codecs[i].is_dec && strcmp(codecs[i].name, name) == 0)
            return &codecs[i];
    }
    return NULL;
}

EXPORT const struct AVCodec *avcodec_find_decoder(int id)
{
    size_t i;
    for (i = 0; i < sizeof(codecs) / sizeof(codecs[0]); i++) {
        if (codecs[i].is_dec && codecs[i].id == id)
            return &codecs[i];
    }
    return NULL;
}

EXPORT const struct AVCodecDescriptor *avcodec_descriptor_get_by_name(const char *name)
{
    size_t i;
    for (i = 0; i < sizeof(descs) / sizeof(descs[0]); i++) {
        if (strcmp(descs[i].name, name) == 0)
            return &descs[i];
    }
    return NULL;
}

#ifndef OMIT_PARSER_INIT
EXPORT void *av_parser_init(int codec_id)
{
#ifdef ADD_VC1_PARSER
    if (codec_id == 4)
        return (void *)1;
#else
    (void)codec_id;
#endif
    return NULL;
}
#endif
EOF
  "${CC[@]}" -dynamiclib -fvisibility=hidden "$@" \
    -install_name @loader_path/libavcodec.61.dylib \
    -o "$d/libavcodec.61.dylib" "$d/fake.c"
}

self_test() {
  local t; t=$(mktemp -d); trap 'rm -rf "$t"' RETURN
  local helper="$t/decoder_gate"
  compile_helper "$helper"

  mkdir -p "$t/b/libavcodec/aarch64"
  # intrax8.o and msmpeg4_vc1_data.o legitimately stay for wmv2
  touch "$t/b/libavcodec/intrax8.o" "$t/b/libavcodec/msmpeg4_vc1_data.o"

  make_fake_dylib "$t/good"
  gate "$t/good" "$t/b" "$helper" > /dev/null || { echo "self-test: good set failed" >&2; exit 1; }

  make_fake_dylib "$t/wmv3" -DADD_WMV3
  gate "$t/wmv3" "" "$helper" >/dev/null 2>&1 && { echo "self-test: set with wmv3 passed" >&2; exit 1; }

  make_fake_dylib "$t/vc1" -DADD_VC1
  gate "$t/vc1" "" "$helper" >/dev/null 2>&1 && { echo "self-test: set with vc1 passed" >&2; exit 1; }

  make_fake_dylib "$t/no_wmv2" -DDROP_WMV2
  gate "$t/no_wmv2" "" "$helper" >/dev/null 2>&1 && { echo "self-test: missing wmv2 passed" >&2; exit 1; }

  make_fake_dylib "$t/vc1_parser" -DADD_VC1_PARSER
  gate "$t/vc1_parser" "" "$helper" >/dev/null 2>&1 && { echo "self-test: vc1 parser passed" >&2; exit 1; }

  make_fake_dylib "$t/no_sym" -DOMIT_PARSER_INIT
  gate "$t/no_sym" "" "$helper" >/dev/null 2>&1 && { echo "self-test: missing symbol passed" >&2; exit 1; }

  touch "$t/b/libavcodec/vc1dec.o"
  gate "$t/good" "$t/b" "$helper" >/dev/null 2>&1 && { echo "self-test: vc1dec.o in build dir passed" >&2; exit 1; }
  rm -f "$t/b/libavcodec/vc1dec.o"

  touch "$t/b/libavcodec/aarch64/vc1dsp_init_aarch64.o"
  gate "$t/good" "$t/b" "$helper" >/dev/null 2>&1 && { echo "self-test: aarch64/vc1dsp*.o in build dir passed" >&2; exit 1; }

  echo "decoder gate self-test ok"
}

if [ "${1:-}" = --self-test ]; then
  self_test
  exit 0
fi

T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
compile_helper "$T/decoder_gate"
gate "${1:?dir with libavcodec.61.dylib}" "${2:-}" "$T/decoder_gate"
