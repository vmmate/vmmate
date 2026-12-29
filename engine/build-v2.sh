#!/usr/bin/env bash
# Reproducible build of VMMate engine v2 (wine-cx26.3-vmm4). Same source as v1
# (CodeWeavers' published LGPL crossover-sources-26.3.0 = Wine 11.0 + msync + Rosetta-safe
# wow64cpu), plus the capabilities the compat suite showed missing in v1:
#   - GnuTLS: bcrypt/secur32/crypt32 asymmetric crypto + TLS (v1: "bcrypt: no encryption
#     support" in every Chromium/Electron app). Headers from the bundle's GnuTLS 3.8.3
#     source; runtime library = Gcenx's x86_64 libgnutls.30 (3.8.7, same ABI).
#   - Vulkan via MoltenVK (dlopen()ed; Gcenx's universal libMoltenVK.dylib).
#   - OpenGL left at configure's default (macOS OpenGL.framework).
#   - patches/0002: agent runs (VMMATE_AGENT=1) get no Dock icon and never take focus.
#   - patches/0003: core-profile GL contexts are created like on Windows (no forward-
#     compatible bit required): SDL2/Qt/game windows were black.
#   - patches/0006: "%gs = TEB" mode for processes that load the Cygwin/MSYS2 runtime: on
#     macOS %gs is the pthread TSD, so their %gs:0x8 (Tib.StackBase) reads hit macOS data
#     and they hang at startup. Off for every other process.
#   - patches/0007: stack growth commits the next page read/write like Windows (Cygwin
#     fork children reserve their stack PAGE_NOACCESS; exec failed with EFAULT).
#   - patches/0008: ntdll's loader_init loads kernel32 through the exported (hookable)
#     LdrLoadDll instead of the internal load_dll, attaching it later as before, so
#     in-process LdrLoadDll hooks see a load frame around the kernel32/kernelbase mappings:
#     Firefox's launcher no longer crashes at kernel32 RVA 0x554d0.
#     Bridge only (gap policy (b)); Rust destination: vmmate-pe phase 4. The installed
#     wine-cx26.3-vmm4 was updated in place (2026-10-14): 0008's ntdll.dll (both arches) and
#     0009's ntdll.so; a full rebuild with this script produces the same. winemagic was
#     re-installed in place the same day (magic_gpu_wait, dirty-rect presents; protocol 1.3 compute/UAV)
#     with engine/winemagic/build.sh.
#   - patches/0009: the %gs = TEB mode also for processes that load Qt6Core.dll: Qt 6 reads
#     its thread id at %gs:0x48, which is 0 with the macOS TSD in %gs, so every cross-thread
#     AutoConnection ran directly (Qt Quick deadlocks).
#   - patches/0010-0013 (the per-process memory floor; bridges, each names its Rust
#     destination): 0010 win32u gives bitmaps of >= 4 MiB their own anonymous pages (the
#     display DC's virtual-screen bitmap, 8 MB at 1920x1080, came from malloc's medium zone
#     and was dirty on some runs: every GUI process was bimodal by 8 MB); 0011 win32u lists
#     the host's fonts through CoreText once per wineserver and records the files in a
#     volatile registry value that later processes replay (same faces, ~3 MB less per GUI
#     process); 0012 wineserver's msync node pool no longer fills its 4 MB free stack up
#     front; 0013 wineserver's registry keys start with 1-entry value/subkey arrays instead
#     of 8 (~3.5 MB with a full prefix). wine-cx26.3-vmm4-floor (a `cp -c` copy of
#     vmm4-strip) carries 0010-0013 as rebuilt win32u.so and bin/wineserver.
#   - The PE modules are installed without their DWARF debug sections
#     (scripts/strip-engine.sh). The installed wine-cx26.3-vmm4 is not stripped;
#     wine-cx26.3-vmm4-strip (a `cp -c` copy) and base win64-v2-full-strip are, via
#     `scripts/strip-engine.sh <copy> <vmm4> <base copy>`. 2026-10-14: vmm4-strip carries the
#     same ntdll/winemagic as vmm4 and passes 19/19 compat and every e2e scenario; it is the
#     reference engine from now on (with base win64-v2-full-strip).
#   - patches/0014: ntdll's page-protection table and the mapping of PE images with
#     unaligned sections go through crates/vmmate-ntmem (Rust, no_std, linked into
#     ntdll.so): reserved address space no longer costs a table byte per page, and unaligned
#     image sections are mapped from a shared page-aligned layout in <prefix>/.vmmate-images
#     instead of read into every process. VSCodium 4.8 GB -> 1.3 GB. Applied as an
#     engine copy, wine-cx26.3-vmm4-ntmem (= vmm4-strip + this ntdll.so).
#   - wine-cx26.3-vmm5 (2026-10-14) = vmm4-strip + ntdll.so/win32u.so/wineserver with 0010-0014:
#     the reference engine from now on (base win64-v2-full-strip); see engine/README.md.
#     winemagic re-installed in place the same day (zero-copy paced GL presents;
#     previous winemagic.so in the session scratchpad, vmm5-winemagic-backup).
#     Later the same day vmm5 also took 0015 (win32u.so) and 0016/0017 (wineserver, win32u.so),
#     built from the shared tree with 0002-0017 applied: 19/19 compat; defaults to base
#     win64-v2-full-strip2, made by base_refresh.
#   - patches/0015: win32u's message queue skips server round trips that only flipped wake
#     masks between peeks and waits, answers zero-timeout message waits from shared memory,
#     and tells the server about a thread's shortest window timers lazily (Qt's
#     posted-events timer is set and killed before it can fire): OBS's idle requests
#     2700 -> ~1300 per second. Bridge; Rust destination: VMMate's message queue.
#     Applied as an engine copy, wine-cx26.3-vmm5-idle (= vmm5 + this win32u.so).
#   - patches/0016 (wineserver: a session that changes nothing saves no registry file) and 0017
#     (win32u: font init writes only changed external-font values): engine copy
#     wine-cx26.3-vmm5-boot (= vmm5 + rebuilt bin/wineserver and win32u.so); see engine/README.md.
#   - patches/0018 (win32u: host font faces from the controller's read-only cache, VMMATE_FONT_FACES)
#     and 0019 (win32u: the GPU identity from VMMATE_GPU instead of a Vulkan instance): engine
#     copy wine-cx26.3-vmm5-faces (= vmm5 + rebuilt win32u.so); run engine_warm after installing (it
#     also records the GPU identity check the controller requires).
#   - patches/0020 (win32u: the registry font scan and the first process's external-font update
#     served from a snapshot recorded in a steady session, validated by the face set's hash and
#     the font keys' write times/counts) and 0021 (wineserver: a key's write time moves on every
#     change, also within one server tick): engine copy wine-cx26.3-vmm5-su (= vmm5 +
#     rebuilt win32u.so and bin/wineserver); see engine/README.md.
#   - patches/0022 (ntdll serial.c: Darwin line speeds, custom rates through IOSSIOSPEED, and
#     ports without modem lines, in crates/vmmate-ntmem/src/serial.rs): engine copy
#     wine-cx26.3-vmm5-serial (= vmm5 + rebuilt ntdll.so); see engine/README.md.
#   - patches/0023 (wineserver: a private enum_key class returns a key's subtree content hash;
#     ntdll: the time zone result cached across processes in HKLM\Software\Wine\Vmmate, built
#     and validated by vmmate-ntmem's tz module) and 0024 (kernelbase: the time zone display
#     names from that record instead of loading tzres.dll): engine copy
#     wine-cx26.3-vmm5-tzl; see engine/README.md.
#   - patches/0027 (ntdll: a process created from Windows is started by the intermediate child
#     with posix_spawn instead of a second fork): engine copy wine-cx26.3-vmm5-tzs.
#   - patches/0028 (uxtheme: the system metrics read only when used, the active theme parsed on
#     first use): engine copy wine-cx26.3-vmm5-tzu.
#   - patches/0031 (wbemprox: Win32_PnPEntity Name/Caption from FriendlyName; Win32_SerialPort
#     and MSSerial_PortName served from rows VMMate's controller writes under
#     HKLM\Software\Wine\Vmmate\Wmi) and 0032 (wbemdisp: the WinMGMTS class object parses
#     "winmgmts:" names itself): engine copy wine-cx26.3-vmm5-wmi; see engine/README.md.
#   - patches/0047 (ntdll: the process's timer resolution with Windows' rules, AFD poll timeouts
#     ending on its 15.625 ms tick; vmmate-ntmem timeres.rs) and 0048 (kernel32: timeBeginPeriod/
#     timeEndPeriod set it): engine copy wine-cx26.3-vmm5-idle2 (numbered from 0047 in the
#     idle-CPU lane; renumbered at merge into the series engine/patch-series.sh defines).
#   - 0059 (own runtime K1, docs/designs/vmmate-nt.md): vmmate-nt, VMMate's own
#     NT kernel (crates/vmmate-nt, LGPL, carried into ntdll.so by vmmate-ntmem's staticlib), takes
#     over single system calls in ntdll's/win32u's tables with Wine's function as the fallback; kill
#     switches VMMATE_NT=0 / VMMATE_NT_<FAMILY>=0 / VMMATE_NT_OFF; counters and an A/B tracer.
#   - 0065 (own runtime K2, docs/designs/k2-handles.md): the handle table in shared
#     memory (<server dir>/vmmate-handles, written by the wineserver); create_file replies bring
#     their descriptor, NtClose of ordinary objects is queued in process; VMMATE_NT_OBJ=0 = Wine's paths.
#     Numbers missing from the series are held by lanes in flight (engine/patches/RESERVED).
#
#   - Release hygiene: the Gcenx dylibs are pinned by engine/deps.sha256
#     and installed by engine/install-deps.sh (verified before the build and again after the copy;
#     any missing, extra or modified dylib or copy error fails the build); the engine is built into
#     an empty destination (an existing ~/.vmmate/engines/<name> fails the build: no in-place
#     updates of a release engine); scripts/engine-notices.sh writes Contents/Resources/NOTICES and
#     fails if any Mach-O lacks an engine/notices.tsv row. Signing is a separate release step
#     (scripts/sign-engine.sh <Wine.app> [identity], then engine_warm).
#
# Usage: engine/build-v2.sh <work-dir> <gcenx-Wine-Devel.app> [engine-name]
#   <work-dir> may be the v1 work dir; the tarball and gcenx-lib link are reused.
#   [engine-name] default wine-cx26.3-vmm6 (installed at ~/.vmmate/engines/<engine-name>, which
#   must not exist yet).
#   ENGINE_PREPARED_TREE=1 skips the download and patch steps: <work-dir>/cx/sources/wine is
#   already patched (engine/README.md, vmm5/vmm6 one-build sections).
#   ENGINE_TARGETS="dlls/ntdll/ntdll.so ..." builds only those targets in <work-dir>/build64v2 and
#   stops before installing (no destination needed): replacing one module of an installed engine,
#   e.g. ntdll.so with a modified vmmate-ntmem (LGPL relinking).
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/../scripts/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
ENGINE_DIR=$(cd "$(dirname "$0")" && pwd)
WORK=${1:?work dir}; GCENX=${2:?path to Gcenx Wine Devel.app}
SRC_SHA=ac99c8ca4b3848f3e81784135f023df266b61c2345726ea55a50b3e030dd6872
SRC_URL=https://media.codeweavers.com/pub/crossover/source/crossover-sources-26.3.0.tar.gz
ENGINE_NAME=${3:-wine-cx26.3-vmm6}
DEST="$HOME/.vmmate/engines/$ENGINE_NAME"
PREFIX="$DEST/Wine.app/Contents/Resources/wine"
# Empty destination, and pinned dependencies, checked before the (long) build.
if [ -z "${ENGINE_TARGETS:-}" ] && [ -e "$DEST" ]; then echo "destination exists: $DEST (build into a new engine name)" >&2; exit 1; fi
"$ENGINE_DIR/install-deps.sh" --verify "$GCENX/Contents/Resources/wine/lib"
export PATH="/opt/homebrew/opt/bison/bin:$PATH"

