#!/usr/bin/env python3 -I
"""vmmate's Windows font set (crates/vmmate/src/winfonts.rs): open-licence fonts
metric-compatible with the core Windows families, fetched from each project's official release and
pinned by sha256 (archive and every extracted file). The controller copies them into every new
environment's C:\\windows\\Fonts; scripts/package.sh bundles the store as Contents/Resources/fonts.

  scripts/fetch-fonts.py [--store DIR]   fetch + verify + install (default <home>/fonts/vmmate-1)
  scripts/fetch-fonts.py --check [--store DIR]   verify an installed store only (exit 1 on a mismatch)

Licence facts are recorded in docs/compat/licences.md and licenses/fonts/ (review at release).
Nothing is modified or renamed (OFL Reserved Font Names)."""
import hashlib
import io
import os
import shutil
import sys
import tarfile
import tempfile
import urllib.request
import zipfile
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

GH = "https://raw.githubusercontent.com"
# (source id, url, archive sha256 or None for a single file, kind, {member path in archive: (file, sha256)})
SOURCES = [
    ("liberation-2.1.5",
     "https://github.com/liberationfonts/liberation-fonts/files/7261482/liberation-fonts-ttf-2.1.5.tar.gz",
     "7191c669bf38899f73a2094ed00f7b800553364f90e2637010a69c0e268f25d0", "tar", {
         "liberation-fonts-ttf-2.1.5/LiberationSans-Regular.ttf": ("LiberationSans-Regular.ttf", "76d04c18ea243f426b7de1f3ad208e927008f961dc5945e5aad352d0dfde8ee8"),
         "liberation-fonts-ttf-2.1.5/LiberationSans-Bold.ttf": ("LiberationSans-Bold.ttf", "788abee4c806d660e8aee46689dd8540cd4bb98da03dcc9d171ce3efd99a9173"),
         "liberation-fonts-ttf-2.1.5/LiberationSans-Italic.ttf": ("LiberationSans-Italic.ttf", "e5bae5c4cde31f22142753855f4f8fb86da6ff39955ed3c0a11248b0d16948b0"),
         "liberation-fonts-ttf-2.1.5/LiberationSans-BoldItalic.ttf": ("LiberationSans-BoldItalic.ttf", "698da70fc191cc5f33ad4d6d3fe830fe4624b898ea2e3169955928b7c491f1ee"),
         "liberation-fonts-ttf-2.1.5/LiberationSerif-Regular.ttf": ("LiberationSerif-Regular.ttf", "058ea80864aef09a23f45cbec2bb5400bc3dfbdea01c3f10538a21fcb497fb74"),
         "liberation-fonts-ttf-2.1.5/LiberationSerif-Bold.ttf": ("LiberationSerif-Bold.ttf", "d754ba427cfe0bca54ae052384baa8f842da5bd6550ad4da024ac441e7a7d5ce"),
         "liberation-fonts-ttf-2.1.5/LiberationSerif-Italic.ttf": ("LiberationSerif-Italic.ttf", "0e3dea9f8d613e006ccfa62201f33e265d19167bd0907725c3e145368b04fc2e"),
         "liberation-fonts-ttf-2.1.5/LiberationSerif-BoldItalic.ttf": ("LiberationSerif-BoldItalic.ttf", "f17db8af71e24d2066b587546021d4f0b296be389512b658dec3c09affeb11a7"),
         "liberation-fonts-ttf-2.1.5/LiberationMono-Regular.ttf": ("LiberationMono-Regular.ttf", "f2b83c763e8afd21709333370bed4774337fae82267937e2b5aea7e2fbd922c1"),
         "liberation-fonts-ttf-2.1.5/LiberationMono-Bold.ttf": ("LiberationMono-Bold.ttf", "bd62a0672d0b9b6710b01df434c80ad54fa5f0835207eb7b17b7a761463067bb"),
         "liberation-fonts-ttf-2.1.5/LiberationMono-Italic.ttf": ("LiberationMono-Italic.ttf", "605c01c711b44480a7508d349dfbf3264e81fa43d69e61cfa7d10b86e764c4d1"),
         "liberation-fonts-ttf-2.1.5/LiberationMono-BoldItalic.ttf": ("LiberationMono-BoldItalic.ttf", "79451f3c09fe25116098853b7a2ca6e2436220ccc11af022979adbcf195be130"),
         "liberation-fonts-ttf-2.1.5/LICENSE": ("licenses/liberation/LICENSE", "93fed46019c38bbe566b479d22148e2e8a1e85ada614accb0211c37b2c61c19b"),
     }),
    ("selawik-1.01", "https://github.com/microsoft/Selawik/releases/download/1.01/Selawik_Release.zip",
     "3f62c51e05e3b5a1e6241cf92a371f0be2ea1183aa87b30718bbd40832a8d423", "zip", {
         "selawk.ttf": ("selawk.ttf", "e9d98518d8ac2817782a9a382430463a2e0793ea68350b695bb727d9a830ee1c"),
         "selawkb.ttf": ("selawkb.ttf", "f0db5e174a90e0956ad7d2844bdca1d5e6da92ec65b2c04e57ba9b180668c904"),
         "selawkl.ttf": ("selawkl.ttf", "8e19d073091a1e869b5b0d48b925e605c0a4c6ece7df7b22a364fb065314c4c5"),
         "selawksb.ttf": ("selawksb.ttf", "0a9e9d0549a10f24bef9b3a29e06fe6e0b5c21e7a784c503b048a307841a7783"),
         "selawksl.ttf": ("selawksl.ttf", "8620960344f12093482cded984a1aafa5a57d24cbf7e9299da125ccf0e9d4102"),
     }),
    # the release zip has no licence file: the repository's at the 1.01 tag
    ("selawik-1.01-licence", f"{GH}/microsoft/Selawik/b65ff9ce7c4673e75ec5c622924a6b6f61f2f876/LICENSE.txt", None, "file",
     {"": ("licenses/selawik/LICENSE.txt", "77b7c2506d4efb22e09c8ccf10159f4956eab3ef7c007fef95de136bcf45300c")}),
]
# Carlito 1.104 and Caladea 1.001 publish no release archives: the files of the official
# repositories at a pinned commit.
for _name, _repo, _commit, _files, _lic in [
    ("carlito-1.104", "googlefonts/carlito", "3a810cab78ebd6e2e4eed42af9e8453c4f9b850a", [
        ("Carlito-Regular.ttf", "f6418f708baede9789daef5d458c0f53d2a888af9820e8062934e504fedc6595"),
        ("Carlito-Bold.ttf", "bb5d20f79b82599ec72983597437373a80f2d2085fa91fc144fd74e876a594db"),
        ("Carlito-Italic.ttf", "0b019225e58d702bfedcbd35c21696769f8ee115cb6343f84c2f240312450d1c"),
        ("Carlito-BoldItalic.ttf", "b32928186c119599e03ca6a1ffc680fdcb7fac95772f4b95d989cf6cd3861517")],
     "58402f82a7c332a700294988fe7554fbb0a63a8d27ccc1ee3bbc640311990a00"),
    ("caladea-1.001", "huertatipografica/Caladea", "336a529cfad3d103d6527752686f8331d13e820a", [
        ("Caladea-Regular.ttf", "f1e899278b7b4491aba5b6a8253c4b04c050cc59b21865be5c37559a775153cd"),
        ("Caladea-Bold.ttf", "ae3cb2dcbc925809dd29d2a44e9802211cab66be541bacbfc9c08c74b27c3742"),
        ("Caladea-Italic.ttf", "4359a8e24f748b6447b1ff6d7a174febe70961d29f8bb8634b56dacd740a3deb"),
        ("Caladea-BoldItalic.ttf", "ccabaa7b7e2fdf253d2b1a5fa699dd8a3df8d835a9eb285ad82631a677eb76c0")],
     "ccdab61d371d8c8683a128a92cd7d498dbdb1d37689f7cb21f1bf6b16658d213"),
]:
    for _f, _h in _files:
        SOURCES.append((f"{_name}/{_f}", f"{GH}/{_repo}/{_commit}/fonts/ttf/{_f}", None, "file", {"": (_f, _h)}))
    SOURCES.append((f"{_name}/OFL.txt", f"{GH}/{_repo}/{_commit}/OFL.txt", None, "file",
                    {"": (f"licenses/{_name.split('-')[0]}/OFL.txt", _lic)}))

