#!/usr/bin/env python3 -I
"""WPF font probe: builds tests/engine/wpffonts.cs with Wine Mono's
csc inside a fresh environment of a base and runs it: per core family (Segoe UI, Tahoma, Arial, ...)
the GlyphTypeface WPF picks, its font URI and a text width, then every Fonts.SystemFontFamilies entry.
Also counts the `\\??\\unix` values DirectWrite would see in the environment's HKLM Fonts key.

  scripts/wpf-fonts-probe.py [--base win64-ref1-full] [--out FILE.txt] [--drift] [--foreign FAMILY]
                             [--foreign-value FAMILY] [--installer-value FILE]

--foreign FAMILY: one font outside the system font roots, as a font in /Library/Fonts or ~/Library/Fonts
(Office, Adobe) would be: a copy of vmmate's Liberation Sans renamed FAMILY (fontTools) in the environment's own
directory outside every drive, registered as a host font (an external face, as CoreText's list gives it to
win32u: HKCU\\Software\\Wine\\Fonts "Path" names the directory), so win32u's update_external_font_keys writes
its HKLM value (patch 0237 writes none for a set or Replacements family such as Calibri).
--foreign-value FAMILY: the same file, its `\\??\\unix` value written straight into the two HKLM Fonts keys
(one such value breaks only that family, not WPF as a whole).

Exit 0 when every family measured (no exception), 1 otherwise. Headless, no GPU (WPF's text
measurement only). The environment is destroyed at the end."""
import os
import re
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import compat  # noqa: E402

ROOT = os.path.dirname(HERE)
MONO = "C:\\windows\\mono\\mono-2.0\\lib\\mono\\4.5"
GAC = "C:\\windows\\mono\\mono-2.0\\lib\\mono\\gac"


def unix_values(prefix):
    """(\\??\\unix values, all values) of HKLM ...\\Windows NT\\CurrentVersion\\Fonts (names starting @ excluded:
    DirectWrite skips them)."""
    text = open(os.path.join(prefix, "system.reg"), errors="replace").read()
    m = re.search(r"^\[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts\][^\n]*\n(.*?)(?:\n\n|\Z)", text, re.S | re.M)
    vals = [l for l in (m.group(1).splitlines() if m else []) if l.startswith('"') and not l.startswith('"@')]
    return sum(1 for l in vals if '"=\"\\\\??\\\\unix' in l), len(vals)


def drift(prefix):
    """--drift: the state of a font win32u registers after env_create (a macOS update, a base that never booted a GUI
    process): every host-link value leaves the two HKLM Fonts keys and External Fonts, and win32u's registry font
    snapshot goes, so the first GUI process registers those faces again (update_external_font_keys). With engine patch
    0237 they come back at their C:\\windows\\Fonts\\host link; without it as \\??\\unix paths. Returns the values dropped."""
    names, dropped = set(), 0
    sysreg = os.path.join(prefix, "system.reg")
    out, key = [], None
    for line in open(sysreg, encoding="utf-8", errors="surrogateescape").read().splitlines(True):
        if line.startswith("["):
            key = line
        fonts = key and re.match(r"\[Software\\\\Microsoft\\\\Windows( NT)?\\\\CurrentVersion\\\\Fonts\]", key)
        m = re.match(r'"((?:[^"\\]|\\.)*)"="C:\\\\windows\\\\Fonts\\\\host\\\\', line) if fonts else None
        if m:
            names.add(m.group(1))
            dropped += 1
            continue
        out.append(line)
    open(sysreg, "w", encoding="utf-8", errors="surrogateescape").write("".join(out))
    userreg = os.path.join(prefix, "user.reg")
    out, key, cont = [], None, False
    for line in open(userreg, encoding="utf-8", errors="surrogateescape").read().splitlines(True):
        if cont:  # the rest of a dropped multi-line (hex) value
            cont = line.rstrip("\n").endswith("\\")
            continue
        if line.startswith("["):
            key = line
        m = re.match(r'"((?:[^"\\]|\\.)*)"=', line)
        if key and key.startswith("[Software\\\\Wine\\\\Fonts\\\\External Fonts]") and m and m.group(1) in names:
            continue
        if key and key.startswith("[Software\\\\Wine\\\\Fonts]") and line.startswith('"Vmmate Registry Fonts"='):
            cont = line.rstrip("\n").endswith("\\")
            continue
        out.append(line)
    open(userreg, "w", encoding="utf-8", errors="surrogateescape").write("".join(out))
    return dropped


