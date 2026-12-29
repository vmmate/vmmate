#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Fetch and verify the pinned libMoltenVK.dylib required by engine/build-arm64.sh's deps step
# (VMM_VULKAN=1). Downloads Gcenx's pinned Wine Devel 11.18 macOS archive, verifies the archive
# SHA-256 before unpacking, extracts only the member ending in /lib/libMoltenVK.dylib, verifies
# the extracted dylib against engine/deps.sha256, and installs it atomically at:
#   $HOME/.vmmate/cache/deps/libMoltenVK-<first 16 hex chars of pin>.dylib
#
# Usage:
#   engine/fetch-moltenvk.sh              download (if missing/wrong), verify, install atomically
#   engine/fetch-moltenvk.sh --self-test  run offline self-tests using local fixtures only
set -euo pipefail
hg="$(dirname "${BASH_SOURCE[0]}")/../scripts/home-guard.sh"; [ ! -f "$hg" ] || . "$hg"  # never a second, empty ~/.vmmate

ENGINE_DIR=$(cd "$(dirname "$0")" && pwd)
PINS_FILE="$ENGINE_DIR/deps.sha256"

ARCHIVE_URL="https://github.com/Gcenx/macOS_Wine_builds/releases/download/11.18/wine-devel-11.18-macos-x64.tar.xz"
ARCHIVE_SHA="aa0ea4c82e636ae7bca2076387cb0a5affa26509ad13f119ecd0d62bd7ba6f82"

# Replace $HOME prefix/occurrences with ~ so error logs never expose the current user's path.
redact_home() {
  local s=$1 h=${HOME:-}
  if [ -n "$h" ] && [ "$h" != "/" ]; then
    h="${h%/}"
    s="${s//$h/~}"
  fi
  printf '%s' "$s"
}

die() {
  printf 'fetch-moltenvk.sh: %s\n' "$(redact_home "$*")" >&2
  exit 1
}

sha256_of() {
  shasum -a 256 < "$1" | awk '{print $1}'
}

is_hex64() {
  [ "${#1}" -eq 64 ] || return 1
  case "$1" in
    *[!0-9a-f]*) return 1 ;;
  esac
  return 0
}

read_moltenvk_pin() {
  local pins_path=$1 pin count
  [ -f "$pins_path" ] && [ ! -L "$pins_path" ] || die "missing pins file: $pins_path"
  count=$(awk '/^[^#]/ && $2 == "libMoltenVK.dylib" { c++ } END { print c + 0 }' "$pins_path")
  [ "$count" -eq 1 ] || die "expected exactly 1 libMoltenVK.dylib row in $pins_path (found $count)"
  pin=$(awk '/^[^#]/ && $2 == "libMoltenVK.dylib" { print $1 }' "$pins_path")
  is_hex64 "$pin" || die "invalid sha256 for libMoltenVK.dylib in $pins_path"
  printf '%s\n' "$pin"
}