CAP = 32 << 20  # the largest archive is 2.4 MB


def home():
    return os.environ.get("VMMATE_HOME") or os.path.join(os.path.expanduser("~"), ".vmmate")


def sha(b):
    return hashlib.sha256(b).hexdigest()


def fetch(url):
    with urllib.request.urlopen(url, timeout=120) as r:
        data = r.read(CAP + 1)
    if len(data) > CAP:
        sys.exit(f"{url}: larger than {CAP} bytes")
    return data


def members(kind, data, wanted):
    """{member: bytes} of the wanted members only (never extracted to disk by name)."""
    if kind == "file":
        return {"": data}
    out = {}
    if kind == "tar":
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as t:
            for m in t.getmembers():
                if m.name in wanted and m.isfile():
                    out[m.name] = t.extractfile(m).read()
    else:
        with zipfile.ZipFile(io.BytesIO(data)) as z:
            for n in z.namelist():
                if n in wanted:
                    out[n] = z.read(n)
    return out


def expected():
    """{store-relative file: sha256}"""
    return {f: h for _, _, _, _, m in SOURCES for f, h in m.values()}


def check(store):
    bad = []
    for f, h in sorted(expected().items()):
        p = os.path.join(store, f)
        if os.path.islink(p) or not os.path.isfile(p):
            bad.append(f"{f}: missing")
            continue
        with open(p, "rb") as fh:
            if sha(fh.read()) != h:
                bad.append(f"{f}: sha256 mismatch")
    return bad


