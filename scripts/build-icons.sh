#!/usr/bin/env bash
# Render vmmate's icons from their vector masters (docs/designs/branding-v1/src, design notes in
# docs/designs/branding-v1.md "Icons") into assets/brand/, which is checked in so the package build
# needs no renderer. Tools: swiftc (Command Line Tools) for scripts/icon-render.swift (AppKit's own
# SVG renderer), iconutil, sips; for the B "VM" iterations also Xcode's actool and Icon Composer's
# ictool (the Liquid Glass renderer). Nothing is downloaded. Run by hand after changing a master.
#
# Which icon ships: ICON below (one variable), or scripts/build-icons.sh <id>.
#   b1  VM ligature             b2  M holds V   b3  vm lowercase    (src/b-vm, Icon Composer .icon)
#   g1  graphite: white VM (default)   g2  silver: graphite VM   g3  etched glass  (b1's ligature, grayscale)
#   a, b, c                     the first-round flat SVG variants (src/*.svg)
#   dmg-background              render only assets/brand/dmg-background{,@2x}.png from src/dmg-background.svg
ICON=g1
#
# Outputs:
#   assets/brand/Assets.car       the macOS 26+ app icon (B iterations: Liquid Glass; light, dark,
#                                 tinted and clear appearances), CFBundleIconName "vmmate"
#   assets/brand/vmmate.iconset/  icon_16x16.png .. icon_512x512@2x.png, every size rendered from the
#                                 vector master at that size (16/32 px from the -small master)
#   assets/brand/vmmate.icns      the same (iconutil): CFBundleIconFile, the DMG volume icon
#   assets/brand/menubar-template{,@2x,@3x}.png  the menu-bar mark (18 pt template image)
#   assets/brand/menubar-mark.txt the menu-bar mark's stroke paths, drawn by the status-bar app
#                                 (crates/vmmate-statusbar/src/app/icon.rs)
#   assets/brand/dmg-background{,@2x}.png        the DMG window background (640x400 pt)
#   docs/designs/branding-v1/preview-{a,b,c,b1,b2,b3,g1,g2,g3}.png  previews
#   docs/designs/branding-v1/iter-{b,g}-sheet.png  the B / grayscale iterations x sizes x appearances
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC="$ROOT/docs/designs/branding-v1/src"
BVM="$SRC/b-vm"
OUT="$ROOT/assets/brand"
PREV="$ROOT/docs/designs/branding-v1"
VARIANT="${1:-$ICON}"
if [ "$VARIANT" = "dmg-background" ]; then
  command -v swiftc >/dev/null || { echo "build-icons.sh: needs swiftc" >&2; exit 1; }
  TMP="$(mktemp -d "${TMPDIR:-/tmp}/vmmate-icons.XXXXXX")"
  trap 'rm -rf "$TMP"' EXIT
  swiftc -O -o "$TMP/icon-render" "$ROOT/scripts/icon-render.swift"
  "$TMP/icon-render" "$SRC/dmg-background.svg" "$TMP/dmg-background.png" 640 400
  "$TMP/icon-render" "$SRC/dmg-background.svg" "$TMP/dmg-background@2x.png" 1280 800
  mkdir -p "$OUT"
  mv "$TMP/dmg-background.png" "$OUT/dmg-background.png"
  mv "$TMP/dmg-background@2x.png" "$OUT/dmg-background@2x.png"
  echo "dmg-background -> $OUT/dmg-background{,@2x}.png"
  exit 0
fi
case "$VARIANT" in
  a) MASTER="$SRC/a-mate-window.svg"; SMALL="$SRC/a-mate-window-small.svg" ;;
  b) MASTER="$SRC/b-v-panes.svg"; SMALL="$MASTER" ;;
  c) MASTER="$SRC/c-twin-windows.svg"; SMALL="$MASTER" ;;
  b1|b2|b3|g1|g2|g3) MASTER="$BVM/$VARIANT.icon"; SMALL="$BVM/$VARIANT-small.icon" ;;
  *) echo "build-icons.sh: icon a, b, c, b1, b2, b3, g1, g2, g3, or dmg-background" >&2; exit 2 ;;
