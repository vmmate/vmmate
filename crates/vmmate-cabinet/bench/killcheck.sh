#!/bin/bash
# day-1 kill check: Wine 9.0 cabinet.dll (FDICopy, in-memory callbacks, PE x86_64 under wine64) and
# Wine 11.18's LZXfdi_decomp compiled natively (gcc -O2, no checksums) vs vmmate-cabinet, one thread.
# A record of the 6 Nov run (killcheck-20261106.log): KC_DIR is the lane's scratch directory with
# cabs/, harness/winecab.exe (bench/winecab.c), harness/winelzx (Wine's LZX C, LGPL, never committed),
# wpfx/ and target/. CABS="a b" picks cabinets, DUMP=1 adds the byte comparison.
KC_DIR=${KC_DIR:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/cab-decode}
export WINEDEBUG=-all WINEPREFIX=$KC_DIR/wpfx
B=$KC_DIR/target/release/examples/cabbench
N=$KC_DIR/harness/winelzx
cd $KC_DIR/cabs
for c in ${CABS:-inkscape libreoffice}; do
  for i in 1 2 3; do wine64 ../harness/winecab.exe $c.cab | tr -d '\r'; TIMEFORMAT="native-wine-11.18-gcc-O2 $c: %R s"; time $N $c.cab >/dev/null; $B $c.cab; done
  if [ -n "$DUMP" ]; then
    wine64 ../harness/winecab.exe $c.cab "Z:${KC_DIR//\//\\}\\dumps\\$c.wine" >/dev/null
    $B $c.cab ../dumps/$c.rust >/dev/null
    cmp ../dumps/$c.wine ../dumps/$c.rust && echo "$c IDENTICAL $(sha256sum < ../dumps/$c.rust)"
    rm -f ../dumps/$c.wine ../dumps/$c.rust
  fi
done
echo DONE