def main():
    args = sys.argv[1:]
    store = os.path.join(home(), "fonts", "vmmate-1")
    if "--store" in args:
        store = os.path.abspath(args[args.index("--store") + 1])
    if "--check" in args:
        bad = check(store)
        print("\n".join(bad) if bad else f"fonts ok: {len(expected())} files in {store}")
        sys.exit(1 if bad else 0)
    if not check(store):
        print(f"fonts ok: {len(expected())} files in {store} (nothing to fetch)")
        return
    local = os.path.join(home(), "fonts", "vmmate-1")
    if os.path.abspath(local) != store and not check(local):
        # a verified home store (package.sh): copied, not downloaded again
        if os.path.lexists(store):
            shutil.rmtree(store)
        shutil.copytree(local, store, symlinks=False)
        bad = check(store)
        if bad:
            sys.exit("\n".join(bad))
        print(f"fonts installed: {len(expected())} files in {store} (from {local})")
        return
    stage = tempfile.mkdtemp(prefix=".vmmate-1-", dir=os.path.dirname(store) if os.path.isdir(os.path.dirname(store)) else None)
    try:
        for sid, url, arch_sha, kind, want in SOURCES:
            data = fetch(url)
            if arch_sha and sha(data) != arch_sha:
                sys.exit(f"{sid}: archive sha256 {sha(data)} != pinned {arch_sha}")
            got = members(kind, data, want)
            for member, (dest, h) in want.items():
                b = got.get(member)
                if b is None:
                    sys.exit(f"{sid}: {member or url} not in the download")
                if sha(b) != h:
                    sys.exit(f"{sid}: {dest} sha256 {sha(b)} != pinned {h}")
                p = os.path.join(stage, dest)
                os.makedirs(os.path.dirname(p), exist_ok=True)
                with open(p, "xb") as fh:
                    fh.write(b)
            print(f"{sid}: {len(want)} file(s) verified")
        with open(os.path.join(stage, "MANIFEST.tsv"), "w") as fh:
            fh.write("# vmmate-1 font store (scripts/fetch-fonts.py). Columns: file, sha256.\n")
            for f, h in sorted(expected().items()):
                fh.write(f"{f}\t{h}\n")
        os.makedirs(os.path.dirname(store), exist_ok=True)
        if os.path.lexists(store):
            shutil.rmtree(store)
        os.rename(stage, store)
        stage = None
    finally:
        if stage:
            shutil.rmtree(stage, ignore_errors=True)
    bad = check(store)
    if bad:
        sys.exit("\n".join(bad))
    print(f"fonts installed: {len(expected())} files in {store}")


if __name__ == "__main__":
    main()