def foreign(prefix, family, via_host=True):
    """--foreign / --foreign-value: a renamed copy of the set's Liberation Sans at `<prefix>/foreign-font/` (no
    drive letter reaches it), registered as a host font directory (`via_host`) or as a `\\??\\unix` value in the
    two HKLM Fonts keys. Returns the line written."""
    from fontTools.ttLib import TTFont
    src = os.path.join(os.path.expanduser("~/.vmmate/fonts/vmmate-1"), "LiberationSans-Regular.ttf")
    font = TTFont(src)
    ps = re.sub(r"[^A-Za-z0-9-]", "", family) + "-Regular"
    for rec in font["name"].names:
        if rec.nameID in (1, 16):
            rec.string = family
        elif rec.nameID in (4,):
            rec.string = family + " Regular" if family else rec.string
        elif rec.nameID in (3, 6):
            rec.string = ps
    d = os.path.join(prefix, "foreign-font")
    os.makedirs(d, exist_ok=True)
    path = os.path.join(d, ps + ".ttf")
    font.save(path)
    if via_host:
        data = "\\\\??\\\\unix" + os.path.realpath(d).replace("/", "\\\\")
        line = f'"Path"="{data}"\n'
        reg, keys = os.path.join(prefix, "user.reg"), r"\[Software\\\\Wine\\\\Fonts\] "
    else:
        data = "\\\\??\\\\unix" + os.path.realpath(path).replace("/", "\\\\")
        line = f'"{family} (TrueType)"="{data}"\n'
        reg = os.path.join(prefix, "system.reg")
        keys = r"\[Software\\\\Microsoft\\\\Windows( NT)?\\\\CurrentVersion\\\\Fonts\]"
    add_reg_line(reg, keys, line)
    return line.strip()


def installer_value(prefix, family, file):
    """--installer-value FILE: `"FAMILY Regular (TrueType)"="FILE"` in the two HKLM Fonts keys, as an installer
    writes it for a font it put in C:\\windows\\Fonts (patch 0237 deletes a shadowing host face's
    value only when its data is a \\??\\unix path or the face's file, so this one stays)."""
    line = f'"{family} Regular (TrueType)"="{file}"\n'
    add_reg_line(os.path.join(prefix, "system.reg"),
                 r"\[Software\\\\Microsoft\\\\Windows( NT)?\\\\CurrentVersion\\\\Fonts\]", line)
    return line.strip()


def add_reg_line(reg, keys, line):
    """`line` as the first value of every key of `reg` matching `keys`."""
    out, key, wrote = [], None, 0
    for l in open(reg, encoding="utf-8", errors="surrogateescape").read().splitlines(True):
        out.append(l)
        if l.startswith("[") and re.match(keys, l):
            key = True
        elif key and l.startswith("#time="):
            out.append(line)
            key, wrote = None, wrote + 1
    if not wrote:
        sys.exit(f"foreign: no key {keys} in {reg}")
    open(reg, "w", encoding="utf-8", errors="surrogateescape").write("".join(out))


