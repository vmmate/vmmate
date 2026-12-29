#!/bin/bash
# Builds the Movie Maker subject (main.gd says what it is): build.sh <outdir> writes moviemaker-x86_64.exe and
# moviemaker-arm64.exe (Windows release templates with the project's pck embedded) and SOURCE.txt.
# Needs the Godot 4.7.2-stable macOS editor (GODOT, default ~/.vmmate/toolchains/godot-4.7.2/Godot.app/Contents/MacOS/Godot)
# and the official 4.7.2-stable Windows release templates (GODOT_TEMPLATES, default ~/.vmmate/toolchains/godot-4.7.2/templates:
# windows_release_x86_64.exe and windows_release_arm64.exe from Godot_v4.7.2-stable_export_templates.tpz, whose SHA512 is in
# the release's SHA512-SUMS.txt; the editor binary, from Godot_v4.7.2-stable_macos.universal.zip, likewise). All three are
# pinned by sha256 below and a mismatch exits 2. The editor runs headless on a temporary copy of the project, with HOME and the XDG
# directories pointed into that copy, so it writes nothing to the user's Godot settings and nothing into this directory.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out=${1:?usage: build.sh <outdir>}
G=${GODOT:-$HOME/.vmmate/toolchains/godot-4.7.2/Godot.app/Contents/MacOS/Godot}
T=${GODOT_TEMPLATES:-$HOME/.vmmate/toolchains/godot-4.7.2/templates}
pin() {
  [ -f "$1" ] || { echo "missing $1" >&2; exit 2; }
  [ "$(shasum -a 256 "$1" | cut -d' ' -f1)" = "$2" ] || { echo "sha256 of $1 is not the pinned $2" >&2; exit 2; }
}
pin "$G" c7cccbf8fb143e34e02fd6521e09be2c2b974f0d5db080b19071c9c570718ccf
pin "$T/windows_release_x86_64.exe" d34d36f3be1a6c49c56525ae86469b92e4f417ddf0b43cf00dd80c385c4b0562
pin "$T/windows_release_arm64.exe" 7a2ccd688f6c3d53d2d67878bc98a96bebe8463bf97acf986b9c2c9e1ba9a292
w=$(mktemp -d)
trap 'rm -rf "$w"' EXIT
mkdir -p "$w/home" "$w/proj" "$out"
cp "$here/project.godot" "$here/main.tscn" "$here/main.gd" "$w/proj/"
sed -e "s#@TEMPLATE_X86_64@#$T/windows_release_x86_64.exe#" -e "s#@TEMPLATE_ARM64@#$T/windows_release_arm64.exe#" \
  "$here/export_presets.in" > "$w/proj/export_presets.cfg"
export HOME="$w/home" XDG_CONFIG_HOME="$w/home/config" XDG_DATA_HOME="$w/home/data" XDG_CACHE_HOME="$w/home/cache"
"$G" --headless --path "$w/proj" --import > "$w/import.log" 2>&1 || { tail -20 "$w/import.log" >&2; exit 1; }
for a in x86_64 arm64; do
  "$G" --headless --path "$w/proj" --export-release "Windows $a" "$out/moviemaker-$a.exe" > "$w/export-$a.log" 2>&1 \
    || { tail -20 "$w/export-$a.log" >&2; exit 1; }
  [ -s "$out/moviemaker-$a.exe" ] || { echo "export $a wrote nothing" >&2; tail -20 "$w/export-$a.log" >&2; exit 1; }
done
{
  echo "built $(date '+%F %T') by tests/godot/moviemaker/build.sh with $("$G" --headless --version 2>/dev/null | tail -1)"
  (cd "$here" && shasum -a 256 project.godot main.tscn main.gd export_presets.in)
  (cd "$T" && shasum -a 256 windows_release_x86_64.exe windows_release_arm64.exe)
  (cd "$out" && shasum -a 256 moviemaker-x86_64.exe moviemaker-arm64.exe)
} > "$out/SOURCE.txt"
cat "$out/SOURCE.txt"
