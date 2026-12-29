#!/usr/bin/env python3
"""big.py <dir> [files] [per-component]: the timed uninstall's MSI source (README.md).

Writes <dir>/big.wxs and <dir>/payload/fNNNNN.dll: tiny PE images with a version resource (1.2.3.4), in
components of <per-component> files under ProgramFiles64Folder/VmmBig, default 19252 files (LibreOffice's count) in
components of 100. build.sh turns it into big.msi and gives every File row the version 1.2.3.4, so an uninstall with
the switch on runs every rule, the version read included, for every file (sole owner: all are deleted).
"""
import os
import struct
import sys

out = sys.argv[1]
n = int(sys.argv[2]) if len(sys.argv) > 2 else 19252
per = int(sys.argv[3]) if len(sys.argv) > 3 else 100


def synth_pe(ms, ls):
    """crates/vmmate-msiref/src/pe.rs synth_pe(true, AMD64, ms, ls), byte for byte."""
    v = bytearray(0x400)
    v[0:2] = b"MZ"
    v[0x3c:0x40] = struct.pack("<I", 0x80)
    v[0x80:0x84] = b"PE\0\0"
    v[0x84:0x86] = struct.pack("<H", 0x8664)
    v[0x86:0x88] = struct.pack("<H", 1)
    v[0x94:0x96] = struct.pack("<H", 240)
    opt = 0x98
    v[opt:opt + 2] = struct.pack("<H", 0x20b)
    v[opt + 108:opt + 112] = struct.pack("<I", 16)
    rva = 0x2000
    v[opt + 112 + 16:opt + 112 + 20] = struct.pack("<I", rva)
    sec = opt + 240
    v[sec:sec + 5] = b".rsrc"
    rsrc = bytearray(0x60)
    rsrc[14:16] = struct.pack("<H", 1)
    rsrc[16:24] = struct.pack("<II", 16, 0x80000018)
    rsrc[0x18 + 14:0x18 + 16] = struct.pack("<H", 1)
    rsrc[0x28:0x30] = struct.pack("<II", 1, 0x80000030)
    rsrc[0x30 + 14:0x30 + 16] = struct.pack("<H", 1)
    rsrc[0x40:0x48] = struct.pack("<II", 0x409, 0x48)
    info = bytearray(struct.pack("<HHH", 0, 52, 0)) + "VS_VERSION_INFO\0".encode("utf-16-le")
    while len(info) % 4:
        info.append(0)
    for d in (0xFEEF04BD, 0x10000, ms, ls, ms, ls, 0x3f, 0, 4, 2, 0, 0, 0):
        info += struct.pack("<I", d)
    info[0:2] = struct.pack("<H", len(info))
    rsrc[0x48:0x50] = struct.pack("<II", rva + 0x60, len(info))
    rsrc += info
    v[sec + 8:sec + 24] = struct.pack("<IIII", len(rsrc), rva, len(rsrc), 0x200)
    return bytes(v[:0x200] + rsrc)


img = synth_pe(1 << 16 | 2, 3 << 16 | 4)
os.makedirs(f"{out}/payload", exist_ok=True)
comps = []
for c in range(0, n, per):
    files = []
    for i in range(c, min(c + per, n)):
        with open(f"{out}/payload/f{i:05d}.dll", "wb") as f:
            f.write(img)
        files.append(f'          <File Id="F{i:05d}" Name="f{i:05d}.dll" Source="payload/f{i:05d}.dll"{" KeyPath=\"yes\"" if i == c else ""}/>')
    comps.append(f'        <Component Id="C{c:05d}" Guid="{{4B1C0000-0000-4000-8000-{c:012d}}}" Win64="yes">\n'
                 + "\n".join(files) + "\n        </Component>")
refs = "\n".join(f'      <ComponentRef Id="C{c:05d}"/>' for c in range(0, n, per))
with open(f"{out}/big.wxs", "w") as f:
    f.write(f'''<?xml version="1.0" encoding="utf-8"?>
<Wix xmlns="http://schemas.microsoft.com/wix/2006/wi">
  <Product Id="{{4B1C0000-0000-4000-8000-000000019252}}" Name="VmmProbeBig" Language="1033" Version="1.0.0" Manufacturer="vmmate" UpgradeCode="{{4B1C0001-0000-4000-8000-000000019252}}">
    <Package InstallerVersion="200" Compressed="yes" Platform="x64" InstallScope="perMachine"/>
    <Media Id="1" Cabinet="p.cab" EmbedCab="yes"/>
    <Directory Id="TARGETDIR" Name="SourceDir">
      <Directory Id="ProgramFiles64Folder">
        <Directory Id="BIG" Name="VmmBig">
{chr(10).join(comps)}
        </Directory>
      </Directory>
    </Directory>
    <Feature Id="Main" Level="1">
{refs}
    </Feature>
  </Product>
</Wix>
''')
print(f"{n} files in {len(comps)} components")
