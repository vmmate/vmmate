#!/bin/sh
# Generates the codecs lane's tiny test clips from FFmpeg's synthetic sources (testsrc2, sine):
# no third-party media. Rerun with the Homebrew ffmpeg to regenerate (bytes may differ by version).
set -eu
export SVT_LOG=1
cd "$(dirname "$0")"
V="-f lavfi -i testsrc2=size=64x48:rate=10:duration=1"
A="-f lavfi -i sine=frequency=440:sample_rate=48000:duration=1"
ff() { ffmpeg -hide_banner -loglevel error -y "$@"; }
# VP9 at 320x240: VideoToolbox's VP9 decoder refuses tiny frames (64x48 fails to set up)
ff -f lavfi -i testsrc2=size=320x240:rate=10:duration=1 $A -c:v libvpx-vp9 -b:v 60k -g 5 -c:a libopus -b:a 16k -ac 1 tiny-vp9.webm
ff $V -c:v libvpx -b:v 50k -g 5 tiny-vp8.webm
ff $V -c:v libx265 -x265-params log-level=0:keyint=5:bframes=2 -tag:v hvc1 tiny-hevc.mp4
ff $V -c:v libx265 -x265-params log-level=0:keyint=5:bframes=2 tiny-hevc.mkv
ff $V -c:v libsvtav1 -preset 12 -g 5 tiny-av1.mkv
ff $V -c:v libx264 -g 5 -bf 2 -c:a aac -b:a 32k $A tiny-h264.mkv 2>/dev/null || ff $V $A -c:v h264_videotoolbox -c:a aac -b:a 32k tiny-h264.mkv
ff $V $A -c:v h264_videotoolbox -g 5 -c:a aac -b:a 32k -movflags frag_keyframe+empty_moov+default_base_moof tiny-frag.mp4
# Opus (codecs2): stereo 440/660 Hz at 20 ms frames, and mono 440 Hz at 60 ms frames (other TOC configs)
ff $A -f lavfi -i sine=frequency=660:sample_rate=48000:duration=1 -filter_complex "[0][1]amerge=inputs=2" -c:a libopus -b:a 48k tiny-opus.webm
ff $A -c:a libopus -b:a 24k -frame_duration 60 -ac 1 tiny-opus60.webm
# codecs4: VP8 + Vorbis (FFmpeg's native Vorbis encoder: Homebrew's ffmpeg has no libvorbis), and VP9
# with two mono Opus tracks tagged eng/deu (IAMStreamSelect alternatives)
ff -f lavfi -i testsrc2=size=64x48:rate=15:duration=1 $A -f lavfi -i sine=frequency=660:sample_rate=48000:duration=1 -filter_complex "[1][2]amerge=inputs=2[a]" -map 0:v -map "[a]" -c:v libvpx -b:v 100k -g 15 -c:a vorbis -strict -2 -ac 2 -b:a 64k tiny-vp8-vorbis.webm
ff -f lavfi -i testsrc2=size=64x48:rate=15:duration=1 $A -f lavfi -i sine=frequency=880:sample_rate=48000:duration=1 -map 0:v -map 1:a -map 2:a -metadata:s:a:0 language=eng -metadata:s:a:1 language=deu -c:v libvpx-vp9 -b:v 100k -g 15 -c:a libopus -b:a 24k -ac 1 tiny-vp9-2audio.webm
# A5 (VMMATE_MEDIA_GAPS): interlaced MPEG-2 (field DCT, field motion) and VP8 with a hidden
# alternate reference frame, raw elementary/IVF streams for the built-in decoders' tests
ff -f lavfi -i testsrc2=size=96x64:rate=25 -frames:v 12 -c:v mpeg2video -g 6 -bf 2 -b:v 400k -flags +ilme+ildct -f mpeg2video tiny-mpeg2.m2v
ff -f lavfi -i testsrc2=size=64x48:rate=15 -frames:v 12 -c:v libvpx -b:v 100k -g 6 -auto-alt-ref 1 -lag-in-frames 6 -f ivf tiny-vp8.ivf
ff -f lavfi -i testsrc2=size=64x48:rate=15 -frames:v 6 -c:v wmv2 -b:v 100k -f avi tiny-wmv2.avi
# C1 (VMMATE_MEDIA_GAPS): MPEG-4 Part 2 for the FFmpeg subset's decoder: Simple Profile tagged XVID,
# Advanced Simple Profile (B-frames, quarter-pel, 4MV) tagged DX50, and an MP4 'mp4v' track
ff -f lavfi -i testsrc2=size=64x48:rate=15 -frames:v 6 -c:v mpeg4 -b:v 100k -g 6 -vtag XVID -f avi tiny-xvid.avi
ff -f lavfi -i testsrc2=size=64x48:rate=15 -frames:v 9 -c:v mpeg4 -b:v 150k -g 9 -bf 2 -flags +qpel+mv4 -vtag DX50 -f avi tiny-dx50-asp.avi
ff -f lavfi -i testsrc2=size=64x48:rate=15 -frames:v 6 -c:v mpeg4 -b:v 100k -g 6 -bf 1 tiny-mp4v.mp4
