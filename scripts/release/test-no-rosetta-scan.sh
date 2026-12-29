#!/bin/bash
# Test of scripts/release/no-rosetta-scan.sh on made-up fixtures (no real binary, no compiler, no Mac needed).
# A clean bundle (arm64 thin and universal Mach-O, a static archive, a Java class file, Windows PE files of
# three machines, native scripts, binary and XML plists) passes as a directory and as a zip; each bad file
# added to a copy of it fails with a line naming that file, in both forms; symlinks to x86_64 files are not
# followed; --live judges recorded process tables (--table: nothing of ours but the scan's own process tree,
# ours all native, one translated, a missing --require'd role, the scan inside ours, a missing root, case,
# unknown and unreadable executables, arm64e, bad tables, the filtered --record). Ends "NO-ROSETTA SCAN TEST PASS" or "... FAIL (n)".
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SCAN=$ROOT/scripts/release/no-rosetta-scan.sh
W=$(mktemp -d "${TMPDIR:-/tmp}/no-rosetta-test.XXXXXX")
trap 'rm -rf "$W"' EXIT
FAILS=0
pass() { echo "PASS  $*"; }
fail() { echo "FAIL  $*"; FAILS=$((FAILS + 1)); }

python3 -I - "$W" <<'PY' || { echo "NO-ROSETTA SCAN TEST FAIL (fixtures)"; exit 1; }
import os, plistlib, struct, sys
w = sys.argv[1]
ARM64, X86_64, I386 = 0x0100000C, 0x01000007, 7

def thin(cpu, magic=b"\xcf\xfa\xed\xfe"):
    return magic + struct.pack("<III", cpu, 0, 6) + b"\0" * 100

def fat(*cpus):
    h = b"\xca\xfe\xba\xbe" + struct.pack(">I", len(cpus))
    for i, c in enumerate(cpus):
        h += struct.pack(">IIIII", c, 0, 4096 * (i + 1), 128, 12)
    h = h.ljust(4096, b"\0")
    for c in cpus:
        h += thin(c).ljust(4096, b"\0")
    return h

def pe(machine):
    return (b"MZ" + b"\0" * 58 + struct.pack("<I", 0x80)).ljust(0x80, b"\0") + b"PE\0\0" + struct.pack("<H", machine) + b"\0" * 64

def ar(*members):
    out = b"!<arch>\n"
    for name, data in members:
        n = name.encode()
        size = len(n) + len(data)
        out += f"#1/{len(n):<13}{0:<12}{0:<6}{0:<6}{100644:<8}{size:<10}".encode() + b"\x60\n" + n + data
        if size & 1:
            out += b"\n"
    return out

def put(rel, data, mode=0o644):
    p = os.path.join(w, rel)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "wb") as f:
        f.write(data)
    os.chmod(p, mode)

good = "good/vmmate.app/Contents/"
put(good + "Info.plist", plistlib.dumps({"CFBundleExecutable": "vmmate", "LSRequiresNativeExecution": True},
                                        fmt=plistlib.FMT_BINARY))
put(good + "MacOS/vmmate", thin(ARM64), 0o755)
put(good + "MacOS/vmmate-statusbar", fat(ARM64), 0o755)
put(good + "SharedSupport/engine/lib/libfoo.a", ar(("foo.o", thin(ARM64)), ("README", b"text")))
put(good + "SharedSupport/engine/wine.app/Contents/Info.plist",
    plistlib.dumps({"CFBundleExecutable": "wine", "LSArchitecturePriority": ["arm64"]}))
