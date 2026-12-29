#!/usr/bin/env bash
# H.264 test clips for vmmate-media's bit-exactness gate (docs/designs/mfplat-rust.md §8, M1):
# Annex B streams made with the local Homebrew FFmpeg (libx264 and VideoToolbox's encoder) from
# FFmpeg's synthetic sources, each with a per-frame MD5 reference from FFmpeg's software decoder
# (`-f framemd5`, NV12). FFmpeg is a local test oracle only: neither it nor the clips are
# committed or shipped. Output: ${VMMATE_MEDIA_CLIPS:-~/.vmmate/cache/media-clips}.
#   tests/media/make-clips.sh            make missing clips
#   FORCE=1 tests/media/make-clips.sh    remake all
# Clips named reject_* use features the decoder must refuse cleanly (10-bit, 4:2:2, interlaced).
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/../../scripts/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
OUT=${VMMATE_MEDIA_CLIPS:-$HOME/.vmmate/cache/media-clips}
mkdir -p "$OUT"
FF=(ffmpeg -nostdin -hide_banner -loglevel error -y)
SRC() { echo "testsrc2=size=$1:rate=${2:-30},noise=alls=12:allf=t"; }

clip() { # name, then ffmpeg encode arguments (input included)
  local name=$1; shift
  [ -z "${FORCE:-}" ] && [ -s "$OUT/$name.h264" ] && [ -s "$OUT/$name.framemd5" ] && return 0
  "${FF[@]}" "$@" -an -f h264 "$OUT/$name.h264.part"
  mv "$OUT/$name.h264.part" "$OUT/$name.h264"
  case "$name" in
    reject_*) echo "# reject: the decoder must refuse this stream" > "$OUT/$name.framemd5" ;;
    *) "${FF[@]}" -threads 1 -i "$OUT/$name.h264" -pix_fmt nv12 -f framemd5 "$OUT/$name.framemd5" ;;
  esac
  echo "$name: $(grep -vc '^#' "$OUT/$name.framemd5") frames"
}

X=(-c:v libx264 -preset medium)
clip baseline_cif          -f lavfi -i "$(SRC 352x288)" -frames:v 60 "${X[@]}" -profile:v baseline
clip main_720p_b3          -f lavfi -i "$(SRC 1280x720)" -frames:v 60 "${X[@]}" -profile:v main -bf 3
clip high_1080p_pyramid    -f lavfi -i "$(SRC 1920x1080 60)" -frames:v 60 "${X[@]}" -profile:v high -x264-params bframes=3:b-pyramid=normal
clip high_854x480_crop     -f lavfi -i "$(SRC 854x480)" -frames:v 60 "${X[@]}" -profile:v high -bf 2
clip high_refs16_weighted  -f lavfi -i "$(SRC 640x360)" -frames:v 90 "${X[@]}" -profile:v high -x264-params ref=16:bframes=8:b-adapt=2:weightb=1:weightp=2
clip high_slices8_720p     -f lavfi -i "$(SRC 1280x720)" -frames:v 45 "${X[@]}" -profile:v high -x264-params slices=8:bframes=2
clip high_4k_l51           -f lavfi -i "$(SRC 3840x2160 60)" -frames:v 30 "${X[@]}" -preset veryfast -profile:v high -level 5.1
clip high_nob_idr20        -f lavfi -i "$(SRC 640x480)" -frames:v 60 "${X[@]}" -profile:v high -x264-params bframes=0:keyint=20:min-keyint=20
clip high_fullrange_bt709  -f lavfi -i "$(SRC 1280x720)" -frames:v 30 "${X[@]}" -profile:v high -x264-params fullrange=on:colorprim=bt709:transfer=bt709:colormatrix=bt709
clip high_qcif_opengop     -f lavfi -i "$(SRC 176x144)" -frames:v 120 "${X[@]}" -profile:v high -x264-params keyint=15:open-gop=1:bframes=3
clip vtenc_main_720p       -f lavfi -i "$(SRC 1280x720)" -frames:v 60 -c:v h264_videotoolbox -profile:v main -b:v 4M
clip reject_high10         -f lavfi -i "$(SRC 640x360)" -frames:v 10 "${X[@]}" -pix_fmt yuv420p10le -profile:v high10
clip reject_high422        -f lavfi -i "$(SRC 640x360)" -frames:v 10 "${X[@]}" -pix_fmt yuv422p -profile:v high422
clip reject_interlaced     -f lavfi -i "$(SRC 720x576 25)" -frames:v 10 "${X[@]}" -profile:v high -x264-params interlaced=1

# AAC (ADTS) with FFmpeg's float decode as the reference (f32le, interleaved; AAC decoders agree
# to rounding, so the test compares by signal-to-noise ratio, not bytes).
aac() { # name, channels, rate
  local name=$1 ch=$2 rate=$3
  [ -z "${FORCE:-}" ] && [ -s "$OUT/$name.aac" ] && [ -s "$OUT/$name.f32" ] && return 0
  "${FF[@]}" -f lavfi -i "sine=frequency=440:sample_rate=$rate:duration=3,aformat=channel_layouts=$4" -ac "$ch" \
    -c:a aac -b:a 128k -f adts "$OUT/$name.aac"
  "${FF[@]}" -i "$OUT/$name.aac" -f f32le -acodec pcm_f32le "$OUT/$name.f32"
  echo "$name: $(($(stat -f %z "$OUT/$name.f32") / 4 / ch)) frames"
}
aac aac_lc_stereo_44k 2 44100 stereo
aac aac_lc_mono_48k 1 48000 mono
aac aac_lc_51_48k 6 48000 5.1

# MP4 with H.264 (B-frames) and AAC, and FFmpeg's own Annex B extraction of its video track.
if [ -n "${FORCE:-}" ] || [ ! -s "$OUT/av_h264_aac.mp4" ]; then
  "${FF[@]}" -f lavfi -i "testsrc2=size=640x360:rate=30" -f lavfi -i "sine=frequency=440:sample_rate=44100" -t 4 \
    -c:v libx264 -profile:v high -bf 2 -c:a aac -b:a 128k -movflags +faststart "$OUT/av_h264_aac.mp4"
  "${FF[@]}" -i "$OUT/av_h264_aac.mp4" -map 0:v -c copy -bsf:v h264_mp4toannexb -f h264 "$OUT/av_h264_aac.video.h264"
fi
