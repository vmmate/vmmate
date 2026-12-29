#!/bin/bash
# Seeds for vmmate-pe's fuzz targets: small mingw PEs with what the controller and the planner read
# (VERSIONINFO, two icon groups with PNG and DIB images, imports, delay imports, exports with a
# forwarder and an ordinal-only export, relocations, TLS), x86_64 and i686, each under 64 KB.
# GNU ld links delay-load thunks (dlltool -y) but leaves data directory 13 empty, so
# set-delay-dir.py points it at the descriptor. Needs mingw-w64 (gcc, windres, dlltool) and python3. Writes seeds/pe/*; deterministic apart from
# the linker's timestamp (--no-insert-timestamp keeps it 0).
#   seeds/gen-pe-seeds.sh
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out=$here/pe
w=$(mktemp -d)
trap 'rm -rf "$w"' EXIT
mkdir -p "$out"
python3 -I - "$w" <<'PY'
import struct, sys, zlib
w = sys.argv[1]
def png(n):
    rows = b"".join(b"\0" + b"".join(bytes([(x * 16) & 255, (y * 16) & 255, 128, 255 if (x + y) % 3 else 0]) for x in range(n)) for y in range(n))
    def chunk(t, d):
        return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", n, n, 8, 6, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b"")
def dib32(n):
    hdr = struct.pack("<IiiHHIIiiII", 40, n, 2 * n, 1, 32, 0, 0, 0, 0, 0, 0)
    px = b"".join(bytes([x * 8 & 255, y * 8 & 255, 200, 255]) for y in range(n) for x in range(n))
    mask = b"\0" * (((n + 31) // 32) * 4 * n)
    return hdr + px + mask
def dib4(n):
    hdr = struct.pack("<IiiHHIIiiII", 40, n, 2 * n, 1, 4, 0, 0, 0, 0, 16, 0)
    pal = b"".join(bytes([i * 16, 255 - i * 16, i * 8, 0]) for i in range(16))
    stride = ((n * 4 + 31) // 32) * 4
    px = b"".join(bytes(((x * 2 + y) & 15) << 4 | ((x * 2 + 1 + y) & 15) for x in range(stride)) for y in range(n))
    mask = b"\xaa" * (((n + 31) // 32) * 4 * n)
    return hdr + pal + px + mask
def ico(imgs):
    d = struct.pack("<HHH", 0, 1, len(imgs))
    off = 6 + 16 * len(imgs)
    body = b""
    for n, bpp, b in imgs:
        d += struct.pack("<BBBBHHII", n % 256, n % 256, 16 if bpp == 4 else 0, 0, 1, bpp, len(b), off)
        off += len(b)
        body += b
    return d + body
open(f"{w}/a.ico", "wb").write(ico([(16, 32, png(16)), (32, 32, dib32(32))]))
open(f"{w}/b.ico", "wb").write(ico([(16, 4, dib4(16))]))
PY
cat > "$w/r.rc" <<'RC'
#include <winver.h>
1 ICON "a.ico"
7 ICON "b.ico"
1 VERSIONINFO
FILEVERSION 1,2,3,4
PRODUCTVERSION 1,2,3,4
FILEFLAGSMASK 0x3f
FILEOS 0x40004
FILETYPE 1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "Fuzz Seeds Ltd"
      VALUE "FileDescription", "vmmate-pe seed"
      VALUE "FileVersion", "1.2.3.4"
      VALUE "OriginalFilename", "seed.exe"
      VALUE "ProductName", "Seed Product"
      VALUE "ProductVersion", "1.2"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
RC
cat > "$w/app.c" <<'C'
#include <windows.h>
__declspec(dllimport) int seed_add(int, int);
static void NTAPI tls_cb(PVOID h, DWORD r, PVOID p) { (void)h; (void)r; (void)p; }
PIMAGE_TLS_CALLBACK seed_tls_cb __attribute__((section(".CRT$XLB"))) = tls_cb;
static __thread int tls_counter;
int main(void) {
  DWORD n = GetFileVersionInfoSizeW(L"x", NULL);
  tls_counter++;
  return seed_add((int)n, tls_counter) + (int)GetTickCount() + MessageBeep(0);
}
C
cat > "$w/dll.c" <<'C'
#include <windows.h>
__declspec(dllexport) int seed_add(int a, int b) { return a + b; }
__declspec(dllexport) int seed_data = 7;
int seed_by_ordinal(void) { return 3; }
BOOL WINAPI DllMain(HINSTANCE h, DWORD r, LPVOID p) { (void)h; (void)r; (void)p; return TRUE; }
C
cat > "$w/dll.def" <<'DEF'
LIBRARY seed.dll
EXPORTS
  seed_add
  seed_data DATA
  seed_by_ordinal @40 NONAME
  SeedTick = kernel32.GetTickCount
DEF
printf 'LIBRARY version.dll\nEXPORTS\n  GetFileVersionInfoSizeW\n' > "$w/version-x86_64.def"
printf 'LIBRARY version.dll\nEXPORTS\n  GetFileVersionInfoSizeW@8\n' > "$w/version-i686.def"
for arch in x86_64 i686; do
  cc=$arch-w64-mingw32-gcc
  ( cd "$w"
    $arch-w64-mingw32-windres -O coff r.rc -o r-$arch.o
    $arch-w64-mingw32-dlltool -k -d version-$arch.def -y libversion-delay-$arch.a
    $cc -Os -s -shared -o seed-$arch.dll dll.c dll.def r-$arch.o -Wl,--no-insert-timestamp,--out-implib,libseed-$arch.a
    $cc -Os -s -o app-$arch.exe app.c r-$arch.o libseed-$arch.a libversion-delay-$arch.a -luser32 \
      -Wl,--no-insert-timestamp,--dynamicbase )
  python3 -I "$here/set-delay-dir.py" "$w/app-$arch.exe"
  cp "$w/app-$arch.exe" "$w/seed-$arch.dll" "$out/"
done
ls -l "$out"
