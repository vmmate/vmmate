#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Builds the nettle and GnuTLS that engine/build-arm64.sh's deps step bundles with VMM_OWN_CRYPTO=1
# in place of Homebrew's bottles of the same releases, so that Schannel TLS,
# bcrypt and crypt32 run GnuTLS's ARMv8 AES-GCM, SHA-512 and HMAC code on macOS.
#
#   engine/crypto/build.sh <out-dir>
#
# Output: <out-dir>/lib/{libnettle.8,libhogweed.6,libgnutls.30}.dylib (install names under
# <out-dir>/lib, which the deps step renames to @rpath/<leaf>). They link Homebrew's arm64 gmp,
# p11-kit, libidn2, libunistring, libtasn1 and libintl, the files engine/deps-arm64.sha256 pins.
# A second run with the same script, patch, pins, compiler and Homebrew kegs reuses <out-dir> (<out-dir>/STAMP).
#
# Why (BLD1-D; read Homebrew's bottles with scripts/macho_insn.py):
# - nettle 3.10.2: Homebrew's default configure is a fat build whose ARMv8 AES, GHASH (PMULL),
#   SHA-1 and SHA-256 code is compiled in and selected at run time; fat-arm64.c reads
#   hw.optional.arm.FEAT_* with sysctlbyname on Apple systems (nettle 3.10 NEWS). M1 is the floor,
#   so we compile those paths in unconditionally instead (--disable-fat --enable-arm64-crypto): the
#   same instructions, called directly, with no detection to fail. nettle has no arm64 SHA-512 code.
# - GnuTLS 3.8.12 compiles its ARMv8 code in on macOS but detects CPU features only through
#   getauxval, elf_aux_info or OpenBSD's sysctl, so on macOS it registers none of it (and SHA-384/512
#   run nettle's C code). engine/crypto/gnutls-aarch64-apple-caps.patch sets the M1 features.
# - Every other configure flag is Homebrew's (formula gnutls.rb: --disable-libdane, --with-p11-kit,
#   --disable-heartbeat-support, its sysconfdir and trust store file), so the libraries link the same
#   closure and behave like the bottles; the rest only switch off what the engine does not bundle.
#
# Sources: the projects' release tarballs, sha256-pinned below and cached in ~/.vmmate/cache/deps
# (downloaded once when missing; signatures checked when the pins were taken: nettle by Niels Möller
# 343C2FF0FBEE5EC2EDBEF399F3599FF828C67298, GnuTLS by Zoltan Fridrich 5D46CB0F763405A7053556F47A75A648B3F9220C).
# Toolchain: Apple clang, Homebrew pkgconf and m4 (nettle), the floor from engine/macos-floor.sh.
# Heavy builds take the host lock: scripts/with-lock.sh heavy-build ...
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/../../scripts/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/../macos-floor.sh"  # minos = the macOS floor (release-v1 R0)
OUT=$(mkdir -p "${1:?out dir}" && cd "$1" && pwd -P)  # real path: the install names and the deps step's closure
CACHE="$HOME/.vmmate/cache/deps"
BREW=/opt/homebrew/opt
NETTLE=nettle-3.10.2
NETTLE_SHA256=fe9ff51cb1f2abb5e65a6b8c10a92da0ab5ab6eaf26e7fc2b675c45f1fb519b5
NETTLE_URLS="https://ftp.gnu.org/gnu/nettle/$NETTLE.tar.gz https://mirrors.kernel.org/gnu/nettle/$NETTLE.tar.gz"
GNUTLS=gnutls-3.8.12
GNUTLS_SHA256=a7b341421bfd459acf7a374ca4af3b9e06608dcd7bd792b2bf470bea012b8e51
GNUTLS_URLS="https://www.gnupg.org/ftp/gcrypt/gnutls/v3.8/$GNUTLS.tar.xz https://www.mirrorservice.org/sites/ftp.gnupg.org/gcrypt/gnutls/v3.8/$GNUTLS.tar.xz"
PATCH="$HERE/gnutls-aarch64-apple-caps.patch"
# The stamp also names the compiler and the Homebrew kegs the libraries link (a new keg or Xcode rebuilds).
deps=$(for d in gmp p11-kit libidn2 libunistring libtasn1 gettext; do (cd "$BREW/$d" 2>/dev/null && pwd -P); done | tr '\n' ' ')
stamp="$(shasum -a 256 "$0" "$PATCH" | cut -c1-64 | tr '\n' ' ')$NETTLE_SHA256 $GNUTLS_SHA256 $MACOS_FLOOR $deps$(/usr/bin/clang --version 2>/dev/null | head -1)"
if [ "$(cat "$OUT/STAMP" 2>/dev/null)" = "$stamp" ]; then
  echo "crypto: reusing $OUT/lib (same script, patch and pins)"; exit 0