# Verify archive SHA-256, extract only the single regular member ending /lib/libMoltenVK.dylib,
# verify its SHA-256 against the pin, and atomically install it to $dest.
install_from_archive() {
  local archive=$1 want_arch_sha=$2 want_dylib_sha=$3 dest=$4
  local got_arch_sha dest_dir py_err rc

  [ -f "$archive" ] && [ ! -L "$archive" ] || die "archive is not a regular file: $archive"
  got_arch_sha=$(sha256_of "$archive")
  if [ "$got_arch_sha" != "$want_arch_sha" ]; then
    die "archive sha256 mismatch before unpack (got $got_arch_sha, expected $want_arch_sha)"
  fi

  dest_dir=$(dirname "$dest")
  if [ -L "$dest_dir" ]; then
    die "destination directory must not be a symlink: $dest_dir"
  fi
  mkdir -p "$dest_dir"
  if [ -L "$dest" ]; then
    die "refusing to overwrite symlink destination: $dest"
  fi

  rc=0
  py_err=$(python3 -I - "$archive" "$want_dylib_sha" "$dest" 2>&1 <<'PY'
import hashlib
import os
import stat
import sys
import tarfile
import tempfile

archive_path, want_sha, dest_path = sys.argv[1:4]
dest_dir = os.path.dirname(os.path.abspath(dest_path))

def is_safe_member(name):
    if not name or "\x00" in name or "\\" in name or name.startswith("/"):
        return False
    norm = name[2:] if name.startswith("./") else name
    parts = [p for p in norm.split("/") if p]
    if not parts or any(p in (".", "..") for p in parts):
        return False
    return True

matched = []
tmp_path = None
try:
    with tarfile.open(archive_path, mode="r:xz") as tf:
        for m in tf:
            name = m.name
            norm = name[2:] if name.startswith("./") else name
            if not norm.endswith("/lib/libMoltenVK.dylib"):
                continue
            if not is_safe_member(name):
                sys.stderr.write("unsafe archive member path\n")
                sys.exit(1)
            if not m.isreg():
                sys.stderr.write("matching libMoltenVK.dylib member is not a regular file\n")
                sys.exit(1)
            matched.append(name)
            if len(matched) > 1:
                sys.stderr.write("archive contains multiple /lib/libMoltenVK.dylib members\n")
                sys.exit(1)
            src = tf.extractfile(m)
            if src is None:
                sys.stderr.write("failed to read libMoltenVK.dylib from archive\n")
                sys.exit(1)
            fd, tmp_path = tempfile.mkstemp(prefix=".libMoltenVK.", suffix=".tmp", dir=dest_dir)
            h = hashlib.sha256()
            nbytes = 0
            try:
                with os.fdopen(fd, "wb") as out:
                    while True:
                        chunk = src.read(1024 * 1024)
                        if not chunk:
                            break
                        h.update(chunk)
                        out.write(chunk)
                        nbytes += len(chunk)
                    out.flush()
                    os.fsync(out.fileno())
            except BaseException:
                raise
            if nbytes != m.size:
                sys.stderr.write("truncated libMoltenVK.dylib tar member\n")
                sys.exit(1)
            got_sha = h.hexdigest()
            if got_sha != want_sha:
                sys.stderr.write(
                    "extracted libMoltenVK.dylib sha256 mismatch (got {}, expected {})\n".format(
                        got_sha, want_sha
                    )
                )
                sys.exit(1)
    if len(matched) != 1 or tmp_path is None:
        sys.stderr.write("archive does not contain a member ending in /lib/libMoltenVK.dylib\n")
        sys.exit(1)
    if os.path.lexists(dest_path):
        st = os.lstat(dest_path)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
            sys.stderr.write("refusing to replace non-regular destination file\n")
            sys.exit(1)
    os.chmod(tmp_path, 0o644)
    os.replace(tmp_path, dest_path)
    tmp_path = None
except SystemExit:
    if tmp_path:
        try:
            os.unlink(tmp_path)
        except OSError:
            pass
    raise
except Exception as exc:
    if tmp_path:
        try:
            os.unlink(tmp_path)
        except OSError:
            pass
    sys.stderr.write("unpack failed: {}\n".format(exc))
    sys.exit(1)
PY
  ) || rc=$?
  if [ "$rc" -ne 0 ]; then
    die "${py_err:-failed to extract libMoltenVK.dylib}"
  fi
}

fetch_and_install() {
  local pins_path=$1 url=$2 want_arch_sha=$3 local_archive=${4:-}
  local pin dest dest_dir dl_dir archive part curl_err rc

  is_hex64 "$want_arch_sha" || die "invalid archive sha256 pin"
  pin=$(read_moltenvk_pin "$pins_path")
  dest="${VMM_MOLTENVK:-$HOME/.vmmate/cache/deps/libMoltenVK-${pin:0:16}.dylib}"
  dest_dir=$(dirname "$dest")

  if [ -L "$dest" ]; then
    die "refusing symlink at destination: $dest"
  fi
  if [ -f "$dest" ]; then
    if [ "$(sha256_of "$dest")" = "$pin" ]; then
      printf 'cached %s\n' "$(redact_home "$dest")"
      return 0
    fi
  fi

  if [ -n "$local_archive" ]; then
    install_from_archive "$local_archive" "$want_arch_sha" "$pin" "$dest"
    printf 'installed %s\n' "$(redact_home "$dest")"
    return 0
  fi

  if [ -L "$dest_dir" ]; then
    die "destination directory must not be a symlink: $dest_dir"
  fi
  mkdir -p "$dest_dir"
  dl_dir=$(mktemp -d "$dest_dir/.moltenvk-dl.XXXXXX")
  part="$dl_dir/archive.tar.xz.part"
  rc=0
  curl_err=$(curl -fsSL --proto '=https' --proto-redir '=https' -o "$part" "$url" 2>&1) || rc=$?
  if [ "$rc" -ne 0 ]; then
    rm -rf "$dl_dir"
    die "download failed: $url (${curl_err:-curl exit $rc})"
  fi

  rc=0
  (install_from_archive "$part" "$want_arch_sha" "$pin" "$dest") || rc=$?
  rm -rf "$dl_dir"
  [ "$rc" -eq 0 ] || exit "$rc"
  printf 'installed %s\n' "$(redact_home "$dest")"
}

