#!/usr/bin/env bash
# build.sh: the MSI1 Linux probe's inputs (stock Wine 9 on Ubuntu 24.04, no vmmate engine; README.md).
#   1. Wine 9.0's msi.dll for x86_64 with the vmmate-msiref glue (glue.py), its builtin marker cleared so it loads
#      as a native override;
#   2. the x86_64 vmmate_msiref.dll (cargo rustc --crate-type cdylib);
#   3. the four probe MSIs (wixl; c and d get SharedDllRefCount with msibuild) and big.msi for timed.sh.
# Work dir: $MSIREF_PROBE (default ${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/msiref-probe). Needs wine64-tools' build deps, mingw-w64, msitools, wixl.
set -euo pipefail
H=$(cd "$(dirname "$0")" && pwd)
R=$(cd "$H/../../.." && pwd)
W=${MSIREF_PROBE:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/msiref-probe}
SHA=7cfd090a5395f5b76d95bb5defac8a312c8de4c070c1163b8b58da38330ca6ee
mkdir -p "$W" && cd "$W"
[ -f wine-9.0.tar.xz ] || curl -sfL -o wine-9.0.tar.xz https://dl.winehq.org/wine/source/9.0/wine-9.0.tar.xz
echo "$SHA  wine-9.0.tar.xz" | sha256sum -c - >/dev/null
[ -d wine-9.0 ] || tar xf wine-9.0.tar.xz
python3 -I "$H/glue.py" wine-9.0/dlls/msi/files.c
mkdir -p b64 && cd b64
[ -f Makefile ] || ../wine-9.0/configure --enable-win64 --without-x --without-freetype --without-gstreamer --without-pulse \
  --without-alsa --without-cups --without-sane --without-gphoto --without-v4l2 --without-wayland --without-vulkan \
  --without-opencl --without-pcap --without-usb --without-krb5 --without-netapi --without-gssapi --without-dbus \
  --without-capi --without-osmesa --without-opengl --without-unwind >../configure.log 2>&1
make -j"$(nproc)" dlls/msi/x86_64-windows/msi.dll >../make.log 2>&1
cd ..
python3 -I - "$W/b64/dlls/msi/x86_64-windows/msi.dll" "$W/msi-glue-native.dll" <<'EOF'
import sys
d = bytearray(open(sys.argv[1], "rb").read())
i = d.find(b"Wine builtin DLL")
assert i >= 0
d[i:i + 16] = bytes(16)
open(sys.argv[2], "wb").write(d)
EOF
(cd "$R" && CARGO_TARGET_DIR=$W/target cargo rustc -q -p vmmate-msiref --target x86_64-pc-windows-gnu --release --crate-type cdylib)
cp "$W/target/x86_64-pc-windows-gnu/release/vmmate_msiref.dll" "$W/vmmate_msiref.dll"
echo "probe A file" >shared-A.dll; cp shared-A.dll shared-C.dll
echo "probe B file (newer owner)" >shared-B.dll; cp shared-B.dll shared-D.dll
for x in a b c d; do wixl -a x64 -o $x.msi "$H/$x.wxs" 2>/dev/null; done
for x in c d; do
  msiinfo export $x.msi Component >Component.idt
  sed -i 's/\t256\t\t/\t264\t\t/' Component.idt
  msibuild $x.msi -i Component.idt
done
rm -f Component.idt
# the timed uninstall's MSI (timed.sh): 19 252 versioned files, every File row at version 1.2.3.4
rm -rf big && mkdir big && python3 -I "$H/big.py" big
(cd big && wixl -a x64 -o ../big.msi big.wxs 2>/dev/null)
msiinfo export big.msi File >File.idt
awk -F'\t' 'BEGIN{OFS="\t"} NR>3{$5="1.2.3.4"} {print}' File.idt >File2.idt
msibuild big.msi -i File2.idt
rm -f File.idt File2.idt
sha256sum msi-glue-native.dll vmmate_msiref.dll
