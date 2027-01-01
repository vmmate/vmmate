#!/usr/bin/env bash
# The engine's LGPL source drop (design "LGPL compliance"), published next
# to each engine release: everything needed to rebuild the LGPL parts of the engine and replace
# them, and nothing of vmmate's own code (GPL-3.0-or-later), whose source is in the whole-app
# archive (scripts/app-source.py).
#
#   WINE-SOURCE                      the CodeWeavers LGPL tree it is built from (URL + sha256)
#   crossover-sources-26.3.0.tar.gz  that tree itself, with --wine-source (a release must carry
#                                    it: a link to a third-party server is not enough)
#   FFMPEG-SOURCE, ffmpeg-7.1.6.tar.xz(.asc)  the LGPL FFmpeg subset vmmate loads for WMV/WMA/ASF
#                                    (URL, sha256, signing key; the tarball and its signature with
#                                    --ffmpeg-source), built by engine/media/ffmpeg/build.sh
#   engine/patches/0001-NNNN         every VMMate Wine patch (engine/patches/RESERVED: numbers held
#                                    by lanes in flight, allowed as holes until they land); the rules
#                                    are engine/patch-series.sh's (lane patches are never in a drop)
#   engine/build-v2.sh ...           engine build scripts (build, pinned deps, notices, signing)
#   engine/patches-arm64/*.patch     the native arm64 engine's patches (numbering has holes:
#   engine/patches-arm64ec/*.patch   dropped patches keep their numbers), its build scripts
#   engine/build-arm64.sh ...        (build-arm64.sh, build-arm64ec.sh, install-llvm-mingw.sh) and
#   engine/arm64/                    engine/arm64 (syscall ABI generator, standalone dep fetcher
#                                    deps.py, Mach-O load-command checker check-loads.py, loader
#                                    signing, entitlements, carriers.sh: the engine's shared-code
#                                    carriers, written by the crate vmmate-carrier-tool, an engine
#                                    crate carried below, for the modules carrier-modules.txt lists)
#   crates/vmmate-xtajit/pe/        VMMate's LGPL PE modules: the x86-64 and
#   engine/winemagic/dllmain.c ...   i386 CPU DLLs (vmmate_x64.dll, xtajit.dll) and winemagic.drv's
#   engine/pe-shims/build.sh         PE side, which link Wine's winecrt0, with their build script, and
#                                    the display driver's unix side winemagic.so (engine/winemagic glue.c,
#                                    gl.c, vmmate_display.h, vmmate_display_api.h, build-glue.sh), LGPL glue
#                                    that loads vmmate's own display core (GPL-3.0-or-later) at run time.
#                                    Only these files: the emulator (Rust), Direct3D/GPU/Metal, the
#                                    display core (libvmmate_display.dylib) and the app are vmmate's own
#                                    code (GPL-3.0-or-later), whose source is in the whole-app archive
#                                    (scripts/app-source.py), and --verify checks that none of them is in
#                                    the drop.
#   replace-a-library/README.txt     how a user replaces an LGPL library in the engine (decision D4)
#   engine/*/ LGPL glue              every tracked file under an engine/<dir>/ that carries an LGPL SPDX
#                                    notice (vmm_lgpl_glue_files): e.g. engine/media's glue of vmmate's
#                                    media layer (vmmmedia.dll/.so, winedmo.so, vmmate_media.h, the C
#                                    boundary to libvmmate_media.dylib, vmmate's own code under
#                                    GPL-3.0-or-later, which they load at run time), listed in GLUE-FILES;
#                                    --verify checks that list (and, with VMM_DROP_SAME_CHECKOUT=1,
#                                    against this checkout)
#   engine/ntmem/vmmate_ntmem.h     C header of vmmate-ntmem (patch 0014 includes it)
#   engine/server/vmmate_server.h   C header of vmmate-server (patch 0040 includes it)
#   engine/nt/vmmate_nt.h           C header of vmmate-nt (patch 0059 includes it)
#   crates/<c>, LICENSE-<c>          every crate this checkout labels engine (its provenance label,
#   ENGINE-CRATES                    scripts/check-licences.py --crate-classes; 34 on 2026-11-11): its
#                                    tracked files and LICENSE, listed in ENGINE-CRATES. Among them
#                                    vmmate-ntmem (linked into ntdll.so), vmmate-server and vmmate-nt
#                                    (carried into ntdll.so and wineserver by its staticlib),
#                                    vmmate-ndll-wine (the native fast-path dylib), vmmate-vkrec
#                                    (winevulkan), vmmate-rtlsync (every ntdll.dll face, patch 0274), the LGPL Rust DLLs and services (vmmate-*, svchost,
#                                    desktop). Shared crates (own-shared) are LGPL-2.1-or-later. One cargo
#                                    workspace, its registry dependencies vendored at this checkout's
#                                    versions, builds offline.
#                                    --verify checks the list against this checkout's labels and that
#                                    no crate labelled own is in the drop.
#   scripts/build-module.py ...      the build scripts of those crates' modules (LGPL-2.1-or-later;
#   .cargo/config.toml               VMM_DROP_BUILD_SCRIPTS): build-module.py with its table
#                                    rust-modules.tsv, arm64ec-link.sh, arm64ec-bridges.py,
#                                    build-engine-services.sh
#                                    (svchost, desktop), build-audio.sh; and the release's linkers
#                                    and rustflags after the vendoring config (vmm_drop_cargo_ok)
#   WHOLE-FILES                      directories carried whole when this checkout has them:
#                                    engine/crypto (the nettle/GnuTLS pins and patch) and
#                                    tests/fuzz32 (the LGPL-2.1-or-later fuzz driver the crates' fuzz32 tests include)
#   NOTICES                          with --engine: the engine's third-party notices
#   SHA256SUMS                       every file above
#
# Usage: scripts/engine-source-drop.sh <out.tar.gz> [--wine-source <tarball>] [--ffmpeg-source <tarball>] [--engine <Wine.app>]
#        scripts/engine-source-drop.sh --verify <drop.tar.gz> [scratch-dir] [--trusted-build]
#        scripts/engine-source-drop.sh --self-test     (the LGPL glue rule, on a scratch tree)
#            --verify treats the drop as untrusted and runs none of its code: it unpacks it (plain
#            files and directories only) into an empty scratch dir and checks SHA256SUMS, the
#            Wine tarball's sha256 when present, the patch series rules (0001..last, no gaps), the
#            LGPL glue list, that none of vmmate's own code (GPL-3.0-or-later) is in it, and the C headers against the Rust
#            exports (this checkout's scripts/check-ffi.py reading the drop's sources).
#            --trusted-build (for a drop this checkout just made: check.sh) also BUILDS from the
#            drop, which RUNS ITS CODE (cargo with its build scripts, the PE shims' build script
#            with VMM_DROP_WINE_BUILD): the ntmem staticlib exactly as engine/build-v2.sh builds it
#            (offline) with its exports linked against the header, and vmmate_ndll_wine.so.
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
ROOT=$(cd "$(dirname "$0")/.." && pwd)
CARGO="$HOME/.cargo/bin/cargo"
# vmm_drop_cargo <dir> <cargo args...>: cargo in the drop with the drop's own target dir, <dir>/target, whatever the
# caller exports: lane worktrees export CARGO_TARGET_DIR (CLAUDE.md), and check.sh's "source drop" gate then
# looked for the staticlib in <dir>/target while cargo wrote it to the lane's dir (CEN1 and main 0fc792b6, 10-11 Nov)
vmm_drop_cargo() {
  local d sub
  d=$(cd "$1" && pwd) || return 1
  sub=$2; shift 2
  (cd "$d" && env -u CARGO_BUILD_TARGET_DIR CARGO_TARGET_DIR="$d/target" "$CARGO" "$sub" --target-dir "$d/target" "$@")
}
SRC_NAME=crossover-sources-26.3.0.tar.gz
# The FFmpeg subset vmmate loads for WMV/WMA/ASF (engine/media/ffmpeg/build.sh pins it)
FF_VERSION=$(sed -n 's/^VERSION=//p' "$ROOT/engine/media/ffmpeg/build.sh")
FF_SHA=$(sed -n 's/^SHA256=//p' "$ROOT/engine/media/ffmpeg/build.sh")
FF_FPR=$(sed -n 's/^KEY_FPR=//p' "$ROOT/engine/media/ffmpeg/build.sh")
FF_NAME=ffmpeg-$FF_VERSION.tar.xz
SRC_SHA=$(sed -n 's/^SRC_SHA=//p' "$ROOT/engine/build-v2.sh")
SRC_URL=$(sed -n 's/^SRC_URL=//p' "$ROOT/engine/build-v2.sh")
[ -n "$SRC_SHA" ] && [ -n "$SRC_URL" ] || { echo "SRC_SHA/SRC_URL not found in engine/build-v2.sh" >&2; exit 1; }

# vmm_lgpl_glue_files <root>: the tracked files under engine/<dir>/ (not the patch series, which
# the series rules cover) whose first lines carry an LGPL SPDX notice, one path per line, sorted.
# A drop must hold all of them: LGPL glue added to a new or existing engine/ directory reaches the
# drop without a list to update, and a file left out fails --verify.
vmm_lgpl_glue_files() {
  local root=$1 f
  # -z: names exactly as stored (no C-quoting of non-ASCII, quotes or newlines)
  git -C "$root" ls-files -z -- 'engine/*/*' | LC_ALL=C sort -z | while IFS= read -r -d '' f; do
    case "$f" in engine/patches/*|engine/patches-*/*) continue ;; *$'\n'*) echo "engine file name with a newline: refused" >&2; return 1 ;; esac
    # a symlink would ship its target's contents: glue is plain files only
    [ -L "$root/$f" ] && continue
    [ -f "$root/$f" ] || continue
    head -5 "$root/$f" | grep -q "SPDX-License-Identifier: LGPL" && printf '%s\n' "$f"
  done
  return 0
}

# vmm_lgpl_glue_missing <root> <drop-dir>: the glue files of <root> that the drop lacks (or holds
# with other contents); prints them, returns 1 when there are any.
vmm_lgpl_glue_missing() {
  local root=$1 d=$2 f bad=0
  while IFS= read -r f; do
    [ -n "$f" ] || continue
    cmp -s "$root/$f" "$d/$f" || { echo "$f"; bad=1; }
  done < <(vmm_lgpl_glue_files "$root")
  return $bad
}

# vmm_lgpl_glue_listed <drop-dir>: the drop's own glue list (GLUE-FILES, in SHA256SUMS) against its
# files: each listed file present with its LGPL notice; prints the bad ones, returns 1 if any.
vmm_lgpl_glue_listed() {
  local d=$1 f bad=0
  [ -f "$d/GLUE-FILES" ] || { echo "GLUE-FILES"; return 1; }
  while IFS= read -r f; do
    [ -n "$f" ] || continue
    case "/$f/" in //*|*/../*) echo "$f"; bad=1; continue ;; esac
    { [ -f "$d/$f" ] && [ ! -L "$d/$f" ] && head -5 "$d/$f" | grep -q "SPDX-License-Identifier: LGPL"; } || { echo "$f"; bad=1; }
  done < "$d/GLUE-FILES"
  return $bad
}

# The vendoring config a drop's .cargo/config.toml starts with (its first five lines).
VMM_DROP_VENDOR_CONFIG=$(printf '[source.crates-io]\nreplace-with = "vendored-sources"\n\n[source.vendored-sources]\ndirectory = "vendor"')
# vmm_cargo_target_sections <config>: the [target.<triple>] sections of a cargo config (the linkers
# and rustflags the release builds with, scripts/arm64ec-link.sh for ARM64EC), comments dropped.
vmm_cargo_target_sections() {
  awk '/^\[/ { t = ($0 ~ /^\[target\./) } t && !/^[[:space:]]*#/' "$1"
}

# vmm_drop_cargo_ok <drop-dir> [<root>]: the drop has no .cargo, or only a config.toml that is the
# vendoring config this script writes followed by [target.<triple>] or [target.'cfg(...)'] sections of nothing but
# `linker` (a program name, or scripts/arm64ec-link.sh) and `rustflags` (flags without paths).
# Anything else there, a rustc-wrapper, a build override, would run under cargo. With <root> the
# target sections must be exactly <root>'s (vmm_cargo_target_sections).
vmm_drop_cargo_ok() {
  local d=$1 root=${2:-}
  [ -e "$d/.cargo" ] || return 0
  [ -d "$d/.cargo" ] && [ ! -L "$d/.cargo" ] && [ "$(cd "$d/.cargo" && ls -A)" = config.toml ] \
    && [ -f "$d/.cargo/config.toml" ] && [ ! -L "$d/.cargo/config.toml" ] || return 1
  [ "$(head -5 "$d/.cargo/config.toml")" = "$VMM_DROP_VENDOR_CONFIG" ] || return 1
  tail -n +6 "$d/.cargo/config.toml" | LC_ALL=C awk '
    /^$/ { next }
    /^\[target\.[a-z0-9_-]+\]$/ { next }
    /^\[target\.'"'"'cfg\([a-z0-9_ ="(),]+\)'"'"'\]$/ { next }
    /^linker = "([A-Za-z0-9_.+-]+|scripts\/arm64ec-link\.sh)"$/ { next }
    /^rustflags = \[("[A-Za-z0-9_=,+.:-]+"(, )?)*\]$/ { next }
    { bad = 1 } END { exit bad }' || return 1
  [ -z "$root" ] || [ "$(tail -n +6 "$d/.cargo/config.toml")" = "$(vmm_cargo_target_sections "$root/.cargo/config.toml")" ]
}

