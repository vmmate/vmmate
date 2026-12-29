#!/usr/bin/env bash
# winegstreamer.dll forwarders for vmmate's Media Foundation classes (docs/designs/mfplat-rust.md §10).
# vmmate engines are built without GStreamer, so Wine's winegstreamer.dll does not exist; Wine's
# wmvcore delay-imports winegstreamer_create_wm_sync_reader from it (WMCreateSyncReader, and the inner
# object of WMCreateReader). The controller puts this forwarder beside vmmate_media.dll in system32
# (x86-64) and syswow64 (i686): winegstreamer_create_wm_sync_reader forwards to vmmate_media.dll's
# Rust sync reader. Wine's ir50_32.dll (the Indeo 5 VfW codec) statically imports the other export,
# winegstreamer_create_video_decoder: without it here ir50_32 now loads (it did not while there was no
# winegstreamer.dll) and its ICM_OPEN aborts on the unimplemented import in any app that enumerates
# VfW decoders (FFXIV's DX11 client, ref-refresh8 2026-10-21). It is a stub that returns E_NOTIMPL, so
# ir50's open fails and VfW skips the codec, as before. No Wine code.
# Usage: engine/media/build-forwarders.sh <x86_64 out dir> <i686 out dir>
set -euo pipefail
X64=${1:?x86_64 out dir}; X86=${2:?i686 out dir}
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
cat > "$T/stub.c" <<'EOF'
int __stdcall DllMain(void *h, unsigned long r, void *p) { return 1; }
/* HRESULT winegstreamer_create_video_decoder(IMFTransform **out): no GStreamer video decoder here */
long __stdcall winegstreamer_create_video_decoder(void **out) { if (out) *out = 0; return (long)0x80004001; }
EOF
for a in x86_64:"$X64":DllMain i686:"$X86":DllMain@12; do
  arch=${a%%:*}; rest=${a#*:}; out=${rest%:*}; entry=${rest##*:}
  dec=winegstreamer_create_video_decoder; [ "$arch" = i686 ] && dec=winegstreamer_create_video_decoder@4
  { echo "LIBRARY winegstreamer.dll"; echo "EXPORTS"
    echo "  winegstreamer_create_wm_sync_reader=vmmate_media.winegstreamer_create_wm_sync_reader"
    echo "  winegstreamer_create_video_decoder=$dec"; } > "$T/wg.def"
  mkdir -p "$out"
  "$arch-w64-mingw32-gcc" -shared -nostdlib -O2 -Wl,--entry,"$entry" -o "$out/winegstreamer.dll" "$T/stub.c" "$T/wg.def"
done
echo "built $X64/winegstreamer.dll $X86/winegstreamer.dll"