put(good + "SharedSupport/engine/wine.app/Contents/MacOS/wine", thin(ARM64), 0o755)
put(good + "Resources/windows/x86_64/vmmate-helper.exe", pe(0x8664))
put(good + "Resources/windows/i386/vmmate-helper.exe", pe(0x14C))
put(good + "Resources/windows/aarch64/vmmate-helper.exe", pe(0xAA64))
put(good + "Resources/java/Old.class", b"\xca\xfe\xba\xbe\x00\x00\x00\x34" + b"\0" * 64)
put(good + "Resources/launch.sh", b"#!/bin/sh\nexec \"$0\".real \"$@\"\n", 0o755)
put(good + "Resources/search.sh", b"#!/bin/sh\nexec /usr/bin/search --target x86_64-pc-windows-gnu\n", 0o755)

# the bad files; each case is the good bundle plus that case's files
put("bad/thin-x86_64/vmmate.app/Contents/MacOS/x86tool", thin(X86_64), 0o755)
put("bad/thin-i386/vmmate.app/Contents/MacOS/i386tool", thin(I386, b"\xce\xfa\xed\xfe"), 0o755)
put("bad/fat-x86_64/vmmate.app/Contents/MacOS/universal", fat(ARM64, X86_64), 0o755)
put("bad/fat64-x86_64/vmmate.app/Contents/MacOS/universal64",
    b"\xca\xfe\xba\xbf" + struct.pack(">I", 1) + struct.pack(">IIQQII", X86_64, 0, 4096, 128, 12, 0) + b"\0" * 64)
put("bad/arm64_32/vmmate.app/Contents/MacOS/watch", thin(0x0200000C), 0o755)
put("bad/ar-x86_64/vmmate.app/Contents/SharedSupport/engine/lib/libbar.a",
    ar(("ok.o", thin(ARM64)), ("intel_long_member_name.o", thin(X86_64))))
put("bad/script-arch/vmmate.app/Contents/Resources/rosetta.sh", b"#!/bin/sh\n/usr/bin/arch -x86_64 \"$0\".real \"$@\"\n", 0o755)
put("bad/script-arch2/vmmate.app/Contents/Resources/rosetta2.sh", b"#!/bin/bash\nexec arch -arch x86_64 /bin/true\n", 0o755)
put("bad/fat-many/vmmate.app/Contents/MacOS/many", fat(*([ARM64] * 19 + [X86_64])), 0o755)
put("bad/py-arch/vmmate.app/Contents/Resources/tool.py", b"import subprocess\nsubprocess.run([\"arch\", \"-x86_64\", \"/bin/true\"])\n")
put("bad/backtick/vmmate.app/Contents/Resources/bt.sh", b"#!/bin/sh\nV=`arch -x86_64 /usr/bin/uname -m`\n", 0o755)
put(good + "SharedSupport/engine/lib/libthin.a", b"!<thin>\n" + b"\0" * 60)
put(good + "Resources/notes.py", b"print('arm64 only; search --target x86_64-pc-windows-gnu')\n")
put("bad/plist-prio/vmmate.app/Contents/SharedSupport/engine/wine.app/Contents/Info.plist",
    plistlib.dumps({"CFBundleExecutable": "wine", "LSArchitecturePriority": ["x86_64", "arm64"]}))
put("bad/no-native/vmmate.app/Contents/Info.plist", plistlib.dumps({"CFBundleExecutable": "vmmate"}))
put("bad/bad-plist/vmmate.app/Contents/Info.plist", b"<?xml this is not a plist")
os.makedirs(os.path.join(w, "bad/links"))
put("outside/x86tool", thin(X86_64), 0o755)
PY