mkdir -p "$WORK" && cd "$WORK"
if [ -n "${ENGINE_PREPARED_TREE:-}" ]; then
  # <work-dir>/cx/sources/wine already carries patches 0002..last (no pristine tarball on disk:
  # a clone of a lane tree, patches reverse-applied down to the shared base and re-applied in
  # order; engine/README.md, vmm5/vmm6 one-build sections). No download, no patch step.
  [ -f cx/sources/wine/configure ] || { echo "ENGINE_PREPARED_TREE: no cx/sources/wine in $WORK" >&2; exit 1; }
else
  [ -f crossover-sources-26.3.0.tar.gz ] || curl -fsSL -o crossover-sources-26.3.0.tar.gz "$SRC_URL"
  echo "$SRC_SHA  crossover-sources-26.3.0.tar.gz" | shasum -a 256 -c -
  mkdir -p cx && tar -xzf crossover-sources-26.3.0.tar.gz -C cx sources/wine sources/freetype sources/gnutls/gnutls/lib/includes
  # VMMate patches on top of CodeWeavers' source (idempotent): the main series of
  # engine/patch-series.sh (gap-free NNNN; 0001 is engine v0 only, already in the CX source). A lane's
  # engine/patches-lane are arm64-only (vmm_series_kinds rosetta: main only; the skip is printed).
  # A stray file fails the build.
  . "$ENGINE_DIR/patch-series.sh"
  series=$(vmm_patch_series "$ENGINE_DIR" "${VMM_LANE_PATCHES:+1}") || exit 1
  vmm_lane_skip_note rosetta "$series"
  kinds=" $(vmm_series_kinds rosetta) "
  while read -r kind p; do
    [ -n "$p" ] || continue
    case "$kinds" in *" $kind "*) ;; *) continue ;; esac   # patches-arm64/-arm64ec/-lane: native engine only
    case "$kind/$(basename "$p")" in main/0001-*) continue ;; esac
    patch -p1 -N -s -d cx/sources/wine < "$p" || patch -p1 -R --dry-run -s -d cx/sources/wine < "$p"
  done <<EOS