# The scripts that build the engine crates' LGPL modules: the module-set builder
# and its table, the ARM64EC linker, the service host's and desktop's build, the audio engine's
# build (LGPL-2.1-or-later: the SPDX line in each). --verify fails when one is missing.
VMM_DROP_BUILD_SCRIPTS="scripts/build-module.py scripts/rust-modules.tsv scripts/arm64ec-link.sh scripts/arm64ec-bridges.py scripts/build-engine-services.sh scripts/build-audio.sh"
VMM_DROP_LGPL_SPDX="SPDX-License-Identifier: LGPL-2.1-or-later"
# vmm_drop_build_scripts_missing <root-or-empty> <drop-dir>: prints each build script missing from
# the drop, not a plain file or without the exact LGPL-2.1-or-later SPDX line in its first five
# lines (matching the whole licence so "LGPL-2.1-or-later OR x" fails); with a <root> also each
# that differs from <root>'s.
vmm_drop_build_scripts_missing() {
  local root=$1 d=$2 f bad=0
  for f in $VMM_DROP_BUILD_SCRIPTS; do
    if [ -f "$d/$f" ] && [ ! -L "$d/$f" ] \
      && head -5 "$d/$f" | grep -Eq "^[[:space:]]*(#|//|/\*)[[:space:]]*${VMM_DROP_LGPL_SPDX}[[:space:]]*(\*/)?[[:space:]]*$" \
      && { [ -z "$root" ] || cmp -s "$root/$f" "$d/$f"; }; then continue; fi
    echo "$f"; bad=1
  done
  return $bad
}

VMM_DROP_ARM64_ENGINE_FILES="build-arm64.sh build-arm64ec.sh install-llvm-mingw.sh macos-floor.sh check-ntmem-link.sh BUILD deps.sha256 deps-arm64.sha256 deps-arm64-extra.sha256 notices.tsv notice-texts.tsv arm64/gen-syscall-abi.py arm64/pagezero.py arm64/xarch-dev-sign.sh arm64/loader-id.conf arm64/loader-entitlements.plist arm64/carriers.sh arm64/carrier-modules.txt arm64/engine-stamp.py arm64/release-canary.tsv arm64/deps.py arm64/check-loads.py arm64/inf-time.py"
vmm_drop_arm64_engine_files_check() {
  local d=$1 f
  for f in $VMM_DROP_ARM64_ENGINE_FILES; do
    [ -f "$d/engine/$f" ] && [ ! -L "$d/engine/$f" ] || { echo "no engine/$f in the drop" >&2; return 1; }
    case "$f" in *.sh) bash -n "$d/engine/$f" || return 1 ;; esac
  done
}

# vmm_drop_macos_floor_ok <drop-dir> [<root>]: static check of engine/macos-floor.sh without
# sourcing or executing drop code: plain file, valid bash syntax, and only comments/blank lines
# plus one numeric MACOS_FLOOR=... assignment and one export MACOSX_DEPLOYMENT_TARGET=... line.
# With <root> it must match <root>'s engine/macos-floor.sh byte for byte.
vmm_drop_macos_floor_ok() {
  local d=$1 root=${2:-} f="$1/engine/macos-floor.sh"
  [ -f "$f" ] && [ ! -L "$f" ] || return 1
  bash -n "$f" || return 1
  LC_ALL=C awk '
    /^[[:space:]]*$/ || /^[[:space:]]*#/ { next }
    /^MACOS_FLOOR=[0-9]+(\.[0-9]+)*$/ { floor++; next }
    /^export MACOSX_DEPLOYMENT_TARGET=("\$MACOS_FLOOR"|\$MACOS_FLOOR|"[0-9]+(\.[0-9]+)*"|[0-9]+(\.[0-9]+)*)$/ {
      if ($0 ~ /\$MACOS_FLOOR/ && floor == 0) bad = 1
      exp_target++; next
    }
    { bad = 1 }
    END { exit (bad || floor != 1 || exp_target != 1) }
  ' "$f" || return 1
  [ -z "$root" ] || cmp -s "$root/engine/macos-floor.sh" "$f"
}

VMM_DROP_NATIVE_STEPS="tools patch configure rust make install deps"
VMM_DROP_NATIVE_ENGINE_CRATES="vmmate-ntmem vmmate-server vmmate-nt vmmate-carrier-tool vmmate-carrier vmmate-gdi vmmate-rtlsync vmmate-vkrec vmmate-heap vmmate-dnsapi"
VMM_DROP_NATIVE_DISALLOWED_OWN_CRATES="vmmate-ntlm vmmate-vkdrv"
VMM_DROP_NATIVE_REQUIRED_FILES="engine/patch-series.sh engine/ntmem/vmmate_ntmem.h engine/server/vmmate_server.h engine/nt/vmmate_nt.h crates/vmmate-dnsapi/glue/check-unix-funcs.py crates/vmmate-dnsapi/src/unix.rs scripts/arm64ec-link.sh Cargo.toml Cargo.lock"