self_test() {
  local tmp fake_home pins dylib_body dylib_sha good_arch good_sha bad_dylib_arch bad_dylib_sha
  local empty_arch empty_sha dup_arch dup_sha sym_arch sym_sha dest out err rc real_pin

  # Verify real repo pins are well-formed.
  is_hex64 "$ARCHIVE_SHA" || die "self-test: invalid ARCHIVE_SHA"
  real_pin=$(read_moltenvk_pin "$PINS_FILE")
  is_hex64 "$real_pin" || die "self-test: invalid real libMoltenVK.dylib pin"

  # Use paths with spaces for both fixture work dir and HOME.
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/fetch moltenvk test.XXXXXX")
  SELF_TEST_TMP=$tmp
  trap 'rm -rf "$SELF_TEST_TMP"' EXIT
  fake_home="$tmp/user home"
  mkdir -p "$fake_home"

  dylib_body="fake-moltenvk-macho-fixture-payload"
  printf '%s' "$dylib_body" > "$tmp/fixture.dylib"
  dylib_sha=$(sha256_of "$tmp/fixture.dylib")
  pins="$tmp/deps.sha256"
  printf '# test pin\n%s  libMoltenVK.dylib\n' "$dylib_sha" > "$pins"

  # Build local .tar.xz fixtures via python3 (no network, deterministic, spaces in member path).
  python3 -I - "$tmp" "$tmp/fixture.dylib" <<'PY'
import io
import os
import tarfile
import sys

tmp, dylib_path = sys.argv[1:3]
with open(dylib_path, "rb") as fh:
    good_bytes = fh.read()

def add_bytes(tf, name, data):
    ti = tarfile.TarInfo(name)
    ti.size = len(data)
    ti.mode = 0o644
    tf.addfile(ti, io.BytesIO(data))

with tarfile.open(os.path.join(tmp, "good.tar.xz"), "w:xz") as tf:
    add_bytes(tf, "Wine Devel.app/Contents/Resources/wine/lib/other.dylib", b"ignored")
    add_bytes(tf, "Wine Devel.app/Contents/Resources/wine/lib/libMoltenVK.dylib", good_bytes)

with tarfile.open(os.path.join(tmp, "bad-dylib.tar.xz"), "w:xz") as tf:
    add_bytes(tf, "Wine Devel.app/Contents/Resources/wine/lib/libMoltenVK.dylib", b"wrong-bytes")

with tarfile.open(os.path.join(tmp, "empty.tar.xz"), "w:xz") as tf:
    add_bytes(tf, "Wine Devel.app/Contents/Resources/wine/lib/other.dylib", b"no-mvk")

with tarfile.open(os.path.join(tmp, "dup.tar.xz"), "w:xz") as tf:
    add_bytes(tf, "a/lib/libMoltenVK.dylib", good_bytes)
    add_bytes(tf, "b/lib/libMoltenVK.dylib", good_bytes)

with tarfile.open(os.path.join(tmp, "symlink.tar.xz"), "w:xz") as tf:
    ti = tarfile.TarInfo("Wine Devel.app/Contents/Resources/wine/lib/libMoltenVK.dylib")
    ti.type = tarfile.SYMTYPE
    ti.linkname = "/etc/passwd"
    tf.addfile(ti)
PY

  good_arch="$tmp/good.tar.xz"
  good_sha=$(sha256_of "$good_arch")
  bad_dylib_arch="$tmp/bad-dylib.tar.xz"
  bad_dylib_sha=$(sha256_of "$bad_dylib_arch")
  empty_arch="$tmp/empty.tar.xz"
  empty_sha=$(sha256_of "$empty_arch")
  dup_arch="$tmp/dup.tar.xz"
  dup_sha=$(sha256_of "$dup_arch")
  sym_arch="$tmp/symlink.tar.xz"
  sym_sha=$(sha256_of "$sym_arch")

  dest="$fake_home/.vmmate/cache/deps/libMoltenVK-${dylib_sha:0:16}.dylib"

  # 1. Valid archive installs atomically with matching pin and paths with spaces.
  out=$(HOME="$fake_home" VMM_MOLTENVK= fetch_and_install "$pins" "https://unused.invalid" "$good_sha" "$good_arch")
  [ -f "$dest" ] && [ ! -L "$dest" ] || die "self-test 1: destination missing"
  [ "$(sha256_of "$dest")" = "$dylib_sha" ] || die "self-test 1: installed hash mismatch"
  case "$out" in
    *"$fake_home"*) die "self-test 1: output leaked HOME" ;;
    *"~/.vmmate/cache/deps/libMoltenVK-${dylib_sha:0:16}.dylib"*) ;;
    *) die "self-test 1: unexpected output: $out" ;;
  esac

  # 2. Already there and right = no-op (proves archive is not even read).
  out=$(HOME="$fake_home" VMM_MOLTENVK= fetch_and_install "$pins" "https://unused.invalid" "$good_sha" "$tmp/does-not-exist.tar.xz")
  case "$out" in
    "cached ~/.vmmate/cache/deps/libMoltenVK-${dylib_sha:0:16}.dylib") ;;
    *) die "self-test 2: expected cached no-op, got: $out" ;;
  esac

  # 3. Archive hash mismatch is refused before unpacking and leaves destination absent.
  rm -f "$dest"
  rc=0
  err=$(HOME="$fake_home" VMM_MOLTENVK= fetch_and_install "$pins" "https://unused.invalid" "0000000000000000000000000000000000000000000000000000000000000000" "$good_arch" 2>&1) || rc=$?
  [ "$rc" -ne 0 ] || die "self-test 3: bad archive hash was accepted"
  [ ! -e "$dest" ] || die "self-test 3: destination created on bad archive hash"

  # 4. Good archive hash but mismatched dylib pin is refused.
  rc=0
  err=$(HOME="$fake_home" VMM_MOLTENVK= fetch_and_install "$pins" "https://unused.invalid" "$bad_dylib_sha" "$bad_dylib_arch" 2>&1) || rc=$?
  [ "$rc" -ne 0 ] || die "self-test 4: bad dylib pin was accepted"
  [ ! -e "$dest" ] || die "self-test 4: destination created on bad dylib pin"

  # 5. Missing member is refused.
  rc=0
  err=$(HOME="$fake_home" VMM_MOLTENVK= fetch_and_install "$pins" "https://unused.invalid" "$empty_sha" "$empty_arch" 2>&1) || rc=$?
  [ "$rc" -ne 0 ] || die "self-test 5: missing member was accepted"
  [ ! -e "$dest" ] || die "self-test 5: destination created on missing member"

  # 6. Duplicate matching members are refused.
  rc=0
  err=$(HOME="$fake_home" VMM_MOLTENVK= fetch_and_install "$pins" "https://unused.invalid" "$dup_sha" "$dup_arch" 2>&1) || rc=$?
  [ "$rc" -ne 0 ] || die "self-test 6: duplicate member was accepted"
  [ ! -e "$dest" ] || die "self-test 6: destination created on duplicate member"

  # 7. Symlink member in archive is refused.
  rc=0
  err=$(HOME="$fake_home" VMM_MOLTENVK= fetch_and_install "$pins" "https://unused.invalid" "$sym_sha" "$sym_arch" 2>&1) || rc=$?
  [ "$rc" -ne 0 ] || die "self-test 7: symlink member was accepted"
  [ ! -e "$dest" ] || die "self-test 7: destination created on symlink member"

  # 8. Symlink destination is refused and error redacts $HOME to ~.
  ln -s "/tmp/somewhere" "$dest"
  rc=0
  err=$(HOME="$fake_home" VMM_MOLTENVK= fetch_and_install "$pins" "https://unused.invalid" "$good_sha" "$good_arch" 2>&1) || rc=$?
  [ "$rc" -ne 0 ] || die "self-test 8: symlink destination was accepted"
  case "$err" in
    *"$fake_home"*) die "self-test 8: error message leaked HOME: $err" ;;
    *"~/.vmmate/cache/deps/"*) ;;
    *) die "self-test 8: expected redacted ~ path in error: $err" ;;
  esac
  rm -f "$dest"

  # 9. Corrupted existing regular file is atomically replaced once verified.
  printf 'corrupt' > "$dest"
  HOME="$fake_home" VMM_MOLTENVK= fetch_and_install "$pins" "https://unused.invalid" "$good_sha" "$good_arch" >/dev/null
  [ "$(sha256_of "$dest")" = "$dylib_sha" ] || die "self-test 9: corrupted file was not replaced"

  printf 'fetch-moltenvk.sh self-test: 9/9 passed (real pin %s)\n' "${real_pin:0:16}"
}

case "${1:-}" in
  --self-test)
    [ $# -eq 1 ] || die "usage: engine/fetch-moltenvk.sh [--self-test]"
    self_test
    ;;
  "")
    fetch_and_install "$PINS_FILE" "$ARCHIVE_URL" "$ARCHIVE_SHA"
    ;;
  -h|--help)
    printf 'Usage:\n  engine/fetch-moltenvk.sh\n  engine/fetch-moltenvk.sh --self-test\n'
    ;;
  *)
    die "usage: engine/fetch-moltenvk.sh [--self-test]"
    ;;
esac