copy() {  # <case>: the good bundle with the case's files laid over it, in $W/case/<case>/vmmate.app
  local d="$W/case/$1" f
  mkdir -p "$d" && cp -R "$W/good/vmmate.app" "$d/"
  (cd "$W/bad/$1" && find . -type f) | while IFS= read -r f; do mkdir -p "$d/$(dirname "$f")"; cp "$W/bad/$1/$f" "$d/$f"; done
  echo "$d/vmmate.app"
}
mkzip() {  # <app dir> <zip>: a zip laid out like ditto's (top folder vmmate.app/, symlinks stored as links)
  python3 -I - "$1" "$2" <<'PY'
import os, sys, zipfile
src, out = sys.argv[1], sys.argv[2]
base = os.path.dirname(os.path.normpath(src))
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
    for d, dirs, files in os.walk(src):
        for n in sorted(files) + [x for x in dirs if os.path.islink(os.path.join(d, x))]:
            p = os.path.join(d, n)
            rel = os.path.relpath(p, base)
            if os.path.islink(p):
                i = zipfile.ZipInfo(rel)
                i.external_attr = 0o120777 << 16
                z.writestr(i, os.readlink(p))
            else:
                z.write(p, rel)
PY
}
run() {  # <want rc> <what> <text the output must hold> <scan args...>
  local want=$1 what=$2 pat=$3 out rc; shift 3
  out=$("$SCAN" "$@" 2>&1); rc=$?
  if [ "$rc" = "$want" ] && grep -qF -- "$pat" <<<"$out"; then pass "$what (rc $rc)"; else fail "$what: rc $rc, want $want and '$pat': $out"; fi
}