fi

fetch() {  # <sha256> <url>...: the cached tarball's path, downloaded first (from the first URL that answers)
  local sha=$1 f u
  shift
  f="$CACHE/$(basename "$1")"
  if [ ! -f "$f" ]; then
    mkdir -p "$CACHE"
    for u in "$@"; do curl -fsSL --retry 2 -o "$f.part" "$u" >&2 && mv "$f.part" "$f" && break; done
  fi
  echo "$sha  $f" | shasum -a 256 -c --quiet - >&2 || { echo "sha256 mismatch or download failed: $f" >&2; return 1; }
  echo "$f"
}
# shellcheck disable=SC2086  # the URL lists split on spaces
nettle_tar=$(fetch "$NETTLE_SHA256" $NETTLE_URLS)
# shellcheck disable=SC2086
gnutls_tar=$(fetch "$GNUTLS_SHA256" $GNUTLS_URLS)
for d in gmp p11-kit libidn2 libunistring libtasn1 gettext; do
  [ -d "$BREW/$d/lib" ] || { echo "missing Homebrew $d (the bundled closure links it)" >&2; exit 1; }
done
command -v pkg-config >/dev/null || { echo "missing pkg-config (brew install pkgconf)" >&2; exit 1; }

W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
rm -rf "$OUT/lib" "$OUT/include" "$OUT/bin" "$OUT/share" "$OUT/STAMP"
tar -xzf "$nettle_tar" -C "$W"
tar -xJf "$gnutls_tar" -C "$W"
export CC=/usr/bin/clang

(cd "$W/$NETTLE" && ./configure --prefix="$OUT" --disable-fat --enable-arm64-crypto --enable-shared \
   --disable-static --disable-documentation --disable-openssl \
   CPPFLAGS="-I$BREW/gmp/include" LDFLAGS="-L$BREW/gmp/lib" > configure.log 2>&1) \
  || { tail -20 "$W/$NETTLE/configure.log" >&2; echo "nettle configure failed" >&2; exit 1; }
grep -q '^  Assembly files: *arm64/crypto arm64$' "$W/$NETTLE/configure.log" \
  || { grep 'Assembly files' "$W/$NETTLE/configure.log" >&2; echo "nettle did not take arm64/crypto" >&2; exit 1; }
make -C "$W/$NETTLE" -j"${MAKE_JOBS:-4}" > "$W/nettle-make.log" 2>&1 || { tail -20 "$W/nettle-make.log" >&2; exit 1; }
make -C "$W/$NETTLE" install > /dev/null
# nettle's own testsuite (about a minute): AES, GCM, SHA-1 and SHA-256 vectors through the ARMv8 code
make -C "$W/$NETTLE" -j"${MAKE_JOBS:-4}" check > "$W/nettle-check.log" 2>&1 \
  || { grep -E '^FAIL|failed' "$W/nettle-check.log" >&2; echo "nettle make check failed" >&2; exit 1; }