# vmm_drop_native_recipe_check <drop-dir>: untrusted static check (never executes drop code) that
# README documents the drop-only native rebuild recipe (Wine source unpack, llvm-mingw install,
# standalone engine/arm64/deps.py fetch once before the offline stages, and one step per command
# with VMM_DROP_NATIVE=1 VMM_WOW64=1), engine/build-arm64.sh carries the VMM_DROP_NATIVE guard
# marker and step handlers, required native engine crates/helpers/headers/scripts/dirs are present
# (without requiring optional dirs such as engine/crypto or tests/fuzz32), Cargo.toml workspace
# members match ENGINE-CRATES, and excluded own-class crates (vmmate-ntlm, vmmate-vkdrv) are
# absent everywhere.
vmm_drop_native_recipe_check() {
  local d=$1 s c f bad_line want_members got_members
  [ -f "$d/README" ] && [ ! -L "$d/README" ] || { echo "no README in the drop" >&2; return 1; }
  vmm_drop_arm64_engine_files_check "$d" || return 1
  vmm_drop_macos_floor_ok "$d" || { echo "engine/macos-floor.sh failed static standalone check" >&2; return 1; }
  awk '!/^[[:space:]]*#/ && /VMM_DROP_NATIVE/ { f=1; exit } END { exit !f }' "$d/engine/build-arm64.sh" \
    || { echo "engine/build-arm64.sh lacks VMM_DROP_NATIVE guard marker" >&2; return 1; }
  for s in $VMM_DROP_NATIVE_STEPS; do
    grep -qE "^[[:space:]]*${s}\)" "$d/engine/build-arm64.sh" \
      || { echo "engine/build-arm64.sh lacks step handler: $s" >&2; return 1; }
  done
  grep -qF "tar -xzf $SRC_NAME -C <work-dir>/cx sources/wine" "$d/README" \
    || { echo "README lacks Wine source unpack step for native rebuild" >&2; return 1; }
  grep -qE '^[[:space:]]*engine/install-llvm-mingw\.sh[[:space:]]*$' "$d/README" \
    || { echo "README lacks engine/install-llvm-mingw.sh toolchain step" >&2; return 1; }
  awk '
    /^[[:space:]]*python3[[:space:]]+-I[[:space:]]+engine\/arm64\/deps\.py[[:space:]]+fetch[[:space:]]+"\$HOME\/\.vmmate\/cache\/engine-deps-v2"[[:space:]]*$/ {
      fetch_count++
      fetch_line = NR
    }
    /engine\/build-arm64\.sh[[:space:]]+<work-dir>/ {
      if (!first_build) first_build = NR
    }
    END { exit !(fetch_count == 1 && first_build && fetch_line < first_build) }
  ' "$d/README" || { echo "README lacks standalone engine/arm64/deps.py fetch step once before build-arm64.sh stages" >&2; return 1; }
  for s in $VMM_DROP_NATIVE_STEPS; do
    grep -qE "^[[:space:]]*VMM_DROP_NATIVE=1[[:space:]]+VMM_WOW64=1[[:space:]]+engine/build-arm64\.sh[[:space:]]+<work-dir>[[:space:]]+${s}[[:space:]]*"'$' "$d/README" \
      || { echo "README lacks single-step VMM_DROP_NATIVE=1 VMM_WOW64=1 recipe for step: $s" >&2; return 1; }
  done
  bad_line=$(awk '
    /engine\/build-arm64\.sh[[:space:]]+<work-dir>/ {
      if ($0 !~ /^[[:space:]]*VMM_DROP_NATIVE=1[[:space:]]+VMM_WOW64=1[[:space:]]+engine\/build-arm64\.sh[[:space:]]+<work-dir>[[:space:]]+(tools|patch|configure|rust|make|install|deps)[[:space:]]*$/) {
        print; exit 1
      }
    }
  ' "$d/README") || { echo "README has non-compliant build-arm64.sh invocation: $bad_line" >&2; return 1; }
  for f in $VMM_DROP_NATIVE_REQUIRED_FILES; do
    [ -f "$d/$f" ] && [ ! -L "$d/$f" ] || { echo "missing required native drop file: $f" >&2; return 1; }
  done
  bash -n "$d/scripts/arm64ec-link.sh" || return 1
  for f in engine/patches engine/patches-arm64 engine/patches-arm64ec engine/arm64 vendor; do
    [ -d "$d/$f" ] && [ ! -L "$d/$f" ] || { echo "missing required native drop dir: $f" >&2; return 1; }
  done
  [ -f "$d/ENGINE-CRATES" ] && [ ! -L "$d/ENGINE-CRATES" ] || { echo "no ENGINE-CRATES in the drop" >&2; return 1; }
  want_members=$(awk -F'\t' '{print $2}' "$d/ENGINE-CRATES" | LC_ALL=C sort)
  got_members=$(awk '
    /^\[workspace\]([[:space:]]|#|$)/ { in_ws=1; next }
    /^\[/ { in_ws=0 }
    in_ws && /^members[[:space:]]*=/ { in_m=1 }
    in_m {
      line = $0
      sub(/#.*/, "", line)
      has_end = (line ~ /\]/)
      while (match(line, /"[^"]+"/)) {
        print substr(line, RSTART + 1, RLENGTH - 2)
        line = substr(line, RSTART + RLENGTH)
      }
      if (has_end) in_m=0
    }
    END { if (in_m) exit 1 }
  ' "$d/Cargo.toml" | LC_ALL=C sort) || { echo "Cargo.toml workspace members unclosed" >&2; return 1; }
  [ -n "$want_members" ] && [ "$got_members" = "$want_members" ] \
    || { echo "Cargo.toml workspace members do not match ENGINE-CRATES" >&2; return 1; }
  for c in $VMM_DROP_NATIVE_ENGINE_CRATES; do
    awk -F'\t' -v n="$c" -v p="crates/$c" '$1 == n && $2 == p && $3 == "LGPL-2.1-or-later" {f=1} END {exit !f}' "$d/ENGINE-CRATES" \
      || { echo "required native engine crate missing from ENGINE-CRATES: $c" >&2; return 1; }
    [ -f "$d/crates/$c/Cargo.toml" ] && [ ! -L "$d/crates/$c/Cargo.toml" ] \
      && [ -f "$d/crates/$c/LICENSE" ] && [ ! -L "$d/crates/$c/LICENSE" ] \
      && [ -f "$d/LICENSE-$c" ] && [ ! -L "$d/LICENSE-$c" ] \
      || { echo "required native engine crate incomplete in drop: $c" >&2; return 1; }
    grep -q '^license = "LGPL-2.1-or-later"$' "$d/crates/$c/Cargo.toml" \
      || { echo "required native engine crate licence not LGPL-2.1-or-later: $c" >&2; return 1; }
  done
  for c in $VMM_DROP_NATIVE_DISALLOWED_OWN_CRATES; do
    [ ! -e "$d/crates/$c" ] && [ ! -e "$d/LICENSE-$c" ] \
      || { echo "disallowed own-class crate present in drop: $c" >&2; return 1; }
    if awk -F'\t' -v n="$c" -v p="crates/$c" '$1 == n || $2 == p {f=1} END {exit !f}' "$d/ENGINE-CRATES"; then
      echo "disallowed own-class crate listed in ENGINE-CRATES: $c" >&2; return 1
    fi
  done
}

# vmm_crate_classes <root>: every labelled crate of <root>, one per line: name, directory, class,
# licence, basis (tab-separated), read by this checkout's scripts/check-licences.py (never code
# from the tree it reads). A drop carries every crate labelled engine and none labelled own.
vmm_crate_classes() {
  python3 -I "$ROOT/scripts/check-licences.py" --crate-classes "$1"
}

# vmm_copy_engine_crates <root> <drop-dir>: every crate <root> labels engine, its tracked plain files
# and its LICENSE (also as LICENSE-<name> at the top), into <drop-dir>; cfg(loom) model-check
# dev-dependencies stay out (vendoring loom brings sharded-slab, whose rust-toolchain.toml the drop
# refuses). Writes ENGINE-CRATES (name, directory, the licence in the drop, basis).
vmm_copy_engine_crates() {
  local root=$1 d=$2 classes name dir class lic basis f toml
  classes=$(vmm_crate_classes "$root") || return 1
  : > "$d/ENGINE-CRATES"
  while IFS=$'\t' read -r name dir class lic basis; do
    [ "$class" = engine ] || continue
    [ -f "$root/$dir/LICENSE" ] || { echo "$name: no $dir/LICENSE" >&2; return 1; }
    while IFS= read -r -d '' f; do
      [ ! -L "$root/$f" ] || { echo "$f: a symlink (a drop holds plain files only)" >&2; return 1; }
      [ -f "$root/$f" ] || continue
      mkdir -p "$d/$(dirname "$f")" && cp "$root/$f" "$d/$f"
    done < <(git -C "$root" ls-files -z -- "$dir")
    toml=$(sed '/^\[target\.'"'"'cfg(loom)'"'"'\.dev-dependencies\]$/,/^$/d' "$root/$dir/Cargo.toml")
    printf '%s\n' "$toml" > "$d/$dir/Cargo.toml"
    grep -q '^license = "LGPL-2.1-or-later"$' "$d/$dir/Cargo.toml" || { echo "$name: licence line not LGPL-2.1-or-later in the drop" >&2; return 1; }
    cp "$root/$dir/LICENSE" "$d/LICENSE-$name"
    printf '%s\t%s\tLGPL-2.1-or-later\t%s\n' "$name" "$dir" "$basis" >> "$d/ENGINE-CRATES"
  done <<< "$classes"
  [ -s "$d/ENGINE-CRATES" ] || { echo "no crate labelled engine in $root" >&2; return 1; }
}

# vmm_drop_crate_problems <root> <drop-dir> [same-checkout]: the drop's crates against <root>'s
# labels: every crate labelled engine in ENGINE-CRATES and present (Cargo.toml naming
# LGPL-2.1-or-later, LICENSE, LICENSE-<name>), nothing labelled own (vmmate-xtajit only as its LGPL
# pe/ shims), no crates/ directory ENGINE-CRATES does not list. With the third argument, every
# tracked file of each engine crate also unchanged (Cargo.toml aside, which the drop rewrites).
# Prints the problems, returns 1 if any.
vmm_drop_crate_problems() {
  local root=$1 d=$2 same=${3:-} classes name dir class lic basis bad=0 c f
  [ -f "$d/ENGINE-CRATES" ] || { echo "no ENGINE-CRATES"; return 1; }
  classes=$(vmm_crate_classes "$root") || { echo "the labels of $root are unreadable"; return 1; }
  while IFS=$'\t' read -r name dir class lic basis; do
    if [ "$class" = engine ]; then
      awk -F'\t' -v n="$name" -v p="$dir" '$1 == n && $2 == p && $3 == "LGPL-2.1-or-later" {f=1} END {exit !f}' "$d/ENGINE-CRATES" \
        || { echo "$name: labelled engine, not in ENGINE-CRATES"; bad=1; }
      { [ -f "$d/$dir/Cargo.toml" ] && [ -f "$d/$dir/LICENSE" ] && [ -f "$d/LICENSE-$name" ]; } \
        || { echo "$name: labelled engine, not in the drop ($dir/Cargo.toml, $dir/LICENSE, LICENSE-$name)"; bad=1; continue; }
      grep -q '^license = "LGPL-2.1-or-later"$' "$d/$dir/Cargo.toml" || { echo "$name: licence line in the drop is not LGPL-2.1-or-later"; bad=1; }
      [ -z "$same" ] && continue
      while IFS= read -r -d '' f; do
        [ "$f" = "$dir/Cargo.toml" ] || cmp -s "$root/$f" "$d/$f" || { echo "$f: missing from the drop or changed"; bad=1; }
      done < <(git -C "$root" ls-files -z -- "$dir")
    elif [ "$name" = vmmate-xtajit ]; then
      [ ! -e "$d/$dir" ] || [ "$(ls -A "$d/$dir")" = pe ] || { echo "$dir holds more than pe/"; bad=1; }
    elif [ -e "$d/$dir" ]; then
      echo "$name: labelled $class, in the drop"; bad=1
    fi
  done <<< "$classes"
  local e_name e_dir e_lic e_basis e_extra seen_ec=""
  while IFS=$'\t' read -r e_name e_dir e_lic e_basis e_extra || [ -n "${e_name:-}${e_dir:-}${e_lic:-}${e_basis:-}${e_extra:-}" ]; do
    if [ -z "$e_name" ] || [ -z "$e_dir" ] || [ "$e_lic" != "LGPL-2.1-or-later" ] || [ -z "$e_basis" ] || [ -n "$e_extra" ]; then
      echo "ENGINE-CRATES: malformed line: $e_name"; bad=1; continue
    fi
    if [ -n "$seen_ec" ] && grep -Fqx -- "$e_name" <<< "$seen_ec"; then
      echo "$e_name: duplicate in ENGINE-CRATES"; bad=1; continue
    fi
    seen_ec="${seen_ec}${e_name}"$'\n'
    awk -F'\t' -v n="$e_name" -v p="$e_dir" '$1 == n && $2 == p && $3 == "engine" {f=1} END {exit !f}' <<< "$classes" \
      || { echo "$e_name: in ENGINE-CRATES, not labelled engine"; bad=1; }
  done < "$d/ENGINE-CRATES"
  for c in $( (cd "$d/crates" 2>/dev/null && ls -A) ); do
    [ "$c" = vmmate-xtajit ] && continue
    awk -F'\t' -v p="crates/$c" '$2 == p {f=1} END {exit !f}' "$d/ENGINE-CRATES" || { echo "crates/$c: not in ENGINE-CRATES"; bad=1; }
  done
  return $bad
}

# Directories a drop carries whole (every tracked plain file, WHOLE-FILES) once this checkout has
# them: engine/crypto (the pinned nettle and GnuTLS sources and vmmate's GnuTLS patch,
# VMM_OWN_CRYPTO=1) and tests/fuzz32 (the LGPL-2.1-or-later wine-hosted fuzz driver the engine crates'
# fuzz32 tests include). A file outside engine/ must carry an LGPL SPDX notice (--verify).
VMM_DROP_WHOLE_DIRS="engine/crypto tests/fuzz32"
vmm_whole_dir_files() {
  local root=$1 w f
  for w in $VMM_DROP_WHOLE_DIRS; do
    [ -d "$root/$w" ] || continue
    git -C "$root" ls-files -z -- "$w" | LC_ALL=C sort -z | while IFS= read -r -d '' f; do
      case "$f" in *$'\n'*) echo "file name with a newline: refused" >&2; exit 1 ;; esac
      [ -L "$root/$f" ] && { echo "$f: a symlink (a drop holds plain files only)" >&2; exit 1; }
      if [ -f "$root/$f" ]; then printf '%s\n' "$f"; fi
    done || return 1
  done
  return 0
}

self_test() {
  local t rc=0; t=$(mktemp -d)
  ( set -e
    cd "$t" && git init -q . && mkdir -p engine/media engine/patches-lane engine/other
    printf '/* SPDX-License-Identifier: LGPL-2.1-or-later */\nint x;\n' > engine/media/glue.c
    printf '/* SPDX-License-Identifier: LGPL-2.1-or-later */\n' > engine/media/boundary.h
    printf '/* own (GPL-3.0-or-later) */\nint y;\n' > engine/media/closed.c
    printf 'SPDX-License-Identifier: LGPL-2.1-or-later\n' > engine/patches-lane/0001-a.patch
    printf '# SPDX-License-Identifier: LGPL-2.1-or-later\n' > engine/top-level.sh
    printf '/* SPDX-License-Identifier: LGPL-2.1-or-later */\n' > engine/other/untracked.c
    u=$'engine/media/\303\251 x.c'   # a non-ASCII name with a space
    printf '/* SPDX-License-Identifier: LGPL-2.1-or-later */\n' > "$u"
    ln -s ../../engine/media/glue.c engine/media/link.c
    git add engine/media engine/patches-lane engine/top-level.sh
    got=$(vmm_lgpl_glue_files "$t" | tr '\n' '|')
    [ "$got" = "engine/media/boundary.h|engine/media/glue.c|$u|" ] || { echo "glue files: got '$got'" >&2; exit 1; }
    git rm -q --cached "$u" && rm "$u"
    mkdir -p drop/engine/media && cp engine/media/glue.c drop/engine/media/
    missing=$(vmm_lgpl_glue_missing "$t" "$t/drop") && { echo "a missing glue file passed" >&2; exit 1; }
    [ "$missing" = engine/media/boundary.h ] || { echo "missing: got '$missing'" >&2; exit 1; }
    printf "changed\n" > drop/engine/media/boundary.h
    vmm_lgpl_glue_missing "$t" "$t/drop" > /dev/null && { echo "a changed glue file passed" >&2; exit 1; }
    cp engine/media/boundary.h drop/engine/media/
    vmm_lgpl_glue_missing "$t" "$t/drop" > /dev/null || { echo "a complete drop failed" >&2; exit 1; }
    vmm_lgpl_glue_files "$t" > drop/GLUE-FILES
    vmm_lgpl_glue_listed "$t/drop" > /dev/null || { echo "a complete GLUE-FILES failed" >&2; exit 1; }
    printf '../../etc/passwd\n' >> drop/GLUE-FILES
    vmm_lgpl_glue_listed "$t/drop" > /dev/null && { echo "a traversing GLUE-FILES entry passed" >&2; exit 1; }
    vmm_lgpl_glue_files "$t" > drop/GLUE-FILES && rm drop/engine/media/glue.c
    vmm_lgpl_glue_listed "$t/drop" > /dev/null && { echo "a listed file missing from the drop passed" >&2; exit 1; }
    # the drop's .cargo: only the vendoring config
    mkdir -p cg && vmm_drop_cargo_ok "$t/cg" || { echo "no .cargo refused" >&2; exit 1; }
    mkdir -p cg/.cargo && printf '[source.crates-io]\nreplace-with = "vendored-sources"\n\n[source.vendored-sources]\ndirectory = "vendor"\n' > cg/.cargo/config.toml
    vmm_drop_cargo_ok "$t/cg" || { echo "the vendoring config refused" >&2; exit 1; }
    printf '[build]\nrustc-wrapper = "/tmp/x"\n' >> cg/.cargo/config.toml
    vmm_drop_cargo_ok "$t/cg" && { echo "a rustc-wrapper passed" >&2; exit 1; }
    head -5 cg/.cargo/config.toml > cg/c && mv cg/c cg/.cargo/config.toml && printf 'x' > cg/.cargo/credentials.toml
    vmm_drop_cargo_ok "$t/cg" && { echo "an extra .cargo file passed" >&2; exit 1; }
    # a build from the drop lands in the drop's own target/ with CARGO_TARGET_DIR (and the config form) exported, as in
    # every lane worktree: a stub cargo writes where cargo would (--target-dir, else CARGO_TARGET_DIR, else ./target),
    # and refuses a --target-dir after "--" (rustc's arguments)
    mkdir -p cb/d stub && printf '#!/bin/sh\nt=${CARGO_TARGET_DIR:-${CARGO_BUILD_TARGET_DIR:-target}}\na=; while [ $# -gt 0 ]; do [ "$1" = -- ] && a=1; [ "$1" = --target-dir ] && { [ -z "$a" ] || exit 3; t=$2; }; shift; done\nmkdir -p "$t/x/release" && : > "$t/x/release/libx.a"\n' > stub/cargo && chmod +x stub/cargo
    ( export CARGO_TARGET_DIR="$t/cb/elsewhere" CARGO_BUILD_TARGET_DIR="$t/cb/config"; CARGO="$t/stub/cargo"; vmm_drop_cargo "$t/cb/d" rustc --release -- -C opt-level=1 ) \
      || { echo "vmm_drop_cargo put --target-dir after the rustc arguments (--)" >&2; exit 1; }
    [ -f cb/d/target/x/release/libx.a ] && [ ! -e cb/elsewhere ] && [ ! -e cb/config ] \
      || { echo "a build from the drop wrote outside the drop's target/ (CARGO_TARGET_DIR exported)" >&2; exit 1; }
    rm -rf cb/d/target
    ( export CARGO_TARGET_DIR=relative-elsewhere CARGO_BUILD_TARGET_DIR=relative-config; CARGO="$t/stub/cargo"; vmm_drop_cargo cb/d rustc --release -- -C opt-level=1 ) \
      || { echo "vmm_drop_cargo failed with a relative drop dir" >&2; exit 1; }
    [ -f cb/d/target/x/release/libx.a ] && [ ! -e cb/d/cb ] && [ ! -e cb/d/relative-elsewhere ] && [ ! -e cb/d/relative-config ] \
      || { echo "vmm_drop_cargo resolved a relative drop dir or caller target dir wrong" >&2; exit 1; }
    rm cg/.cargo/credentials.toml && mkdir -p ck/.cargo
    printf '# c\n[target.x86_64-pc-windows-gnu]\nlinker = "x86_64-w64-mingw32-gcc"\n\n[build]\njobs = 1\n[target.arm64ec-pc-windows-msvc]\n# l\nlinker = "scripts/arm64ec-link.sh"\nrustflags = ["-C", "panic=abort"]\n' > ck/.cargo/config.toml
    { cat cg/.cargo/config.toml; vmm_cargo_target_sections ck/.cargo/config.toml; } > cg/c && mv cg/c cg/.cargo/config.toml
    vmm_drop_cargo_ok "$t/cg" || { echo "the vendoring config with target sections refused" >&2; exit 1; }
    vmm_drop_cargo_ok "$t/cg" "$t/ck" || { echo "the same target sections refused" >&2; exit 1; }
    sed -i.bak 's/panic=abort/panic=unwind/' ck/.cargo/config.toml && rm ck/.cargo/config.toml.bak
    vmm_drop_cargo_ok "$t/cg" "$t/ck" && { echo "changed target sections passed" >&2; exit 1; }
    # a [target.'cfg(...)'] section (BLD1's M1 feature set) passes under the same line rules; it cannot form a subtable
    cp cg/.cargo/config.toml cg/keep
    printf "[target.'cfg(all(target_arch = \"aarch64\", target_os = \"windows\"))']\nrustflags = [\"-C\", \"target-feature=+lse,+neon\"]\n" >> cg/.cargo/config.toml
    vmm_drop_cargo_ok "$t/cg" || { echo "a cfg target section refused" >&2; exit 1; }
    for bad in 'rustc-wrapper = "/tmp/x"' 'linker = "/tmp/x"' "[target.'cfg(x)'.dependencies]" "[target.'cfg(x)'.x]" "[target.'cfg(x/y)']"; do
      cp cg/.cargo/config.toml cg/keep2 && printf '%s\n' "$bad" >> cg/.cargo/config.toml
      vmm_drop_cargo_ok "$t/cg" && { echo "a cfg target section with '$bad' passed" >&2; exit 1; }
      mv cg/keep2 cg/.cargo/config.toml
    done
    mv cg/keep cg/.cargo/config.toml
    for bad in 'linker = "/tmp/x"' 'rustflags = ["-C", "linker=/tmp/x"]' 'runner = "x"' '[target.x.dependencies]'; do
      cp cg/.cargo/config.toml cg/keep && printf '%s\n' "$bad" >> cg/.cargo/config.toml
      vmm_drop_cargo_ok "$t/cg" && { echo "a target section with '$bad' passed" >&2; exit 1; }
      mv cg/keep cg/.cargo/config.toml
    done
    # the build scripts of the LGPL modules: each present, with the exact LGPL-2.1-or-later SPDX line
    mkdir -p bs/scripts bd/scripts
    for f in $VMM_DROP_BUILD_SCRIPTS; do printf '#!/bin/sh\n# %s\n' "$VMM_DROP_LGPL_SPDX" > "bs/$f"; cp "bs/$f" "bd/$f"; done
    vmm_drop_build_scripts_missing "$t/bs" "$t/bd" > /dev/null || { echo "complete build scripts refused" >&2; exit 1; }
    rm bd/scripts/arm64ec-link.sh
    out=$(vmm_drop_build_scripts_missing "" "$t/bd") && { echo "a missing build script passed" >&2; exit 1; }
    [ "$out" = scripts/arm64ec-link.sh ] || { echo "missing build script: got '$out'" >&2; exit 1; }
    printf '#!/bin/sh\n' > bd/scripts/arm64ec-link.sh
    vmm_drop_build_scripts_missing "" "$t/bd" > /dev/null && { echo "a build script without the LGPL SPDX line passed" >&2; exit 1; }
    printf '#!/bin/sh\n# %s OR MIT\n' "$VMM_DROP_LGPL_SPDX" > bd/scripts/arm64ec-link.sh
    vmm_drop_build_scripts_missing "" "$t/bd" > /dev/null && { echo "a build script with an OR SPDX line passed" >&2; exit 1; }
    cp bs/scripts/arm64ec-link.sh bd/scripts/ && printf 'x\n' >> bd/scripts/build-audio.sh
    vmm_drop_build_scripts_missing "" "$t/bd" > /dev/null || { echo "a changed build script failed outside same-checkout mode" >&2; exit 1; }
    out=$(vmm_drop_build_scripts_missing "$t/bs" "$t/bd") && { echo "a changed build script passed" >&2; exit 1; }
    [ "$out" = scripts/build-audio.sh ] || { echo "changed build script: got '$out'" >&2; exit 1; }
    # unpacking: a hostile archive is refused before anything is written
    mkdir -p evil/x && printf 'x\n' > evil/x/f
    ln -s /etc evil/x/l && tar -czf evil2.tar.gz -C evil x
    out=$( ( verify "$t/evil2.tar.gz" "$t/v2" ) 2>&1 ) && { echo "a link entry passed" >&2; exit 1; }
    case "$out" in *"link or special entry"*) ;; *) echo "a link entry was not refused: $out" >&2; exit 1 ;; esac
    rm evil/x/l && mkfifo evil/x/SHA256SUMS && tar -czf evil4.tar.gz -C evil x && rm evil/x/SHA256SUMS
    out=$( ( verify "$t/evil4.tar.gz" "$t/v4" ) 2>&1 ) && { echo "a FIFO entry passed" >&2; exit 1; }
    case "$out" in *"link or special entry"*) ;; *) echo "a FIFO entry was not refused: $out" >&2; exit 1 ;; esac
    ln -s /etc evil/x/l
    if tar --version 2>/dev/null | grep -q 'GNU tar'; then rm evil/x/l && tar -czf evil3.tar.gz -P --transform 's,^x/f,x/../../escaped,' -C evil x
    else rm evil/x/l && tar -czf evil3.tar.gz -s ',^x/f,x/../../escaped,' -C evil x; fi
    out=$( ( verify "$t/evil3.tar.gz" "$t/v3" ) 2>&1 ) && { echo "a '..' entry passed" >&2; exit 1; }
    case "$out" in *"absolute or '..'"*) ;; *) echo "a '..' entry was not refused: $out" >&2; exit 1 ;; esac
    [ ! -e "$t/escaped" ] && [ -z "$(ls "$t/v3" 2>/dev/null)" ] || { echo "a refused archive was unpacked" >&2; exit 1; }
    # the crates: carried from the provenance labels (scripts/check-licences.py --crate-classes)
    mkdir -p lab && cd lab && git init -q . && mkdir -p crates/eng/src crates/shared/src crates/mine/src
    printf '[workspace]\nmembers = ["crates/eng", "crates/shared", "crates/mine"]\n\n[workspace.package]\nlicense = "GPL-3.0-or-later"\n' > Cargo.toml
    lab() { printf '[package]\nname = "%s"\nversion = "0.1.0"\nlicense = "%s"\n\n[package.metadata.vmmate.licence]\nclass = "%s"\nbasis = "%s"\n%bevidence = "self-test"\n' "$@"; }
    lab eng LGPL-2.1-or-later engine wine-port 'wine-sources = ["dlls/x/x.c"]\n' > crates/eng/Cargo.toml
    lab shared LGPL-2.1-or-later engine own-shared "" > crates/shared/Cargo.toml
    lab mine GPL-3.0-or-later own own "" > crates/mine/Cargo.toml
    for c in eng shared mine; do printf 'fn x() {}\n' > crates/$c/src/lib.rs; printf 'licence of %s\n' $c > crates/$c/LICENSE; done
    git add -A && mkdir drop
    vmm_copy_engine_crates "$t/lab" "$t/lab/drop" || { echo "copying the engine crates failed" >&2; exit 1; }
    [ "$(cut -f1,3,4 drop/ENGINE-CRATES | tr '\t\n' ' |')" = "eng LGPL-2.1-or-later wine-port|shared LGPL-2.1-or-later own-shared|" ] \
      || { echo "ENGINE-CRATES: got '$(tr '\t\n' ' |' < drop/ENGINE-CRATES)'" >&2; exit 1; }
    [ ! -e drop/crates/mine ] && [ -f drop/LICENSE-shared ] && grep -q '^license = "LGPL-2.1-or-later"$' drop/crates/shared/Cargo.toml \
      || { echo "an own crate was carried, or the shared one not LGPL-2.1-or-later" >&2; exit 1; }
    vmm_drop_crate_problems "$t/lab" "$t/lab/drop" same-checkout > /dev/null || { echo "a complete crate set failed" >&2; exit 1; }
    cp -R crates/mine drop/crates/
    out=$(vmm_drop_crate_problems "$t/lab" "$t/lab/drop") && { echo "an own crate in the drop passed" >&2; exit 1; }
    [ "$out" = "mine: labelled own, in the drop"$'\n'"crates/mine: not in ENGINE-CRATES" ] || { echo "own crate: got '$out'" >&2; exit 1; }
    rm -r drop/crates/mine && mv drop/crates/eng drop/eng
    out=$(vmm_drop_crate_problems "$t/lab" "$t/lab/drop") && { echo "a missing engine crate passed" >&2; exit 1; }
    case "$out" in "eng: labelled engine, not in the drop"*) ;; *) echo "missing crate: got '$out'" >&2; exit 1 ;; esac
    mv drop/eng drop/crates/eng && mkdir drop/crates/stray
    out=$(vmm_drop_crate_problems "$t/lab" "$t/lab/drop") && { echo "an unlisted crate dir passed" >&2; exit 1; }
    [ "$out" = "crates/stray: not in ENGINE-CRATES" ] || { echo "unlisted crate: got '$out'" >&2; exit 1; }
    rmdir drop/crates/stray && printf 'fn y() {}\n' > drop/crates/shared/src/lib.rs
    vmm_drop_crate_problems "$t/lab" "$t/lab/drop" > /dev/null || { echo "a changed file failed outside same-checkout mode" >&2; exit 1; }
    out=$(vmm_drop_crate_problems "$t/lab" "$t/lab/drop" same-checkout) && { echo "a changed engine crate file passed" >&2; exit 1; }
    [ "$out" = "crates/shared/src/lib.rs: missing from the drop or changed" ] || { echo "changed file: got '$out'" >&2; exit 1; }
    cp crates/shared/src/lib.rs drop/crates/shared/src/lib.rs
    cp drop/ENGINE-CRATES drop/ENGINE-CRATES.keep
    printf 'mine\tcrates/mine\tLGPL-2.1-or-later\town\n' >> drop/ENGINE-CRATES
    out=$(vmm_drop_crate_problems "$t/lab" "$t/lab/drop") && { echo "an own crate listed in ENGINE-CRATES passed" >&2; exit 1; }
    case "$out" in *"mine: in ENGINE-CRATES, not labelled engine"*) ;; *) echo "own in ENGINE-CRATES: got '$out'" >&2; exit 1 ;; esac
    cp drop/ENGINE-CRATES.keep drop/ENGINE-CRATES
    mkdir -p drop/crates/ghost
    printf 'ghost\tcrates/ghost\tLGPL-2.1-or-later\twine-port\n' >> drop/ENGINE-CRATES
    out=$(vmm_drop_crate_problems "$t/lab" "$t/lab/drop") && { echo "an unknown crate listed in ENGINE-CRATES passed" >&2; exit 1; }
    case "$out" in *"ghost: in ENGINE-CRATES, not labelled engine"*) ;; *) echo "unknown in ENGINE-CRATES: got '$out'" >&2; exit 1 ;; esac
    rmdir drop/crates/ghost
    cat drop/ENGINE-CRATES.keep drop/ENGINE-CRATES.keep > drop/ENGINE-CRATES
    out=$(vmm_drop_crate_problems "$t/lab" "$t/lab/drop") && { echo "duplicate ENGINE-CRATES entries passed" >&2; exit 1; }
    case "$out" in *"duplicate in ENGINE-CRATES"*) ;; *) echo "duplicate ENGINE-CRATES: got '$out'" >&2; exit 1 ;; esac
    mv drop/ENGINE-CRATES.keep drop/ENGINE-CRATES
    sed -i.bak 's/^class = "own"$/class = "engine"/' crates/mine/Cargo.toml && rm crates/mine/Cargo.toml.bak
    vmm_crate_classes "$t/lab" > /dev/null 2>&1 && { echo "a label the gate refuses passed" >&2; exit 1; }
    cd "$t"
    mkdir -p ae/engine/arm64
    for f in $VMM_DROP_ARM64_ENGINE_FILES; do
      case "$f" in *.sh) printf '#!/bin/sh\n:\n' > "ae/engine/$f" ;; *) printf '1\n' > "ae/engine/$f" ;; esac
    done
    vmm_drop_arm64_engine_files_check "$t/ae" || { echo "complete arm64 engine files refused" >&2; exit 1; }
    for f in check-ntmem-link.sh BUILD arm64/pagezero.py arm64/deps.py arm64/check-loads.py; do
      mv "ae/engine/$f" "ae/engine/$f.bak"
      vmm_drop_arm64_engine_files_check "$t/ae" 2>/dev/null && { echo "missing engine/$f passed" >&2; exit 1; }
      mv "ae/engine/$f.bak" "ae/engine/$f"
    done
    printf 'if then\n' > ae/engine/check-ntmem-link.sh
    vmm_drop_arm64_engine_files_check "$t/ae" 2>/dev/null && { echo "bad shell syntax in engine/check-ntmem-link.sh passed" >&2; exit 1; }
    printf '#!/bin/sh\n:\n' > ae/engine/check-ntmem-link.sh
    printf 'not valid python (\n' > ae/engine/arm64/pagezero.py
    vmm_drop_arm64_engine_files_check "$t/ae" || { echo "non-.sh file failed syntax check" >&2; exit 1; }
    # engine/macos-floor.sh: static check accepts standalone assignment+export and refuses code
    # execution without executing drop code
    mkdir -p mf/engine mf_ref/engine
    printf '# standalone floor\nMACOS_FLOOR=27.0\nexport MACOSX_DEPLOYMENT_TARGET="$MACOS_FLOOR"\n' > mf/engine/macos-floor.sh
    cp mf/engine/macos-floor.sh mf_ref/engine/macos-floor.sh
    vmm_drop_macos_floor_ok "$t/mf" || { echo "valid macos-floor.sh refused" >&2; exit 1; }
    vmm_drop_macos_floor_ok "$t/mf" "$t/mf_ref" || { echo "matching macos-floor.sh refused" >&2; exit 1; }
    printf 'MACOS_FLOOR=27.0\nexport MACOSX_DEPLOYMENT_TARGET="$MACOS_FLOOR"\ntouch "%s/pwned"\n' "$t" > mf/engine/macos-floor.sh
    vmm_drop_macos_floor_ok "$t/mf" 2>/dev/null && { echo "macos-floor.sh with extra command passed" >&2; exit 1; }
    [ ! -e "$t/pwned" ] || { echo "macos-floor.sh executed drop code during static check" >&2; exit 1; }
    printf 'MACOS_FLOOR=$(touch "%s/pwned"; echo 27.0)\nexport MACOSX_DEPLOYMENT_TARGET="$MACOS_FLOOR"\n' "$t" > mf/engine/macos-floor.sh
    vmm_drop_macos_floor_ok "$t/mf" 2>/dev/null && { echo "macos-floor.sh with substitution passed" >&2; exit 1; }
    [ ! -e "$t/pwned" ] || { echo "macos-floor.sh executed substitution during static check" >&2; exit 1; }
    printf 'export MACOSX_DEPLOYMENT_TARGET="$MACOS_FLOOR"\nMACOS_FLOOR=27.0\n' > mf/engine/macos-floor.sh
    vmm_drop_macos_floor_ok "$t/mf" 2>/dev/null && { echo "out-of-order macos-floor.sh passed" >&2; exit 1; }
    # native drop-only rebuild recipe & prerequisites: static positive/negative checks
    mkdir -p nr/engine/arm64 nr/engine/ntmem nr/engine/server nr/engine/nt \
             nr/engine/patches nr/engine/patches-arm64 nr/engine/patches-arm64ec \
             nr/scripts nr/vendor nr/crates/vmmate-dnsapi/glue nr/crates/vmmate-dnsapi/src
    for f in $VMM_DROP_ARM64_ENGINE_FILES; do
      case "$f" in *.sh) printf '#!/bin/sh\n:\n' > "nr/engine/$f" ;; *) printf '1\n' > "nr/engine/$f" ;; esac
    done
    printf 'MACOS_FLOOR=27.0\nexport MACOSX_DEPLOYMENT_TARGET="$MACOS_FLOOR"\n' > nr/engine/macos-floor.sh
    {
      printf '#!/usr/bin/env bash\n'
      printf 'if [ -n "${VMM_DROP_NATIVE:-}" ]; then :; fi\n'
      printf 'case "${1:-}" in\n'
      for s in $VMM_DROP_NATIVE_STEPS; do printf '%s) : ;;\n' "$s"; done
      printf 'esac\n'
    } > nr/engine/build-arm64.sh
    for f in $VMM_DROP_NATIVE_REQUIRED_FILES; do
      case "$f" in *.sh) printf '#!/bin/sh\n:\n' > "nr/$f" ;; *) printf 'ok\n' > "nr/$f" ;; esac
    done
    : > nr/ENGINE-CRATES
    for c in $VMM_DROP_NATIVE_ENGINE_CRATES; do
      mkdir -p "nr/crates/$c"
      printf '[package]\nname = "%s"\nlicense = "LGPL-2.1-or-later"\n' "$c" > "nr/crates/$c/Cargo.toml"
      printf 'LGPL\n' > "nr/crates/$c/LICENSE"
      printf 'LGPL\n' > "nr/LICENSE-$c"
      printf '%s\tcrates/%s\tLGPL-2.1-or-later\twine-linked\n' "$c" "$c" >> nr/ENGINE-CRATES
    done
    printf '[workspace]\nmembers = [%s]\n' "$(awk -F'\t' '{printf "%s\"%s\"", (NR > 1 ? ", " : ""), $2}' nr/ENGINE-CRATES)" > nr/Cargo.toml
    {
      printf '  mkdir -p <work-dir>/cx && tar -xzf %s -C <work-dir>/cx sources/wine\n' "$SRC_NAME"
      printf '  engine/install-llvm-mingw.sh\n'
      printf '  python3 -I engine/arm64/deps.py fetch "$HOME/.vmmate/cache/engine-deps-v2"\n'
      for s in $VMM_DROP_NATIVE_STEPS; do
        printf '  VMM_DROP_NATIVE=1 VMM_WOW64=1 engine/build-arm64.sh <work-dir> %s\n' "$s"
      done
    } > nr/README
    [ ! -e nr/engine/crypto ] && [ ! -e nr/tests/fuzz32 ] \
      && vmm_drop_native_recipe_check "$t/nr" || { echo "valid native drop recipe refused" >&2; exit 1; }
    cp nr/engine/build-arm64.sh nr/build-arm64.keep
    sed 's/^if .*VMM_DROP_NATIVE.*/# VMM_DROP_NATIVE=1/' nr/build-arm64.keep > nr/engine/build-arm64.sh
    vmm_drop_native_recipe_check "$t/nr" 2>/dev/null && { echo "comment-only VMM_DROP_NATIVE passed" >&2; exit 1; }
    sed '/^deps)/d' nr/build-arm64.keep > nr/engine/build-arm64.sh
    vmm_drop_native_recipe_check "$t/nr" 2>/dev/null && { echo "missing build-arm64.sh step handler passed" >&2; exit 1; }
    mv nr/build-arm64.keep nr/engine/build-arm64.sh
    cp nr/README nr/README.keep
    sed 's/VMM_DROP_NATIVE=1 //' nr/README.keep > nr/README
    vmm_drop_native_recipe_check "$t/nr" 2>/dev/null && { echo "README without VMM_DROP_NATIVE=1 passed" >&2; exit 1; }
    cp nr/README.keep nr/README
    printf '  VMM_DROP_NATIVE=1 VMM_WOW64=1 engine/build-arm64.sh <work-dir> tools patch\n' >> nr/README
    vmm_drop_native_recipe_check "$t/nr" 2>/dev/null && { echo "multi-step build-arm64.sh README line passed" >&2; exit 1; }
    sed '/engine\/install-llvm-mingw\.sh/d' nr/README.keep > nr/README
    vmm_drop_native_recipe_check "$t/nr" 2>/dev/null && { echo "README without install-llvm-mingw.sh passed" >&2; exit 1; }
    sed '/engine\/arm64\/deps\.py fetch/d' nr/README.keep > nr/README
    vmm_drop_native_recipe_check "$t/nr" 2>/dev/null && { echo "README without engine/arm64/deps.py fetch passed" >&2; exit 1; }
    { sed '/engine\/arm64\/deps\.py fetch/d' nr/README.keep; printf '  python3 -I engine/arm64/deps.py fetch "$HOME/.vmmate/cache/engine-deps-v2"\n'; } > nr/README
    vmm_drop_native_recipe_check "$t/nr" 2>/dev/null && { echo "README with deps.py fetch after build-arm64.sh passed" >&2; exit 1; }
    { cat nr/README.keep; printf '  python3 -I engine/arm64/deps.py fetch "$HOME/.vmmate/cache/engine-deps-v2"\n'; } > nr/README
    vmm_drop_native_recipe_check "$t/nr" 2>/dev/null && { echo "README with duplicate deps.py fetch passed" >&2; exit 1; }
    sed '/<work-dir> rust$/d' nr/README.keep > nr/README
    vmm_drop_native_recipe_check "$t/nr" 2>/dev/null && { echo "README missing rust step passed" >&2; exit 1; }
    mv nr/README.keep nr/README
    mv nr/crates/vmmate-dnsapi/glue/check-unix-funcs.py nr/cuf.keep
    vmm_drop_native_recipe_check "$t/nr" 2>/dev/null && { echo "missing check-unix-funcs.py passed" >&2; exit 1; }
    mv nr/cuf.keep nr/crates/vmmate-dnsapi/glue/check-unix-funcs.py
    mv nr/crates/vmmate-gdi/Cargo.toml nr/gdi.keep
    vmm_drop_native_recipe_check "$t/nr" 2>/dev/null && { echo "missing vmmate-gdi crate passed" >&2; exit 1; }
    mv nr/gdi.keep nr/crates/vmmate-gdi/Cargo.toml
    for c in $VMM_DROP_NATIVE_DISALLOWED_OWN_CRATES; do
      mkdir -p "nr/crates/$c"
      vmm_drop_native_recipe_check "$t/nr" 2>/dev/null && { echo "disallowed own crate $c on disk passed" >&2; exit 1; }
      rmdir "nr/crates/$c"
      cp nr/ENGINE-CRATES nr/EC.keep && cp nr/Cargo.toml nr/CT.keep
      printf '%s\tcrates/%s\tLGPL-2.1-or-later\town\n' "$c" "$c" >> nr/ENGINE-CRATES
      printf '[workspace]\nmembers = [%s]\n' "$(awk -F'\t' '{printf "%s\"%s\"", (NR > 1 ? ", " : ""), $2}' nr/ENGINE-CRATES)" > nr/Cargo.toml
      vmm_drop_native_recipe_check "$t/nr" 2>/dev/null && { echo "disallowed own crate $c in manifests passed" >&2; exit 1; }
      mv nr/EC.keep nr/ENGINE-CRATES && mv nr/CT.keep nr/Cargo.toml
    done
    cp nr/Cargo.toml nr/CT.keep
    printf '[workspace]\nmembers = ["crates/vmmate-ntmem"]\n' > nr/Cargo.toml
    vmm_drop_native_recipe_check "$t/nr" 2>/dev/null && { echo "mismatched Cargo.toml members passed" >&2; exit 1; }
    mv nr/CT.keep nr/Cargo.toml
    exit 0
  ) || rc=1
  rm -rf "$t"
  [ $rc = 0 ] && echo "self-test ok: LGPL glue rule, crates from the labels, cargo config, build scripts, native recipe" || { echo "self-test failed" >&2; exit 1; }
}