esac
# Icon Composer ships inside Xcode: <Xcode.app>/Contents/Applications (xcode-select -p is
# <Xcode.app>/Contents/Developer).
XDEV="$(xcode-select -p 2>/dev/null || echo /Applications/Xcode.app/Contents/Developer)"
ICTOOL="${ICTOOL:-${XDEV%/Developer}/Applications/Icon Composer.app/Contents/Executables/ictool}"
for t in swiftc iconutil sips; do command -v "$t" >/dev/null || { echo "build-icons.sh: needs $t" >&2; exit 1; }; done

TMP="$(mktemp -d "${TMPDIR:-/tmp}/vmmate-icons.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
swiftc -O -o "$TMP/icon-render" "$ROOT/scripts/icon-render.swift"
R="$TMP/icon-render"

# An Icon Composer document rendered at <px>: the full-bleed glyph at the macOS grid's body size
# (824 of 1024), centred on a transparent <px> canvas, the way the system draws app icons (no
# upscaling: ictool renders the vectors at the body's own pixel size).
ic_render() {  # <doc.icon> <out.png> <px> [rendition]
  local body=$(( ($3 * 824 + 512) / 1024 ))
  "$ICTOOL" "$1" --export-image --output-file "$TMP/ic-body.png" --platform macOS \
    --rendition "${4:-Default}" --width "$body" --height "$body" --scale 1 \
    --tint-color 0.6 --tint-strength 0.75 >/dev/null
  python3 -I - "$TMP/ic-body.png" "$2" "$3" <<'PY'
import sys
from PIL import Image
b = Image.open(sys.argv[1]).convert("RGBA"); px = int(sys.argv[3])
c = Image.new("RGBA", (px, px), (0, 0, 0, 0)); c.alpha_composite(b, ((px - b.width) // 2, (px - b.height) // 2))
c.save(sys.argv[2])
PY
}
case "$VARIANT" in
  [bg][0-9]) [ -x "$ICTOOL" ] && command -v xcrun >/dev/null && xcrun --find actool >/dev/null \
        || { echo "build-icons.sh: the B icons need Xcode (actool, Icon Composer's ictool)" >&2; exit 1; }
      python3 -I -c "import PIL" || { echo "build-icons.sh: needs python3 with Pillow" >&2; exit 1; } ;;
esac

# The app icon: every size rendered from the vector master, never downscaled from a bitmap.
# Sizes below 64 px come from the simplified small master.
SET="$TMP/vmmate.iconset"; mkdir -p "$SET"
for pt in 16 32 128 256 512; do
  for scale in 1 2; do
    px=$((pt * scale))
    name="icon_${pt}x${pt}"; [ "$scale" = 2 ] && name="${name}@2x"
    m="$MASTER"; [ "$px" -lt 64 ] && m="$SMALL"
    case "$VARIANT" in
      [bg][0-9]) ic_render "$m" "$SET/$name.png" "$px" ;;
      *) "$R" "$m" "$SET/$name.png" "$px" ;;
    esac
  done
done
iconutil -c icns -o "$TMP/vmmate.icns" "$SET"

mkdir -p "$OUT"
rm -rf "$OUT/vmmate.iconset"; cp -R "$SET" "$OUT/vmmate.iconset"
cp "$TMP/vmmate.icns" "$OUT/vmmate.icns"
rm -f "$OUT/Assets.car"
case "$VARIANT" in
  [bg][0-9])
    # The Liquid Glass icon: actool compiles the .icon (named vmmate, so CFBundleIconName=vmmate)
    # into Assets.car; its own .icns output is not used (ours has the small-size master).
    mkdir -p "$TMP/car"; cp -R "$MASTER" "$TMP/car/vmmate.icon"
    xcrun actool "$TMP/car/vmmate.icon" --compile "$TMP/car" --platform macosx \
      --minimum-deployment-target 27.0 --app-icon vmmate \
      --output-partial-info-plist "$TMP/car/partial.plist" --errors >/dev/null
    cp "$TMP/car/Assets.car" "$OUT/Assets.car"
    MB="$BVM/$VARIANT-menubar.svg"; cp "$BVM/$VARIANT-menubar.txt" "$OUT/menubar-mark.txt" ;;
  *)
    # The flat variants have no Assets.car; the menu-bar mark is variant A's window face.
    MB="$SRC/menubar-template.svg"; cp "$SRC/menubar-mark-a.txt" "$OUT/menubar-mark.txt" ;;
