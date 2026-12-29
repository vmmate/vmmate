# Sourced (bash) by every script that builds a unix-side Mach-O of the engine: engine/build-arm64.sh,
# engine/winemagic/build.sh + build-glue.sh, engine/media/build.sh + build-ffmpeg-glue.sh + ffmpeg/build.sh,
# crates/vmmate-xtajit/build.sh, scripts/build-audio.sh. Exports MACOSX_DEPLOYMENT_TARGET = the macOS
# floor; Apple clang/ld and rustc/cargo all honour it, and without it they target the running OS (27.2
# binaries failed package.sh verify: release-v1 R0, 2026-11-03).
# Self-contained on purpose: the LGPL source drop (scripts/engine-source-drop.sh) ships this file with
# build-arm64.sh and the glue build scripts but not the app's crates. The value must equal
# crates/vmmate-statusbar/src/cli.rs MACOS_FLOOR; scripts/package.sh refuses to package when they differ.
# shellcheck shell=bash
MACOS_FLOOR=27.0
export MACOSX_DEPLOYMENT_TARGET="$MACOS_FLOOR"