G="$W/good/vmmate.app"
run 0 "clean bundle passes" "NO-ROSETTA SCAN PASS: 4 Mach-O files, all arm64 only (1 universal), 0 x86_64; 1 top-level app" "$G"
run 0 "PE files are counted, never failed" "arm64/ARM64X 1, i386 1, x86_64/ARM64EC 1" "$G"
run 0 "scripts without arch(1) pass, a .py without #! too" "3 scripts checked; 1 thin archives" "$G"
mkzip "$G" "$W/good.zip"
run 0 "clean bundle as a zip passes" "NO-ROSETTA SCAN PASS: 4 Mach-O files, all arm64 only (1 universal)" "$W/good.zip"
for c in thin-x86_64:x86tool thin-i386:i386tool fat-x86_64:universal fat64-x86_64:universal64 arm64_32:watch \
         "ar-x86_64:libbar.a(intel_long_member_name.o)" script-arch:rosetta.sh script-arch2:rosetta2.sh \
         "plist-prio:LSArchitecturePriority asks for Intel" "no-native:without LSRequiresNativeExecution" \
         "bad-plist:unreadable Info.plist" fat-many:many py-arch:tool.py backtick:bt.sh; do
  name=${c%%:*} pat=${c#*:}
  a=$(copy "$name")
  run 1 "$name fails" "$pat" "$a"
  mkzip "$a" "$W/$name.zip"
  run 1 "$name fails in a zip" "$pat" "$W/$name.zip"
done
L=$(copy links)
ln -s "$W/outside/x86tool" "$L/Contents/MacOS/link-to-x86"
ln -s "$W/outside" "$L/Contents/linkdir"
run 0 "symlinks to x86_64 files are not followed" "2 symlinks not followed" "$L"
mkzip "$L" "$W/links.zip"
run 0 "symlink entries in a zip are not followed" "2 symlinks not followed" "$W/links.zip"
mkdir -p "$W/empty"
run 1 "a folder without Mach-O fails" "no Mach-O found" "$W/empty"
run 2 "no argument: usage" "usage"
run 2 "a plain file: refused" "neither a directory nor a zip" "$W/outside/x86tool"

# recorded process tables (no-rosetta-scan.sh --record's format: pid, ppid, flags, slices, executable, command)
row() { printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$@"; }
# roots reached through a symlink and a doubled slash, as macOS gives them (TMPDIR ends in "/", /var is a link)
WL=$(cd "$W" && pwd) && mkdir -p "$W/real" && ln -s "$W/real" "$W/via-link"
R="$WL/via-link/"
A="$R/rc/vmmate.app" H="$R/home/.vmmate" E="$R/rc/vmmate.app/Contents/SharedSupport/engine/Contents/Resources/wine"
mkdir -p "$A/Contents/MacOS" "$H/libexec" "$R/rc/vmmate.app.old" "$R/home/.vmmate-old"
self_tree() {  # <bash exe> <ps exe>: launchd, Terminal, zsh, the shell running the scan, the scan (pid 500), its ps
  echo "# self 500"
  row 1 0 4004 arm64 /sbin/launchd /sbin/launchd
  row 400 1 4004 arm64 /System/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal Terminal
  row 450 400 4004 arm64 /bin/zsh -zsh
  row 490 450 4004 arm64 "$1" "/bin/bash /Users/Shared/v1rc1/no-rosetta-scan.sh --live $A $H"
  row 500 490 4004 arm64 /opt/homebrew/Cellar/python/3.15/bin/python3.15 "python3 -I - --live $A $H"
  row 510 500 4004 arm64 "$2" "/bin/ps -axww -o pid=,ppid=,flags=,stat=,command="
  row 600 1 24004 x86_64 /Applications/Other.app/Contents/MacOS/Other "Other --secret-token abc"
  row 610 1 4004 arm64 /Applications/CrossOver.app/Contents/SharedSupport/CrossOver/lib/wine/x86_64-unix/wine 'C:\windows\system32\explorer.exe'
  row 620 1 4004 arm64 "$R/rc/vmmate.app.old/Contents/MacOS/vmmate" "$R/rc/vmmate.app.old/Contents/MacOS/vmmate"
  row 630 1 4004 arm64 "$R/home/.vmmate-old/libexec/envhost" "envhost $H/envs/x"
  row 640 1 4004 - "(zombie)" "(defunct)"
}
ours() {  # <wineserver slices>: the app running a game, all native
  row 700 1 4004 arm64 "$A/Contents/MacOS/vmmate-statusbar" "$A/Contents/MacOS/vmmate-statusbar"
  row 710 700 4004 arm64 "$A/Contents/MacOS/vmmate" "$A/Contents/MacOS/vmmate run tmnf"
  row 720 710 4004 arm64 "$H/libexec/envhost" "envhost --host"
  row 725 720 4004 arm64 "$H/libexec/envhost.leader" envhost.leader
  row 730 720 4004 "$1" "$E/bin/wineserver" "$E/bin/wineserver"
  row 740 720 4004 arm64 "$E/lib/wine/aarch64-unix/wine.app/Contents/MacOS/wine" 'C:\Program Files (x86)\TmNationsForever\TmForever.exe'
  row 750 740 4004 arm64 "$E/lib/wine/aarch64-unix/vmmate-gpu-host" "vmmate-gpu-host 740"
  row 760 710 4004 arm64e /usr/bin/codesign "/usr/bin/codesign --verify $H/libexec/envhost"
}
self_tree /bin/bash /bin/ps > "$W/t-none.tsv"
self_tree /bin/bash "$H/tools/ps" > "$W/t-child-under-root.tsv"
{ self_tree /bin/bash /bin/ps; ours arm64; } > "$W/t-native.tsv"
{ cat "$W/t-native.tsv"; row 770 740 24004 x86_64 /usr/local/bin/x86helper "x86helper --probe"; } > "$W/t-translated.tsv"
{ self_tree /bin/bash /bin/ps; ours x86_64; } > "$W/t-noarm.tsv"
{ self_tree /bin/bash /bin/ps; ours arm64; } | sed "s#^400	1	4004	arm64	[^	]*	Terminal#400	710	4004	arm64	$A/Contents/MacOS/vmmate	vmmate#" > "$W/t-inside.tsv"
sed 's#^710	700	4004	arm64#710	700	24004	x86_64#' "$W/t-inside.tsv" > "$W/t-inside-translated.tsv"
{ cat "$W/t-native.tsv"; row 800 1 4004 - - 'C:\hidden\x86.exe'; } > "$W/t-unknown.tsv"
{ cat "$W/t-native.tsv"; row 810 720 4004 - - "$H/libexec/env host copy --x"; } > "$W/t-fallback.tsv"
sed 's#^730	720	4004	arm64#730	720	4004	-#' "$W/t-native.tsv" > "$W/t-unreadable.tsv"
python3 -I -c 'import struct,sys; open(sys.argv[1],"wb").write(b"\xcf\xfa\xed\xfe"+struct.pack("<IiI",0x0100000C,2,2)+b"\0"*64)' "$A/Contents/MacOS/vmmate-pads"
{ cat "$W/t-native.tsv"; row 820 710 4004 - "$A/Contents/MacOS/vmmate-pads" vmmate-pads; } > "$W/t-arm64e.tsv"
echo "# self 500" > "$W/t-empty.tsv"
grep -v '^500	' "$W/t-native.tsv" > "$W/t-noself.tsv"
run 3 "live: nothing of ours, only the scan's own processes and other apps" \
  "NO-ROSETTA SCAN FAIL (nothing to check): no vmmate process is running" --live "$A" "$H" --table "$W/t-none.tsv"
run 3 "live: the scan's ps child under a root is not ours" "SKIP  5 processes of the scan itself (pid 500" \
  --live "$A" "$H" --table "$W/t-child-under-root.tsv"
run 2 "live: the scan started from inside ours (the controller is its ancestor)" \
  "NO-ROSETTA SCAN FAIL (inside ours): the scan runs under 400 $A/Contents/MacOS/vmmate" --live "$A" "$H" --table "$W/t-inside.tsv"
run 2 "live: a translated controller that started the scan's shell never passes" "(inside ours)" \
  --live "$A" "$H" --table "$W/t-inside-translated.tsv"
run 0 "live: ours all native (Wine's Windows command line, a child from /usr/bin)" \
  "NO-ROSETTA SCAN PASS: 8 processes of ours running, 0 under Rosetta (child 1, controller 1, engine 1, envhost 1, gpuhost 1, leader 1, statusbar 1, wineserver 1; 1 other" \
  --live "$A" "$H" --table "$W/t-native.tsv"
run 0 "live: each of ours listed with role and architecture" \
  "OURS  740 engine: arm64 native; binary arm64; $E/lib/wine/aarch64-unix/wine.app/Contents/MacOS/wine | C:\Program Files (x86)" \
  --live "$A" "$H" --table "$W/t-native.tsv"
run 0 "live: a translated process not ours is named by pid and executable" \
  "OTHER 600: x86_64 under Rosetta, not ours; /Applications/Other.app/Contents/MacOS/Other" --live "$A" "$H" --table "$W/t-native.tsv"
run 0 "live: a zombie is counted, not failed" "1 zombies (run no code)" --live "$A" "$H" --table "$W/t-native.tsv"
run 0 "live: --require controller,envhost,engine,wineserver (E5) present" "NO-ROSETTA SCAN PASS: 8" \
  --live "$A" "$H" --require controller,envhost,engine,wineserver --table "$W/t-native.tsv"
run 3 "live: a --require'd role missing" "no presenter process of ours is running" \
  --live "$A" "$H" --require engine,presenter --table "$W/t-native.tsv"
run 3 "live: E5's controller missing when only the data home is given" "no controller process of ours is running" \
  --live "$H" --require controller,envhost,engine,wineserver --table "$W/t-native.tsv"
run 2 "live: a root that does not exist" "NO-ROSETTA SCAN FAIL (bad root): $WL/via-link/rc/vmmate-typo.app does not exist" \
  --live "$R/rc/vmmate-typo.app" "$H" --table "$W/t-native.tsv"
sed "s#^700	1	4004	arm64	$R/rc/vmmate.app/#700	1	4004	arm64	$R/rc/VMMATE.app/#" "$W/t-native.tsv" > "$W/t-case.tsv"
if [ -e "$W/REAL" ]; then
  run 0 "live: a case-blind volume matches the root in any case" "OURS  700 statusbar" --live "$A" "$H" --table "$W/t-case.tsv"
else
  run 3 "live: a case-sensitive volume does not match another case" "no statusbar process of ours" \
    --live "$A" "$H" --require statusbar --table "$W/t-case.tsv"
fi
run 1 "live: an unknown executable fails the check" \
  "FAIL  executable unknown (proc_pidpath failed), cannot tell whether it is ours: 800" --live "$A" "$H" --table "$W/t-unknown.tsv"
run 1 "live: the command-line fallback keeps a path with spaces" "OURS  810 other: arm64 native; binary unknown; (executable unknown) | $H/libexec/env host copy" \
  --live "$A" "$H" --table "$W/t-fallback.tsv"
run 1 "live: an unreadable binary of ours fails" "binary unreadable or not a Mach-O, its slices cannot be checked: 730 wineserver" \
  --live "$A" "$H" --table "$W/t-unreadable.tsv"
run 0 "live: arm64e is told apart from arm64" "OURS  820 helper: arm64 native; binary arm64e" --live "$A" "$H" --table "$W/t-arm64e.tsv"
run 2 "live: an empty process table" "NO-ROSETTA SCAN FAIL (bad table): 0 processes" --live "$A" "$H" --table "$W/t-empty.tsv"
run 2 "live: a table without the scan's own pid" "the scan's own pid 500 is not among them" --live "$A" "$H" --table "$W/t-noself.tsv"
run 1 "live: an x86_64 helper an engine process started from /usr/local is ours and translated" \
  "FAIL  under Rosetta: 770 child /usr/local/bin/x86helper" --live "$A" "$H" --table "$W/t-translated.tsv"
run 1 "live: one translated shows x86_64 under Rosetta" "OURS  770 child: x86_64 under Rosetta; binary x86_64" \
  --live "$A" "$H" --table "$W/t-translated.tsv"
run 1 "live: untranslated with no arm64 slice is not proven native" "not translated, yet its binary has no arm64 slice (x86_64): 730 wineserver" \
  --live "$A" "$H" --table "$W/t-noarm.tsv"
"$SCAN" --live "$A" "$H" --table "$W/t-translated.tsv" --record "$W/t-rec.tsv" > /dev/null 2>&1
run 1 "live: a --record'ed table judges the same" "FAIL  under Rosetta: 770 child" --live "$A" "$H" --table "$W/t-rec.tsv"
"$SCAN" --live "$A" "$H" --table "$W/t-native.tsv" --record "$W/t-rec2.tsv" > /dev/null 2>&1
if grep -q -e explorer.exe -e secret-token -e "$(printf '\tTerminal$')" "$W/t-rec2.tsv" || ! grep -q '^600	1	24004	x86_64	/Applications/Other.app/Contents/MacOS/Other	-$' "$W/t-rec2.tsv" \
   || [ "$(grep -vc '^#' "$W/t-rec2.tsv")" != 14 ]; then
  fail "live: --record keeps ours, the scan's tree and the translated ones, no other command line: $(cat "$W/t-rec2.tsv")"
else
  pass "live: --record keeps ours, the scan's tree and the translated ones, no other command line"
fi
run 0 "live: the filtered record judges the same" "NO-ROSETTA SCAN PASS: 8 processes of ours" --live "$A" "$H" --table "$W/t-rec2.tsv"
run 2 "live: unknown --require role" "unknown role" --live "$A" --require wine --table "$W/t-native.tsv"
run 2 "live: no root" "usage" --live --table "$W/t-native.tsv"
[ "$(uname)" = Darwin ] || run 2 "live: refused off macOS without --table" "reads macOS processes" --live "$A"

[ "$FAILS" = 0 ] && echo "NO-ROSETTA SCAN TEST PASS" || echo "NO-ROSETTA SCAN TEST FAIL ($FAILS)"
[ "$FAILS" = 0 ]
