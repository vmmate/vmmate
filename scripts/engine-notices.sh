#!/usr/bin/env bash
# Third-party notices for an engine: every Mach-O file in the engine
# with its library name, version, licence and source URL, from the checked-in table
# engine/notices.tsv. Release blocker like the LGPL source drop: the NOTICES file ships in the
# app (About / Licenses) and in the engine tarball.
#
# Usage: scripts/engine-notices.sh <Wine.app> [out]   write NOTICES (default <Wine.app>/Contents/Resources/NOTICES)
#        scripts/engine-notices.sh --check-table       no engine needed: every dylib in
#                                                        engine/deps.sha256 has a table row
# Fails if any Mach-O in the engine (or any manifest dylib) matches no row of the table.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
TABLE="$ROOT/engine/notices.tsv"; MANIFEST="$ROOT/engine/deps.sha256"
if [ "${1:-}" = "--check-table" ]; then
  APP=""; OUT=""
else
  APP=${1:?usage: engine-notices.sh <Wine.app> [out] | --check-table}
  [ -d "$APP/Contents/Resources/wine" ] || { echo "not an engine: $APP" >&2; exit 2; }
  OUT=${2:-$APP/Contents/Resources/NOTICES}
fi
LIST=$(mktemp); trap 'rm -f "$LIST"' EXIT
[ -z "$APP" ] || python3 -I "$ROOT/scripts/engine-macho.py" "$APP/Contents/Resources/wine" > "$LIST"

python3 -I - "$TABLE" "$MANIFEST" "$LIST" "$OUT" "${APP:+$(basename "$(cd "$APP/../" && pwd)")}" <<'PY'
import fnmatch, sys
table, manifest, listing, out, engine = sys.argv[1:6]
rows = []
for n, line in enumerate(open(table), 1):
    if not line.strip() or line.startswith("#"):
        continue
    cols = line.rstrip("\n").split("\t")
    if len(cols) != 5 or not all(c.strip() for c in cols):
        sys.exit(f"{table}:{n}: want 5 non-empty tab-separated columns")
    rows.append(cols)

def row_for(rel):
    return next((r for r in rows if fnmatch.fnmatchcase(rel, r[0])), None)

missing = []
names = [l.split()[1] for l in open(manifest) if l.strip() and not l.startswith("#")]
for name in names:
    r = row_for("lib/" + name)
    if r is None or not r[0].startswith("lib/lib") and not r[0].startswith("lib/p11"):
        missing.append("lib/" + name + " (deps.sha256)")
files = [l.rstrip("\n").split("\t") for l in open(listing) if l.strip()]
entries = []
for kind, rel in files:
    r = row_for(rel)
    if r is None:
        missing.append(rel)
    else:
        entries.append((rel, kind, r))
if missing:
    sys.exit("no notices.tsv row for:\n  " + "\n  ".join(missing))
if not out:
    print(f"notices table covers all {len(names)} dylibs in deps.sha256 ({len(rows)} rows)")
    sys.exit(0)

# Group by library (name, version, licence, URL), listing each library's files.
groups = {}
for rel, kind, r in entries:
    groups.setdefault(tuple(r[1:]), []).append(rel)
lic = sorted({r[3] for r in [e[2] for e in entries]})
with open(out, "w") as f:
    f.write(f"VMMate engine {engine}: third-party and open-source notices\n")
    f.write("=" * 72 + "\n\n")
    f.write("This engine is built from open-source Wine (the CodeWeavers LGPL source, crossover-sources-26.3.0)\n"
            "with VMMate's patches, plus the third-party libraries below. The Wine source, VMMate's Wine\n"
            "patches, vmmate-ntmem (LGPL-2.1-or-later) and the engine build scripts form the corresponding\n"
            "engine source package (for public releases, see the release source offer); you may rebuild and\n"
            "replace the engine.\n"
            "The files in lib/wine/aarch64-carriers are copies of the code of the PE modules in\n"
            "lib/wine/aarch64-windows (LGPL, like the modules they are derived from), written from those\n"
            "modules by vmmate-carrier (crates/vmmate-carrier, under LGPL-2.1-or-later in the corresponding\n"
            "engine source package).\n"
            "A rebuilt or replaced module needs no carrier: the engine then copies the module's code as before.\n\n")
    f.write(f"{len(entries)} Mach-O files, {len(groups)} libraries. Licences: {', '.join(lic)}\n\n")
    for (name, ver, licence, url), rels in sorted(groups.items(), key=lambda g: g[0][0].lower()):
        f.write(f"{name}\n  version: {ver}\n  licence: {licence}\n  source:  {url}\n  files:\n")
        for rel in sorted(rels):
            f.write(f"    {rel}\n")
        f.write("\n")
print(f"wrote {out}: {len(entries)} Mach-O files, {len(groups)} libraries; table covers all {len(names)} manifest dylibs")
PY