esac
"$R" "$MB" "$OUT/menubar-template.png" 18
"$R" "$MB" "$OUT/menubar-template@2x.png" 36
"$R" "$MB" "$OUT/menubar-template@3x.png" 54
"$R" "$SRC/dmg-background.svg" "$OUT/dmg-background.png" 640 400
"$R" "$SRC/dmg-background.svg" "$OUT/dmg-background@2x.png" 1280 800

# Previews for every variant: the 512 px icon with its 64/32/16 px renderings beside it.
for v in a b c; do
  case "$v" in
    a) m="$SRC/a-mate-window.svg"; s="$SRC/a-mate-window-small.svg" ;;
    b) m="$SRC/b-v-panes.svg"; s="$m" ;;
    c) m="$SRC/c-twin-windows.svg"; s="$m" ;;
  esac
  "$R" "$m" "$TMP/p512.png" 512
  "$R" "$m" "$TMP/p64.png" 64
  "$R" "$s" "$TMP/p32.png" 32
  "$R" "$s" "$TMP/p16.png" 16
  python3 -I - "$TMP" "$PREV/preview-$v.png" <<'PY' || cp "$TMP/p512.png" "$PREV/preview-$v.png"
import sys
from PIL import Image
t, out = sys.argv[1:3]
big = Image.open(f"{t}/p512.png")
sheet = Image.new("RGBA", (512 + 24 + 64 + 24, 512), (246, 245, 255, 255))
sheet.alpha_composite(big, (0, 0))
y = 40
for n in (64, 32, 16):
    im = Image.open(f"{t}/p{n}.png")
    sheet.alpha_composite(im, (536 + (64 - n) // 2, y))
    y += n + 40
sheet.save(out)
PY
done
# The B "VM" iterations: previews and the comparison sheet (needs Xcode; skipped without it).
if [ -x "$ICTOOL" ] && python3 -I -c "import PIL" 2>/dev/null; then
  for v in b1 b2 b3 g1 g2 g3; do
    d="$TMP/sheet/$v"; mkdir -p "$d"
    for px in 16 32 64 128 256 512; do
      m="$BVM/$v.icon"; [ "$px" -lt 64 ] && m="$BVM/$v-small.icon"
      ic_render "$m" "$d/d$px.png" "$px" Default
      ic_render "$m" "$d/k$px.png" "$px" Dark
    done
    for r in Default Dark TintedLight TintedDark ClearLight ClearDark; do
      ic_render "$BVM/$v.icon" "$d/r-$r.png" 128 "$r"
    done
    "$R" "$BVM/$v-menubar.svg" "$d/mb18.png" 18
    "$R" "$BVM/$v-menubar.svg" "$d/mb36.png" 36
  done
  python3 -I "$ROOT/scripts/icon-sheet.py" "$TMP/sheet" "$PREV/iter-b-sheet.png" "$PREV" "$ICON" b1 b2 b3
  # The grayscale round, with b1 first for comparison.
  python3 -I "$ROOT/scripts/icon-sheet.py" "$TMP/sheet" "$PREV/iter-g-sheet.png" "$PREV" "$ICON" b1 g1 g2 g3
else
  echo "build-icons.sh: no Icon Composer / Pillow: B previews and iter-b-sheet.png not rendered" >&2
fi
echo "icons: $VARIANT -> $OUT ($(du -sh "$OUT/vmmate.icns" | cut -f1) icns); previews in $PREV"