(cd "$W/$GNUTLS" && patch -p1 < "$PATCH" > /dev/null)
# pkg-config sees our nettle and only the Homebrew packages of the closure (never Homebrew's nettle)
export PKG_CONFIG_LIBDIR="$OUT/lib/pkgconfig:$BREW/p11-kit/lib/pkgconfig:$BREW/libidn2/lib/pkgconfig:$BREW/libtasn1/lib/pkgconfig"
export PKG_CONFIG_PATH=
(cd "$W/$GNUTLS" && ./configure --prefix="$OUT" --sysconfdir=/opt/homebrew/etc \
   --with-default-trust-store-file=/opt/homebrew/etc/gnutls/cert.pem --with-p11-kit \
   --disable-libdane --disable-heartbeat-support --disable-static --disable-doc --disable-tools \
   --disable-tests --disable-cxx --without-brotli --without-zstd --without-tpm2 --without-tpm \
   --without-leancrypto --with-libintl-prefix="$BREW/gettext" \
   GMP_CFLAGS="-I$BREW/gmp/include" GMP_LIBS="-L$BREW/gmp/lib -lgmp" \
   CPPFLAGS="-I$BREW/libunistring/include" LDFLAGS="-L$BREW/libunistring/lib" > configure.log 2>&1) \
  || { tail -20 "$W/$GNUTLS/configure.log" >&2; echo "GnuTLS configure failed" >&2; exit 1; }
grep -q 'Hardware accel: *aarch64' "$W/$GNUTLS/configure.log" \
  || { grep -i 'hardware accel' "$W/$GNUTLS/configure.log" >&2; echo "GnuTLS did not enable its aarch64 code" >&2; exit 1; }
make -C "$W/$GNUTLS" -j"${MAKE_JOBS:-4}" > "$W/gnutls-make.log" 2>&1 || { tail -20 "$W/gnutls-make.log" >&2; exit 1; }
make -C "$W/$GNUTLS" install > /dev/null

# GnuTLS must link our nettle and hogweed, and nothing outside our lib, Homebrew's opt and the system
for f in "$OUT/lib/libgnutls.30.dylib" "$OUT/lib/libhogweed.6.dylib" "$OUT/lib/libnettle.8.dylib"; do
  for dep in $(otool -L "$f" | tail -n +2 | awk '{print $1}'); do
    case "$dep" in
      "$OUT"/lib/*|/usr/lib/*|/System/Library/*) ;;
      "$BREW"/nettle/*) echo "$f links Homebrew's nettle ($dep)" >&2; exit 1 ;;
      "$BREW"/*) ;;
      *) echo "$f links $dep" >&2; exit 1 ;;
    esac
  done
done
# GnuTLS's known-answer self-tests for every cipher, digest and MAC, through the implementations it
# registered, which must include all four ARMv8 groups (its debug log names them)
cat > "$W/selftest.c" <<'EOF'
#include <gnutls/gnutls.h>
#include <gnutls/self-test.h>
int main(void)
{
	if (gnutls_global_init() < 0)
		return 2;
	return gnutls_cipher_self_test(GNUTLS_SELF_TEST_FLAG_ALL, 0) < 0 ||
	       gnutls_digest_self_test(GNUTLS_SELF_TEST_FLAG_ALL, 0) < 0 ||
	       gnutls_mac_self_test(GNUTLS_SELF_TEST_FLAG_ALL, 0) < 0;
}
EOF
"$CC" -I"$OUT/include" "$W/selftest.c" -L"$OUT/lib" -lgnutls -o "$W/selftest"
env -u GNUTLS_CPUID_OVERRIDE GNUTLS_DEBUG_LEVEL=2 "$W/selftest" 2> "$W/selftest.log" \
  || { tail -20 "$W/selftest.log" >&2; echo "GnuTLS self-tests failed" >&2; exit 1; }
for f in SHA1 SHA2 AES PMULL; do
  grep -q "Aarch64 $f was detected" "$W/selftest.log" || { echo "GnuTLS did not register its ARMv8 $f code" >&2; exit 1; }
done
python3 -I "$HERE/../../scripts/macho_insn.py" "$OUT/lib/libnettle.8.dylib" "$OUT/lib/libhogweed.6.dylib" "$OUT/lib/libgnutls.30.dylib"
echo "$stamp" > "$OUT/STAMP"
echo "built: $OUT/lib/{libnettle.8,libhogweed.6,libgnutls.30}.dylib"