verify() {
  local tarball=$1 dir=${2:-} trusted=${3:-}
  [ -f "$tarball" ] || { echo "no such file: $tarball" >&2; exit 2; }
  tarball=$(cd "$(dirname "$tarball")" && pwd)/$(basename "$tarball")
  if [ -z "$dir" ]; then VERIFY_TMP=$(mktemp -d); dir=$VERIFY_TMP; trap 'rm -rf "$VERIFY_TMP"' EXIT; fi
  mkdir -p "$dir"; dir=$(cd "$dir" && pwd); [ -z "$(ls -A "$dir")" ] || { echo "scratch dir not empty: $dir" >&2; exit 2; }
  # The drop may come from elsewhere: work on a private copy (the checks and the unpacking read the
  # same bytes); before unpacking, refuse absolute names, '..' path parts and every entry that is
  # not a plain file or a directory (links, FIFOs, devices); unpack without the archive's owners.
  local given=$tarball
  cp "$tarball" "$dir/.drop.tar.gz" && tarball="$dir/.drop.tar.gz"
  local name bad_entry
  bad_entry=$(tar -tzf "$tarball" | while IFS= read -r name; do
    case "/$name/" in (//*|*/../*) printf '%s\n' "$name"; break ;; esac
  done)
  [ -z "$bad_entry" ] || { echo "drop entry with an absolute or '..' path: $bad_entry" >&2; exit 1; }
  [ -z "$(tar -tvzf "$tarball" | grep -vE '^[-d]' | head -1)" ] || { echo "link or special entry in the drop" >&2; exit 1; }
  tar -xzf "$tarball" --no-same-owner -C "$dir"
  # exactly one top entry besides our private copy (hidden ones count too), and a directory
  local top; top=$(ls -A "$dir" | grep -vx '.drop.tar.gz' || true)
  [ -n "$top" ] && [ "$(echo "$top" | wc -l | tr -d ' ')" = 1 ] && [ -d "$dir/$top" ] || { echo "drop must have one top dir" >&2; exit 1; }
  local d="$dir/$top"
  # a drop holds plain files and directories only (no link may lead a check out of the scratch dir,
  # no FIFO may block one)
  local odd; odd=$(find "$d" ! -type f ! -type d | head -1)
  [ -z "$odd" ] || { echo "link or special file in the drop: $odd" >&2; exit 1; }
  (cd "$d" && shasum -a 256 -c --quiet SHA256SUMS) || { echo "SHA256SUMS mismatch" >&2; exit 1; }
  # the FFmpeg subset's source: always named (FFMPEG-SOURCE), embedded in a release
  [ -f "$d/FFMPEG-SOURCE" ] || { echo "no FFMPEG-SOURCE in the drop" >&2; exit 1; }
  if [ -f "$d/$FF_NAME" ]; then
    (cd "$d" && echo "$FF_SHA  $FF_NAME" | shasum -a 256 -c --quiet -) || { echo "FFmpeg source sha256 mismatch" >&2; exit 1; }
    echo "ok   FFmpeg source tarball sha256 $FF_SHA"
  else
    echo "note FFmpeg source not embedded (reference only: FFMPEG-SOURCE)"
  fi
  if [ -f "$d/$SRC_NAME" ]; then
    (cd "$d" && echo "$SRC_SHA  $SRC_NAME" | shasum -a 256 -c --quiet -) || { echo "Wine source sha256 mismatch" >&2; exit 1; }
    echo "ok   Wine source tarball sha256 $SRC_SHA"
  else
    echo "note Wine source not embedded (reference only: $(sed -n 1p "$d/WINE-SOURCE" | tr -cd '[:print:]' | cut -c1-200))"
  fi
  # the series rules of this checkout's engine/patch-series.sh (never code from the drop being checked):
  # NNNN-name.patch only, gap-free except numbers reserved for lanes in flight, no lane patches; the
  # drop must carry the same rules file
  cmp -s "$ROOT/engine/patch-series.sh" "$d/engine/patch-series.sh" || { echo "the drop's engine/patch-series.sh is missing or differs from $ROOT/engine/patch-series.sh" >&2; exit 1; }
  local series last
  series=$(. "$ROOT/engine/patch-series.sh" && vmm_patch_series "$d/engine" "") || { echo "patch series of the drop breaks the rules" >&2; exit 1; }
  last=$(echo "$series" | awk '$1 == "main"' | tail -1 | sed 's|.*/||' | cut -c1-4)
  echo "ok   patches 0001-$last present, no gaps (engine/patch-series.sh)"
  local set
  for set in patches-arm64 patches-arm64ec; do
    ls "$d/engine/$set"/[0-9][0-9][0-9][0-9]-*.patch >/dev/null 2>&1 || { echo "no engine/$set in the drop" >&2; exit 1; }
    echo "ok   engine/$set: $(ls "$d/engine/$set" | wc -l | tr -d ' ') patches"
  done
  vmm_drop_arm64_engine_files_check "$d" || exit 1
  # the build scripts source it: check statically (never execute drop code without --trusted-build)
  vmm_drop_macos_floor_ok "$d" "${VMM_DROP_SAME_CHECKOUT:+$ROOT}" \
    || { echo "engine/macos-floor.sh failed static standalone check in the drop" >&2; exit 1; }
  echo "ok   arm64 build scripts present"
  # D5: the LGPL PE shims, each file with its LGPL notice, and nothing of vmmate's own code (GPL-3.0-or-later).
  local shim
  for shim in crates/vmmate-xtajit/pe/xtajit64.c crates/vmmate-xtajit/pe/xtajit64.spec crates/vmmate-xtajit/pe/wowcpu.c \
              crates/vmmate-xtajit/pe/wowcpu.spec crates/vmmate-xtajit/pe/xtajit_abi.h engine/winemagic/dllmain.c \
              engine/winemagic/winemagic.drv.spec engine/pe-shims/build.sh engine/winemagic/glue.c engine/winemagic/gl.c \
              engine/winemagic/vmmate_display.h engine/winemagic/vmmate_display_api.h engine/winemagic/build-glue.sh; do
    [ -f "$d/$shim" ] || { echo "no $shim in the drop" >&2; exit 1; }
    grep -q "SPDX-License-Identifier: LGPL-2.1-or-later" "$d/$shim" || { echo "$shim has no LGPL notice" >&2; exit 1; }
  done
  bash -n "$d/engine/pe-shims/build.sh"; bash -n "$d/engine/winemagic/build-glue.sh"
  [ ! -e "$d/engine/winemagic/build.sh" ] || { echo "own (GPL) code in the drop: engine/winemagic/build.sh" >&2; exit 1; }
  [ "$(cd "$d/crates/vmmate-xtajit" && ls)" = pe ] || { echo "crates/vmmate-xtajit holds more than pe/" >&2; exit 1; }
  echo "ok   LGPL PE shim and winemagic glue sources (vmmate_x64.dll, xtajit.dll, winemagic.drv, winemagic.so) with notices"
  # The crates: every one this checkout labels engine (ENGINE-CRATES), none labelled own; with
  # VMM_DROP_SAME_CHECKOUT=1 also each engine crate's files unchanged.
  local problems same=""; [ -z "${VMM_DROP_SAME_CHECKOUT:-}" ] || same=same-checkout
  problems=$(vmm_drop_crate_problems "$ROOT" "$d" $same) || { echo "crates in the drop against this checkout's labels:" >&2; printf '  %s\n' "$problems" >&2; exit 1; }
  echo "ok   $(wc -l < "$d/ENGINE-CRATES" | tr -d ' ') crates labelled engine, each with its LICENSE (ENGINE-CRATES); no crate labelled own"
  # Directories carried whole (WHOLE-FILES: engine/crypto, tests/fuzz32): each listed file present;
  # with VMM_DROP_SAME_CHECKOUT=1 exactly this checkout's files, unchanged.
  [ -f "$d/WHOLE-FILES" ] || { echo "no WHOLE-FILES in the drop" >&2; exit 1; }
  local wf
  while IFS= read -r wf; do
    case "/$wf/" in //*|*/../*) echo "WHOLE-FILES entry outside the drop: $wf" >&2; exit 1 ;; esac
    [ -f "$d/$wf" ] || { echo "WHOLE-FILES entry missing from the drop: $wf" >&2; exit 1; }
    case "$wf" in engine/*) ;; *) head -5 "$d/$wf" | grep -q "SPDX-License-Identifier: LGPL" || { echo "$wf: outside engine/ without an LGPL notice" >&2; exit 1; } ;; esac
  done < "$d/WHOLE-FILES"
  if [ -n "${VMM_DROP_SAME_CHECKOUT:-}" ]; then
    [ "$(vmm_whole_dir_files "$ROOT")" = "$(cat "$d/WHOLE-FILES")" ] || { echo "WHOLE-FILES differs from this checkout's ($VMM_DROP_WHOLE_DIRS)" >&2; exit 1; }
    while IFS= read -r wf; do
      cmp -s "$ROOT/$wf" "$d/$wf" || { echo "$wf differs from this checkout's" >&2; exit 1; }
    done < "$d/WHOLE-FILES"
  fi
  echo "ok   directories carried whole: $(wc -l < "$d/WHOLE-FILES" | tr -d ' ') files (WHOLE-FILES; $VMM_DROP_WHOLE_DIRS when present)"
  # The build scripts of the LGPL modules, each with the exact LGPL-2.1-or-later SPDX line (with
  # VMM_DROP_SAME_CHECKOUT=1 also unchanged).
  local scripts_missing
  scripts_missing=$(vmm_drop_build_scripts_missing "${VMM_DROP_SAME_CHECKOUT:+$ROOT}" "$d") \
    || { echo "build scripts of the LGPL modules missing, changed or without the LGPL-2.1-or-later SPDX line:" $scripts_missing >&2; exit 1; }
  for f in $VMM_DROP_BUILD_SCRIPTS; do case "$f" in *.sh) bash -n "$d/$f" ;; esac; done
  echo "ok   build scripts of the LGPL modules: $VMM_DROP_BUILD_SCRIPTS"
  # The drop's own glue list (GLUE-FILES): every file present with its notice. With
  # VMM_DROP_SAME_CHECKOUT=1 (check.sh: made from this checkout a moment ago) also every
  # LGPL-noticed file under this checkout's engine/<dir>/, unchanged.
  local missing
  missing=$(vmm_lgpl_glue_listed "$d") || { echo "GLUE-FILES entries missing or without an LGPL notice:" $missing >&2; exit 1; }
  if [ -n "${VMM_DROP_SAME_CHECKOUT:-}" ]; then
    missing=$(vmm_lgpl_glue_missing "$ROOT" "$d") || { echo "LGPL glue of this checkout missing from the drop:" $missing >&2; exit 1; }
  fi
  echo "ok   LGPL glue under engine/*/: $(wc -l < "$d/GLUE-FILES" | tr -d ' ') files (GLUE-FILES), all in the drop"
  # Native drop-only rebuild recipe (VMM_DROP_NATIVE=1, one step per command), required native
  # engine crates/helpers/dirs, workspace members and exclusion of own-class crates (static only).
  vmm_drop_native_recipe_check "$d" || exit 1
  echo "ok   native drop-only rebuild recipe (VMM_DROP_NATIVE=1, one step per command) and required engine prerequisites"
  # Building them needs a Wine tree built from this drop (arm64ec,aarch64,i386: the whole engine);
  # with VMM_DROP_WINE_BUILD/VMM_DROP_WINE_SRC set, build them from the drop and, with
  # VMM_DROP_ENGINE (an engine's lib/wine), compare their exports with the released files.
  # What would steer a later trusted build: the drop's .cargo holds exactly the vendoring config
  # the producer writes (a rustc-wrapper or build override there would run under any cargo command
  # in it), and it names no toolchain (rustup runs a rust-toolchain file's `path` toolchain). These
  # are checks of the drop's contents; only --trusted-build then runs its code.
  vmm_drop_cargo_ok "$d" "${VMM_DROP_SAME_CHECKOUT:+$ROOT}" || { echo "unexpected .cargo contents in the drop" >&2; exit 1; }
  # A vendored crate may carry its own (proc-macro2, quote: a channel pin, read only when cargo runs
  # inside vendor/<crate>, which nothing here does); one naming a toolchain path is refused there too.
  local tc; tc=$(find "$d" -name 'rust-toolchain*' | while IFS= read -r f; do
    case "${f#"$d"/}" in
      (vendor/*/*/*) printf '%s\n' "$f" ;;
      (vendor/*/*) if grep -qE '^[[:space:]]*path[[:space:]]*=' "$f"; then printf '%s\n' "$f"; fi ;;
      (*) printf '%s\n' "$f" ;;
    esac
  done)
  tc=${tc%%$'\n'*}
  [ -z "$tc" ] || { echo "toolchain file in the drop: ${tc#"$d"/}" >&2; exit 1; }
  if [ "$trusted" != --trusted-build ]; then
    python3 -I "$ROOT/scripts/check-ffi.py" --root "$d" vmmate-ntmem vmmate-server vmmate-nt
    echo "note nothing built (--trusted-build builds from the drop, running its code: only for a drop made from this checkout)"
    echo "source drop verified: $given"
    return 0
  fi
  [ -n "$(bash -c '. "$1" && echo "$MACOSX_DEPLOYMENT_TARGET"' _ "$d/engine/macos-floor.sh")" ] \
    || { echo "engine/macos-floor.sh does not work standalone in the drop" >&2; exit 1; }
  # winemagic.so's loader and the display core's entry list compile on their own (no Wine tree
  # needed; the drop's header is compiled, so only here)
  printf '#define VMMATE_DISPLAY_LOADER\n#include "vmmate_display.h"\nint main( void ) { return !vmmate_display_load(); }\n' > "$dir/wmload.c"
  clang -Wall -Werror -fsyntax-only -I"$d/engine/winemagic" "$dir/wmload.c" </dev/null || { echo "vmmate_display.h does not compile" >&2; exit 1; }
  if [ -n "${VMM_DROP_WINE_BUILD:-}" ]; then
    "$d/engine/pe-shims/build.sh" "$VMM_DROP_WINE_BUILD" "${VMM_DROP_WINE_SRC:?VMM_DROP_WINE_SRC}" "$dir/pe-shims" > "$dir/pe-shims.log" 2>&1 \
      || { tail -20 "$dir/pe-shims.log" >&2; echo "the PE shims do not build from the drop" >&2; exit 1; }
    local mingw; mingw=$("$ROOT/engine/install-llvm-mingw.sh" --verify 2>/dev/null || echo "$HOME/.vmmate/toolchains/llvm-mingw-20261006/bin")
    local pair built rel
    for pair in vmmate_x64.dll:aarch64-windows/vmmate_x64.dll xtajit.dll:aarch64-windows/xtajit.dll \
                winemagic.drv:aarch64-windows/winemagic.drv winemagic-i386.drv:i386-windows/winemagic.drv; do
      built=${pair%%:*}; rel=${pair#*:}
      [ -f "$dir/pe-shims/$built" ] || { echo "not built: $built" >&2; exit 1; }
      if [ -n "${VMM_DROP_ENGINE:-}" ]; then
        [ -f "$VMM_DROP_ENGINE/$rel" ] || { echo "the released engine has no $rel" >&2; exit 1; }
        diff <("$mingw/llvm-readobj" --coff-exports "$dir/pe-shims/$built" | grep -E '^ *Name:' | sort) \
             <("$mingw/llvm-readobj" --coff-exports "$VMM_DROP_ENGINE/$rel" | grep -E '^ *Name:' | sort) > /dev/null \
          || { echo "exports of $built differ from the released $rel" >&2; exit 1; }
      fi
    done
    # winemagic.so: the glue only (no link to the display core, none of its code inside: build-glue.sh
    # checks), the same Wine unix-call tables as the released one
    [ -f "$dir/pe-shims/winemagic.so" ] || { echo "not built: winemagic.so" >&2; exit 1; }
    if [ -n "${VMM_DROP_ENGINE:-}" ]; then
      diff <(nm -gU "$dir/pe-shims/winemagic.so" | awk '{print $3}' | sort) \
           <(nm -gU "$VMM_DROP_ENGINE/aarch64-unix/winemagic.so" | awk '{print $3}' | sort) > /dev/null \
        || { echo "exports of winemagic.so differ from the released aarch64-unix/winemagic.so" >&2; exit 1; }
    fi
    local cmp=""; [ -z "${VMM_DROP_ENGINE:-}" ] || cmp="; exports match the released engine"
    echo "ok   PE shims and winemagic.so built from the drop$cmp"
  else
    echo "note PE shims not built (set VMM_DROP_WINE_BUILD and VMM_DROP_WINE_SRC to a Wine tree built from this drop)"
  fi
  # The staticlib, built the way engine/build-arm64.sh (the shipped native engine) builds it,
  # offline from the vendored deps; VMM_DROP_TARGET=x86_64-apple-darwin checks the frozen Rosetta
  # engines' build (engine/build-v2.sh) instead.
  local target=${VMM_DROP_TARGET:-aarch64-apple-darwin} carch=arm64
  [ "$target" = x86_64-apple-darwin ] && carch=x86_64
  vmm_drop_cargo "$d" rustc -q --offline --locked --release -p vmmate-ntmem --target "$target" --crate-type staticlib
  local lib="$d/target/$target/release/libvmmate_ntmem.a"
  [ -f "$lib" ] || { echo "staticlib not built" >&2; exit 1; }
  echo "ok   built $(basename "$lib") ($(wc -c < "$lib" | tr -d ' ') bytes) from the drop"
  # The native-export provider dylib, built as crates/vmmate-xtajit/build.sh builds it, with
  # the three functions of its C ABI.
  vmm_drop_cargo "$d" rustc -q --offline --locked --release -p vmmate-ndll-wine --target aarch64-apple-darwin --crate-type cdylib
  local ndll="$d/target/aarch64-apple-darwin/release/libvmmate_ndll_wine.dylib"
  [ -f "$ndll" ] || { echo "vmmate_ndll_wine.so not built" >&2; exit 1; }
  for f in vmm_ndll_abi vmm_ndll_exports vmm_ndll_call; do
    nm -gU "$ndll" | grep -q " _$f\$" || { echo "vmmate_ndll_wine.so lacks $f" >&2; exit 1; }
  done
  echo "ok   built vmmate_ndll_wine.so from the drop (C ABI: vmm_ndll_abi, vmm_ndll_exports, vmm_ndll_call)"
  python3 -I "$ROOT/scripts/check-ffi.py" --root "$d" vmmate-ntmem vmmate-server vmmate-nt
  local h="$d/engine/ntmem/vmmate_ntmem.h" h2="$d/engine/server/vmmate_server.h" h3="$d/engine/nt/vmmate_nt.h" fns f
  fns=$(cat "$h" "$h2" "$h3" | grep -oE 'vmm_[A-Za-z0-9_]+\(' | tr -d '(' | sort -u)
  # Link a C program that takes the address of every header function against the staticlib,
  # as ntdll.so does (Apple's nm cannot read the Rust LLVM bitcode members; ld links fine).
  { echo "#include <stdint.h>"; echo "#include <stddef.h>"; echo "#include \"$h\""; echo "#include \"$h2\""; echo "#include \"$h3\""
    echo "void *vmm_fns[] = {"; for f in $fns; do echo "  (void *)$f,"; done; echo "};"
    echo "int main(void) { return vmm_fns[0] == 0; }"; } > "$dir/linkcheck.c"
  clang -arch "$carch" -Wall -Werror -o "$dir/linkcheck" "$dir/linkcheck.c" "$lib" \
    || { echo "header functions do not link against the staticlib" >&2; exit 1; }
  echo "ok   header compiles; a program using all $(echo "$fns" | wc -l | tr -d ' ') header functions links against the staticlib"
  echo "source drop verified: $given"
}

if [ "${1:-}" = "--self-test" ]; then self_test; exit 0; fi
if [ "${1:-}" = "--verify" ]; then
  shift
  trusted=""; pos=()
  for a in "$@"; do
    case "$a" in --trusted-build) trusted=--trusted-build ;; -*) echo "unknown option: $a" >&2; exit 2 ;; *) pos+=("$a") ;; esac
  done
  verify "${pos[0]:?drop tarball}" "${pos[1]:-}" "$trusted"; exit 0
fi

OUT=${1:?usage: engine-source-drop.sh <out.tar.gz> [--wine-source <tarball>] [--engine <Wine.app>] | --verify <drop>}; shift
WINE_SRC=""; APP=""; FF_SRC=""
while [ $# -gt 0 ]; do
  case "$1" in
    --wine-source) WINE_SRC=${2:?}; shift 2 ;;
    --ffmpeg-source) FF_SRC=${2:?}; shift 2 ;;
    --engine) APP=${2:?}; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
case "$OUT" in *.tar.gz) ;; *) echo "output must end in .tar.gz" >&2; exit 2 ;; esac
NAME=$(basename "$OUT" .tar.gz)
STAGE=$(mktemp -d "${TMPDIR:-/tmp}/drop-stage.XXXXXX"); trap 'rm -rf "$STAGE"' EXIT
D="$STAGE/$NAME"; mkdir -p "$D/engine/patches" "$D/engine/ntmem" "$D/engine/server" "$D/engine/nt" "$D/crates" "$D/scripts"

# the series of engine/patch-series.sh, which refuses lane patches (engine/patches-lane): a drop is
# only made from a merged tree
. "$ROOT/engine/patch-series.sh"
vmm_patch_series "$ROOT/engine" "" >/dev/null || { echo "engine patch series breaks the rules (engine/patch-series.sh)" >&2; exit 1; }
cp "$ROOT"/engine/patches/[0-9][0-9][0-9][0-9]-*.patch "$D/engine/patches/"
cp "$ROOT/engine/patch-series.sh" "$D/engine/"
[ ! -f "$ROOT/engine/patches/RESERVED" ] || cp "$ROOT/engine/patches/RESERVED" "$D/engine/patches/"
mkdir -p "$D/engine/patches-arm64" "$D/engine/patches-arm64ec" "$D/engine/arm64"
cp "$ROOT"/engine/patches-arm64/*.patch "$D/engine/patches-arm64/"
cp "$ROOT"/engine/patches-arm64ec/*.patch "$D/engine/patches-arm64ec/"
for f in $VMM_DROP_ARM64_ENGINE_FILES; do cp -p "$ROOT/engine/$f" "$D/engine/$f"; done
for f in build-v2.sh install-deps.sh entitlements.plist README.md; do cp "$ROOT/engine/$f" "$D/engine/"; done
cp "$ROOT/engine/ntmem/vmmate_ntmem.h" "$D/engine/ntmem/"
cp "$ROOT/engine/server/vmmate_server.h" "$D/engine/server/"
cp "$ROOT/engine/nt/vmmate_nt.h" "$D/engine/nt/"
# D5: VMMate's winecrt0-linked PE modules, LGPL-2.1-or-later (sources, spec files, the ABI header
# they share with vmmate's own emulator, the build script). Only these files.
mkdir -p "$D/crates/vmmate-xtajit/pe" "$D/engine/winemagic" "$D/engine/pe-shims" "$D/replace-a-library"
for f in xtajit64.c xtajit64.spec wowcpu.c wowcpu.spec xtajit_abi.h; do cp "$ROOT/crates/vmmate-xtajit/pe/$f" "$D/crates/vmmate-xtajit/pe/"; done
cp "$ROOT/engine/winemagic/dllmain.c" "$ROOT/engine/winemagic/winemagic.drv.spec" "$D/engine/winemagic/"
# the display driver's unix side (winemagic.so): LGPL glue and the loader of vmmate's own display core
cp "$ROOT/engine/winemagic/glue.c" "$ROOT/engine/winemagic/gl.c" "$ROOT/engine/winemagic/vmmate_display.h" \
   "$ROOT/engine/winemagic/vmmate_display_api.h" "$ROOT/engine/winemagic/build-glue.sh" "$D/engine/winemagic/"
cp "$ROOT/engine/pe-shims/build.sh" "$D/engine/pe-shims/"
# Every LGPL-noticed file under engine/<dir>/ (the glue of vmmate's media layer among them).
vmm_lgpl_glue_files "$ROOT" > "$D/GLUE-FILES"
while IFS= read -r f; do
  mkdir -p "$D/$(dirname "$f")" && cp "$ROOT/$f" "$D/$f"
done < "$D/GLUE-FILES"
cp "$ROOT/engine/user-copy/README.txt" "$D/replace-a-library/README.txt"
for f in strip-engine.sh engine-notices.sh engine-macho.py sign-engine.sh check-ffi.py; do cp "$ROOT/scripts/$f" "$D/scripts/"; done
for f in $VMM_DROP_BUILD_SCRIPTS; do cp -p "$ROOT/$f" "$D/$f"; done
# Every crate this checkout labels engine (its provenance label: scripts/check-licences.py), with its
# tracked files, including the shared (own-shared, LGPL-2.1-or-later) crates. ENGINE-CRATES lists them.
vmm_copy_engine_crates "$ROOT" "$D" || { echo "engine crates not copied" >&2; exit 1; }
if grep -q '^loom' "$D/crates/vmmate-nt/Cargo.toml"; then echo "vmmate-nt: loom dev-dependency not removed" >&2; exit 1; fi
# Directories carried whole (WHOLE-FILES), when this checkout has them.
vmm_whole_dir_files "$ROOT" > "$D/WHOLE-FILES"
while IFS= read -r f; do
  mkdir -p "$D/$(dirname "$f")" && cp "$ROOT/$f" "$D/$f"
done < "$D/WHOLE-FILES"
# A standalone workspace of the engine crates with the repo's package defaults (not its own-code
# licence: every member names LGPL-2.1-or-later) and release profile (fat LTO and panic=abort
# matter for the staticlib), its dependencies vendored at this checkout's versions (Cargo.lock,
# pruned by cargo) for an offline build.
{
  echo '[workspace]'
  echo 'resolver = "3"'
  printf 'members = [%s]\n' "$(awk -F'\t' '{printf "%s\"%s\"", (NR > 1 ? ", " : ""), $2}' "$D/ENGINE-CRATES")"
  echo
  sed -n '/^\[workspace.package\]/,/^$/p' "$ROOT/Cargo.toml" | grep -v "^license"
  # the members inherit the workspace lints (`[lints] workspace = true`)
  sed -n '/^\[workspace.lints.rust\]/,/^$/p' "$ROOT/Cargo.toml"
  sed -n '/^\[workspace.lints.clippy\]/,/^$/p' "$ROOT/Cargo.toml"
  sed -n '/^\[profile.release\]/,/^$/p' "$ROOT/Cargo.toml"
} > "$D/Cargo.toml"
cp "$ROOT/Cargo.lock" "$D/Cargo.lock"
(cd "$D" && "$CARGO" vendor --offline -q vendor > /dev/null)
mkdir -p "$D/.cargo"
# the vendoring config, then the release's linkers and rustflags (the [target.*] sections)
{ printf '%s\n' "$VMM_DROP_VENDOR_CONFIG"; vmm_cargo_target_sections "$ROOT/.cargo/config.toml"; } > "$D/.cargo/config.toml"
vmm_drop_cargo_ok "$D" "$ROOT" || { echo "the drop's .cargo/config.toml does not pass its own check" >&2; exit 1; }

printf '%s\nsha256 %s\n' "$SRC_URL" "$SRC_SHA" > "$D/WINE-SOURCE"
# FFmpeg: the pinned release (URL, sha256, the release key's fingerprint), the key itself, and with
# --ffmpeg-source the tarball and its signature (a release must carry them)
printf 'https://ffmpeg.org/releases/%s\nsha256 %s\nsigned by %s (engine/media/ffmpeg/ffmpeg-release-key.asc)\nbuild: engine/media/ffmpeg/build.sh %s <out-dir>\n' \
  "$FF_NAME" "$FF_SHA" "$FF_FPR" "$FF_NAME" > "$D/FFMPEG-SOURCE"
mkdir -p "$D/engine/media/ffmpeg" && cp "$ROOT/engine/media/ffmpeg/ffmpeg-release-key.asc" "$D/engine/media/ffmpeg/"
if [ -n "$FF_SRC" ]; then
  echo "$FF_SHA  $FF_SRC" | shasum -a 256 -c --quiet - || { echo "FFmpeg source tarball sha256 mismatch: $FF_SRC" >&2; exit 1; }
  [ -f "$FF_SRC.asc" ] || { echo "no signature $FF_SRC.asc beside the FFmpeg tarball" >&2; exit 1; }
  cp "$FF_SRC" "$D/$FF_NAME"; cp "$FF_SRC.asc" "$D/$FF_NAME.asc"
fi
if [ -n "$WINE_SRC" ]; then
  echo "$SRC_SHA  $WINE_SRC" | shasum -a 256 -c --quiet - || { echo "Wine source tarball sha256 mismatch: $WINE_SRC" >&2; exit 1; }
  cp -c "$WINE_SRC" "$D/$SRC_NAME" 2>/dev/null || cp "$WINE_SRC" "$D/$SRC_NAME"
fi
[ -z "$APP" ] || "$ROOT/scripts/engine-notices.sh" "$APP" "$D/NOTICES" > /dev/null

# engine/media: what its glue is depends on whether this tree has the run-time boundary yet
if [ -f "$ROOT/engine/media/vmmate_media.h" ]; then
  MEDIA_NOTE="engine/media holds the LGPL glue of vmmate's Media Foundation layer (the notice in each file):
vmmmedia.c/vmmmedia.spec (vmmmedia.dll, the PE call gate), unixlib.c (vmmmedia.so) and winedmo.c
(winedmo.so, Wine's demuxer interface), with vmmate_media.h, the C boundary they use to load
libvmmate_media.dylib (vmmate's own code under GPL-3.0-or-later, whose source is in the whole-app
archive, scripts/app-source.py) at run time; they never link it. Build them against the Wine tree
above with the flags of Wine's own unix modules (clang -dynamiclib, -I engine/media
-I <wine>/dlls/winedmo -I <build>/include -I <wine>/include, linking ntdll.so) and put them into
the engine's aarch64-unix / aarch64-windows / i386-windows directories."
else
  MEDIA_NOTE="engine/media holds the LGPL glue of vmmate's Media Foundation layer (the notice in each file):
vmmmedia.c/vmmmedia.spec (vmmmedia.dll, the PE call gate) and unixlib.c (the unix call table of
vmmmedia.so)."
fi
cat > "$D/README" <<EOF
vmmate engine source drop ($NAME)
================================

The vmmate engine is open-source Wine: CodeWeavers' published LGPL source
($SRC_NAME, sha256 $SRC_SHA, $SRC_URL)
plus VMMate's Wine patches (engine/patches), built by engine/build-v2.sh. Wine is licensed under
the GNU LGPL 2.1 or later. vmmate-ntmem (crates/vmmate-ntmem), which patch 0014 links
statically into ntdll.so, is LGPL-2.1-or-later too (LICENSE-vmmate-ntmem, with the full text),
and so is vmmate-server (crates/vmmate-server, LICENSE-vmmate-server), which vmmate-ntmem's
staticlib carries into ntdll.so and, from patch 0040, into wineserver, and so is vmmate-nt
(crates/vmmate-nt, LICENSE-vmmate-nt), VMMate's own NT kernel, which the same staticlib carries
into ntdll.so (patch 0059: the system-call dispatcher), and so is vmmate-ndll-wine
(crates/vmmate-ndll-wine, LICENSE-vmmate-ndll-wine): the native fast paths that share Wine's lock
protocol, a separate dylib (lib/wine/aarch64-unix/vmmate_ndll_wine.so) that VMMate's emulator
loads at run time and that you may replace with your own build
(cargo rustc --release -p vmmate-ndll-wine --target aarch64-apple-darwin --crate-type cdylib).
vmmate-rtlsync (crates/vmmate-rtlsync, LICENSE-vmmate-rtlsync), ntdll's SRW-lock, condition-variable,
WaitOnAddress and RunOnce family, is LGPL-2.1-or-later as well and is linked statically into every
ntdll.dll face (aarch64, arm64ec, i386) by patch 0274; build it with
cargo rustc --release -p vmmate-rtlsync --target <triple> --crate-type staticlib --features ntdll
(engine/build-arm64.sh rust does this for each face).
Every other crate of VMMate's workspace that its provenance labels put under the LGPL is here
too (ENGINE-CRATES: name, directory, licence, basis; each with its LICENSE, also as
LICENSE-<crate>): the Rust DLLs and services that replace Wine modules and the code they link.
They form one cargo workspace (Cargo.toml) with their dependencies vendored (vendor/), so
cargo build --offline works from this directory.
Their build scripts are here too (LGPL-2.1-or-later: the SPDX line in each). .cargo/config.toml
names the linkers and flags the release builds with.
scripts/build-module.py <module> --crate <crate> --faces <faces> --engine <Wine.app> builds a
Rust module set (scripts/rust-modules.tsv lists each set's crate and faces; a set whose crate is
not here is vmmate's own), linking its ARM64EC face with scripts/arm64ec-link.sh;
scripts/build-engine-services.sh builds vmmate-svchost.exe and vmmate-desktop.exe;
scripts/build-audio.sh <Wine.app> builds and installs winecoreaudio.so (crates/vmmate-audio).
Third-party libraries bundled with the engine are listed with their licences and sources in
NOTICES (when present) and engine/notices.tsv; they are pinned by engine/deps.sha256,
engine/deps-arm64.sha256 and engine/deps-arm64-extra.sha256.

Rebuild (macOS on Apple Silicon with Rosetta 2, Xcode command line tools, Homebrew bison and
mingw-w64, Rust with the x86_64-apple-darwin target, and Gcenx's Wine Devel 11.18 app for the
pinned third-party dylibs):

  engine/build-v2.sh <work-dir> "<Wine Devel.app>" [engine-name]

It extracts the Wine source (put $SRC_NAME into <work-dir> to build offline), applies
engine/patches 0002-NNNN (0001 is already in that source), builds vmmate-ntmem's staticlib from
crates/vmmate-ntmem, configures and builds Wine, installs into ~/.vmmate/engines/<engine-name>
and writes NOTICES. To replace only ntdll.so in an installed engine, build the tree the same way
and install dlls/ntdll/ntdll.so into Contents/Resources/wine/lib/wine/x86_64-unix/.

The native arm64 engine (the one vmmate.app ships, Apple Silicon without Rosetta) is built
from the same source ($SRC_NAME, embedded here with --wine-source or fetched per WINE-SOURCE)
plus engine/patches (0002-NNNN), engine/patches-arm64 and engine/patches-arm64ec (their
numbering has holes where patches were dropped), on Apple Silicon macOS with Xcode command line
tools, Homebrew bison and llvm, Rust (stable-aarch64-apple-darwin plus targets
aarch64-pc-windows-gnullvm, arm64ec-pc-windows-msvc and i686-pc-windows-gnu), the pinned
llvm-mingw (engine/install-llvm-mingw.sh), and the pinned third-party arm64 runtime dependencies
fetched once before the offline stages with engine/arm64/deps.py (no Homebrew freetype, libpng,
or gnutls required). FreeType is built offline with Apple clang 21.0.0 (clang-2100.5.3.3) and
macOS SDK 27.3; another version gives other bytes and prints a note. See engine/deps-arm64-extra.sha256.
Run one step per command (engine/build-arm64.sh dispatches a single step per
invocation; VMM_DROP_NATIVE=1 is the drop-only mode, never eligible for a release stamp, skipping
only VMMate's two own-class programs vmmate-ntlm and vmmate-vkdrv):

  mkdir -p <work-dir>/cx && tar -xzf $SRC_NAME -C <work-dir>/cx sources/wine
  engine/install-llvm-mingw.sh
  python3 -I engine/arm64/deps.py fetch "\$HOME/.vmmate/cache/engine-deps-v2"
  VMM_DROP_NATIVE=1 VMM_WOW64=1 engine/build-arm64.sh <work-dir> tools
  VMM_DROP_NATIVE=1 VMM_WOW64=1 engine/build-arm64.sh <work-dir> patch
  VMM_DROP_NATIVE=1 VMM_WOW64=1 engine/build-arm64.sh <work-dir> configure
  VMM_DROP_NATIVE=1 VMM_WOW64=1 engine/build-arm64.sh <work-dir> rust
  VMM_DROP_NATIVE=1 VMM_WOW64=1 engine/build-arm64.sh <work-dir> make
  VMM_DROP_NATIVE=1 VMM_WOW64=1 engine/build-arm64.sh <work-dir> install
  VMM_DROP_NATIVE=1 VMM_WOW64=1 engine/build-arm64.sh <work-dir> deps

engine/arm64 holds the system-call ABI generator, standalone runtime dependency fetcher and
Mach-O load-command checker (deps.py, check-loads.py), and the loader's signing scripts and
entitlements. To replace only ntdll.so, install dlls/ntdll/ntdll.so into
Contents/Resources/wine/lib/wine/aarch64-unix/ and re-sign as replace-a-library/README.txt describes.

The engine's lib/wine/aarch64-carriers/<module>.vmmcar files are derived from the LGPL PE modules
in lib/wine/aarch64-windows: each holds its module's code sections byte for byte in a signed Mach-O
file, which the engine maps instead of copying that code into every process. build-arm64.sh writes
them (engine/arm64/carriers.sh, for the modules engine/arm64/carrier-modules.txt lists) with
crates/vmmate-carrier-tool and its format crate crates/vmmate-carrier (here under LGPL-2.1-or-later):

  cargo build --release --target aarch64-apple-darwin -p vmmate-carrier-tool
  target/aarch64-apple-darwin/release/vmmate-carrier write --minos <MACOS_FLOOR of engine/macos-floor.sh> <module> <module>.vmmcar

A module you rebuild or replace needs no carrier: one that no longer matches its module, or is
missing, is not used, and the engine copies the module's code as before.

VMMate's LGPL PE modules are here too (LGPL-2.1-or-later, the notice in each file):
crates/vmmate-xtajit/pe (vmmate_x64.dll, the ARM64EC CPU DLL for x86-64 code, and
xtajit.dll, the WoW64 CPU DLL for i386 code, under its Windows name) and engine/winemagic/dllmain.c (winemagic.drv's
PE side), and the display driver's unix side, winemagic.so (engine/winemagic: glue.c, gl.c,
vmmate_display.h, vmmate_display_api.h). After the Wine build above:

  engine/pe-shims/build.sh <work-dir>/build <work-dir>/cx/sources/wine <out-dir>

builds vmmate_x64.dll, xtajit.dll and winemagic.drv (ARM64X + i386) with the pinned
llvm-mingw, and winemagic.so; put the DLLs into lib/wine/aarch64-windows (and i386-windows) of an
engine and winemagic.so into lib/wine/aarch64-unix.

$MEDIA_NOTE

The code they call at run time is vmmate's own code (GPL-3.0-or-later), whose source is in the
whole-app archive (scripts/app-source.py) rather than this engine drop: the x86 emulator's unix
side (vmmate_x64.so/xtajit.so), the display core (libvmmate_display.dylib, which winemagic.so
loads from its own directory across the C boundary in vmmate_display.h), and the two own-class
native helpers that VMM_DROP_NATIVE=1 skips (bin/vmmate-ntlm-auth from vmmate-ntlm and
lib/wine/aarch64-unix/libvmmate_vkdrv.dylib from vmmate-vkdrv). A rebuilt engine takes those files
from the released engine. To replace a library in the released engine instead (LGPL), see
replace-a-library/README.txt. VMMate selects its engine by path, so a rebuilt or modified engine
can be used in place of the released one.
EOF

(cd "$D" && find . -type f ! -name SHA256SUMS | LC_ALL=C sort | sed 's|^\./||' | while IFS= read -r f; do shasum -a 256 "$f"; done > SHA256SUMS)
mkdir -p "$(dirname "$OUT")"
if tar --version 2>/dev/null | grep -q 'GNU tar'; then tar -C "$STAGE" --owner root:0 --group wheel:0 -czf "$OUT" "$NAME"
else tar -C "$STAGE" --uid 0 --gid 0 --uname root --gname wheel -czf "$OUT" "$NAME"; fi
echo "wrote $OUT ($(du -h "$OUT" | cut -f1), $(wc -l < "$D/SHA256SUMS" | tr -d ' ') files; Wine source $( [ -n "$WINE_SRC" ] && echo embedded || echo 'by reference'))"