def main():
    args = sys.argv[1:]
    base = args[args.index("--base") + 1] if "--base" in args else "win64-ref1-full"
    out = args[args.index("--out") + 1] if "--out" in args else None
    err = tempfile.NamedTemporaryFile(prefix="wpffonts-", suffix=".err", delete=False).name
    s = compat.Session("openwine", err, timeout=900)
    eid = None
    try:
        ok, env, raw = s.call("env_create", base=base)
        if not ok:
            sys.exit(f"env_create failed: {raw}")
        eid, prefix = env["env"], env["dir"]
        unix, total = unix_values(prefix)
        print(f"HKLM Fonts (DirectWrite view): {unix} of {total} values are \\??\\unix paths")
        if "--drift" in args:
            print(f"drift: {drift(prefix)} host-link values dropped")
        if "--foreign" in args:
            print(f"foreign (host font): {foreign(prefix, args[args.index('--foreign') + 1])}")
        if "--foreign-value" in args:
            print(f"foreign (HKLM value): {foreign(prefix, args[args.index('--foreign-value') + 1], False)}")
        if "--installer-value" in args:
            fam = args[args.index("--foreign") + 1] if "--foreign" in args else "Calibri"
            print(f"installer value: {installer_value(prefix, fam, args[args.index('--installer-value') + 1])}")
        print(f"win_fonts: {env.get('services', {}).get('win_fonts', env.get('win_fonts'))}")
        ok, r, raw = s.call("install", env=eid, path=os.path.join(ROOT, "tests/engine/wpffonts.cs"),
                            dest="C:\\compat\\wpffonts.cs")
        if not ok:
            sys.exit(f"install failed: {raw}")
        refs = [f"/r:{GAC}\\{a}\\4.0.0.0__31bf3856ad364e35\\{a}.dll" for a in ("PresentationCore", "WindowsBase")]
        ok, r, raw = s.call("run", env=eid, exe=MONO + "\\csc.exe", timeout_ms=300000, display="headless",
                            args=["/nologo", "/target:exe", "/out:C:\\compat\\wpffonts.exe"] + refs
                            + ["/r:System.Xaml.dll", "C:\\compat\\wpffonts.cs"])
        if not ok or r.get("exit_code") not in (0, None):
            sys.exit(f"csc failed: {str(r)[:2000]}")
        ok, r, raw = s.call("run", env=eid, exe="C:\\compat\\wpffonts.exe", args=["C:\\compat\\wpffonts.txt"],
                            timeout_ms=300000, display="headless")
        s.call("stop", env=eid)
        after, total2 = unix_values(prefix)
        print(f"HKLM Fonts after the runs: {after} of {total2} values are \\??\\unix paths")
        if "--foreign" in args or "--foreign-value" in args:
            # win32u registered the face (External Fonts in user.reg) and which HKLM values name its file
            for name in ("user.reg", "system.reg"):
                hits = [l.split("=")[0] for l in open(os.path.join(prefix, name), errors="replace")
                        if "foreign-font" in l and not l.startswith('"Path"')]
                print(f"foreign file in {name}: {len(hits)} {hits}")
        if "--installer-value" in args:
            fam = args[args.index("--foreign") + 1] if "--foreign" in args else "Calibri"
            want = f'"{fam} Regular (TrueType)"="{args[args.index("--installer-value") + 1]}"'.lower()
            text = open(os.path.join(prefix, "system.reg"), errors="replace").read()
            kept = sum(1 for l in text.splitlines() if l.strip().lower() == want)
            print(f"installer value after the runs: {kept} of 2 kept")
        res = os.path.join(prefix, "drive_c/compat/wpffonts.txt")
        text = open(res, errors="replace").read() if os.path.isfile(res) else f"(no output; run: {str(r)[:1500]})\n"
        print(text, end="")
        if out:
            with open(out, "w") as f:
                f.write(f"base {base}; HKLM unix values {unix}/{total}, after the runs {after}/{total2}\n{text}")
        m = re.search(r"summary ok=(\d+) fail=(\d+)", text)
        sys.exit(0 if m and m.group(2) == "0" else 1)
    finally:
        if eid:
            s.cleanup_call("env_destroy", env=eid)
        s.close()


if __name__ == "__main__":
    main()
