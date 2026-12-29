#!/usr/bin/env bash
# Fetch a few legally redistributable Windows PE binaries for a no-ground-truth
# function-discovery run. Outputs go to $FUNCDISC_WORK/thirdparty (never the repo);
# they are never committed or redistributed. A failed download is skipped.
set -u
WORK=${FUNCDISC_WORK:-${VMMATE_SCRIPT_CACHE:-$HOME/.cache/vmmate-dev}/funcdisc}
OUT=$WORK/thirdparty
DL=$WORK/dl/thirdparty
PYVER=${PYVER:-3.15.2}
SQLITE=${SQLITE:-2026/sqlite-dll-win-%s-3540100.zip}
mkdir -p "$OUT" "$DL"
MAN=$OUT/MANIFEST.tsv
printf 'file\turl\tsha256\tsize\tlicence\tsource_archive_sha256\n' > "$MAN"
failed=()

record() { # file url licence [archive_sha]
  local f=$1
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$(basename "$f")" "$2" "$(sha256sum "$f" | cut -d' ' -f1)" "$(stat -c %s "$f")" "$3" "${4:--}" >> "$MAN"
}

get() { # url dest
  curl -fsSL --proto =https --retry 2 -o "$2.part" "$1" && mv "$2.part" "$2"
}

plain() { # url outname licence
  if get "$1" "$OUT/$2"; then record "$OUT/$2" "$1" "$3"; else failed+=("$1"); fi
}

fromzip() { # url licence member:outname...
  local url=$1 lic=$2; shift 2
  local d; d=$(mktemp -d "$DL/z.XXXXXX")
  local z=$d/a.zip
  if ! get "$url" "$z"; then failed+=("$url"); return; fi
  local zs; zs=$(sha256sum "$z" | cut -d' ' -f1)
  for m in "$@"; do
    local mem=${m%%:*} name=${m#*:}
    if python3 -I -c 'import sys,zipfile; open(sys.argv[3],"wb").write(zipfile.ZipFile(sys.argv[1]).read(sys.argv[2]))' "$z" "$mem" "$OUT/$name"; then
      record "$OUT/$name" "$url#$mem" "$lic" "$zs"
    else failed+=("$url#$mem"); fi
  done
}

plain https://the.earth.li/~sgtatham/putty/latest/w64/putty.exe putty-x64.exe MIT
plain https://the.earth.li/~sgtatham/putty/latest/w32/putty.exe putty-x86.exe MIT
plain https://www.7-zip.org/a/7zr.exe 7zr.exe LGPL-2.1-or-later
PYND=python$(echo "$PYVER" | cut -d. -f1-2 | tr -d .)
for a in amd64:x64 win32:x86; do
  fromzip "https://www.python.org/ftp/python/$PYVER/python-$PYVER-embed-${a%%:*}.zip" PSF-2.0 \
    "python.exe:python-$PYVER-${a#*:}.exe" "$PYND.dll:$PYND-${a#*:}.dll"
done
for a in x64 x86; do
  fromzip "https://www.sqlite.org/$(printf "$SQLITE" "$a")" public-domain "sqlite3.dll:sqlite3-$a.dll"
done
rm -rf "$DL"
column -t -s $'\t' "$MAN" 2>/dev/null || cat "$MAN"
if ((${#failed[@]})); then printf 'FAILED: %s\n' "${failed[@]}"; exit 1; fi