$series
EOS
fi
ln -sfn "$GCENX/Contents/Resources/wine/lib" gcenx-lib
# 0014's Rust side: the header next to ntdll's sources, the x86_64 staticlib in the build dir
# (dlls/ntdll/Makefile.in links dlls/ntdll/libvmmate_ntmem.a).
# Patch 0034 links the same staticlib into wineserver (the loopback namespace, netns.rs).
cp "$ENGINE_DIR/ntmem/vmmate_ntmem.h" cx/sources/wine/dlls/ntdll/
cp "$ENGINE_DIR/ntmem/vmmate_ntmem.h" cx/sources/wine/server/
(cd "$ENGINE_DIR/.." && "$HOME/.cargo/bin/cargo" rustc -q --release -p vmmate-ntmem --target x86_64-apple-darwin --crate-type staticlib)
mkdir -p build64v2/dlls/ntdll build64v2/server
cp "$ENGINE_DIR/../target/x86_64-apple-darwin/release/libvmmate_ntmem.a" build64v2/dlls/ntdll/
# 0040 (vmmate-server's registry mirror): its header next to ntdll's and the server's sources;
# the staticlib above carries vmmate-server into both binaries.
cp "$ENGINE_DIR/server/vmmate_server.h" cx/sources/wine/dlls/ntdll/
cp "$ENGINE_DIR/server/vmmate_server.h" cx/sources/wine/server/
# 0059 (vmmate-nt, the own runtime's system-call dispatcher): its header next to ntdll's sources;
# vmmate-ntmem's staticlib carries the crate into ntdll.so.
cp "$ENGINE_DIR/nt/vmmate_nt.h" cx/sources/wine/dlls/ntdll/
cp "$ENGINE_DIR/nt/vmmate_nt.h" cx/sources/wine/server/  # 0065: the handle mirror's writer
cp "$ENGINE_DIR/../target/x86_64-apple-darwin/release/libvmmate_ntmem.a" build64v2/server/
# 0046 (the native registry server): the wineserver starts bin/vmmate-server (native
# arm64, next to itself); without it the registry stays in the wineserver as with 0040.
(cd "$ENGINE_DIR/.." && "$HOME/.cargo/bin/cargo" build -q --release -p vmmate-server --bin vmmate-server --target aarch64-apple-darwin)

# gnutls.h from the bundle's template (GnuTLS 3.8.3; macOS has struct iovec in sys/uio.h).
INC="$WORK/gnutls-include"; mkdir -p "$INC/gnutls"
cp cx/sources/gnutls/gnutls/lib/includes/gnutls/*.h "$INC/gnutls/"
sed -e 's|@VERSION@|3.8.3|; s|@MAJOR_VERSION@|3|; s|@MINOR_VERSION@|8|; s|@PATCH_VERSION@|3|; s|@NUMBER_VERSION@|0x030803|' \
    -e 's|@DEFINE_IOVEC_T@|#include <sys/uio.h>\
typedef struct iovec giovec_t;|' \
    cx/sources/gnutls/gnutls/lib/includes/gnutls/gnutls.h.in > "$INC/gnutls/gnutls.h"

mkdir -p build64v2 && cd build64v2
ln -sf ../gcenx-lib/libfreetype.6.dylib libfreetype.dylib
# i386 PE modules use SSE2 math: mingw's i686 default is x87, which Rosetta emulates in
# software (Wine's dsound mixer took a whole core for TrackMania's 3D sounds, 2-3 % with
# SSE2). Windows' own x86 code has assumed SSE2 since the 2010s.
arch -x86_64 /bin/bash -c "CC='clang -arch x86_64' i386_CFLAGS='-g -O2 -msse2 -mfpmath=sse' \
  FREETYPE_CFLAGS='-I$WORK/cx/sources/freetype/include' FREETYPE_LIBS='-L$WORK/gcenx-lib -lfreetype' \
  GNUTLS_CFLAGS='-I$INC' GNUTLS_LIBS='-L$WORK/gcenx-lib -lgnutls' LDFLAGS='-L$WORK/gcenx-lib' \
  ../cx/sources/wine/configure --prefix='$PREFIX' --enable-archs=i386,x86_64 --without-x \
  --without-gstreamer --without-cups --without-gphoto --without-sane --without-krb5 --without-netapi \
  --without-pcap --without-usb --without-v4l2 --without-wayland --without-opencl \
  --without-sdl --without-capi --without-dbus --without-pulse --without-oss \
  --without-alsa --without-inotify" > configure.log 2>&1

# configure mis-parses otool output for sonames; pin the names Wine dlopen()s.
pin() { grep -q "^#define $1 " include/config.h && sed -i '' "s|^#define $1 .*|#define $1 \"$2\"|" include/config.h || printf '\n#define %s "%s"\n' "$1" "$2" >> include/config.h; }
pin SONAME_LIBFREETYPE libfreetype.6.dylib
pin SONAME_LIBGNUTLS libgnutls.30.dylib
pin SONAME_LIBVULKAN libMoltenVK.dylib
grep -q '^#define HAVE_GNUTLS_CIPHER_INIT' include/config.h || printf '#define HAVE_GNUTLS_CIPHER_INIT 1\n' >> include/config.h

if [ -n "${ENGINE_TARGETS:-}" ]; then
  arch -x86_64 /bin/bash -c "make -j\"\$(sysctl -n hw.ncpu)\" $ENGINE_TARGETS > make.log 2>&1"
  echo "built in $WORK/build64v2: $ENGINE_TARGETS"; exit 0
fi
# make does not track the Rust staticlib: relink the two binaries that link it on every build
# (an incremental build on a prepared tree otherwise keeps a wineserver/ntdll.so from an older
# libvmmate_ntmem.a, the "silently stale wineserver" a lane once shipped).
rm -f dlls/ntdll/ntdll.so server/wineserver
arch -x86_64 /bin/bash -c 'make -j"$(sysctl -n hw.ncpu)" > make.log 2>&1'
# Abort on any compiler error even if a sub-make's status was lost, and on a key binary missing
# or older than the staticlib it must contain.
if grep -nE '(: |^)(fatal )?error: ' make.log | grep -v 'warning' | head -20 | grep .; then
  echo "compile errors in $WORK/build64v2/make.log" >&2; exit 1
fi
for f in dlls/ntdll/ntdll.so server/wineserver dlls/win32u/win32u.so loader/wine; do
  [ -s "$f" ] || { echo "missing after make: $f" >&2; exit 1; }
done
for f in dlls/ntdll/ntdll.so server/wineserver; do
  [ "$f" -nt "${f%/*}/libvmmate_ntmem.a" ] || { echo "stale (older than libvmmate_ntmem.a): $f" >&2; exit 1; }
done
arch -x86_64 /bin/bash -c 'make install > install.log 2>&1'

# Runtime libraries: Gcenx's x86_64 dylibs, pinned by engine/deps.sha256, visible from the unix
# module dir Wine dlopen()s from (@loader_path deps resolve inside lib/). Fails on any error.
"$ENGINE_DIR/install-deps.sh" "$WORK/gcenx-lib" "$PREFIX"
# vmmate-server (0046), from the same build as the staticlib in wineserver/ntdll.so (protocol
# checked at start; a mismatch keeps the registry in the wineserver).
install -m 755 "$ENGINE_DIR/../target/aarch64-apple-darwin/release/vmmate-server" "$PREFIX/bin/vmmate-server"

# winemagic: VMMate's headless display driver (Rust core + C glue), see engine/winemagic.
# The engine source drop (scripts/engine-source-drop.sh) does not carry winemagic (VMMate's own
# module, not LGPL): a rebuild from the drop takes winemagic.so/winemagic.drv from the binary engine.
if [ -f "$ENGINE_DIR/winemagic/build.sh" ]; then
  arch -x86_64 /bin/bash -c "'$ENGINE_DIR/winemagic/build.sh' '$WORK/build64v2' '$WORK/cx/sources/wine' '${PREFIX%/Contents/Resources/wine}'"
else
  echo "engine/winemagic not in this tree: copy lib/wine/x86_64-unix/winemagic.so and lib/wine/*-windows/winemagic.drv from the released engine"
fi

# Wine installs its PE modules with their DWARF (-g): 1.44 GB instead of ~560 MB, and apps
# that hash their loaded modules read all of it (Firefox: ~3 CPU-s per start).
"$ENGINE_DIR/../scripts/strip-engine.sh" "${PREFIX%/Contents/Resources/wine}"

cat > "$PREFIX/../vmmate-engine.json" <<JSON
{"name":"$ENGINE_NAME","source":"crossover-sources-26.3.0 (LGPL, Wine 11.0 + CodeWeavers patches incl. msync and the Rosetta-safe wow64cpu) + GnuTLS + Vulkan/MoltenVK + vmmate patches 0002-0067, 0070 + vmmate-ntmem + vmmate-server + vmmate-nt + winemagic, built by vmmate","env":{"WINEMSYNC":"1"}}
JSON
# Third-party notices (fails if a Mach-O has no engine/notices.tsv row).
"$ENGINE_DIR/../scripts/engine-notices.sh" "${PREFIX%/Contents/Resources/wine}"
echo "engine v2 installed at ${PREFIX%/Contents/Resources/wine}"
