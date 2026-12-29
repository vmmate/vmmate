#!/usr/bin/env python3 -I
"""Check the vendored licence texts (licenses/**/SOURCES.tsv: every file's sha256) and that every
third-party Rust crate shipped in vmmate.app or its engine has a licence text (scripts/rust-notices.py,
driven by scripts/shipped-crates.tsv, which this gate holds to the build scripts). A check.sh gate
(docs/designs/packaging.md).

Licence classes (docs/licensing/provenance.md, LICENSING.md): every workspace crate carries a
provenance label, [package.metadata.vmmate.licence] in its Cargo.toml, with a class and a basis.
Class "engine" is LGPL-2.1-or-later: code ported from Wine (basis wine-port), code linked
statically into a Wine module or with Wine-derived code (wine-linked), code kept LGPL while its
origin is in doubt (held), and our own code that engine crates and own crates both link
(own-shared, LGPL-2.1-or-later). Class "own" is GPL-3.0-or-later: our own code with no Wine
ancestry (own), our own code that also holds Wine-ported parts with Wine's authors credited in
its LICENSE (own-ported), and our own code holding Wine-derived parts whose authors are not
credited yet (own-pending, which blocks --publication). The gate fails on a crate without a label,
on a label it does not know, and on a licence field that disagrees with the label's basis. It
keeps the provenance table in docs/licensing/provenance.md generated from the labels
(--write-provenance rewrites it), and checks that the root LICENSE is byte for byte
licenses/vmmate/GPL-3.0.txt.

It also checks the licence boundary of the engine: only crates whose SPDX expression offers an
option made solely of allow-listed engine licences (ENGINE_TERMS: LGPL-2.1-or-later and
LGPL-2.1-compatible permissive licences) may be linked into a Wine module or other LGPL code; own
code (GPL-3.0-or-later, or any other crate outside that allow list) is refused. LGPL glue loads
such a component at run time, as a separate dynamic library across a stable C ABI
(docs/designs/mfplat-rust.md §10, engine/media/vmmate_media.h; docs/designs/winemagic-boundary.md,
engine/winemagic/vmmate_display.h). Flagged, in tracked build scripts, Makefiles, patches,
Cargo.toml files and Rust sources: a refused crate built as a static library (`--crate-type`
lists containing `staticlib`, `crate-type = ["staticlib"]` or `#![crate_type = "staticlib"]`),
its static archive (lib<crate>.a) or dynamic library linked, or its sources included into an
engine crate. LGPL crates (crates/vmmate-ntmem, -nt, -server) may be linked. The other direction
is fine: own (GPL) crates may link LGPL crates.

It also checks third-party Rust licences across the resolved normal-dependency graph (one
`cargo metadata --offline --locked --all-features` run): third-party registry and path crates
(including third_party/) reached from engine crates must satisfy ENGINE_TERMS (or a named
THIRD_PARTY_EXCEPTIONS entry proved to be reached only through proc-macro crates), and those
reached from own crates must satisfy OWN_TERMS (GPL-3.0-or-later compatible).

It also checks licence headers and notices in tracked files under engine/ and
crates/vmmate-xtajit/pe/ (.md/.tsv documents and licence texts excepted), and in tracked source
files (.rs .c .h .m .mm .cpp .cc .hpp .S .asm .spec .idl .rc .sh .py .toml, including nested
fuzz packages; LICENSE files, *.md and test data excepted) of every engine-class crate: every
SPDX-License-Identifier line must be LGPL-2.1-or-later, optionally joined by AND with other
ENGINE_TERMS ids (patches too; no OR, no GPL id, no non-LGPL id alone), non-Lesser GNU General
Public License and PolyForm text are refused, and every compiled glue file under engine/ or
crates/vmmate-xtajit/pe/ (.c .h .m .mm .cpp .cc .hpp .spec .S .asm .idl .rc) must carry an
LGPL-2.1-or-later SPDX line or an LGPL notice (engine crate source files need no header line).

Retired licence ids (the old proprietary ids and the retired Shield id; RETIRED below) may not
appear in tracked source, script, test, config or root licence files any more."""
import argparse
import ast
from collections import deque
import glob
import hashlib
import json
import os
import posixpath
import re
import runpy
import shlex
import subprocess
import sys
import tempfile
import tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SHIPPED_LIST = "scripts/shipped-crates.tsv"
HOST_TRIPLE = "aarch64-apple-darwin"
FACE_TRIPLES = {
    "aarch64": "aarch64-pc-windows-gnullvm",
    "arm64ec": "arm64ec-pc-windows-msvc",
    "i386": "i686-pc-windows-gnu",
}
SHIPPED_BUILD_SCRIPTS = (
    "scripts/package.sh",
    "engine/build-arm64.sh",
    "crates/vmmate-xtajit/build.sh",
    "engine/media/build.sh",
    "engine/winemagic/build.sh",
    "scripts/build-d3d.sh",
    "scripts/build-engine-services.sh",
    "scripts/build-audio.sh",
    "scripts/build-module.py",
)
# Path components excluded from the build-script completeness scan (test/fuzz harnesses only). docs/ is
# excluded too: nothing there is shipped, and the source archive and the public copy leave most of it out.
BUILD_SCRIPT_EXCLUDED_DIRS = frozenset({"fuzz", "winetest", "tests", "testdata"})
# Tracked .sh and .py scripts (outside BUILD_SCRIPT_EXCLUDED_DIRS) that invoke `cargo build` or
# `cargo rustc` but do not build shipped app/engine artifacts: path -> one-line reason.
NOT_SHIPPING_SCRIPTS = {
    "crates/vmmate-dnsapi/glue/linux-wine-tests.sh": "test: Linux Wine test harness for vmmate-dnsapi",
    "crates/vmmate-heap/oracle/build.sh": "oracle: builds vmmate-heap staticlib for the Wine heap differential oracle",
    "crates/vmmate-rtlsync/oracle/build.sh": "oracle: builds vmmate-rtlsync staticlib for the Wine rtlsync differential oracle",
    "engine/build-public.sh": "tool: runs the shipping engine build scripts in order for a self-built engine",
    "engine/build-v2.sh": "tool: builds the frozen Rosetta x86_64 baseline engine, never packaged",
    "scripts/app-source.py": "tool: verifies the generated whole-app source archive builds offline",
    "scripts/build-app.sh": "tool: builds the command and its Windows parts for a self-built engine",
    "scripts/check.sh": "test: repository verification gate",
    "scripts/crt-linux-wt.sh": "test: Linux Wine test runner for vmmate-crt",
    "scripts/customer-path.py": "test: customer-path E2E harness building vmmate-storestate",
    "scripts/d3dcompiler-linux-wt.sh": "test: Linux Wine test runner for vmmate-d3dcompiler",
    "scripts/engine-source-drop.sh": "tool: verifies the generated LGPL engine source drop builds offline",
    "scripts/face-wine-tests.py": "test: Linux Wine test runner for Rust module faces",
    "scripts/gdi-wine-tests.py": "test: Wine test runner for vmmate-gdi",
    "scripts/linux-pregate.sh": "test: Linux cloud lane pregate CI script",
    "scripts/msi-probe/build.sh": "bench: builds out-of-workspace msi-probe measurement tool",
    "scripts/pgo.sh": "tool: PGO training and profile-match builds (shipped builds are in crates/vmmate-xtajit/build.sh)",
    "scripts/test-customer-path.py": "test: self-test for customer-path.py",
    "scripts/test-update-rc.sh": "test: update RC test harness building vmmate-update-test",
    "scripts/test-updater.sh": "test: updater test harness building vmmate-update-test",
    "scripts/w64face-probe.sh": "tool: diagnostic link probe for vmmate-d3d",
    "scripts/wic-difffuzz-linux.sh": "test: Linux differential fuzzer for vmmate-wic",
    "scripts/wic-linux-wt.sh": "test: Linux Wine test runner for vmmate-wic",
}
# Workspace crates built by the packaging/engine scripts that do not ship in the app or engine.
NOT_SHIPPED = {
    "vmmate-fixture": "test app built for the simulation e2e harness",
    "vmmate-carrier-tool": "build tool that writes PE shared-code carriers during staging",
}


# Own (GPL) crates still linked statically into an engine module, each with its owner and the
# decision it waits for. A new case fails the gate; a listed one that is gone is reported so the
# entry can be removed.
# Keyed by (file, crate): an exception covers that file only, never the crate's static library
# anywhere else. Empty since the display split (2026-10-19): winemagic.so loads
# libvmmate_display.dylib at run time (engine/winemagic/vmmate_display.h,
# docs/designs/winemagic-boundary.md).
KNOWN_STATIC = {}
# Names an own crate's dynamic library is installed under besides lib<crate>.dylib: linking any
# of them (-l<name>, or lib<name>.dylib as an input of a link command) is linking own GPL code
# into LGPL code too. Building such a library (its own -o and -install_name, as
# engine/winemagic/test-loader.sh builds a stand-in core) is not.
CLOSED_DYLIB_NAMES = {
    "vmmate-media": ["vmmate_media"],
    "vmmate-display": ["vmmate_display"],
}
# Names an own crate's unix library is installed under as <name>.so (without a lib prefix).
CLOSED_SO_NAMES = {
    "vmmate-xtajit": ["xtajit", "vmmate_x64", "vmmate_x86"],
}
# Libraries vmmate only ever loads at run time from LGPL glue, never links (the FFmpeg subset,
# docs/designs/mfplat-rust.md §9.3): any link of them in a tracked build file is flagged, and so
# is a Rust dependency on an FFmpeg binding crate.
RUNTIME_ONLY = {"ffmpeg": ["avcodec", "avformat", "avutil", "swresample"]}
# The one build file that links them: LGPL glue (Wine's winedmo demuxer) into winedmo_ffmpeg.so,
# which LGPL winedmo.so loads at run time.
RUNTIME_ONLY_LINKERS = {"engine/media/build-ffmpeg-glue.sh"}
# SPDX ids that code linked into an LGPL-2.1-or-later engine module may carry. Apache-2.0 is
# excluded (it does not combine with LGPL-2.1 on its own terms), and no GPL id is included.
ENGINE_TERMS = frozenset({
    "LGPL-2.1-or-later", "MIT", "Zlib", "BSD-2-Clause", "BSD-3-Clause", "0BSD", "ISC", "CC0-1.0",
})
# SPDX ids compatible with GPL-3.0-or-later (own crates). GPL-2.0-only, AGPL, SSPL, BUSL,
# CC-BY-NC, OpenSSL and unknown ids are refused.
OWN_TERMS = ENGINE_TERMS | frozenset({
    "Apache-2.0",
    "Apache-2.0 WITH LLVM-exception",
    "BSL-1.0",
    "Unlicense",
    "Unicode-3.0",
    "MPL-2.0",
    "GPL-2.0-or-later",
    "GPL-3.0-only",
    "GPL-3.0-or-later",
    "LGPL-3.0-or-later",
    "LGPL-2.1-only",
    "LGPL-3.0-only",
})
# Named third-party licence exceptions, keyed by (package name, exact licence expression).
# For an engine crate, an entry applies only when every normal-dependency path from that engine
# crate to the package passes through a proc-macro crate. An unused or changed entry fails.
THIRD_PARTY_EXCEPTIONS = {
    ("unicode-ident", "(MIT OR Apache-2.0) AND Unicode-3.0"): (
        "only the build-time macro crates (proc-macro2, syn, quote) use it, so none of it is "
        "linked into an engine module; its Unicode-3.0 data licence is permissive"
    ),
}


def package_licence(data, workspace_licence):
    """The license field of a parsed Cargo.toml's [package] as TOML reads it (any string form),
    `license.workspace = true` resolved to the workspace's; "" when the field is missing or is not
    a string, which every caller treats as a failure, never as the workspace default."""
    lic = data.get("package", {}).get("license")
    if isinstance(lic, dict) and set(lic) == {"workspace"} and lic["workspace"] is True:
        lic = workspace_licence
    return lic if isinstance(lic, str) else ""


def workspace_licence(root):
    """[workspace.package] license of the root Cargo.toml ("" when it has none)."""
    lic = load_toml(os.path.join(root, "Cargo.toml")).get("workspace", {}).get("package", {}).get("license")
    return lic if isinstance(lic, str) else ""


def crate_licences(root):
    """crate name -> licence string, from crates/*/Cargo.toml read as TOML (workspace inheritance
    resolved; "" for a crate without a license field)."""
    ws = workspace_licence(root)
    out = {}
    for toml in glob.glob(os.path.join(root, "crates", "*", "Cargo.toml")):
        data = load_toml(toml)
        name = data.get("package", {}).get("name")
        if name:
            out[name] = package_licence(data, ws)
    return out


OWN_LICENCE = "GPL-3.0-or-later"
ENGINE_LICENCE = "LGPL-2.1-or-later"
# retired licence ids (built from pieces so this file does not match itself)
RETIRED = (
    "LicenseRef-" + "vmmate-proprietary",
    "LicenseRef-" + "PolyForm-Shield-1.0.0",
)
# basis -> (class, the licence field the basis requires)
BASES = {
    "wine-port": ("engine", ENGINE_LICENCE),
    "wine-linked": ("engine", ENGINE_LICENCE),
    "held": ("engine", ENGINE_LICENCE),
    "own-shared": ("engine", ENGINE_LICENCE),
    "own": ("own", OWN_LICENCE),
    "own-ported": ("own", OWN_LICENCE),
    "own-pending": ("own", OWN_LICENCE),
}
LABEL_KEYS = {"class", "basis", "evidence", "wine-sources", "wine-modules", "other-ancestry", "fix"}
PROVENANCE_DOC = "docs/licensing/provenance.md"
ROOT_LICENCE = "LICENSE"
GPL_TEXT = "licenses/vmmate/GPL-3.0.txt"
DRAFT_MARKER = "DRAFT FOR LAWYER"
PUBLICATION_DRAFT_ROOT_FILES = ("LICENSING.md", "NOTICE", "CONTRIBUTING.md", "TRADEMARK.md")
FORBIDDEN_LEGAL_WORDS_RE = re.compile(r"\b(?:counsels?|lawyers?|attorneys?)\b", re.IGNORECASE)
PUBLISHED_LEGAL_ROOT_FILES = ("NOTICE", "LICENSING.md", "README.md", "CONTRIBUTING.md", "TRADEMARK.md")
TABLE_BEGIN = "<!-- provenance-table:begin (generated by scripts/check-licences.py --write-provenance) -->"
TABLE_END = "<!-- provenance-table:end -->"


def crate_labels(root):
    """crate name -> (crate dir relative to root, resolved licence, label table or None), from
    crates/*/Cargo.toml."""
    licences = crate_licences(root)
    out = {}
    for toml in sorted(glob.glob(os.path.join(root, "crates", "*", "Cargo.toml"))):
        data = load_toml(toml)
        name = data.get("package", {}).get("name")
        if not name:
            continue
        label = data["package"].get("metadata", {}).get("vmmate", {}).get("licence")
        out[name] = (os.path.relpath(os.path.dirname(toml), root), licences.get(name, ""), label)
    return out


def publication_blockers(labels):
    """--publication's refusal: one line per own-pending crate, with the Wine sources whose authors
    are not credited yet and the fix its label names (the fix field)."""
    lines = [f"not publishable: {len(pending(labels))} own crates hold Wine-derived parts whose authors are not credited yet (basis own-pending):"]
    for name in pending(labels):
        label = labels[name][2]
        fix = str(label.get("fix", "")).strip()
        lines.append(f"  {name}: derives from {', '.join(label.get('wine-sources') or [])}. {fix}")
    return "\n".join(lines)


def forbidden_legal_word_problems(root):
    """Refuse the whole words counsel(s), lawyer(s), attorney(s) in published files (NOTICE,
    LICENSING.md, README.md, CONTRIBUTING.md, TRADEMARK.md, docs/licensing/**, crates/*/LICENSE,
    crates/*/Cargo.toml). Licence texts under licenses/ are not scanned."""
    paths = [os.path.join(root, f) for f in PUBLISHED_LEGAL_ROOT_FILES]
    lic_docs_dir = os.path.join(root, "docs", "licensing")
    if os.path.isdir(lic_docs_dir):
        for dirpath, dirnames, filenames in os.walk(lic_docs_dir):
            dirnames.sort()
            for fn in sorted(filenames):
                paths.append(os.path.join(dirpath, fn))
    paths += sorted(glob.glob(os.path.join(root, "crates", "*", "LICENSE")))
    paths += sorted(glob.glob(os.path.join(root, "crates", "*", "Cargo.toml")))
    bad = []
    for p in paths:
        if not os.path.isfile(p):
            continue
        rel = os.path.relpath(p, root)
        text = open(p, encoding="utf-8", errors="replace").read()
        for lineno, line in enumerate(text.splitlines(), 1):
            m = FORBIDDEN_LEGAL_WORDS_RE.search(line)
            if m:
                bad.append(
                    f"{rel}:{lineno}: contains {m.group(0)!r} in a published file "
                    "(move open legal questions to docs/legal/open-questions.md)"
                )
    return bad


_LICENCE_SEP_RE = re.compile(r"^-{20,}\s*$", re.M)
_GNU_HEADER_RE = re.compile(r"^\s*GNU\s+(?:LESSER\s+)?GENERAL\s+PUBLIC\s+LICENSE\b", re.I | re.M)
_COPYRIGHT_CLAUSE_RE = re.compile(r"Copyright\s+(?:\([cC]\)\s*)?(?:19|20)\d{2}\b[^\n;]*", re.I)
_EMAIL_ANGLE_RE = re.compile(r"<[^<>\s@]+@[^<>\s@]+>")


def _wine_source_candidates(wine_sources):
    """Extract (full_path, basename) candidates from a label's wine-sources entries, stripping
    parenthetical comments, expanding comma-separated file lists, and trimming /* globs."""
    out = []
    for raw in wine_sources or ():
        clean = re.sub(r"\([^)]*\)", "", str(raw)).strip()
        base_dir = ""
        for part in (p.strip() for p in clean.split(",") if p.strip()):
            if "/" in part:
                base_dir = posixpath.dirname(part)
                path = part
            else:
                path = posixpath.join(base_dir, part) if base_dir else part
            if "*" in path:
                d = path.split("*")[0].rstrip("/")
                if d:
                    out.append((d, posixpath.basename(d)))
            else:
                out.append((path, posixpath.basename(path)))
    return out


def _notice_header(text):
    """Return the crate's notice header before the quoted GNU licence text (or separator line)."""
    cut = len(text)
    for pat in (_LICENCE_SEP_RE, _GNU_HEADER_RE):
        m = pat.search(text)
        if m and m.start() < cut:
            cut = m.start()
    return text[:cut]


def wine_licence_problems(root, labels):
    """Every wine-port and own-ported crate must have a LICENSE whose notice header (before the
    quoted licence text) carries at least one Wine-author copyright line (besides our own and the
    Free Software Foundation's), names Wine, and names at least one file from wine-sources (full
    path or base name)."""
    bad = []
    for name, (d, _, label) in sorted(labels.items()):
        if not isinstance(label, dict) or label.get("basis") not in ("wine-port", "own-ported"):
            continue
        lic_path = os.path.join(root, d, "LICENSE")
        if not os.path.isfile(lic_path):
            bad.append(f"{name}: basis {label['basis']} but no {d}/LICENSE naming Wine's authors")
            continue
        text = open(lic_path, encoding="utf-8", errors="replace").read()
        header = _notice_header(text)
        wine_authors = []
        for line in header.splitlines():
            for part in line.split(";"):
                m = _COPYRIGHT_CLAUSE_RE.search(part)
                if not m:
                    continue
                clause = m.group(0).strip()
                low = clause.lower()
                if ("oleg kozynenko" in low or "vmmate" in low
                        or "free software foundation" in low or "freetype project" in low
                        or "<" in _EMAIL_ANGLE_RE.sub("", clause)):
                    continue
                # Must have an author name after the copyright years.
                after_years = re.sub(
                    r"^Copyright\s+(?:\([cC]\)\s*)?(?:(?:19|20)\d{2}(?:\s*[-,]\s*(?:19|20)\d{2})*\s*)+",
                    "", clause, flags=re.I,
                ).strip()
                if re.search(r"[A-Za-z]{2,}", after_years):
                    wine_authors.append(clause)
        if not wine_authors:
            bad.append(f"{name} ({d}/LICENSE): no Wine author copyright line in notice header "
                       "(must credit Wine's authors besides our own and FSF lines)")
        if not re.search(r"\bWine\b", header):
            bad.append(f"{name} ({d}/LICENSE): notice header does not name Wine")
        cands = _wine_source_candidates(label.get("wine-sources"))
        matched = False
        for path, base in cands:
            if path and path in header:
                matched = True
                break
            if base and re.search(r"(?<![A-Za-z0-9_.-])" + re.escape(base) + r"(?![A-Za-z0-9_.-])", header):
                matched = True
                break
        if cands and not matched:
            bad.append(f"{name} ({d}/LICENSE): notice header names none of its wine-sources "
                       f"({', '.join(label.get('wine-sources') or [])})")
    return bad


def draft_marker_problems(root):
    """--publication refuses a draft marker in the licensing documents."""
    paths = [os.path.join(root, f) for f in PUBLICATION_DRAFT_ROOT_FILES]
    paths += sorted(glob.glob(os.path.join(root, "docs", "licensing", "*.md")))
    bad = []
    for p in paths:
        if not os.path.isfile(p):
            continue
        text = open(p, encoding="utf-8", errors="replace").read()
        if DRAFT_MARKER in text:
            bad.append(f"{os.path.relpath(p, root)}: contains draft marker {DRAFT_MARKER!r}")
    return bad


def root_licence_problem(root):
    """Root LICENSE must be byte for byte licenses/vmmate/GPL-3.0.txt."""
    root_p = os.path.join(root, ROOT_LICENCE)
    gpl_p = os.path.join(root, GPL_TEXT)
    try:
        have = open(root_p, "rb").read()
    except OSError:
        return f"{ROOT_LICENCE} is missing"
    try:
        want = open(gpl_p, "rb").read()
    except OSError:
        return f"{GPL_TEXT} is missing"
    if have != want:
        return f"{ROOT_LICENCE} differs from {GPL_TEXT} (must be byte for byte identical)"
    return None


def label_problems(labels):
    """One line per crate whose provenance label is missing, malformed, or disagrees with its
    licence field."""
    bad = []
    for name, (_, licence, label) in sorted(labels.items()):
        if not isinstance(label, dict):
            bad.append(f"{name}: no provenance label ([package.metadata.vmmate.licence], {PROVENANCE_DOC})")
            continue
        if not licence:
            bad.append(f"{name}: no license field (license = \"...\" or license.workspace = true): "
                       "a crate without one is never read as the workspace licence")
        unknown = sorted(set(label) - LABEL_KEYS)
        if unknown:
            bad.append(f"{name}: unknown label keys {unknown}")
        basis, cls = label.get("basis"), label.get("class")
        if basis not in BASES:
            bad.append(f"{name}: basis {basis!r} is not one of {sorted(BASES)}")
            continue
        want_class, want_licence = BASES[basis]
        if cls != want_class:
            bad.append(f"{name}: class {cls!r} disagrees with basis {basis!r} (class {want_class!r})")
        if licence != want_licence:
            bad.append(f"{name}: licence {licence!r} disagrees with its class {want_class!r} "
                       f"(basis {basis!r} needs license = {want_licence!r})")
        if not str(label.get("evidence", "")).strip():
            bad.append(f"{name}: the label has no evidence")
        for key in ("wine-sources", "wine-modules"):
            if not isinstance(label.get(key, []), list):
                bad.append(f"{name}: {key} must be a list")
        if basis in ("wine-port", "own-ported") and not label.get("wine-sources"):
            bad.append(f"{name}: basis {basis} names no wine-sources")
        if basis == "own-pending" and (not label.get("wine-sources") or not str(label.get("fix", "")).strip()):
            bad.append(f"{name}: basis own-pending needs the Wine-derived sources (wine-sources) and the fix (fix = ...)")
    return bad


def member_problems(root, labels):
    """The labelled crates (crates/*/Cargo.toml) must be exactly the workspace members: an empty or
    partial crate list never passes."""
    members = load_toml(os.path.join(root, "Cargo.toml")).get("workspace", {}).get("members", [])
    have = {d for d, _, _ in labels.values()}
    bad = []
    if not members or not have:
        bad.append("no workspace crates found (Cargo.toml [workspace] members, crates/*/Cargo.toml)")
    bad += [f"{m}: a workspace member without crates/<name>/Cargo.toml read by the gate" for m in sorted(set(members) - have)]
    bad += [f"{d}: a crate the gate read that is not a workspace member" for d in sorted(have - set(members))]
    return bad


def outside_crates(root):
    """Tracked Cargo.toml packages outside the workspace (cargo-fuzz harnesses, the root fuzz/
    workspace, tools under scripts/), third_party/ excepted: relative path -> parsed data."""
    r = subprocess.run(["git", "-C", root, "ls-files", "-z", "--", "*Cargo.toml"], capture_output=True, text=True)
    if r.returncode:
        sys.exit(f"git ls-files for the Cargo.toml files failed: {r.stderr.strip()}")
    members = set(load_toml(os.path.join(root, "Cargo.toml")).get("workspace", {}).get("members", []))
    out = {}
    for f in sorted(p for p in r.stdout.split("\0") if p.endswith("Cargo.toml")):
        d = os.path.dirname(f)
        if f == "Cargo.toml" or d in members or f.startswith("third_party/"):
            continue
        data = load_toml(os.path.join(root, f))
        if "package" in data:
            out[f] = data
    return out


def outside_problems(root, licences):
    """Every package outside the workspace declares its licence (never inherited, never missing).
    One under crates/<c>/ carries <c>'s licence (a harness follows the crate it exercises); any
    other carries one of the two class licences and keeps the boundary rule for the workspace crates
    it links (LGPL-only never links own code; own code may link LGPL)."""
    bad = []
    ws_deps = workspace_dependencies(root)
    crate_dirs = {d: n for n, (d, _, _) in crate_labels(root).items()}
    for f, data in outside_crates(root).items():
        lic = package_licence(data, "")
        parts = f.split("/")
        parent = crate_dirs.get("/".join(parts[:2])) if parts[0] == "crates" else None
        if not lic:
            bad.append(f"{f}: no license field (an out-of-workspace crate declares its own)")
            continue
        if parent is not None:
            if lic != licences.get(parent):
                bad.append(f"{f}: licence {lic!r} is not its crate's ({parent}: {licences.get(parent)!r})")
            continue
        if lic not in (OWN_LICENCE, ENGINE_LICENCE):
            bad.append(f"{f}: licence {lic!r} is neither {OWN_LICENCE!r} nor {ENGINE_LICENCE!r}")
            continue
        local_ws = data["workspace"].get("dependencies", {}) if isinstance(data.get("workspace"), dict) else ws_deps
        for dep in linked_dependencies(data, local_ws):
            if dep not in licences:
                continue
            if not offers_own(lic) and closed(licences[dep]):
                bad.append(f"{f}: LGPL-only but links {dep} ({licences[dep]})")
    return bad


def pending(labels):
    """Own crates that hold Wine-derived parts whose authors are not credited yet (basis
    own-pending): each blocks publication until its LICENSE names them and it becomes own-ported,
    or the parts are gone."""
    return sorted(n for n, (_, _, label) in labels.items() if (label or {}).get("basis") == "own-pending")


def provenance_table(labels):
    """The generated part of docs/licensing/provenance.md: counts and one row per crate."""
    def cell(v):
        if isinstance(v, list):
            v = "; ".join(v)
        v = " ".join(str(v or "").split()).replace("|", "\\|")
        return v or "-"
    counts = {}
    for _, _, label in labels.values():
        key = (label or {}).get("basis", "unlabelled")
        counts[key] = counts.get(key, 0) + 1
    engine = sum(n for b, n in counts.items() if BASES.get(b, ("",))[0] == "engine")
    own = sum(n for b, n in counts.items() if BASES.get(b, ("",))[0] == "own")
    lines = [TABLE_BEGIN, "",
             f"{len(labels)} crates: {engine} engine ("
             + ", ".join(f"{counts.get(b, 0)} {b}" for b in ("wine-port", "wine-linked", "held", "own-shared"))
             + f"), {own} own ("
             + ", ".join(f"{counts.get(b, 0)} {b}" for b in ("own", "own-ported", "own-pending"))
             + ").", "",
             "Publication blockers (own-pending): " + (", ".join(pending(labels)) or "none") + ".", "",
             "| Crate | Class | Basis | Licence | Wine sources | Wine modules | Other ancestry | Evidence |",
             "|---|---|---|---|---|---|---|---|"]
    for name, (d, licence, label) in sorted(labels.items()):
        label = label or {}
        lines.append("| " + " | ".join([f"[{name}](../../{d})", cell(label.get("class")), cell(label.get("basis")),
                                         cell(licence), cell(label.get("wine-sources")),
                                         cell(label.get("wine-modules")), cell(label.get("other-ancestry")),
                                         cell(label.get("evidence"))]) + " |")
    lines += ["", TABLE_END]
    return "\n".join(lines)


def provenance_doc(root, labels, write=False):
    """None when docs/licensing/provenance.md holds the current table; else why not. With write,
    rewrite the table between its markers instead."""
    path = os.path.join(root, PROVENANCE_DOC)
    try:
        text = open(path).read()
    except OSError:
        return f"{PROVENANCE_DOC} is missing"
    i, j = text.find(TABLE_BEGIN), text.find(TABLE_END)
    if i < 0 or j < i:
        return f"{PROVENANCE_DOC} has no table markers"
    new = text[:i] + provenance_table(labels) + text[j + len(TABLE_END):]
    if new == text:
        return None
    if write:
        with open(path, "w") as f:
            f.write(new)
        return None
    return f"{PROVENANCE_DOC} is stale: run scripts/check-licences.py --write-provenance"


def retired_ids(root):
    """Tracked files (outside this script) that still name a retired licence id."""
    pats = [a for p in RETIRED for a in ("-e", p)]
    r = subprocess.run(
        ["git", "-C", root, "grep", "-l", "-F", *pats, "--",
         "crates", "scripts", "tests", "engine", "packaging", "apps", "fuzz", "profiles", "licenses",
         "Cargo.toml", "LICENSE", "LICENSING.md", "NOTICE", "README.md", "CONTRIBUTING.md", "TRADEMARK.md"],
        capture_output=True, text=True,
    )
    if r.returncode not in (0, 1):
        sys.exit(f"git grep for the retired licence ids failed: {r.stderr.strip()}")
    return [f for f in r.stdout.split() if f != "scripts/check-licences.py"]


_SPDX_TOKEN_RE = re.compile(r"\s*(?:([()])|([A-Za-z0-9.+-]+))")
_SPDX_KEYWORDS = frozenset({"AND", "OR", "WITH"})
_SPDX_MAX_OPTIONS = 256


def spdx_options(licence):
    """Parse an SPDX expression (parentheses, WITH, AND, OR; precedence WITH > AND > OR) into
    DNF: a list of OR-separated options, each a list of AND-separated terms (with `A WITH B` as
    one term). Returns None when empty or unparseable (fail safe)."""
    s = licence.strip()
    if not s:
        return None
    tokens = []
    pos = 0
    n = len(s)
    while pos < n:
        m = _SPDX_TOKEN_RE.match(s, pos)
        if m is None:
            return None
        tok = m.group(1) or m.group(2)
        tokens.append(tok)
        pos = m.end()
    idx = 0

    def parse_term():
        nonlocal idx
        if idx >= len(tokens):
            raise ValueError("unexpected end")
        tok = tokens[idx]
        if tok in ("(", ")") or tok in _SPDX_KEYWORDS:
            raise ValueError(f"unexpected token {tok!r}")
        idx += 1
        if idx < len(tokens) and tokens[idx] == "WITH":
            idx += 1
            if idx >= len(tokens):
                raise ValueError("missing exception after WITH")
            exc = tokens[idx]
            if exc in ("(", ")") or exc in _SPDX_KEYWORDS:
                raise ValueError(f"unexpected exception {exc!r}")
            idx += 1
            return [[f"{tok} WITH {exc}"]]
        return [[tok]]

    def parse_atom():
        nonlocal idx
        if idx < len(tokens) and tokens[idx] == "(":
            idx += 1
            opts = parse_or()
            if idx >= len(tokens) or tokens[idx] != ")":
                raise ValueError("missing ')'")
            idx += 1
            return opts
        return parse_term()

    def parse_and():
        nonlocal idx
        opts = parse_atom()
        while idx < len(tokens) and tokens[idx] == "AND":
            idx += 1
            rhs = parse_atom()
            if len(opts) * len(rhs) > _SPDX_MAX_OPTIONS:
                raise ValueError("expression too large")
            opts = [a + b for a in opts for b in rhs]
        return opts

    def parse_or():
        nonlocal idx
        opts = parse_and()
        while idx < len(tokens) and tokens[idx] == "OR":
            idx += 1
            rhs = parse_and()
            if len(opts) + len(rhs) > _SPDX_MAX_OPTIONS:
                raise ValueError("expression too large")
            opts = opts + rhs
        return opts

    try:
        opts = parse_or()
    except ValueError:
        return None
    if idx != len(tokens):
        return None
    return opts


def spdx_satisfiable(licence, terms):
    """True when the SPDX expression parses and has at least one OR-option whose every AND-term
    is in terms."""
    opts = spdx_options(licence)
    return bool(opts) and any(all(t in terms for t in opt) for opt in opts)


def closed(licence):
    """True unless the SPDX expression has at least one OR-option whose every AND-term is in
    ENGINE_TERMS (empty or unparseable expressions fail safe as closed)."""
    return not spdx_satisfiable(licence, ENGINE_TERMS)


def offers_own(licence):
    """The crate may be used under the own licence: OWN_LICENCE is one of the expression's terms."""
    return any(OWN_LICENCE in opt for opt in (spdx_options(licence) or ()))


LINK_CMD_RE = re.compile(
    r"(?:-dynamiclib|-shared|-bundle)"
    r"|(?:^|[\s/(\"'\[{,=])(?:[\w.+$-]+-)?(?:clang(?:\+\+)?|gcc|g\+\+|winegcc|cc|ld(?:\.lld)?|lld(?:-link)?)(?:$|[\s\"'\)\],;])"
    r"|(?:^|[\s(\[,'\"])[\"']?\$(?:\{?(?:CC|cc|CXX|LD)(?:\[@\])?\}?|\((?:CC|CXX|LD)\))[\"']?(?:$|[\s\"'\)\],;])"
)
OUT_FLAG_RE = re.compile(
    r"""(?<![\w-])(?:(?:-o|-install_name)(?:["']?\s*,\s*["']?|\s+)\S+|-Wl,-install_name,\S+)"""
)
STATICLIB_FLAG_RE = re.compile(
    r"""--crate-type(?:["']?\s*,\s*["']?|[\s=]+)["']?(?:[A-Za-z0-9_-]+,)*staticlib(?![\w-])"""
)
COMMENT_TAIL_RE = re.compile(r"(?:^|\s)#.*")
CMD_SPLIT_RE = re.compile(r"&&|\|\||;|\|")


def static_links(files, licences):
    """(crate, path, line) for every closed crate built or referenced as a static library, or
    linked dynamically into another binary/library via a compiler or linker command."""
    rt_specs = []
    rt_tokens = []
    for name, libs in RUNTIME_ONLY.items():
        alt = "|".join(re.escape(n) for n in libs)
        rt_tokens.extend(libs)
        rt_specs.append((
            name,
            re.compile(r"(?<![\w-])-l\s*(?:" + alt + r")(?![\w.-])"),
            re.compile(r"(?<![\w.])lib(?:" + alt + r")\.a(?![\w.])"),
            re.compile(r"(?<![\w.])lib(?:" + alt + r")(?:\.\d+)*\.dylib(?![\w.])"),
        ))
    rt_any_re = re.compile("|".join(re.escape(t) for t in sorted(set(rt_tokens), key=len, reverse=True))) if rt_tokens else None

    closed_specs = []
    closed_tokens = []
    for crate, lic in licences.items():
        if not closed(lic):
            continue
        stem = crate.replace("-", "_")
        dylib_names = [stem] + CLOSED_DYLIB_NAMES.get(crate, [])
        so_names = dylib_names + CLOSED_SO_NAMES.get(crate, [])
        closed_tokens.append(crate)
        closed_tokens.extend(so_names)
        dylib_alt = "|".join(re.escape(n) for n in dylib_names)
        so_alt = "|".join(re.escape(n) for n in so_names)
        closed_specs.append((
            crate,
            re.compile(r"""(?:-p|--package)(?:["']?\s*,\s*["']?|[\s=]+)["']?""" + re.escape(crate) + r"(?![\w-])"),
            re.compile(
                r"(?<![\w.])(?:lib" + re.escape(stem) + r"(?:-[A-Za-z0-9_${}-]+)?\.a"
                r"|" + re.escape(stem) + r"(?:-[A-Za-z0-9_${}-]+)?\.lib)(?![\w.])"
            ),
            re.compile(r"(?<![\w-])-l\s*(?:" + so_alt + r")(?![\w.-])"),
            re.compile(
                r"(?<![\w.])(?:lib(?:" + dylib_alt + r")\.dylib"
                r"|(?:lib)?(?:" + so_alt + r")\.so)(?![\w.])"
            ),
        ))
    closed_any_re = re.compile("|".join(re.escape(t) for t in sorted(set(closed_tokens), key=len, reverse=True))) if closed_tokens else None

    found = []
    for path, text in files.items():
        if not any(k in text for k in ("staticlib", ".a", ".lib", "-l", ".dylib", ".so")):
            continue
        file_has_rt = path not in RUNTIME_ONLY_LINKERS and rt_any_re is not None and rt_any_re.search(text) is not None
        file_has_closed = closed_any_re is not None and closed_any_re.search(text) is not None
        if not file_has_rt and not file_has_closed:
            continue
        lines = text.splitlines()
        for i, line in enumerate(lines, 1):
            # a command continued over backslash-newlines counts as one line for -p/--crate-type
            j, cmd = i, line
            while "\\" in cmd and cmd.rstrip().endswith("\\") and j < len(lines):
                cmd = cmd.rstrip()[:-1] + " " + lines[j]
                j += 1
            # every rule below needs one of these; most lines (patches) have none
            if not any(k in cmd for k in ("staticlib", ".a", ".lib", "-l", ".dylib", ".so")):
                continue
            check_rt = file_has_rt and rt_any_re.search(cmd) is not None
            check_closed = file_has_closed and closed_any_re.search(cmd) is not None
            if not check_rt and not check_closed:
                continue
            cmd_nc = COMMENT_TAIL_RE.sub("", cmd)
            segs = CMD_SPLIT_RE.split(cmd_nc)
            if check_rt:
                no_out = OUT_FLAG_RE.sub(" ", cmd_nc)
                for name, flag_re, arc_re, dy_re in rt_specs:
                    if (flag_re.search(line)
                            or arc_re.search(line)
                            or (LINK_CMD_RE.search(no_out) and dy_re.search(no_out))):
                        found.append((name, path, i))
            if check_closed:
                has_staticlib = "staticlib" in cmd and STATICLIB_FLAG_RE.search(cmd) is not None
                cmd_segs = CMD_SPLIT_RE.split(cmd) if has_staticlib else ()
                link_inputs = [OUT_FLAG_RE.sub(" ", c) for c in segs if LINK_CMD_RE.search(c)]
                for crate, pkg_re, arc_re, flag_re, dy_re in closed_specs:
                    # one command at a time: `a && b` must not pair a's -p with b's crate type
                    built = has_staticlib and any(pkg_re.search(c) and STATICLIB_FLAG_RE.search(c) for c in cmd_segs)
                    archive = arc_re.search(line)
                    flag = flag_re.search(line)
                    # the dylib/.so itself as an input of any compiler/linker command (its own output
                    # -o/-install_name and copying, signing, dlopen or installing it do not count)
                    linked = any(dy_re.search(c) for c in link_inputs)
                    if built or archive or flag or linked:
                        found.append((crate, path, i))
    return sorted(set(found))


def load_toml(path):
    """A Cargo.toml (tomllib: Python 3.11 or later, which check.sh's python3 is; an older one
    fails the gate on import rather than skipping the check)."""
    with open(path, "rb") as f:
        return tomllib.load(f)


def workspace_dependencies(root):
    """[workspace.dependencies] of the root Cargo.toml ({} when missing)."""
    path = os.path.join(root, "Cargo.toml")
    if not os.path.isfile(path):
        return {}
    deps = load_toml(path).get("workspace", {}).get("dependencies", {})
    return deps if isinstance(deps, dict) else {}


def closed_dependencies(root, licences):
    """(closed crate, path, line) where an open-licence crate depends on a closed one: its code
    would be carried into whatever links the open crate (ntdll.so, wineserver). Linked dependency
    tables only (dependencies, target.*.dependencies; not dev- or build-dependencies), every form
    (tables, renamed via `package`, workspace-inherited)."""
    ws_deps = workspace_dependencies(root)
    found = []
    for toml in glob.glob(os.path.join(root, "crates", "*", "Cargo.toml")):
        data = load_toml(toml)
        name = data.get("package", {}).get("name")
        if not name or closed(licences.get(name, "")):
            continue
        for real in linked_dependencies(data, ws_deps):
            if real in licences and closed(licences[real]):
                found.append((real, os.path.relpath(toml, root), 0))
    return found


def linked_dependencies(data, ws_deps=None):
    """(real crate name) of every linked dependency of a parsed Cargo.toml (dependencies,
    target.*.dependencies; renamed via `package`, or via root `[workspace.dependencies]` when
    `workspace = true`)."""
    ws_deps = ws_deps or {}
    tables = [data.get("dependencies", {})]
    tables += [t.get("dependencies", {}) for t in data.get("target", {}).values() if isinstance(t, dict)]
    out = []
    for table in tables:
        if not isinstance(table, dict):
            continue
        for dep, spec in table.items():
            if isinstance(spec, dict):
                if isinstance(spec.get("package"), str):
                    real = spec["package"]
                elif spec.get("workspace") is True:
                    ws_spec = ws_deps.get(dep)
                    real = (ws_spec["package"]
                            if isinstance(ws_spec, dict) and isinstance(ws_spec.get("package"), str)
                            else dep)
                else:
                    real = dep
            else:
                real = dep
            out.append(real)
    return out


def ffmpeg_bindings(root):
    """(\"ffmpeg\", path, 0) for a crate depending on an FFmpeg binding crate (ffmpeg-*, *ffmpeg*,
    libav*): vmmate loads FFmpeg only at run time from LGPL glue."""
    found = []
    for toml in glob.glob(os.path.join(root, "crates", "*", "Cargo.toml")):
        data = load_toml(toml)
        tables = [data.get(k, {}) for k in ("dependencies", "build-dependencies", "dev-dependencies")]
        tables += [t.get(k, {}) for t in data.get("target", {}).values() for k in ("dependencies", "build-dependencies")]
        for table in tables:
            for dep, spec in table.items():
                real = spec.get("package", dep) if isinstance(spec, dict) else dep
                if "ffmpeg" in real.lower() or real.lower().startswith(("libav", "avcodec", "avformat")):
                    found.append(("ffmpeg", os.path.relpath(toml, root), 0))
    return found


FFMPEG_IN_RUST = re.compile(
    r'rustc-link-lib=(?:(?:dylib|static|framework)=)?(?:avcodec|avformat|avutil|swresample)\b'
    r'|#\[link\([^)]*\bname\s*=\s*"(?:avcodec|avformat|avutil|swresample)"'
    r'|\blib(?:avcodec|avformat|avutil|swresample)\b')


def ffmpeg_in_rust(files, owners, licences):
    """(\"ffmpeg\", path, line) for closed crates' Rust sources and build scripts that link or
    load FFmpeg themselves (rustc-link-lib, #[link(name = ...)], or a libav* name to dlopen /
    LoadLibrary): only LGPL glue loads it."""
    found = []
    for path, text in files.items():
        crate = owners.get(path)
        if not crate or not closed(licences.get(crate, "")):
            continue
        if not any(k in text for k in ("avcodec", "avformat", "avutil", "swresample")):
            continue
        for i, line in enumerate(text.splitlines(), 1):
            if FFMPEG_IN_RUST.search(re.sub(r"//.*", "", line)):
                found.append(("ffmpeg", path, i))
    return found


def rust_sources(root):
    """Tracked .rs files under crates/<dir>/, with the crate each belongs to."""
    names = {}
    for toml in glob.glob(os.path.join(root, "crates", "*", "Cargo.toml")):
        m = re.search(r'^name\s*=\s*"([^"]+)"', open(toml).read(), re.M)
        if m:
            names[os.path.basename(os.path.dirname(toml))] = m.group(1)
    tracked = subprocess.run(["git", "-C", root, "ls-files", "crates"], capture_output=True, text=True,
                             check=True).stdout.split()
    files, owners = {}, {}
    for f in tracked:
        parts = f.split("/")
        if f.endswith(".rs") and len(parts) > 2 and parts[1] in names:
            try:
                files[f] = open(os.path.join(root, f), errors="replace").read()
            except OSError:
                continue
            owners[f] = names[parts[1]]
    return files, owners


def _strip_rust_comments(text):
    """Replace // and nested /* */ comments with spaces, keeping newlines and string literals intact."""
    out, i, n = [], 0, len(text)
    while i < n:
        c = text[i]
        if c == "/" and i + 1 < n and text[i + 1] == "/":
            j = text.find("\n", i + 2)
            if j < 0:
                out.append(" " * (n - i))
                break
            out.append(" " * (j - i))
            i = j
        elif c == "/" and i + 1 < n and text[i + 1] == "*":
            depth, j = 1, i + 2
            while j < n and depth > 0:
                if text[j:j + 2] == "/*":
                    depth += 1
                    j += 2
                elif text[j:j + 2] == "*/":
                    depth -= 1
                    j += 2
                else:
                    j += 1
            out.append(" " + "\n" * text.count("\n", i, j))
            i = j
        elif (c in ("r", "b", "c")
              and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_"))
              and (text[i:i + 2] in ('r"', 'r#', 'b"', 'c"') or text[i:i + 3] in ('br"', 'br#', 'cr"', 'cr#'))):
            j = i + (1 if c in ("b", "c") else 0)
            if j < n and text[j] == "r":
                k = j + 1
                while k < n and text[k] == "#":
                    k += 1
                if k < n and text[k] == '"':
                    end_pat = '"' + "#" * (k - j - 1)
                    end = text.find(end_pat, k + 1)
                    end = n if end < 0 else end + len(end_pat)
                    out.append(text[i:end])
                    i = end
                    continue
            if j < n and text[j] == '"':
                k = j + 1
                while k < n:
                    if text[k] == "\\":
                        k += 2
                    elif text[k] == '"':
                        k += 1
                        break
                    else:
                        k += 1
                out.append(text[i:k])
                i = k
                continue
            out.append(c)
            i += 1
        elif c == '"':
            j = i + 1
            while j < n:
                if text[j] == "\\":
                    j += 2
                elif text[j] == '"':
                    j += 1
                    break
                else:
                    j += 1
            out.append(text[i:j])
            i = j
        else:
            out.append(c)
            i += 1
    return "".join(out)


_RS_PATH_PREFILTER_RE = re.compile(r'#\s*\[[^\]]*\bpath\s*=')
_RS_LINK_PREFILTER_RE = re.compile(r'#\s*\[[^\]]*\blink\s*\(')
_RS_STR_RE = re.compile(r'"((?:\\.|[^"\\])*)"|r(#*)"(.*?)"\2', re.S)
_RS_PATH_ATTR_RE = re.compile(r'#\s*\[\s*path\s*=\s*(?:"((?:\\.|[^"\\])*)"|r(#*)"(.*?)"\2)\s*\]', re.S)
_RS_INCLUDE_STR_RE = re.compile(r'\binclude!\s*[\(\[\{]\s*(?:"((?:\\.|[^"\\])*)"|r(#*)"(.*?)"\2)\s*,?\s*[\)\]\}]', re.S)
_RS_INCLUDE_CONCAT_RE = re.compile(
    r'\binclude!\s*[\(\[\{]\s*concat!\s*[\(\[\{]\s*'
    r'(env!\s*[\(\[\{]\s*"CARGO_MANIFEST_DIR"\s*[\)\]\}]\s*,\s*)?'
    r'((?:(?:"(?:\\.|[^"\\])*"|r#*"[^"]*"#*)\s*,?\s*)+)'
    r'[\)\]\}]\s*,?\s*[\)\]\}]',
    re.S,
)
_RUSTC_LINK_LIB_RE = re.compile(r'cargo::?rustc-link-lib=(?:[A-Za-z0-9_:,+-]+=)?([A-Za-z0-9_./-]+)')
_RS_LINK_ATTR_RE = re.compile(r'#\s*\[\s*link\s*\([^)]*\bname\s*=\s*"([^"]+)"', re.S)


def closed_source_includes(files, owners, licences, crate_dirs=None):
    """(closed crate, file, line) where an engine crate's crates/<dir>/src/**.rs or build.rs
    includes a file inside a closed crate's directory via #[path = ...], include!(...), or
    include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), ...)). Files under tests/, benches/, fuzz/,
    and examples/ do not count."""
    if crate_dirs is None:
        crate_dirs = {}
        for p, c in owners.items():
            parts = p.split("/")
            if len(parts) >= 2 and parts[0] == "crates":
                crate_dirs.setdefault(c, "/".join(parts[:2]))
    closed_dirs = [
        (d.replace(os.sep, "/").rstrip("/"), c)
        for c, d in crate_dirs.items()
        if closed(licences.get(c, ""))
    ]
    if not closed_dirs:
        return []
    found = []
    for path, text in files.items():
        crate = owners.get(path)
        if not crate or closed(licences.get(crate, "")):
            continue
        parts = path.split("/")
        if len(parts) < 3 or parts[0] != "crates":
            continue
        if not (parts[2] == "src" or (len(parts) == 3 and parts[2] == "build.rs")):
            continue
        if "include!" not in text and _RS_PATH_PREFILTER_RE.search(text) is None:
            continue
        stripped = _strip_rust_comments(text)
        file_dir = posixpath.dirname(path)
        manifest_dir = "/".join(parts[:2])
        refs = []
        for m in _RS_PATH_ATTR_RE.finditer(stripped):
            rel = m.group(1) if m.group(1) is not None else m.group(3)
            refs.append((m.start(), file_dir, rel))
        for m in _RS_INCLUDE_STR_RE.finditer(stripped):
            rel = m.group(1) if m.group(1) is not None else m.group(3)
            refs.append((m.start(), file_dir, rel))
        for m in _RS_INCLUDE_CONCAT_RE.finditer(stripped):
            pieces = [sm.group(1) if sm.group(1) is not None else sm.group(3)
                      for sm in _RS_STR_RE.finditer(m.group(2))]
            joined = "".join(pieces)
            if m.group(1):
                refs.append((m.start(), manifest_dir, joined.lstrip("/")))
            else:
                refs.append((m.start(), file_dir, joined))
        for pos, base_dir, rel in refs:
            target = posixpath.normpath(posixpath.join(base_dir, rel.replace("\\", "/")))
            for cdir, closed_crate in closed_dirs:
                if target == cdir or target.startswith(cdir + "/"):
                    found.append((closed_crate, path, stripped.count("\n", 0, pos) + 1))
    return sorted(set(found))


def _closed_lib_owner(raw_name, lib_to_crate):
    base = posixpath.basename(raw_name)
    if base in lib_to_crate:
        return lib_to_crate[base]
    if base.endswith(".a") and base.startswith("lib"):
        stem = base[3:-2].split("-", 1)[0]
        if stem in lib_to_crate:
            return lib_to_crate[stem]
    elif base.endswith(".lib"):
        stem = base[:-4].split("-", 1)[0]
        if stem in lib_to_crate:
            return lib_to_crate[stem]
    elif base.endswith(".dylib") and base.startswith("lib"):
        stem = base[3:-6]
        if stem in lib_to_crate:
            return lib_to_crate[stem]
    elif base.endswith(".so"):
        stem = base[:-3]
        if stem in lib_to_crate:
            return lib_to_crate[stem]
        if stem.startswith("lib") and stem[3:] in lib_to_crate:
            return lib_to_crate[stem[3:]]
    return None


def closed_rust_links(files, owners, licences):
    """(closed crate, path, line) for cargo:rustc-link-lib=[kind=]<name> in a non-closed build.rs
    or #[link(name = \"<name>\")] in an engine crate's .rs naming a closed crate's library."""
    lib_to_crate = {}
    for crate, lic in licences.items():
        if not closed(lic):
            continue
        stem = crate.replace("-", "_")
        for n in [stem] + CLOSED_DYLIB_NAMES.get(crate, []) + CLOSED_SO_NAMES.get(crate, []):
            lib_to_crate[n] = crate
    if not lib_to_crate:
        return []
    found = []
    for path, text in files.items():
        crate = owners.get(path)
        if crate and closed(licences.get(crate, "")):
            continue
        is_build_rs = path == "build.rs" or path.endswith("/build.rs")
        is_engine_rs = bool(crate) and not closed(licences.get(crate, ""))
        if not is_build_rs and not is_engine_rs:
            continue
        has_ll = "rustc-link-lib" in text
        has_la = is_engine_rs and _RS_LINK_PREFILTER_RE.search(text) is not None
        if not has_ll and not has_la:
            continue
        stripped = _strip_rust_comments(text)
        if has_ll:
            for m in _RUSTC_LINK_LIB_RE.finditer(stripped):
                hit = _closed_lib_owner(m.group(1), lib_to_crate)
                if hit:
                    found.append((hit, path, stripped.count("\n", 0, m.start()) + 1))
        if has_la:
            for m in _RS_LINK_ATTR_RE.finditer(stripped):
                hit = _closed_lib_owner(m.group(1), lib_to_crate)
                if hit:
                    found.append((hit, path, stripped.count("\n", 0, m.start()) + 1))
    return sorted(set(found))


_RS_CRATE_TYPE_STATICLIB_RE = re.compile(
    r'#\s*!\s*\[[^\]]*\bcrate_type\s*=\s*(?:"staticlib"|r(#*)"staticlib"\1)', re.S
)


def staticlib_in_rust(files, owners, licences):
    """(closed crate, path, line) for closed crates declaring `#![crate_type = "staticlib"]`
    (including inside `#![cfg_attr(..., crate_type = "staticlib")]`) in Rust source."""
    found = []
    for path, text in files.items():
        crate = owners.get(path)
        if not crate or not closed(licences.get(crate, "")):
            continue
        if "crate_type" not in text or "staticlib" not in text:
            continue
        stripped = _strip_rust_comments(text)
        for m in _RS_CRATE_TYPE_STATICLIB_RE.finditer(stripped):
            found.append((crate, path, stripped.count("\n", 0, m.start()) + 1))
    return sorted(set(found))


def staticlib_declared(root, licences):
    """Closed crates whose Cargo.toml [lib] crate-type / crate_type includes staticlib."""
    found = []
    for toml in glob.glob(os.path.join(root, "crates", "*", "Cargo.toml")):
        data = load_toml(toml)
        name = data.get("package", {}).get("name")
        if not name or not closed(licences.get(name, "")):
            continue
        lib = data.get("lib", {})
        if not isinstance(lib, dict):
            continue
        for key in ("crate-type", "crate_type"):
            val = lib.get(key)
            if isinstance(val, list) and all(isinstance(v, str) for v in val) and "staticlib" in val:
                found.append((name, os.path.relpath(toml, root), 0))
                break
    return found


def boundary(root):
    tracked = subprocess.run(["git", "-C", root, "ls-files"], capture_output=True, text=True, check=True).stdout.split()
    keep = [
        f for f in tracked
        if f.endswith((".sh", ".patch", "Makefile.in", "Makefile", ".mk", "Cargo.toml", "build.rs"))
        or (f.startswith("scripts/build-") and f.endswith(".py"))
        or (f.startswith("engine/") and f.endswith(".py"))
    ]
    files = {}
    for f in keep:
        try:
            files[f] = open(os.path.join(root, f), errors="replace").read()
        except OSError:
            continue
    licences = crate_licences(root)
    crate_dirs = {name: d for name, (d, _, _) in crate_labels(root).items()}
    rs, owners = rust_sources(root)
    rust_link_files = {**rs, **{p: t for p, t in files.items() if p == "build.rs" or p.endswith("/build.rs")}}
    hits = (static_links(files, licences) + closed_dependencies(root, licences)
            + staticlib_declared(root, licences) + staticlib_in_rust(rs, owners, licences)
            + ffmpeg_bindings(root) + ffmpeg_in_rust(rs, owners, licences)
            + closed_source_includes(rs, owners, licences, crate_dirs)
            + closed_rust_links(rust_link_files, owners, licences))
    new, known, gone = classify(hits, KNOWN_STATIC)
    if new:
        sys.exit("own code linked statically (load it at run time as a separate dylib instead):\n" +
                 "\n".join(f"  {c}: {p}:{l}" for c, p, l in new))
    return known, gone


def cargo_metadata(root):
    """Run `cargo metadata --offline --locked --all-features --format-version 1` once for root."""
    cmd = ["cargo", "metadata", "--offline", "--locked", "--all-features", "--format-version", "1"]
    try:
        res = subprocess.run(cmd, cwd=root, check=True, capture_output=True, text=True)
    except (OSError, subprocess.CalledProcessError) as e:
        detail = (getattr(e, "stderr", None) or getattr(e, "stdout", None) or str(e)).strip()
        sys.exit(f"third-party licences: cargo metadata failed: {detail}")
    return json.loads(res.stdout)


def _normal_bfs(start_id, nodes, stop_predicate=None):
    """BFS from start_id over normal-dependency edges (dep_kind.kind is None). Returns
    {pkg_id: parent_pkg_id} (parent of start_id is None). Edges to targets matching
    stop_predicate are not traversed."""
    parent = {start_id: None}
    queue = deque([start_id])
    while queue:
        u = queue.popleft()
        node = nodes.get(u)
        if not node:
            continue
        for dep in node.get("deps", ()):
            if not any(k.get("kind") is None for k in dep.get("dep_kinds", ())):
                continue
            v = dep["pkg"]
            if v in parent:
                continue
            if stop_predicate is not None and stop_predicate(v):
                continue
            parent[v] = u
            queue.append(v)
    return parent


def _format_dep_path(target_id, parent, pkgs):
    chain = []
    cur = target_id
    while cur is not None:
        chain.append(pkgs[cur]["name"])
        cur = parent[cur]
    chain.reverse()
    return " -> ".join(chain)


def _is_proc_macro(pkg):
    return any("proc-macro" in t.get("kind", ()) for t in pkg.get("targets", ()))


def third_party_licence_problems(meta, exceptions=THIRD_PARTY_EXCEPTIONS):
    """Check third-party package licences across the resolved normal-dependency graph from parsed
    `cargo metadata` JSON. Returns a list of problem strings; empty when clean."""
    pkgs = {p["id"]: p for p in meta.get("packages", ())}
    nodes = {n["id"]: n for n in meta.get("resolve", {}).get("nodes", ())}
    ws_members = set(meta.get("workspace_members", ()))
    if not ws_members:
        return ["no workspace members in cargo metadata"]

    is_pm = {pid: _is_proc_macro(p) for pid, p in pkgs.items()}
    stop_pm = lambda pid: is_pm.get(pid, False)

    used_exceptions = set()
    eng_fail = {}
    own_fail = {}

    ws_sorted = sorted(ws_members, key=lambda pid: (pkgs[pid]["name"], pid))
    for root_id in ws_sorted:
        root_pkg = pkgs[root_id]
        root_lic = root_pkg.get("license") or ""
        is_engine = not closed(root_lic)

        full_parent = _normal_bfs(root_id, nodes)
        non_pm_parent = _normal_bfs(root_id, nodes, stop_predicate=stop_pm) if is_engine else None

        for tp_id in sorted(full_parent, key=lambda pid: (pkgs[pid]["name"], pkgs[pid].get("version", ""), pid)):
            if tp_id in ws_members:
                continue
            p = pkgs[tp_id]
            name = p["name"]
            ver = p.get("version", "")
            lic = (p.get("license") or "").strip()
            exc_key = (name, lic)

            if not lic:
                if exc_key in exceptions:
                    used_exceptions.add(exc_key)
                    if is_engine and tp_id in non_pm_parent:
                        eng_fail.setdefault(
                            tp_id,
                            f"{name} {ver}: no license field; THIRD_PARTY_EXCEPTIONS entry requires "
                            f"a proc-macro path for engine crates, but reached from {root_pkg['name']} "
                            f"without one ({_format_dep_path(tp_id, non_pm_parent, pkgs)})",
                        )
                else:
                    msg = (f"{name} {ver}: no license field (license-file only; read its licence text "
                           f"and add a named exception in THIRD_PARTY_EXCEPTIONS if compatible; "
                           f"reached via {_format_dep_path(tp_id, full_parent, pkgs)})")
                    (eng_fail if is_engine else own_fail).setdefault(tp_id, msg)
                continue

            if is_engine:
                if not closed(lic):
                    continue
                if exc_key in exceptions:
                    used_exceptions.add(exc_key)
                    if tp_id in non_pm_parent:
                        eng_fail.setdefault(
                            tp_id,
                            f"{name} {ver} ({lic}): THIRD_PARTY_EXCEPTIONS entry requires a proc-macro "
                            f"path for engine crates, but reached from {root_pkg['name']} without one "
                            f"({_format_dep_path(tp_id, non_pm_parent, pkgs)})",
                        )
                else:
                    eng_fail.setdefault(
                        tp_id,
                        f"{name} {ver}: licence {lic!r} is not satisfiable with ENGINE_TERMS "
                        f"(reached from engine crate {root_pkg['name']}: "
                        f"{_format_dep_path(tp_id, full_parent, pkgs)})",
                    )
            else:
                if spdx_satisfiable(lic, OWN_TERMS):
                    continue
                if exc_key in exceptions:
                    used_exceptions.add(exc_key)
                else:
                    own_fail.setdefault(
                        tp_id,
                        f"{name} {ver}: licence {lic!r} is not satisfiable with OWN_TERMS "
                        f"(reached from own crate {root_pkg['name']}: "
                        f"{_format_dep_path(tp_id, full_parent, pkgs)})",
                    )

    bad = []
    for tp_id in sorted(eng_fail, key=lambda pid: (pkgs[pid]["name"], pkgs[pid].get("version", ""), pid)):
        bad.append(eng_fail[tp_id])
    for tp_id in sorted(own_fail, key=lambda pid: (pkgs[pid]["name"], pkgs[pid].get("version", ""), pid)):
        bad.append(own_fail[tp_id])
    for key in sorted(set(exceptions) - used_exceptions):
        bad.append(f"{key[0]} ({key[1]!r}): unused entry in THIRD_PARTY_EXCEPTIONS (remove it)")
    return bad


ENGINE_GLUE_EXTS = (".c", ".h", ".m", ".mm", ".cpp", ".cc", ".hpp", ".spec", ".S", ".asm", ".idl", ".rc")
ENGINE_CRATE_SOURCE_EXTS = (".rs",) + ENGINE_GLUE_EXTS + (".sh", ".py", ".toml")
_ENGINE_SPDX_LINE_RE = re.compile(r"(?i)SPDX-License-Identifier:\s*(.*)")
_ENGINE_SPDX_NOTE_RE = re.compile(r"\s+\(([^()]*)\)$")
_ENGINE_SPDX_NOTE_BAD_RE = re.compile(r"(?i)(?:^|[^a-z])a?gpl|polyform")
_ENGINE_SPDX_NOTE_OP_RE = re.compile(r"\b(?:OR|AND)\b")
_ENGINE_COMMENT_SEP = r"(?:[ \t]+|[ \t]*\r?\n[ \t\r\n*#;<!/+-]*)"
_ENGINE_GPL_TEXT_RE = re.compile(
    r"(?i)\bGNU" + _ENGINE_COMMENT_SEP + r"General" + _ENGINE_COMMENT_SEP
    + r"Public" + _ENGINE_COMMENT_SEP + r"License\b"
)
_ENGINE_LESSER_PREFIX_RE = re.compile(r"(?i)\bLesser" + _ENGINE_COMMENT_SEP + r"$")
_ENGINE_LGPL_NOTICE_RE = re.compile(
    r"(?i)\bLesser" + _ENGINE_COMMENT_SEP + r"General" + _ENGINE_COMMENT_SEP
    + r"Public" + _ENGINE_COMMENT_SEP + r"License\b"
)
_ENGINE_POLYFORM_RE = re.compile(r"(?i)PolyForm")


def _engine_spdx_valid(raw):
    """True when raw (after `SPDX-License-Identifier:` and comment closers) is LGPL-2.1-or-later,
    optionally joined by AND with other ids in ENGINE_TERMS, with an optional trailing
    parenthetical note such as `(see crates/foo/LICENSE)`. No OR, no GPL id, and no standalone
    non-LGPL id."""
    expr = raw
    opts = spdx_options(expr)
    if opts is None:
        m = _ENGINE_SPDX_NOTE_RE.search(expr)
        if not m:
            return False
        note = m.group(1)
        if (_ENGINE_SPDX_NOTE_BAD_RE.search(note) or _ENGINE_SPDX_NOTE_OP_RE.search(note)
                or spdx_options(note) is not None):
            return False
        expr = expr[:m.start()].strip()
        opts = spdx_options(expr)
    return bool(opts) and len(opts) == 1 and ENGINE_LICENCE in opts[0] and all(t in ENGINE_TERMS for t in opts[0])


_ENGINE_SOURCE_EXTS = ENGINE_CRATE_SOURCE_EXTS + (".patch", ".mk", ".plist", ".json", ".pl", ".rb", ".swift")


def _engine_licence_excluded(path):
    """Documents (.md, .tsv) and licence texts are not covered by the engine header checks;
    files with source extensions are never skipped."""
    if path.endswith((".md", ".tsv")):
        return True
    if path.endswith(_ENGINE_SOURCE_EXTS):
        return False
    base = posixpath.basename(path).upper()
    return base.startswith(("LICENSE", "LICENCE", "COPYING"))


def _engine_file_licence_problems(path, text, require_header=False):
    """Check one engine glue, patch, or engine-crate source file for disallowed SPDX lines,
    non-Lesser GNU General Public License text, PolyForm references, and (when require_header)
    a mandatory LGPL-2.1-or-later SPDX line or LGPL notice."""
    if path.endswith(".patch"):
        # Removed diff lines ('-' but not '---') are not scanned; replace with a non-matching
        # sentinel so line numbers stay exact and multi-line regexes cannot bridge across them.
        text = "\n".join(
            "\x00" if (ln.startswith("-") and not ln.startswith("---")) else ln
            for ln in text.splitlines()
        )
    bad = []
    lower = text.lower()
    has_valid_lgpl_spdx = False

    if "spdx-license-identifier:" in lower:
        for i, line in enumerate(text.splitlines(), 1):
            m = _ENGINE_SPDX_LINE_RE.search(line)
            if not m:
                continue
            raw = re.sub(r"\s*(?:\*/|-->)\s*$", "", m.group(1).strip())
            if _engine_spdx_valid(raw):
                has_valid_lgpl_spdx = True
            else:
                bad.append(f"{path}:{i}: disallowed SPDX-License-Identifier {raw!r} "
                           "(expected LGPL-2.1-or-later, optionally AND other ENGINE_TERMS)")

    if "general" in lower and "public" in lower and "license" in lower:
        for m in _ENGINE_GPL_TEXT_RE.finditer(text):
            prefix = text[max(0, m.start() - 80):m.start()]
            if not _ENGINE_LESSER_PREFIX_RE.search(prefix):
                lineno = text.count("\n", 0, m.start()) + 1
                bad.append(f"{path}:{lineno}: non-Lesser GNU General Public License text")

    if "polyform" in lower:
        for m in _ENGINE_POLYFORM_RE.finditer(text):
            lineno = text.count("\n", 0, m.start()) + 1
            bad.append(f"{path}:{lineno}: PolyForm licence reference")

    if require_header and not has_valid_lgpl_spdx and not _ENGINE_LGPL_NOTICE_RE.search(text):
        bad.append(f"{path}: compiled engine glue has no LGPL-2.1-or-later SPDX line or LGPL notice")

    return bad


def engine_licence_files(root):
    """Tracked files under engine/ and crates/vmmate-xtajit/pe/ covered by engine_licence_problems."""
    r = subprocess.run(
        ["git", "-C", root, "ls-files", "-z", "--", "engine", "crates/vmmate-xtajit/pe"],
        capture_output=True, text=True, check=True,
    )
    files = {}
    for f in sorted(p for p in r.stdout.split("\0") if p):
        if _engine_licence_excluded(f):
            continue
        try:
            files[f] = open(os.path.join(root, f), encoding="utf-8", errors="replace").read()
        except OSError:
            continue
    return files


def engine_licence_problems(files):
    """Check SPDX lines, non-Lesser GPL / PolyForm text, and required LGPL notices on compiled
    glue files under engine/ and crates/vmmate-xtajit/pe/."""
    bad = []
    for path, text in sorted(files.items()):
        if _engine_licence_excluded(path):
            continue
        bad.extend(_engine_file_licence_problems(path, text, require_header=path.endswith(ENGINE_GLUE_EXTS)))
    return bad


def _engine_crate_dir_prefixes(labels):
    """Normalized relative crate directory prefixes (`dir/`) for every engine-class crate."""
    return tuple(sorted(
        d.replace(os.sep, "/").rstrip("/") + "/"
        for _, (d, _, label) in labels.items()
        if isinstance(label, dict) and label.get("class") == "engine"
    ))


def _engine_crate_source_included(path, dir_prefixes):
    """True when path is a tracked source file inside an engine-class crate (nested fuzz packages
    included; LICENSE files, *.md and test data excluded)."""
    norm = path.replace(os.sep, "/")
    if not any(norm.startswith(prefix) for prefix in dir_prefixes):
        return False
    if not norm.endswith(ENGINE_CRATE_SOURCE_EXTS):
        return False
    if "testdata" in norm.split("/")[:-1]:
        return False
    return True


def engine_crate_licence_files(root, labels):
    """Tracked source files of every engine-class crate (including nested fuzz packages) covered
    by engine_crate_licence_problems."""
    prefixes = _engine_crate_dir_prefixes(labels)
    if not prefixes:
        return {}
    dirs = [p.rstrip("/") for p in prefixes]
    r = subprocess.run(
        ["git", "-C", root, "ls-files", "-z", "--", *dirs],
        capture_output=True, text=True, check=True,
    )
    files = {}
    for f in sorted(p for p in r.stdout.split("\0") if p):
        if not _engine_crate_source_included(f, prefixes):
            continue
        try:
            files[f] = open(os.path.join(root, f), encoding="utf-8", errors="replace").read()
        except OSError:
            continue
    return files


def engine_crate_licence_problems(files, labels):
    """Check SPDX lines and non-Lesser GPL / PolyForm text in tracked source files of engine-class
    crates (no header line required)."""
    prefixes = _engine_crate_dir_prefixes(labels)
    if not prefixes:
        return []
    bad = []
    for path, text in sorted(files.items()):
        if not _engine_crate_source_included(path, prefixes):
            continue
        bad.extend(_engine_file_licence_problems(path, text, require_header=False))
    return bad


def third_party_manifests(root):
    """Every tracked file of a vendored crate (third_party/<dir>/) matches third_party/<dir>.sha256,
    which lists each file once: Cargo.lock checksums only registry crates, not a [patch] path copy."""
    n = 0
    for d in sorted(glob.glob(os.path.join(root, "third_party", "*", ""))):
        rel = os.path.relpath(d, root)
        manifest = d.rstrip("/") + ".sha256"
        if not os.path.isfile(manifest):
            sys.exit(f"{rel}: no sha256 manifest {os.path.relpath(manifest, root)} (see VMMATE-PATCH.md)")
        want = {}
        for line in open(manifest):
            if line.strip():
                sha, f = line.rstrip("\n").split("  ", 1)
                want[f.removeprefix("./")] = sha
        tracked = subprocess.run(["git", "-C", d, "ls-files"], capture_output=True, text=True,
                                 check=True).stdout.split("\n")
        tracked = [f for f in tracked if f]
        if sorted(tracked) != sorted(want):
            sys.exit(f"{rel}: files differ from its manifest: extra {sorted(set(tracked) - set(want))}, "
                     f"missing {sorted(set(want) - set(tracked))}")
        for f, sha in want.items():
            got = hashlib.sha256(open(os.path.join(d, f), "rb").read()).hexdigest()
            if got != sha:
                sys.exit(f"{rel}/{f}: sha256 {got} != {sha} ({os.path.relpath(manifest, root)})")
            n += 1
    return n


def classify(hits, exceptions):
    """Split hits (crate, path, line) by the (path, crate) exceptions: (new hits, exceptions
    seen, exceptions no longer needed)."""
    new = [h for h in hits if (h[1], h[0]) not in exceptions]
    known = sorted({(h[1], h[0]) for h in hits if (h[1], h[0]) in exceptions})
    return new, known, sorted(set(exceptions) - set(known))


def licence_text_problem(data):
    """None for a plausible licence text; else why not (a symlink's target saved as text, as a crate
    packaged without resolving its symlinks ships it: "../../LICENSE-MIT"; or an empty stub)"""
    t = data.lstrip()
    if t.startswith((b"../", b"./", b"/")) and b"\n" not in t.strip():
        return "a symlink target, not a licence text"
    if len(data) < 100:
        return f"only {len(data)} bytes"
    return None


def boundary_self_test(own):
    """Own-licence-dependent boundary tests."""
    assert closed(own)
    assert not closed(f"LGPL-2.1-or-later OR {own}")
    assert closed(f"LGPL-2.1-or-later AND {own}")
    lic = {"vmmate-media": own, "vmmate-ntmem": "LGPL-2.1-or-later",
           "vmmate-display": own,
           "vmmate-xtajit": own,
           "vmmate": own,
           "notstaticlib": own}
    bad = {
        "a.sh": 'cargo rustc -q --release -p vmmate-media --target aarch64-apple-darwin --crate-type staticlib\n',
        "b.sh": 'cargo rustc -q -p vmmate-media \\\n  --target x --crate-type staticlib\n',
        # comma-separated --crate-type lists, = form, Python/argv quoted form, and repeated flags
        "ct1.sh": 'cargo rustc -p vmmate-media --crate-type rlib,staticlib\n',
        "ct2.sh": 'cargo rustc -p vmmate-media --crate-type=rlib,staticlib\n',
        "ct3.sh": 'cargo rustc -p vmmate-media --crate-type staticlib,rlib\n',
        "ct4.sh": 'cargo rustc -p vmmate-media --crate-type rlib,cdylib,staticlib\n',
        "ct5.py": 'subprocess.run(["cargo", "rustc", "-p", "vmmate-media", "--crate-type", "rlib,staticlib"])\n',
        "ct6.py": 'subprocess.run(["cargo", "rustc", "-p", "vmmate-media", "--crate-type=rlib,staticlib"])\n',
        "ct7.sh": 'cargo rustc -p vmmate-media --crate-type rlib --crate-type staticlib\n',
        "ct8.sh": 'cargo rustc -p vmmate-media --crate-type=rlib --crate-type=cdylib,staticlib\n',
        "c.sh": 'clang -o winedmo.so x.o "$ROOT/target/r/libvmmate_media.a"\n',
        "g.sh": 'cargo build --package vmmate-media --crate-type staticlib\n',
        "h.sh": 'clang -o x.so x.o -L target -lvmmate_media\n',
        # archive names with suffixes and Windows .lib archives
        "a_suf.sh": 'clang -o ntdll.dll x.o "$BUILD/dlls/ntdll/libvmmate_media-arm64ec.a"\n',
        "lib_win.sh": 'lld-link /OUT:ntdll.dll x.obj "$TARGET/vmmate_media.lib"\n',
        "lib_suf.sh": 'lld-link /OUT:ntdll.dll x.obj "$TARGET/vmmate_media-arm64ec.lib"\n',
        # the closed dylib/.so under its installed name, linked instead of loaded
        "r.sh": 'clang -dynamiclib -o glue.so glue.o -L"$F" -lavcodec\n',
        "s.sh": 'clang -dynamiclib -o glue.so glue.o "$F/libavformat.61.dylib"\n',
        "k.sh": 'clang -dynamiclib -o x.so x.o -L "$OUT" -lvmmate_media\n',
        "l.sh": 'clang -arch arm64 -dynamiclib -o "$OUT/winedmo.so" x.o "$OUT/libvmmate_media.dylib"\n',
        "m.sh": 'clang -dynamiclib -o x.so x.o \\\n  "$OUT/libvmmate_media.dylib"\n',
        "p.sh": 'cc -dynamiclib -o winemagic.so glue.o "$OUT/libvmmate_display.dylib"\n',
        # any compiler/linker command without -dynamiclib/-shared/-bundle, and .so names without lib prefix
        "u1.sh": 'clang -o app main.o "$OUT/libvmmate_display.dylib"\n',
        "u2.sh": 'cc -o app main.o "$OUT/xtajit.so"\n',
        "u3.sh": 'gcc -o app main.o "$OUT/vmmate_x64.so"\n',
        "u4.sh": '$CC -o app main.o "$OUT/libvmmate_media.dylib"\n',
        "u5.sh": '${CC} -o app main.o "$OUT/vmmate_x86.so"\n',
        "u6.sh": '"$CC" -o app main.o "$OUT/libvmmate_display.dylib"\n',
        "u7.sh": 'ld -o app main.o "$OUT/xtajit.so"\n',
        "u8.sh": 'lld -o app main.o "$OUT/vmmate_x64.so"\n',
    }
    good = {
        "d.sh": 'cargo rustc -q -p vmmate-media --target aarch64-apple-darwin --crate-type cdylib\n'
                'cargo rustc -q -p vmmate-ntmem --crate-type staticlib\ncp libvmmate_ntmem.a x\n',
        # --crate-type rlib, notstaticlib crate name, and non-staticlib comma lists stay clean
        "ct_ok.sh": 'cargo rustc -p vmmate-media --crate-type rlib\n'
                    'cargo rustc -p vmmate-media --crate-type rlib,cdylib\n'
                    'cargo rustc -p notstaticlib --crate-type rlib\n'
                    'cargo rustc -p vmmate-media --crate-type rlib,notstaticlib\n'
                    'cargo rustc -p vmmate-media --crate-type rlib --crate-type cdylib\n',
        "ct_ok.py": 'subprocess.run(["cargo", "rustc", "-p", "notstaticlib", "--crate-type", "rlib"])\n',
        # LGPL suffixed .a and .lib archives, and backup suffix on own .lib
        "d_suf.sh": 'cp libvmmate_ntmem-arm64ec.a x\ncp vmmate_ntmem.lib y\ncp vmmate_media.lib.bak z\n',
        # a closed crate whose name prefixes an LGPL one's
        "f.sh": 'cargo rustc -q -p vmmate-ntmem --target x --crate-type staticlib\n',
        "e.sh": 'install libvmmate_media.dylib x\ncp libvmmate_media.a.bak y\n',
        # copying, signing, dlopen, installing own .so/.dylib, and building its own output
        "u_ok.sh": 'cp "$OUT/xtajit.so" "$W/"\ncodesign -s - -f "$W/vmmate_x64.so"\n'
                   'install -m 755 "$OUT/vmmate_x86.so" "$W/"\n'
                   'clang -o "$OUT/xtajit.so" -install_name @rpath/xtajit.so x.o\n'
                   'dlopen("vmmate_x64.so", RTLD_LOCAL)\n',
        # FFmpeg's dylibs installed (not linked) and its own build naming them
        "t.sh": 'install -m 755 "$OUT/libavcodec.61.dylib" "$D/"\nconfigure --install-name-dir=@loader_path\n',
        "j.sh": 'cargo rustc -p vmmate-media --crate-type cdylib && cargo rustc -p vmmate-ntmem --crate-type staticlib\n',
        # building the dylib itself, and a comment naming it, are not links of it
        "o.sh": 'cc -dynamiclib -o "$1/libvmmate_display.dylib" \\\n    -install_name @rpath/libvmmate_display.dylib core.c stubs.c\n',
        "q.sh": 'clang -dynamiclib -Wl,-install_name,@rpath/libvmmate_media.dylib -o x.dylib core.o\n',
        "n.sh": 'clang -dynamiclib -o "$OUT/libvmmate_media.dylib" x.o\n'
                'clang -dynamiclib -o winedmo.so x.o  # loads libvmmate_media.dylib at run time\n',
    }
    with tempfile.TemporaryDirectory() as t:
        with open(os.path.join(t, "Cargo.toml"), "w") as f:
            f.write('[workspace]\nmembers = ["crates/open", "crates/closed", "crates/closed_alias", "crates/closed_cdylib"]\n\n'
                    '[workspace.dependencies]\n'
                    'ws_closed = { package = "vmmate-media", path = "crates/vmmate-media" }\n'
                    'ws_open = { package = "vmmate-ntmem", path = "crates/vmmate-ntmem" }\n')
        os.makedirs(os.path.join(t, "crates", "open"))
        with open(os.path.join(t, "crates", "open", "Cargo.toml"), "w") as f:
            f.write('[package]\nname = "open"\nlicense = "LGPL-2.1-or-later"\n\n[dependencies]\n'
                    'm = { package = "vmmate-media", path = "../vmmate-media" }\n'
                    'ws_closed = { workspace = true }\n'
                    'ws_open = { workspace = true }\n\n'
                    '[dependencies.vmmate]\npath = "../vmmate"\n\n'
                    '[target.\'cfg(unix)\'.dependencies]\nvmmate-media.workspace = true\n\n'
                    '[dev-dependencies]\nvmmate = "1"\n\n[build-dependencies]\nvmmate = "1"\n')
        os.makedirs(os.path.join(t, "crates", "closed"))
        with open(os.path.join(t, "crates", "closed", "Cargo.toml"), "w") as f:
            f.write(f'[package]\nname = "closed"\nlicense = "{own}"\n\n'
                    '[lib]\ncrate-type = [\n  "rlib",\n  "cdylib",\n  "staticlib",\n]\n')
        os.makedirs(os.path.join(t, "crates", "closed_alias"))
        with open(os.path.join(t, "crates", "closed_alias", "Cargo.toml"), "w") as f:
            f.write(f'[package]\nname = "closed_alias"\nlicense = "{own}"\n\n'
                    '[lib]\ncrate_type = ["rlib", "staticlib"]\n')
        os.makedirs(os.path.join(t, "crates", "closed_cdylib"))
        with open(os.path.join(t, "crates", "closed_cdylib", "Cargo.toml"), "w") as f:
            f.write(f'[package]\nname = "closed_cdylib"\nlicense = "{own}"\n\n'
                    '[lib]\ncrate_type = ["rlib", "cdylib"]\n')
        os.makedirs(os.path.join(t, "crates", "open_static"))
        with open(os.path.join(t, "crates", "open_static", "Cargo.toml"), "w") as f:
            f.write('[package]\nname = "open_static"\nlicense = "LGPL-2.1-or-later"\n\n'
                    '[lib]\ncrate_type = ["staticlib"]\n')
        os.makedirs(os.path.join(t, "crates", "closed_str"))
        with open(os.path.join(t, "crates", "closed_str", "Cargo.toml"), "w") as f:
            f.write(f'[package]\nname = "closed_str"\nlicense = "{own}"\n\n'
                    '[lib]\ncrate_type = "staticlib"\n')
        lic2 = {**lic, "open": "LGPL-2.1-or-later", "closed": own, "closed_alias": own,
                "closed_cdylib": own, "open_static": "LGPL-2.1-or-later", "closed_str": own}
        deps = sorted(d[0] for d in closed_dependencies(t, lic2))
        assert deps == ["vmmate", "vmmate-media", "vmmate-media", "vmmate-media"], deps
        open_data = load_toml(os.path.join(t, "crates", "open", "Cargo.toml"))
        ws_deps = workspace_dependencies(t)
        assert sorted(linked_dependencies(open_data, ws_deps)) == [
            "vmmate", "vmmate-media", "vmmate-media", "vmmate-media", "vmmate-ntmem"
        ], linked_dependencies(open_data, ws_deps)
        assert sorted(d[0] for d in staticlib_declared(t, lic2)) == ["closed", "closed_alias"], staticlib_declared(t, lic2)
        os.makedirs(os.path.join(t, "crates", "ff"))
        with open(os.path.join(t, "crates", "ff", "Cargo.toml"), "w") as f:
            f.write('[package]\nname = "ff"\n\n[target.\'cfg(unix)\'.dependencies]\nav = { package = "ffmpeg-sys-next", version = "7" }\n')
        assert [d[1] for d in ffmpeg_bindings(t)] == [os.path.join("crates", "ff", "Cargo.toml")], ffmpeg_bindings(t)
    # forward direction with a dual-licensed kernel: LGPL may link dual, not own
    with tempfile.TemporaryDirectory() as t:
        def crate(d, body):
            os.makedirs(os.path.join(t, "crates", d))
            with open(os.path.join(t, "crates", d, "Cargo.toml"), "w") as f:
                f.write(body)
        dual = f"LGPL-2.1-or-later OR {own}"
        crate("mix", f'[package]\nname = "mix"\nlicense = "{dual}"\n')
        crate("lg", '[package]\nname = "lg"\nlicense = "LGPL-2.1-or-later"\n\n[dependencies]\n'
                    'mix = { path = "../mix" }\n')
        crate("ok", f'[package]\nname = "ok"\nlicense = "{own}"\n\n[dependencies]\n'
                    'mix = { path = "../mix" }\n')
        lic3 = {"mix": dual, "lg": "LGPL-2.1-or-later", "ok": own}
        assert closed_dependencies(t, lic3) == [], closed_dependencies(t, lic3)
        crate("bad", '[package]\nname = "bad"\nlicense = "LGPL-2.1-or-later"\n\n[dependencies]\n'
                     'ok = { path = "../ok" }\n')
        lic3["bad"] = "LGPL-2.1-or-later"
        assert [(c, os.path.basename(os.path.dirname(p))) for c, p, _ in closed_dependencies(t, lic3)] == [("ok", "bad")]
    # source inclusion from engine crates (src/ and build.rs) into closed crate directories;
    # tests/, benches/, fuzz/, examples/, comments, own->own, and engine->engine do not count
    inc_lic = {"eng": "LGPL-2.1-or-later", "eng2": "LGPL-2.1-or-later", "mine": own, "mine2": own}
    inc_dirs = {"eng": "crates/eng", "eng2": "crates/eng2", "mine": "crates/mine", "mine2": "crates/mine2"}
    inc_owners = {
        "crates/eng/src/a.rs": "eng",
        "crates/eng/src/b.rs": "eng",
        "crates/eng/build.rs": "eng",
        "crates/eng/src/ok.rs": "eng",
        "crates/eng/tests/t.rs": "eng",
        "crates/eng/benches/b.rs": "eng",
        "crates/eng/fuzz/f.rs": "eng",
        "crates/eng/examples/e.rs": "eng",
        "crates/mine2/src/lib.rs": "mine2",
    }
    inc_rs = {
        "crates/eng/src/a.rs": '#[path = "../../mine/src/s.rs"]\nmod s;\n',
        "crates/eng/src/b.rs": 'fn f() {\n    include!("../../mine/src/s.rs");\n}\n',
        "crates/eng/build.rs": 'const X: &str = include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../mine/src/s.rs"));\n',
        "crates/eng/src/ok.rs": (
            '#[path = "local.rs"]\nmod local;\n'
            '#[path = "../../eng2/src/ok.rs"]\nmod ok2;\n'
            '// #[path = "../../mine/src/s.rs"]\n'
            '/* include!("../../mine/src/s.rs") */\n'
        ),
        "crates/eng/tests/t.rs": 'include!("../../mine/src/s.rs");\n',
        "crates/eng/benches/b.rs": '#[path = "../../mine/src/s.rs"]\nmod s;\n',
        "crates/eng/fuzz/f.rs": 'include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../mine/src/s.rs"));\n',
        "crates/eng/examples/e.rs": 'include!("../../mine/src/s.rs");\n',
        "crates/mine2/src/lib.rs": '#[path = "../../mine/src/s.rs"]\nmod s;\n',
    }
    assert closed_source_includes(inc_rs, inc_owners, inc_lic, inc_dirs) == [
        ("mine", "crates/eng/build.rs", 1),
        ("mine", "crates/eng/src/a.rs", 1),
        ("mine", "crates/eng/src/b.rs", 2),
    ], closed_source_includes(inc_rs, inc_owners, inc_lic, inc_dirs)
    # rustc-link-lib in build.rs and #[link(name = ...)] in engine .rs naming a closed crate
    rl_owners = {
        "crates/n/build.rs": "vmmate-ntmem",
        "crates/n/src/a.rs": "vmmate-ntmem",
        "crates/n/src/b.rs": "vmmate-ntmem",
        "crates/n/src/ok.rs": "vmmate-ntmem",
        "crates/m/build.rs": "vmmate-media",
        "crates/m/src/lib.rs": "vmmate-media",
    }
    rl_rs = {
        "crates/n/build.rs": 'println!("cargo:rustc-link-lib=static=vmmate_media");\n'
                             'println!("cargo:rustc-link-lib=vmmate_display");\n'
                             'println!("cargo:rustc-link-lib=static=vmmate_ntmem");\n',
        "crates/n/src/a.rs": '#[link(name = "vmmate_media")]\nunsafe extern "C" {}\n',
        "crates/n/src/b.rs": '#[link(kind = "dylib", name = "xtajit")]\nunsafe extern "C" {}\n',
        "crates/n/src/ok.rs": '#[link(name = "vmmate_ntmem")]\n#[link(name = "kernel32")]\n'
                              '// #[link(name = "vmmate_display")]\nunsafe extern "C" {}\n',
        "crates/m/build.rs": 'println!("cargo:rustc-link-lib=vmmate_display");\n',
        "crates/m/src/lib.rs": '#[link(name = "vmmate_display")]\nunsafe extern "C" {}\n',
    }
    assert closed_rust_links(rl_rs, rl_owners, lic) == [
        ("vmmate-display", "crates/n/build.rs", 2),
        ("vmmate-media", "crates/n/build.rs", 1),
        ("vmmate-media", "crates/n/src/a.rs", 1),
        ("vmmate-xtajit", "crates/n/src/b.rs", 1),
    ], closed_rust_links(rl_rs, rl_owners, lic)
    # #![crate_type = "staticlib"] in own crates' .rs; comments, rlib, notstaticlib, and engine crates stay clean
    ct_owners = {
        "crates/m/src/a.rs": "vmmate-media",
        "crates/m/src/b.rs": "vmmate-media",
        "crates/m/src/c.rs": "vmmate-media",
        "crates/m/src/ok.rs": "vmmate-media",
        "crates/ns/src/lib.rs": "notstaticlib",
        "crates/n/src/lib.rs": "vmmate-ntmem",
    }
    ct_rs = {
        "crates/m/src/a.rs": '#![crate_type = "staticlib"]\nfn f() {}\n',
        "crates/m/src/b.rs": '#![cfg_attr(not(test), crate_type = "staticlib")]\n',
        "crates/m/src/c.rs": '#![ crate_type = r#"staticlib"# ]\n',
        "crates/m/src/ok.rs": (
            '//! doc\n'
            '// #![crate_type = "staticlib"]\n'
            '/* #![crate_type = "staticlib"] */\n'
            '#![crate_type = "rlib"]\n'
            '#![crate_type = "notstaticlib"]\n'
        ),
        "crates/ns/src/lib.rs": '#![crate_type = "rlib"]\n',
        "crates/n/src/lib.rs": '#![crate_type = "staticlib"]\n',
    }
    assert staticlib_in_rust(ct_rs, ct_owners, lic) == [
        ("vmmate-media", "crates/m/src/a.rs", 1),
        ("vmmate-media", "crates/m/src/b.rs", 1),
        ("vmmate-media", "crates/m/src/c.rs", 1),
    ], staticlib_in_rust(ct_rs, ct_owners, lic)
    # closed Rust linking or loading FFmpeg itself; LGPL crates and comments may name it
    owners = {"crates/m/build.rs": "vmmate-media", "crates/m/src/a.rs": "vmmate-media",
              "crates/m/src/b.rs": "vmmate-media", "crates/m/src/c.rs": "vmmate-media",
              "crates/n/src/d.rs": "vmmate-ntmem", "crates/m/src/e.rs": "vmmate-media"}
    rs = {"crates/m/build.rs": 'println!("cargo:rustc-link-lib=dylib=avcodec");\n',
          "crates/m/src/a.rs": '#[link(kind = "dylib", name = "avformat")]\nunsafe extern "C" {}\n',
          "crates/m/src/b.rs": 'let h = dlopen(c"libavcodec.61.dylib".as_ptr(), 0);\n',
          "crates/m/src/c.rs": '// like libavcodec does\nfn f() {}\n',
          "crates/n/src/d.rs": 'let h = dlopen(c"libavutil.59.dylib".as_ptr(), 0);\n',
          "crates/m/src/e.rs": 'println!("cargo:rustc-link-lib=avutil");\n'}
    got = sorted(p for _, p, _ in ffmpeg_in_rust(rs, owners, lic))
    assert got == ["crates/m/build.rs", "crates/m/src/a.rs", "crates/m/src/b.rs", "crates/m/src/e.rs"], got
    # the one file allowed to link FFmpeg (LGPL glue into LGPL glue)
    assert static_links({"engine/media/build-ffmpeg-glue.sh": 'clang -dynamiclib -o x.so x.o "$FF/libavformat.61.dylib"\n'}, lic) == []
    got = static_links(bad, lic)
    assert {p for _, p, _ in got} == set(bad), got
    assert static_links(good, lic) == [], static_links(good, lic)
    # end-to-end boundary(root) on a scratch git repository
    saved = {k: os.environ.pop(k) for k in list(os.environ) if k.startswith("GIT_")}
    try:
        with tempfile.TemporaryDirectory() as t:
            def write(path, body):
                os.makedirs(os.path.dirname(os.path.join(t, path)), exist_ok=True)
                with open(os.path.join(t, path), "w") as f:
                    f.write(body)
            def must_refuse(case):
                try:
                    boundary(t)
                    assert False, f"boundary() accepted {case} (own={own})"
                except SystemExit as e:
                    assert "mine" in str(e), (case, e)
            subprocess.run(["git", "init", "-q", t], check=True)
            eng_toml = '[package]\nname = "eng"\nlicense = "LGPL-2.1-or-later"\n'
            mine_toml = f'[package]\nname = "mine"\nlicense = "{own}"\n'
            write("Cargo.toml", '[workspace]\nmembers = ["crates/eng", "crates/mine"]\n')
            write("crates/eng/Cargo.toml", eng_toml)
            write("crates/mine/Cargo.toml", mine_toml)
            subprocess.run(["git", "-C", t, "add", "-A"], check=True)
            assert boundary(t) == ([], [])
            # (a) engine crate depends on mine
            write("crates/eng/Cargo.toml", eng_toml + '\n[dependencies]\nmine = { path = "../mine" }\n')
            must_refuse("engine dep on mine")
            write("crates/eng/Cargo.toml", eng_toml)
            # (b) tracked engine build script compiles mine as staticlib (single or comma-separated)
            write("engine/x/build.sh", "cargo rustc -p mine --crate-type staticlib\n")
            subprocess.run(["git", "-C", t, "add", "engine/x/build.sh"], check=True)
            must_refuse("staticlib build")
            write("engine/x/build.sh", "cargo rustc -p mine --crate-type rlib,staticlib\n")
            must_refuse("comma staticlib build")
            # (c) tracked engine build script links libmine.a into a .so
            write("engine/x/build.sh", 'clang -dynamiclib -o x.so x.o "$OUT/libmine.a"\n')
            must_refuse("libmine.a link")
            subprocess.run(["git", "-C", t, "rm", "-q", "-f", "engine/x/build.sh"], check=True)
            # (d) mine declares staticlib in [lib] crate-type / crate_type or #![crate_type = "staticlib"]
            write("crates/mine/Cargo.toml", mine_toml + '\n[lib]\ncrate-type = ["rlib", "staticlib"]\n')
            must_refuse("staticlib crate-type")
            write("crates/mine/Cargo.toml", mine_toml + '\n[lib]\ncrate_type = ["rlib", "staticlib"]\n')
            must_refuse("staticlib crate_type")
            write("crates/mine/Cargo.toml", mine_toml)
            write("crates/mine/src/lib.rs", '#![crate_type = "staticlib"]\n')
            subprocess.run(["git", "-C", t, "add", "crates/mine/src/lib.rs"], check=True)
            must_refuse("staticlib rust attribute")
            write("crates/mine/src/lib.rs", '#![crate_type = "rlib"]\n')
            assert boundary(t) == ([], [])
            # (e) tracked Python build scripts scripts/build-*.py and engine/**/*.py
            write("scripts/build-demo.py", 'subprocess.run(["clang", "-o", "x.so", "x.o", "libmine.dylib"])\n')
            subprocess.run(["git", "-C", t, "add", "scripts/build-demo.py"], check=True)
            must_refuse("scripts/build-*.py link")
            write("scripts/build-demo.py", 'shutil.copy("libmine.dylib", "out/libmine.dylib")\n')
            assert boundary(t) == ([], [])
            write("engine/sub/helper.py", 'subprocess.run(["clang", "-o", "x.so", "x.o", "libmine-arm64ec.a"])\n')
            subprocess.run(["git", "-C", t, "add", "engine/sub/helper.py"], check=True)
            must_refuse("engine/**/*.py link")
            write("engine/sub/helper.py", 'subprocess.run(["codesign", "-s", "-", "libmine.dylib"])\n')
            assert boundary(t) == ([], [])
            # (f) engine crate includes closed crate source or emits rustc-link-lib
            write("crates/eng/src/lib.rs", '#[path = "../../mine/src/x.rs"]\nmod x;\n')
            subprocess.run(["git", "-C", t, "add", "crates/eng/src/lib.rs"], check=True)
            must_refuse("engine #[path] into closed crate")
            write("crates/eng/src/lib.rs", 'fn ok() {}\n')
            assert boundary(t) == ([], [])
            write("crates/eng/build.rs", 'fn main() { println!("cargo:rustc-link-lib=mine"); }\n')
            subprocess.run(["git", "-C", t, "add", "crates/eng/build.rs"], check=True)
            must_refuse("engine build.rs rustc-link-lib")
    finally:
        os.environ.update(saved)


def self_test():
    assert licence_text_problem(b"../../LICENSE-MIT") is not None
    assert licence_text_problem(b"../../LICENSE-MIT\n") is not None
    assert licence_text_problem(b"MIT") is not None
    assert licence_text_problem(b"Permission is hereby granted, free of charge, to any person obtaining a copy "
                                b"of this software and associated documentation files") is None
    for x in ("", "GPL-3.0-or-later", "LGPL-3.0-or-later", "GPL-2.0-or-later", OWN_LICENCE,
              "Apache-2.0", "LGPL-2.1-or-later AND Apache-2.0", "MIT-0", "LGPL-2.1-only",
              "(MIT OR Apache-2.0) AND Unicode-3.0", "MIT AND GPL-3.0-only",
              "(LGPL-2.1-or-later", "LGPL-2.1-or-later)", "()", "MIT OR", "MIT AND", "MIT WITH",
              "MIT / Apache-2.0", "MIT or Apache-2.0", "Apache-2.0 WITH (LLVM-exception)"):
        assert closed(x), x
    for x in (f"LGPL-2.1-or-later OR {OWN_LICENCE}", "LGPL-2.1-or-later OR GPL-3.0-or-later",
              "LGPL-2.1-or-later AND Zlib", "(LGPL-2.1-or-later)",
              "LGPL-2.1-or-later OR (MIT AND Zlib)", "(MIT OR Apache-2.0) AND Zlib",
              "Zlib OR MIT AND Apache-2.0", "MIT OR GPL-3.0-only",
              "Apache-2.0 WITH LLVM-exception OR MIT", *ENGINE_TERMS):
        assert not closed(x), x
    assert spdx_options("(MIT OR Apache-2.0) AND Unicode-3.0") == [
        ["MIT", "Unicode-3.0"], ["Apache-2.0", "Unicode-3.0"]
    ]
    assert spdx_satisfiable("(MIT OR Apache-2.0) AND Unicode-3.0", OWN_TERMS)
    assert spdx_satisfiable("Apache-2.0 WITH LLVM-exception", OWN_TERMS)
    assert not spdx_satisfiable("Apache-2.0 WITH LLVM-exception", ENGINE_TERMS)
    assert not spdx_satisfiable("GPL-2.0-only", OWN_TERMS)
    assert not spdx_satisfiable("AGPL-3.0-only", OWN_TERMS)
    assert offers_own(OWN_LICENCE) and offers_own(f"LGPL-2.1-or-later OR {OWN_LICENCE}")
    assert not any(offers_own(x) for x in ("", ENGINE_LICENCE, "GPL-2.0-or-later", "Apache-2.0", f"{OWN_LICENCE}-x"))
    boundary_self_test(OWN_LICENCE)
    # Linking direction: an own (GPL-3.0-or-later) crate may link an LGPL crate; an engine
    # (LGPL-2.1-or-later) crate may not link an own or own-ported crate (dev-dependencies do not count).
    saved = {k: os.environ.pop(k) for k in list(os.environ) if k.startswith("GIT_")}
    try:
        with tempfile.TemporaryDirectory() as t:
            def crate(d, body):
                os.makedirs(os.path.join(t, "crates", d), exist_ok=True)
                with open(os.path.join(t, "crates", d, "Cargo.toml"), "w") as f:
                    f.write(body)
            subprocess.run(["git", "init", "-q", t], check=True)
            with open(os.path.join(t, "Cargo.toml"), "w") as f:
                f.write('[workspace]\nmembers = ["crates/lg", "crates/own_ok", "crates/ported"]\n')
            crate("lg", '[package]\nname = "lg"\nlicense = "LGPL-2.1-or-later"\n')
            crate("own_ok", f'[package]\nname = "own_ok"\nlicense = "{OWN_LICENCE}"\n\n'
                            '[dependencies]\nlg = { path = "../lg" }\n')
            crate("ported", f'[package]\nname = "ported"\nlicense = "{OWN_LICENCE}"\n\n'
                            '[package.metadata.vmmate.licence]\nclass = "own"\nbasis = "own-ported"\n'
                            'wine-sources = ["dlls/x/x.c"]\nevidence = "e"\n')
            subprocess.run(["git", "-C", t, "add", "-A"], check=True)
            lic3 = {"lg": ENGINE_LICENCE, "own_ok": OWN_LICENCE, "ported": OWN_LICENCE}
            assert closed_dependencies(t, lic3) == [], closed_dependencies(t, lic3)
            assert boundary(t) == ([], [])
            # engine crate linking own-ported fails
            crate("bad_ported", '[package]\nname = "bad_ported"\nlicense = "LGPL-2.1-or-later"\n\n'
                                '[dependencies]\nported = { path = "../ported" }\n')
            lic3["bad_ported"] = ENGINE_LICENCE
            assert [(c, os.path.basename(os.path.dirname(p))) for c, p, _ in closed_dependencies(t, lic3)] == [("ported", "bad_ported")]
            try:
                boundary(t)
                assert False, "boundary() accepted engine crate linking own-ported crate"
            except SystemExit as e:
                assert "ported" in str(e), e
            # engine crate linking own fails
            os.remove(os.path.join(t, "crates", "bad_ported", "Cargo.toml"))
            del lic3["bad_ported"]
            crate("bad_own", '[package]\nname = "bad_own"\nlicense = "LGPL-2.1-or-later"\n\n'
                             '[dependencies]\nown_ok = { path = "../own_ok" }\n')
            lic3["bad_own"] = ENGINE_LICENCE
            assert [(c, os.path.basename(os.path.dirname(p))) for c, p, _ in closed_dependencies(t, lic3)] == [("own_ok", "bad_own")]
            try:
                boundary(t)
                assert False, "boundary() accepted engine crate linking own crate"
            except SystemExit as e:
                assert "own_ok" in str(e), e
    finally:
        os.environ.update(saved)
    # exceptions cover one (file, crate): the same crate elsewhere is a new hit
    exc = {("engine/winemagic/build.sh", "vmmate-display"): "x"}
    hits = [("vmmate-display", "engine/winemagic/build.sh", 27), ("vmmate-display", "engine/other/build.sh", 3)]
    new, known, gone = classify(hits, exc)
    assert new == [("vmmate-display", "engine/other/build.sh", 3)] and known == list(exc) and gone == [], (new, known, gone)
    assert classify([], exc)[2] == list(exc)


def label_self_test():
    """The provenance labels: each malformed or disagreeing label is named, good ones pass, and the
    table and its document follow the labels."""
    ev = "no Wine code (src/lib.rs)"
    good = {
        "port": ("crates/port", ENGINE_LICENCE, {"class": "engine", "basis": "wine-port", "evidence": ev,
                                                 "wine-sources": ["dlls/a/b.c"]}),
        "link": ("crates/link", ENGINE_LICENCE, {"class": "engine", "basis": "wine-linked", "evidence": ev,
                                                 "wine-modules": ["ntdll.so"]}),
        "hold": ("crates/hold", ENGINE_LICENCE, {"class": "engine", "basis": "held",
                                                 "evidence": "doubt: is a forwarder a work based on Wine?"}),
        "kern": ("crates/kern", ENGINE_LICENCE, {"class": "engine", "basis": "own-shared", "evidence": ev}),
        "mine": ("crates/mine", OWN_LICENCE, {"class": "own", "basis": "own", "evidence": ev}),
        "oport": ("crates/oport", OWN_LICENCE, {"class": "own", "basis": "own-ported", "evidence": ev,
                                                "wine-sources": ["dlls/a/p.c"]}),
        "wait": ("crates/wait", OWN_LICENCE, {"class": "own", "basis": "own-pending", "evidence": ev,
                                              "wine-sources": ["dlls/a/c.c"], "fix": "credit authors in LICENSE"}),
    }
    assert label_problems(good) == [], label_problems(good)
    assert pending(good) == ["wait"]
    bad = {
        "none": ("crates/none", OWN_LICENCE, None),
        "kind": ("crates/kind", OWN_LICENCE, {"class": "own", "basis": "mine", "evidence": ev}),
        "cls": ("crates/cls", OWN_LICENCE, {"class": "engine", "basis": "own", "evidence": ev}),
        "lic": ("crates/lic", ENGINE_LICENCE, {"class": "own", "basis": "own", "evidence": ev}),
        "dual": ("crates/dual", f"{ENGINE_LICENCE} OR {OWN_LICENCE}", {"class": "engine", "basis": "own-shared", "evidence": ev}),
        "old": ("crates/old", RETIRED[1], {"class": "own", "basis": "own", "evidence": ev}),
        "port": ("crates/port", ENGINE_LICENCE, {"class": "engine", "basis": "wine-port", "evidence": ev}),
        "oport": ("crates/oport", OWN_LICENCE, {"class": "own", "basis": "own-ported", "evidence": ev}),
        "lawyer_key": ("crates/lawyer_key", ENGINE_LICENCE, {"class": "engine", "basis": "held", "evidence": ev, "lawyer": "retired key"}),
        "noev": ("crates/noev", OWN_LICENCE, {"class": "own", "basis": "own", "evidence": " "}),
        "key": ("crates/key", OWN_LICENCE, {"class": "own", "basis": "own", "evidence": ev, "licence": "x"}),
        "list": ("crates/list", ENGINE_LICENCE, {"class": "engine", "basis": "wine-linked", "evidence": ev,
                                                 "wine-modules": "ntdll.so"}),
        "apache": ("crates/apache", "GPL-3.0-or-later OR Apache-2.0", {"class": "own", "basis": "own", "evidence": ev}),
        "pend": ("crates/pend", OWN_LICENCE, {"class": "own", "basis": "own-pending", "evidence": ev,
                                              "wine-sources": ["dlls/a/c.c"]}),
    }
    got = label_problems(bad)
    named = sorted({line.split(":")[0] for line in got})
    assert named == sorted(bad), (named, got)
    assert len(got) == len(bad), got
    assert closed("GPL-3.0-or-later OR Apache-2.0") and closed(OWN_LICENCE) and not closed(ENGINE_LICENCE)
    assert any(line.startswith("apache: licence") and "disagrees" in line for line in got), got
    table = provenance_table(good)
    assert "7 crates: 4 engine (1 wine-port, 1 wine-linked, 1 held, 1 own-shared), 3 own (1 own, 1 own-ported, 1 own-pending)." in table, table
    assert "| Lawyer |" not in table, table
    assert "Publication blockers (own-pending): wait." in table
    refusal = publication_blockers(good).splitlines()
    assert refusal[0] == "not publishable: 1 own crates hold Wine-derived parts whose authors are not credited yet (basis own-pending):", refusal
    assert len(refusal) == 2 and refusal[1] == "  wait: derives from dlls/a/c.c. credit authors in LICENSE", refusal
    assert table.count("\n| [") == 7 and "| [mine](../../crates/mine) | own | own | GPL-3.0-or-later |" in table
    saved = {k: os.environ.pop(k) for k in list(os.environ) if k.startswith("GIT_")}
    try:
        with tempfile.TemporaryDirectory() as t:
            os.makedirs(os.path.join(t, "docs", "licensing"))
            doc = os.path.join(t, PROVENANCE_DOC)
            with open(doc, "w") as f:
                f.write(f"# intro\n\n{TABLE_BEGIN}\nold\n{TABLE_END}\n\ntail\n")
            assert "stale" in provenance_doc(t, good)
            assert provenance_doc(t, good, write=True) is None and provenance_doc(t, good) is None
            text = open(doc).read()
            assert text.startswith("# intro\n\n") and text.endswith("\n\ntail\n") and "\nold\n" not in text
            with open(doc, "w") as f:
                f.write("no markers\n")
            assert "markers" in provenance_doc(t, good)
            # root LICENSE vs licenses/vmmate/GPL-3.0.txt
            assert "missing" in root_licence_problem(t)
            os.makedirs(os.path.join(t, "licenses", "vmmate"))
            with open(os.path.join(t, GPL_TEXT), "w") as f:
                f.write("GPL text\n")
            with open(os.path.join(t, ROOT_LICENCE), "w") as f:
                f.write("GPL text\n")
            assert root_licence_problem(t) is None
            with open(os.path.join(t, ROOT_LICENCE), "w") as f:
                f.write("other\n")
            assert "differs" in root_licence_problem(t)
            # --publication draft marker check
            with open(os.path.join(t, "LICENSING.md"), "w") as f:
                f.write("clean\n")
            assert draft_marker_problems(t) == []
            with open(os.path.join(t, "LICENSING.md"), "w") as f:
                f.write("DRAFT FOR LAWYER: pending\n")
            with open(os.path.join(t, "docs", "licensing", "x.md"), "w") as f:
                f.write("DRAFT FOR LAWYER\n")
            got_drafts = draft_marker_problems(t)
            assert len(got_drafts) == 2 and "LICENSING.md" in got_drafts[0] and "docs/licensing/x.md" in got_drafts[1], got_drafts
            # forbidden legal words in published files (licenses/ and docs/legal/ are not scanned)
            with tempfile.TemporaryDirectory() as ft:
                def fwrite(rel, body):
                    p = os.path.join(ft, rel)
                    os.makedirs(os.path.dirname(p), exist_ok=True)
                    with open(p, "w", encoding="utf-8") as f:
                        f.write(body)
                fwrite("NOTICE", "clean notice\n")
                fwrite("LICENSING.md", "clean licensing\n")
                fwrite("README.md", "clean readme\n")
                fwrite("CONTRIBUTING.md", "clean contributing\n")
                fwrite("TRADEMARK.md", "clean trademark\n")
                fwrite("docs/licensing/ok.md", "clean doc\n")
                fwrite("docs/licensing/sub/deep.md", "clean deep doc\n")
                fwrite("crates/a/Cargo.toml", '[package]\nname = "a"\n')
                fwrite("crates/a/LICENSE", "clean crate licence\n")
                fwrite("licenses/rust-std/COPYRIGHT.txt", "Short version for non-lawyers and counsel\n")
                fwrite("docs/legal/open-questions.md", "Questions for counsel, counsels, lawyers, attorneys\n")
                assert forbidden_legal_word_problems(ft) == [], forbidden_legal_word_problems(ft)
                fwrite("NOTICE", "Ask counsel about this.\n")
                fwrite("LICENSING.md", "A Lawyer should review.\n")
                fwrite("README.md", "Consult your lawyers first.\n")
                fwrite("CONTRIBUTING.md", "Check with counsels.\n")
                fwrite("TRADEMARK.md", "Trademark attorneys advise.\n")
                fwrite("docs/licensing/ok.md", "Contact an attorney.\n")
                fwrite("docs/licensing/sub/deep.md", "Ask counsel later.\n")
                fwrite("crates/a/Cargo.toml", 'evidence = "see Counsel notes"\n')
                fwrite("crates/a/LICENSE", "Pending lawyers sign-off.\n")
                got_fw = forbidden_legal_word_problems(ft)
                assert len(got_fw) == 9, got_fw
                for needle in (
                    "NOTICE", "LICENSING.md", "README.md", "CONTRIBUTING.md", "TRADEMARK.md",
                    "docs/licensing/ok.md", "docs/licensing/sub/deep.md",
                    "crates/a/Cargo.toml", "crates/a/LICENSE",
                ):
                    assert any(needle in g for g in got_fw), (needle, got_fw)
            # retired_ids across expanded scan roots (never docs or the private log)
            subprocess.run(["git", "-C", t, "init", "-q"], check=True)
            for rel, body in (
                ("crates/a/lib.rs", f"// SPDX-License-Identifier: {RETIRED[0]}\n"),
                ("crates/a/cat.toml", f'license = "{RETIRED[0]}"\n'),
                ("apps/compat/x.txt", f"{RETIRED[1]}\n"),
                ("README.md", f"{RETIRED[1]}\n"),
                ("crates/a/ok.rs", f"// SPDX-License-Identifier: {OWN_LICENCE}\n"),
                ("docs/history.md", f"{RETIRED[1]}\n"),
                ("KNOWLEDGE.md", f"{RETIRED[1]}\n"),
            ):
                p = os.path.join(t, rel)
                os.makedirs(os.path.dirname(p), exist_ok=True)
                with open(p, "w") as f:
                    f.write(body)
            subprocess.run(["git", "-C", t, "add", "-A"], check=True)
            assert retired_ids(t) == ["README.md", "apps/compat/x.txt", "crates/a/cat.toml", "crates/a/lib.rs"], retired_ids(t)
    finally:
        os.environ.update(saved)


def review_self_test():
    """The holes the licence-split review found (2026-11-11), each shown closed. Its git
    calls run without the caller's GIT_* variables (a git hook sets GIT_DIR), so they only ever
    touch the scratch repositories."""
    saved = {k: os.environ.pop(k) for k in list(os.environ) if k.startswith("GIT_")}
    try:
        review_self_test_scratch()
    finally:
        os.environ.update(saved)


def review_self_test_scratch():
    with tempfile.TemporaryDirectory() as t:
        def write(path, body):
            os.makedirs(os.path.dirname(os.path.join(t, path)), exist_ok=True)
            with open(os.path.join(t, path), "w") as f:
                f.write(body)
        git = ["git", "-C", t, "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false",
               "-c", "tag.gpgsign=false"]
        subprocess.run(["git", "init", "-q", t], check=True)
        lab = f'\n[package.metadata.vmmate.licence]\nclass = "own"\nbasis = "own"\nevidence = "e"\n'
        write("Cargo.toml", f'[workspace]\nmembers = ["crates/sq", "crates/none", "crates/ws", "crates/ml"]\n\n'
                            f'[workspace.package]\nlicense = "{OWN_LICENCE}"\n')
        # MEDIUM: the license field as TOML reads it, in every string form, and never defaulted
        write("crates/sq/Cargo.toml", f"[package]\nname = 'sq'\nlicense = '{OWN_LICENCE} OR Apache-2.0'\n" + lab)
        write("crates/none/Cargo.toml", '[package]\nname = "none"\n' + lab)
        write("crates/ws/Cargo.toml", '[package]\nname = "ws"\nlicense.workspace = true\n' + lab)
        write("crates/ml/Cargo.toml", f'[package]\nname = "ml"\nlicense = """\nLGPL-2.1-or-later"""\n' + lab)
        lic = crate_licences(t)
        assert lic == {"sq": f"{OWN_LICENCE} OR Apache-2.0", "none": "", "ws": OWN_LICENCE,
                       "ml": "LGPL-2.1-or-later"}, lic
        got = label_problems(crate_labels(t))
        assert any(g.startswith("sq: licence") and "disagrees" in g for g in got), got
        assert any(g.startswith("none: no license field") for g in got), got
        assert any(g.startswith("ml: licence 'LGPL-2.1-or-later' disagrees") for g in got), got
        assert not any(g.startswith("ws:") for g in got), got
        # LOW 2: the labelled crates are exactly the members; none at all fails
        assert member_problems(t, crate_labels(t)) == []
        os.remove(os.path.join(t, "crates/ml/Cargo.toml"))
        assert member_problems(t, crate_labels(t)) == [
            "crates/ml: a workspace member without crates/<name>/Cargo.toml read by the gate"]
        write("crates/extra/Cargo.toml", '[package]\nname = "extra"\nlicense.workspace = true\n' + lab)
        assert "crates/extra: a crate the gate read that is not a workspace member" in member_problems(t, crate_labels(t))
        os.remove(os.path.join(t, "crates/extra/Cargo.toml"))
        with tempfile.TemporaryDirectory() as e:
            with open(os.path.join(e, "Cargo.toml"), "w") as f:
                f.write("[workspace]\nmembers = []\n")
            assert member_problems(e, crate_labels(e)) and "no workspace crates" in member_problems(e, crate_labels(e))[0]
        # LOW 5: crates outside the workspace declare a licence; a harness carries its crate's;
        # own (GPL) linking LGPL passes, LGPL-only linking own fails.
        write("crates/ws/fuzz/Cargo.toml", '[package]\nname = "ws-fuzz"\n[workspace]\n')
        write("crates/sq/fuzz/Cargo.toml", f'[package]\nname = "sq-fuzz"\nlicense = "{ENGINE_LICENCE}"\n[workspace]\n')
        write("fuzz/Cargo.toml", f'[package]\nname = "f"\nlicense = "{OWN_LICENCE}"\n[dependencies]\n'
                                 'lg = { path = "../crates/lg" }\n[workspace]\n')
        write("tools/eng/Cargo.toml", f'[package]\nname = "eng"\nlicense = "{ENGINE_LICENCE}"\n[dependencies]\n'
                                      'ws = { path = "../../crates/ws" }\n[workspace]\n')
        write("tools/t/Cargo.toml", '[package]\nname = "t"\nlicense = "MIT"\n[workspace]\n')
        write("third_party/v/Cargo.toml", '[package]\nname = "v"\n')
        write("crates/lg/Cargo.toml", f'[package]\nname = "lg"\nlicense = "{ENGINE_LICENCE}"\n')
        subprocess.run(git + ["add", "-A"], check=True)
        got = sorted(outside_problems(t, crate_licences(t)))
        assert got == [
            "crates/sq/fuzz/Cargo.toml: licence 'LGPL-2.1-or-later' is not its crate's (sq: "
            f"'{OWN_LICENCE} OR Apache-2.0')",
            "crates/ws/fuzz/Cargo.toml: no license field (an out-of-workspace crate declares its own)",
            f"tools/eng/Cargo.toml: LGPL-only but links ws ({OWN_LICENCE})",
            f"tools/t/Cargo.toml: licence 'MIT' is neither '{OWN_LICENCE}' nor '{ENGINE_LICENCE}'",
        ], got


_TRIPLE_RE = re.compile(r"^[A-Za-z0-9_]+(?:-[A-Za-z0-9_.]+)+$")
_HEREDOC_RE = re.compile(r"<<-?\s*['\"]?([A-Za-z0-9_]+)['\"]?")
_FOR_LOOP_RE = re.compile(r"\bfor\s+([A-Za-z_][A-Za-z0-9_]*)\s+in\s+([^;]+);\s*do\b")
_CARGO_GLOBAL_VALUE_FLAGS = frozenset({"-C", "--color", "--config", "-Z"})
_CARGO_GLOBAL_BOOL_FLAGS = frozenset({"-v", "-vv", "--verbose", "-q", "--quiet", "--locked", "--offline", "--frozen"})
_SH_CTRL_TOKS = frozenset({"&&", "||", ";", "|", "(", ")", "{", "}"})
_SH_MSG_CMDS = frozenset({"echo", "printf", "die", "say", "warn", "error"})
_SH_ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")


def _is_cargo_global_bool_flag(tok):
    return tok in _CARGO_GLOBAL_BOOL_FLAGS or (tok.startswith("-") and len(tok) >= 2 and set(tok[1:]) <= {"q", "v"})


def _cargo_subcmd_index(toks, start_idx):
    """Return index of 'build' or 'rustc' starting at start_idx after skipping optional +toolchain
    and global cargo flags (-q, -v, --offline, --locked, --frozen, -C <dir>, --color <when>,
    --config <kv>, -Z <flag>); else None."""
    j = start_idx
    while j < len(toks):
        t = toks[j]
        if t in ("build", "rustc"):
            return j
        if t.startswith("+") and len(t) > 1:
            j += 1
            continue
        if t in _CARGO_GLOBAL_VALUE_FLAGS:
            j += 2
            continue
        if t.startswith(("--color=", "--config=", "-C", "-Z")) and len(t) > 2:
            j += 1
            continue
        if _is_cargo_global_bool_flag(t):
            j += 1
            continue
        break
    return None


def _is_shell_cargo_tok(tok, include_wrapper=False):
    if tok == "cargo" or tok.endswith("/cargo") or tok in ("$CARGO", "${CARGO}"):
        return True
    return include_wrapper and tok == "run_cargo"


def _shell_commands_from_line(line):
    """Tokenize a shell line with shlex (stripping trailing # comments and respecting quotes) and
    split into command token lists on shell control operators; None on unbalanced quotes."""
    lex = shlex.shlex(line, posix=True, punctuation_chars=";&|()")
    lex.whitespace_split = True
    try:
        toks = list(lex)
    except ValueError:
        return None
    cmds, cur = [], []
    for t in toks:
        if t in _SH_CTRL_TOKS:
            if cur:
                cmds.append(cur)
                cur = []
        else:
            cur.append(t)
    if cur:
        cmds.append(cur)
    return cmds


def _shell_function_body(text, name):
    """Lines of a top-level bash function `name() { ... }` (excluding its braces), or None."""
    lines = text.splitlines()
    pat = re.compile(rf"^{re.escape(name)}\(\)\s*\{{\s*$")
    start = next((i for i, ln in enumerate(lines) if pat.match(ln)), None)
    if start is None:
        return None
    for j in range(start + 1, len(lines)):
        if re.match(r"^\}\s*$", lines[j]):
            return "\n".join(lines[start + 1:j])
    return None


def _logical_shell_lines(text):
    """Yield (lineno, line) from shell text: heredoc bodies and `#` comment lines skipped,
    backslash-continued lines joined."""
    lines = text.splitlines()
    i, n = 0, len(lines)
    while i < n:
        raw = lines[i]
        stripped = raw.lstrip()
        if not stripped or stripped.startswith("#"):
            i += 1
            continue
        start = i + 1
        cmd = raw
        while cmd.rstrip().endswith("\\") and i + 1 < n:
            cmd = cmd.rstrip()[:-1] + " " + lines[i + 1].lstrip()
            i += 1
        i += 1
        yield start, cmd
        m = _HEREDOC_RE.search(cmd)
        if m:
            tag = m.group(1)
            while i < n and lines[i].strip() != tag:
                i += 1
            if i < n:
                i += 1


def _parse_cargo_commands(text):
    """Extract (lineno, crates, targets_or_None, features_set) for every `cargo build` / `cargo rustc`
    command in shell text. `targets` is a list of resolved target triples when `--target` is a
    literal triple, `$HOST_TRIPLE`, or an enclosing `for <var> in <triples...>; do` loop variable;
    else None. `features` collects literal `--features` / `-F` names."""
    out = []
    loops = []  # stack of (var, [triples]) or (None, None) for non-triple loops
    for lineno, line in _logical_shell_lines(text):
        # Track `for <var> in <words>; do` and `done` across lines.
        m_for = _FOR_LOOP_RE.search(line)
        if m_for:
            var, words = m_for.group(1), m_for.group(2).split()
            if words and all(_TRIPLE_RE.match(w) for w in words):
                loops.append((var, words))
            else:
                loops.append((None, None))
        elif re.search(r"\b(?:while|until)\b.*;\s*do\b", line):
            loops.append((None, None))
        if "cargo" in line.lower():
            cmds = _shell_commands_from_line(line)
            for cmd in cmds or ():
                cmd_start = 0
                while cmd_start < len(cmd) and _SH_ASSIGN_RE.match(cmd[cmd_start]):
                    cmd_start += 1
                if cmd_start >= len(cmd) or cmd[cmd_start] in _SH_MSG_CMDS:
                    continue
                sub_idx = None
                for idx in range(cmd_start, len(cmd) - 1):
                    if _is_shell_cargo_tok(cmd[idx]):
                        sub_idx = _cargo_subcmd_index(cmd, idx + 1)
                        if sub_idx is not None:
                            break
                if sub_idx is None:
                    continue
                crates, target_raw, feats = [], None, set()
                args = cmd[sub_idx + 1:]
                j = 0
                while j < len(args):
                    a = args[j]
                    if a in ("--", ")"):
                        break
                    if a in ("-p", "--package") and j + 1 < len(args):
                        crates.append(args[j + 1])
                        j += 2
                        continue
                    if a.startswith("--package="):
                        crates.append(a.split("=", 1)[1])
                    elif a.startswith("-p") and len(a) > 2:
                        crates.append(a[2:])
                    elif a == "--target" and j + 1 < len(args):
                        target_raw = args[j + 1]
                        j += 2
                        continue
                    elif a.startswith("--target="):
                        target_raw = a.split("=", 1)[1]
                    elif a in ("-F", "--features") and j + 1 < len(args):
                        val = args[j + 1]
                        if "$" not in val:
                            feats.update(f for f in re.split(r"[,\s]+", val) if f)
                        j += 2
                        continue
                    elif a.startswith("--features="):
                        val = a.split("=", 1)[1]
                        if "$" not in val:
                            feats.update(f for f in re.split(r"[,\s]+", val) if f)
                    elif a.startswith("-F") and len(a) > 2:
                        val = a[2:]
                        if "$" not in val:
                            feats.update(f for f in re.split(r"[,\s]+", val) if f)
                    j += 1
                if not crates:
                    continue
                targets = None
                if target_raw:
                    if target_raw in ("$HOST_TRIPLE", "${HOST_TRIPLE}"):
                        targets = [HOST_TRIPLE]
                    elif "$" not in target_raw and _TRIPLE_RE.match(target_raw):
                        targets = [target_raw]
                    else:
                        mv = re.fullmatch(r"\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?", target_raw)
                        if mv:
                            vname = mv.group(1)
                            for lvar, lvals in reversed(loops):
                                if lvar == vname and lvals:
                                    targets = list(lvals)
                                    break
                out.append((lineno, crates, targets, feats))
        if re.search(r"(?:^|[;\s])done(?:$|[;\s])", line) and loops:
            loops.pop()
    return out


def shipped_problems(root, rows):
    """Compare scripts/shipped-crates.tsv rows against what the packaging and engine build scripts
    actually build (scripts/package.sh step_build + GLUE_MODULES, engine/build-arm64.sh,
    crates/vmmate-xtajit/build.sh, engine/media/build.sh, engine/winemagic/build.sh,
    scripts/build-d3d.sh, scripts/build-engine-services.sh, scripts/build-audio.sh, and
    scripts/rust-modules.tsv). Returns a list of problem strings; empty when in sync."""
    bad = []
    by_pair = {}
    by_crate = {}
    for target, crate, features, _ in rows:
        if crate in NOT_SHIPPED:
            bad.append(f"{crate} ({target}): listed in {SHIPPED_LIST} but exempted in NOT_SHIPPED ({NOT_SHIPPED[crate]})")
            continue
        by_pair[(target, crate)] = set(features)
        by_crate.setdefault(crate, []).append((target, set(features)))

    built_crates = set()
    built_targets = {}  # crate -> set of statically known targets
    dynamic_target_crates = set()  # crates with at least one dynamic/omitted --target command

    def check_requirement(source, crate, targets, feats):
        if crate in NOT_SHIPPED:
            return
        built_crates.add(crate)
        if targets:
            built_targets.setdefault(crate, set()).update(targets)
            for tgt in targets:
                if (tgt, crate) not in by_pair:
                    bad.append(f"{crate}: built for {tgt} in {source} but missing from {SHIPPED_LIST}")
                    continue
                missing_f = sorted(feats - by_pair[(tgt, crate)])
                if missing_f:
                    bad.append(f"{crate} ({tgt}): built with --features {','.join(missing_f)} in {source} "
                               f"but {SHIPPED_LIST} omits them")
        else:
            dynamic_target_crates.add(crate)
            if crate not in by_crate:
                bad.append(f"{crate}: built in {source} but missing from {SHIPPED_LIST}")
            elif feats and not any(feats.issubset(rfeats) for _, rfeats in by_crate[crate]):
                bad.append(f"{crate}: built with --features {','.join(sorted(feats))} in {source} "
                           f"but no row in {SHIPPED_LIST} names them")

    pkg_text = None
    for rel in SHIPPED_BUILD_SCRIPTS:
        path = os.path.join(root, rel)
        try:
            text = open(path, encoding="utf-8").read()
        except OSError:
            bad.append(f"{rel}: build script missing")
            continue
        if rel == "scripts/build-module.py":
            # Parameterized builder; its crates and faces are checked via rust-modules.tsv and GLUE_MODULES.
            continue
        if rel == "scripts/package.sh":
            pkg_text = text
            body = _shell_function_body(text, "step_build")
            if body is None:
                bad.append(f"{rel}: no step_build() function found")
                continue
            scan = body
        else:
            scan = text
        for lineno, crates, targets, feats in _parse_cargo_commands(scan):
            src = f"{rel}:{lineno}" if rel != "scripts/package.sh" else f"{rel} step_build"
            for crate in crates:
                check_requirement(src, crate, targets, feats)

    # scripts/rust-modules.tsv: module, crate, faces
    rm_path = os.path.join(root, "scripts", "rust-modules.tsv")
    try:
        rm_text = open(rm_path, encoding="utf-8").read()
    except OSError:
        bad.append("scripts/rust-modules.tsv: missing")
        rm_text = ""
    for lineno, raw in enumerate(rm_text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split("\t")
        if len(parts) < 3:
            bad.append(f"scripts/rust-modules.tsv:{lineno}: malformed row")
            continue
        _, crate, faces_raw = parts[:3]
        targets = []
        for face in faces_raw.split(","):
            if face not in FACE_TRIPLES:
                bad.append(f"scripts/rust-modules.tsv:{lineno}: unknown face {face!r} for {crate}")
            else:
                targets.append(FACE_TRIPLES[face])
        if targets:
            check_requirement(f"scripts/rust-modules.tsv:{lineno}", crate, targets, set())

    # scripts/package.sh GLUE_MODULES (underscore -> dash; --beside-helpers builds all three faces)
    if pkg_text is not None:
        m_glue = re.search(r'^GLUE_MODULES="([^"]*)"', pkg_text, re.M)
        if not m_glue:
            bad.append("scripts/package.sh: no GLUE_MODULES definition found")
        else:
            glue_targets = list(FACE_TRIPLES.values())
            for mod in m_glue.group(1).split():
                check_requirement("scripts/package.sh GLUE_MODULES", mod.replace("_", "-"), glue_targets, set())

    # Every row in shipped-crates.tsv must correspond to a crate built by the scripts above.
    for target, crate, _, _ in rows:
        if crate in NOT_SHIPPED:
            continue
        if crate not in built_crates:
            bad.append(f"{crate} ({target}): stale row in {SHIPPED_LIST} (not built by any packaging/engine script)")
        elif crate not in dynamic_target_crates and target not in built_targets.get(crate, ()):
            bad.append(f"{crate} ({target}): stale target row in {SHIPPED_LIST} "
                       f"(built only for {', '.join(sorted(built_targets.get(crate, ())))})")

    return bad


_AST_CARGO_WRAP_FUNCS = frozenset({
    "str", "fspath", "abspath", "realpath", "expanduser", "join", "which", "Path", "PurePath", "PosixPath",
})


def _ast_is_cargo_expr(node):
    """True when a Python AST expression refers to the cargo binary (string literal, cargo-named
    var/attr, Path / 'cargo', str(cargo), os.fspath(cargo), find_cargo(), shutil.which('cargo'))."""
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return node.value == "cargo" or node.value.endswith("/cargo")
    if isinstance(node, ast.Name):
        return "cargo" in node.id.lower()
    if isinstance(node, ast.Attribute):
        return "cargo" in node.attr.lower()
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Div):
        return _ast_is_cargo_expr(node.right)
    if isinstance(node, ast.Subscript):
        return _ast_is_cargo_expr(node.slice)
    if isinstance(node, ast.Call):
        fname = (node.func.id if isinstance(node.func, ast.Name)
                 else (node.func.attr if isinstance(node.func, ast.Attribute) else ""))
        if "cargo" in fname.lower():
            return True
        if fname in _AST_CARGO_WRAP_FUNCS:
            return any(_ast_is_cargo_expr(a) for a in node.args)
    return False


def _ast_has_cargo_subcmd(elts, start_idx):
    """True when AST elements starting at start_idx reach 'build' or 'rustc' after optional
    +toolchain and global cargo flags."""
    j = start_idx
    while j < len(elts):
        e = elts[j]
        if isinstance(e, ast.Constant) and isinstance(e.value, str):
            v = e.value
            if v in ("build", "rustc"):
                return True
            if v.startswith("+") and len(v) > 1:
                j += 1
                continue
            if v in _CARGO_GLOBAL_VALUE_FLAGS:
                j += 2
                continue
            if v.startswith(("--color=", "--config=", "-C", "-Z")) and len(v) > 2:
                j += 1
                continue
            if _is_cargo_global_bool_flag(v):
                j += 1
                continue
            break
        if (isinstance(e, ast.JoinedStr) and e.values
                and isinstance(e.values[0], ast.Constant) and isinstance(e.values[0].value, str)
                and e.values[0].value.startswith("+")):
            j += 1
            continue
        if (isinstance(e, ast.BinOp) and isinstance(e.op, ast.Add)
                and isinstance(e.left, ast.Constant) and isinstance(e.left.value, str)
                and e.left.value.startswith("+")):
            j += 1
            continue
        break
    return False


def _script_builds_crate(path, text):
    """True when a .sh or .py script invokes `cargo [+toolchain] [global-flags] build|rustc`."""
    if path.endswith(".sh"):
        for _, line in _logical_shell_lines(text):
            if "cargo" not in line.lower():
                continue
            cmds = _shell_commands_from_line(line)
            if cmds is None:
                continue
            for cmd in cmds:
                i = 0
                while i < len(cmd) and _SH_ASSIGN_RE.match(cmd[i]):
                    i += 1
                if i >= len(cmd) or cmd[i] in _SH_MSG_CMDS:
                    continue
                for k in range(i, len(cmd) - 1):
                    tok = cmd[k]
                    if _is_shell_cargo_tok(tok, include_wrapper=True):
                        if _cargo_subcmd_index(cmd, k + 1) is not None:
                            return True
                    elif tok == "vmm_drop_cargo" and k + 2 < len(cmd):
                        if _cargo_subcmd_index(cmd, k + 2) is not None:
                            return True
        return False
    if path.endswith(".py"):
        try:
            tree = ast.parse(text, filename=path)
        except SyntaxError:
            return False
        for node in ast.walk(tree):
            if isinstance(node, (ast.List, ast.Tuple)):
                elts = node.elts
                for idx in range(len(elts) - 1):
                    if _ast_is_cargo_expr(elts[idx]) and _ast_has_cargo_subcmd(elts, idx + 1):
                        return True
            elif isinstance(node, ast.Call):
                fname = (node.func.id if isinstance(node.func, ast.Name)
                         else (node.func.attr if isinstance(node.func, ast.Attribute) else None))
                if fname and "cargo" in fname.lower():
                    if _ast_has_cargo_subcmd(node.args, 0):
                        return True
                    for arg in node.args:
                        if isinstance(arg, (ast.List, ast.Tuple)) and _ast_has_cargo_subcmd(arg.elts, 0):
                            return True
        return False
    return False


def build_script_coverage_problems(root, shipped=SHIPPED_BUILD_SCRIPTS, not_shipping=NOT_SHIPPING_SCRIPTS):
    """Every tracked .sh and .py file (outside docs/ and BUILD_SCRIPT_EXCLUDED_DIRS) that runs `cargo build`
    or `cargo rustc` must be in SHIPPED_BUILD_SCRIPTS or NOT_SHIPPING_SCRIPTS, and every listed
    script must still exist and build something."""
    bad = []
    shipped_set = set(shipped)
    not_shipping_set = set(not_shipping)
    overlap = sorted(shipped_set & not_shipping_set)
    for f in overlap:
        bad.append(f"{f}: listed in both SHIPPED_BUILD_SCRIPTS and NOT_SHIPPING_SCRIPTS")
    for f, reason in sorted(not_shipping.items()):
        if not str(reason or "").strip():
            bad.append(f"{f}: NOT_SHIPPING_SCRIPTS entry has no reason")

    r = subprocess.run(["git", "-C", root, "ls-files", "-z"], capture_output=True, text=True)
    if r.returncode:
        sys.exit(f"git ls-files for build-script coverage failed: {r.stderr.strip()}")
    detected = set()
    for rel in sorted(p for p in r.stdout.split("\0") if p.endswith((".sh", ".py"))):
        if rel.startswith("docs/") or set(rel.split("/")[:-1]) & BUILD_SCRIPT_EXCLUDED_DIRS:
            continue
        full = os.path.join(root, rel)
        try:
            text = open(full, encoding="utf-8", errors="replace").read()
        except OSError:
            continue
        if _script_builds_crate(rel, text):
            detected.add(rel)

    listed = shipped_set | not_shipping_set
    for f in sorted(detected - listed):
        bad.append(f"{f}: runs cargo build/rustc but is neither in SHIPPED_BUILD_SCRIPTS nor in NOT_SHIPPING_SCRIPTS")
    for f in sorted(listed - detected):
        where = "SHIPPED_BUILD_SCRIPTS" if f in shipped_set else "NOT_SHIPPING_SCRIPTS"
        bad.append(f"{f}: listed in {where} but no longer exists or no longer runs cargo build/rustc")
    return bad


def wine_licence_self_test():
    """wine_licence_problems() requires a Wine author copyright line (besides ours and FSF's),
    the word Wine, and at least one file from wine-sources in the notice header."""
    lgpl_body = (
        "------------------------------------------------------------------------------------------\n\n"
        "\t\t  GNU LESSER GENERAL PUBLIC LICENSE\n"
        "\t\t       Version 2.1, February 1999\n\n"
        " Copyright (C) 1991, 1999 Free Software Foundation, Inc.\n"
        " 51 Franklin Street, Fifth Floor, Boston, MA  02110-1301  USA\n"
    )
    with tempfile.TemporaryDirectory() as t:
        def check(basis, sources, body):
            d = os.path.join(t, "crates", "c")
            os.makedirs(d, exist_ok=True)
            with open(os.path.join(d, "LICENSE"), "w", encoding="utf-8") as f:
                f.write(body)
            lbl = {"c": ("crates/c", ENGINE_LICENCE if basis == "wine-port" else OWN_LICENCE,
                         {"class": "engine" if basis == "wine-port" else "own", "basis": basis,
                          "wine-sources": sources, "evidence": "e"})}
            return wine_licence_problems(t, lbl)

        # Only our copyright line fails (even if Wine and the source file are named)
        got = check("wine-port", ["dlls/foo/bar.c"],
                    "c: ported from Wine's dlls/foo/bar.c\n"
                    "Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors\n\n" + lgpl_body)
        assert got and any("no Wine author copyright" in g for g in got), got

        # Only FSF lines (verbatim LGPL text, or FSF in header) fails
        got = check("wine-port", ["dlls/foo/bar.c"], lgpl_body)
        assert got and any("no Wine author copyright" in g for g in got), got
        got = check("own-ported", ["dlls/foo/bar.c"],
                    "c: ported from Wine's dlls/foo/bar.c\n"
                    "Copyright (C) 1991, 1999 Free Software Foundation, Inc.\n\n" + lgpl_body)
        assert got and any("no Wine author copyright" in g for g in got), got

        # Missing Wine name fails
        got = check("wine-port", ["dlls/foo/bar.c"],
                    "c: ported from dlls/foo/bar.c\n"
                    "  Copyright 2006 Alexandre Julliard\n\n" + lgpl_body)
        assert got and any("does not name Wine" in g for g in got), got

        # Missing source file name fails
        got = check("wine-port", ["dlls/foo/bar.c"],
                    "c: ported from Wine\n"
                    "  Copyright 2006 Alexandre Julliard\n\n" + lgpl_body)
        assert got and any("wine-sources" in g for g in got), got

        # Correct (full path, wine-port) passes
        assert check("wine-port", ["dlls/foo/bar.c"],
                     "c: ported from Wine's dlls/foo/bar.c\n"
                     "Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors\n"
                     "  Copyright 2006 Alexandre Julliard\n\n" + lgpl_body) == []

        # Correct (base name, own-ported) passes
        assert check("own-ported", ["dlls/win32u/font.c"],
                     "c: parts ported from Wine's win32u (font.c)\n"
                     "Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors\n"
                     "  Copyright 1993 Alexandre Julliard\n\n" + lgpl_body) == []

        # Copyright line with <email> counts; template placeholders (<year>, <name of author>) do not
        assert check("wine-port", ["dlls/dsound/dsound.c"],
                     "c: ported from Wine's dlls/dsound/dsound.c\n"
                     "Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors\n"
                     "  Copyright 2002-2003 Rok Mandeljc <rok.mandeljc@gimb.org>\n\n" + lgpl_body) == []
        for placeholder in (
            "  Copyright (C) 2026 <name of author>\n",
            "  Copyright (C) 2026 <year> <author>\n",
            "  Copyright (C) 2026 <name of author> <a@b.org>\n",
        ):
            got = check("wine-port", ["dlls/foo/bar.c"],
                        "c: ported from Wine's dlls/foo/bar.c\n"
                        "Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors\n"
                        + placeholder + "\n" + lgpl_body)
            assert got and any("no Wine author copyright" in g for g in got), (placeholder, got)


def build_scripts_self_test():
    """build_script_coverage_problems() and _script_builds_crate() / _parse_cargo_commands():
    unlisted build script fails until listed; stale listed script fails; +toolchain, global flags,
    str(cargo) in Python lists, and trailing shell comments work as specified."""
    # Direct _script_builds_crate() and _parse_cargo_commands() checks
    for sh in (
        "cargo +1.99.0 build --release -p foo\n",
        "cargo --offline build -p foo\n",
        "cargo -q build -p foo\n",
        "cargo +1.99.0 --offline --locked -q -C sub rustc -p foo\n",
        'vmm_drop_cargo "$d" --offline rustc -p foo\n',
    ):
        assert _script_builds_crate("t.sh", sh), sh
    for sh_no in (
        "true # cargo build -p foo\n",
        "foo=1 # cargo +1.99.0 build -p foo\n",
        'echo "run cargo build -p foo"\n',
        "cargo --offline test -p foo\n",
        "cargo +1.99.0 check -p foo\n",
    ):
        assert not _script_builds_crate("t.sh", sh_no), sh_no
    parsed = _parse_cargo_commands(
        "cargo +1.99.0 --offline -q build -p alpha --target aarch64-apple-darwin\n"
        "true # cargo build -p ghost --target aarch64-apple-darwin\n"
    )
    assert parsed == [(1, ["alpha"], ["aarch64-apple-darwin"], set())], parsed
    for py in (
        'subprocess.run(["cargo", "+1.99.0", "build", "-p", "a"])\n',
        'subprocess.run(["cargo", "--offline", "build", "-p", "a"])\n',
        'subprocess.run(["cargo", "-q", "build", "-p", "a"])\n',
        'subprocess.run([str(cargo), "build", "-p", "a"])\n',
        'subprocess.run([str(cargo_path), "+1.99.0", "--offline", "rustc", "-p", "a"])\n',
        'subprocess.run([find_cargo(), "-C", workdir, "build"])\n',
        'subprocess.run([home / "cargo", f"+{tc}", "build"])\n',
    ):
        assert _script_builds_crate("t.py", py), py
    for py_no in (
        'subprocess.run(["cargo", "--offline", "test", "-p", "a"])\n',
        'subprocess.run([str(cargo), "metadata", "--offline"])\n',
    ):
        assert not _script_builds_crate("t.py", py_no), py_no
    saved = {k: os.environ.pop(k) for k in list(os.environ) if k.startswith("GIT_")}
    try:
        with tempfile.TemporaryDirectory() as t:
            def write(rel, body):
                p = os.path.join(t, rel)
                os.makedirs(os.path.dirname(p), exist_ok=True)
                with open(p, "w", encoding="utf-8") as f:
                    f.write(body)

            subprocess.run(["git", "init", "-q", t], check=True)
            write("scripts/pkg.sh", "#!/usr/bin/env bash\ncargo build --release -p app\n")
            write("scripts/tool.py", 'import subprocess\nsubprocess.run(["cargo", "build", "-p", "helper"])\n')
            write("crates/a/fuzz/run-fuzz.sh", "cargo build --release -p fuzz_drv\n")
            write("crates/a/winetest/run.sh", "cargo rustc -p a --crate-type cdylib\n")
            write("crates/a/tests/run.sh", "cargo build -p a\n")
            write("scripts/testdata/sample.sh", "cargo build -p sample\n")
            subprocess.run(["git", "-C", t, "add", "-A"], check=True)

            shipped = ("scripts/pkg.sh",)
            not_ship = {"scripts/tool.py": "tool: local helper"}
            assert build_script_coverage_problems(t, shipped, not_ship) == []

            # Extra unlisted script engine/newmod/build.sh fails until listed
            write("engine/newmod/build.sh", "#!/usr/bin/env bash\ncargo rustc --release -p newmod --crate-type cdylib\n")
            subprocess.run(["git", "-C", t, "add", "engine/newmod/build.sh"], check=True)
            got = build_script_coverage_problems(t, shipped, not_ship)
            assert got and any("engine/newmod/build.sh" in g for g in got), got

            # Listed in SHIPPED_BUILD_SCRIPTS passes
            assert build_script_coverage_problems(t, shipped + ("engine/newmod/build.sh",), not_ship) == []
            # Listed in NOT_SHIPPING_SCRIPTS passes
            assert build_script_coverage_problems(
                t, shipped, {**not_ship, "engine/newmod/build.sh": "tool: test mod"}
            ) == []

            # Listed script that no longer builds anything fails
            write("engine/newmod/build.sh", "#!/usr/bin/env bash\necho nothing\n")
            got = build_script_coverage_problems(t, shipped + ("engine/newmod/build.sh",), not_ship)
            assert got and any("engine/newmod/build.sh" in g and "no longer" in g for g in got), got
    finally:
        os.environ.update(saved)


def shipped_self_test():
    """shipped_problems() and read_shipped() on a scratch tree: complete list passes; missing
    crate, missing target, missing feature, and stale row each fail naming the crate."""
    read_shipped = runpy.run_path(os.path.join(ROOT, "scripts", "rust-notices.py"))["read_shipped"]
    with tempfile.TemporaryDirectory() as t:
        def write(rel, body):
            p = os.path.join(t, rel)
            os.makedirs(os.path.dirname(p), exist_ok=True)
            with open(p, "w", encoding="utf-8") as f:
                f.write(body)

        for rel in SHIPPED_BUILD_SCRIPTS:
            write(rel, "#!/usr/bin/env bash\n")
        write("scripts/package.sh", """#!/usr/bin/env bash
GLUE_MODULES="vmmate_glue"
build_feed_checker() {
  cargo build -q --target "$HOST_TRIPLE" -p not-in-step-build --bin chk
}
step_build() {
(
  cargo build -q --release --target "$HOST_TRIPLE" -p app-main
  cargo build -q --release --target "$HOST_TRIPLE" -p vmmate-carrier-tool
  for t in x86_64-pc-windows-gnu i686-pc-windows-gnu; do
    # cargo build -q --release -p commented-out --target "$t"
    cargo build -q --release -p win-helper -p vmmate-fixture --target "$t"
  done
)
}
""")
        write("engine/winemagic/build.sh", """#!/usr/bin/env bash
(cd "$ROOT" && "$HOME/.cargo/bin/cargo" rustc -q --release -p disp-core \\
  --features gpu --target aarch64-apple-darwin --crate-type cdylib)
""")
        write("engine/build-arm64.sh", """#!/usr/bin/env bash
(cd "$ROOT" && cargo rustc -q -p eng-rt --release --target "$triple" \\
  --crate-type staticlib --features ntdll) || exit 1
""")
        write("scripts/rust-modules.tsv", "# module\tcrate\tfaces\nmod1\tvmmate-mod1\taarch64,arm64ec\n")

        complete = [
            ("aarch64-apple-darwin", "app-main", (), "app"),
            ("aarch64-apple-darwin", "disp-core", ("gpu",), "engine"),
            ("x86_64-pc-windows-gnu", "win-helper", (), "win"),
            ("i686-pc-windows-gnu", "win-helper", (), "win"),
            ("aarch64-pc-windows-gnullvm", "eng-rt", ("ntdll",), "engine"),
            ("aarch64-pc-windows-gnullvm", "vmmate-mod1", (), "mod"),
            ("arm64ec-pc-windows-msvc", "vmmate-mod1", (), "mod"),
            ("aarch64-pc-windows-gnullvm", "vmmate-glue", (), "glue"),
            ("arm64ec-pc-windows-msvc", "vmmate-glue", (), "glue"),
            ("i686-pc-windows-gnu", "vmmate-glue", (), "glue"),
        ]
        assert shipped_problems(t, complete) == [], shipped_problems(t, complete)

        # Missing crate
        no_crate = [r for r in complete if r[1] != "app-main"]
        got = shipped_problems(t, no_crate)
        assert got and any("app-main" in g for g in got), got

        # Missing target (from `for t in ...` loop)
        no_tgt = [r for r in complete if not (r[0] == "i686-pc-windows-gnu" and r[1] == "win-helper")]
        got = shipped_problems(t, no_tgt)
        assert got and any("win-helper" in g and "i686-pc-windows-gnu" in g for g in got), got

        # Missing target (from rust-modules.tsv)
        no_mod_tgt = [r for r in complete if not (r[0] == "arm64ec-pc-windows-msvc" and r[1] == "vmmate-mod1")]
        got = shipped_problems(t, no_mod_tgt)
        assert got and any("vmmate-mod1" in g and "arm64ec-pc-windows-msvc" in g for g in got), got

        # Missing feature (literal target and dynamic target)
        no_feat = [(r[0], r[1], () if r[1] == "disp-core" else r[2], r[3]) for r in complete]
        got = shipped_problems(t, no_feat)
        assert got and any("disp-core" in g and "gpu" in g for g in got), got

        no_dyn_feat = [(r[0], r[1], () if r[1] == "eng-rt" else r[2], r[3]) for r in complete]
        got = shipped_problems(t, no_dyn_feat)
        assert got and any("eng-rt" in g and "ntdll" in g for g in got), got

        # Stale row (crate not built anywhere)
        stale = complete + [("aarch64-apple-darwin", "vmmate-ghost", (), "old")]
        got = shipped_problems(t, stale)
        assert got and any("vmmate-ghost" in g and "stale" in g for g in got), got

        # Stale target row (crate built, but not for this target)
        stale_tgt = complete + [("i686-pc-windows-gnu", "vmmate-mod1", (), "old")]
        got = shipped_problems(t, stale_tgt)
        assert got and any("vmmate-mod1" in g and "stale" in g for g in got), got

        # Malformed TSV rows rejected by read_shipped
        for bad_tsv in (
            "only\ttwo\n",
            "badtarget\tcrate\t-\twhere\n",
            "aarch64-apple-darwin\tcrate\t-\twhere\naarch64-apple-darwin\tcrate\t-\twhere2\n",
            "aarch64-apple-darwin\tcrate\tfoo,,bar\twhere\n",
        ):
            p = os.path.join(t, "bad.tsv")
            with open(p, "w", encoding="utf-8") as f:
                f.write(bad_tsv)
            try:
                read_shipped(p)
                assert False, f"read_shipped accepted {bad_tsv!r}"
            except ValueError:
                pass


def third_party_self_test():
    """third_party_licence_problems() over synthetic cargo metadata dicts (no cargo invoked)."""
    def pkg(pid, name, lic, targets=("lib",), manifest=None):
        p = {
            "id": pid,
            "name": name,
            "version": "1.0.0",
            "manifest_path": manifest or f"/reg/{name}/Cargo.toml",
            "targets": [{"kind": list(targets)}],
        }
        if lic is not None:
            p["license"] = lic
        return p

    def edge(target, *kinds):
        return {"pkg": target, "dep_kinds": [{"kind": k} for k in kinds]}

    def make_meta(packages, ws_ids, deps_map):
        return {
            "packages": packages,
            "workspace_members": list(ws_ids),
            "resolve": {
                "nodes": [{"id": p["id"], "deps": deps_map.get(p["id"], [])} for p in packages],
            },
        }

    eng = pkg("eng", "eng", ENGINE_LICENCE, manifest="/repo/crates/eng/Cargo.toml")
    own = pkg("own", "own", OWN_LICENCE, manifest="/repo/crates/own/Cargo.toml")
    ext_ws = pkg("ext-ws", "ext-ws", OWN_LICENCE, manifest="/repo/tools/ext-ws/Cargo.toml")

    # 1. GPL-3.0-only direct on an engine crate fails
    gpl3 = pkg("gpl3", "evil-gpl3", "GPL-3.0-only")
    m = make_meta([eng, gpl3], ["eng"], {"eng": [edge("gpl3", None)]})
    got = third_party_licence_problems(m, exceptions={})
    assert len(got) == 1 and "evil-gpl3" in got[0] and "ENGINE_TERMS" in got[0], got

    # 2. GPL-3.0-only two levels deep on an engine crate fails
    mid = pkg("mid", "mid-mit", "MIT")
    m = make_meta([eng, mid, gpl3], ["eng"], {"eng": [edge("mid", None)], "mid": [edge("gpl3", None)]})
    got = third_party_licence_problems(m, exceptions={})
    assert len(got) == 1 and "evil-gpl3" in got[0] and "eng -> mid-mit -> evil-gpl3" in got[0], got

    # 3. GPL-3.0-only as dev- or build-dependency on an engine crate passes
    m = make_meta([eng, gpl3], ["eng"], {"eng": [edge("gpl3", "dev", "build")]})
    assert third_party_licence_problems(m, exceptions={}) == []

    # 4. GPL-3.0-only on an own crate passes
    m = make_meta([own, gpl3], ["own"], {"own": [edge("gpl3", None)]})
    assert third_party_licence_problems(m, exceptions={}) == []

    # 5. GPL-2.0-only and AGPL-3.0-only (and other refused ids) on an own crate fail
    for bad_id in ("GPL-2.0-only", "AGPL-3.0-only", "SSPL-1.0", "BUSL-1.1", "CC-BY-NC-4.0", "OpenSSL", "Unknown-1.0"):
        bad_p = pkg("bad", "bad-crate", bad_id)
        m = make_meta([own, bad_p], ["own"], {"own": [edge("bad", None)]})
        got = third_party_licence_problems(m, exceptions={})
        assert len(got) == 1 and "bad-crate" in got[0] and "OWN_TERMS" in got[0], (bad_id, got)

    # 6. Missing license field fails with message to add a named exception
    nolic = pkg("nolic", "no-lic", None)
    m = make_meta([own, nolic], ["own"], {"own": [edge("nolic", None)]})
    got = third_party_licence_problems(m, exceptions={})
    assert len(got) == 1 and "no-lic" in got[0] and "THIRD_PARTY_EXCEPTIONS" in got[0], got

    # 7. unicode-ident through a proc-macro passes; linked directly into an engine crate fails
    pm = pkg("pm", "windows-implement", "MIT OR Apache-2.0", targets=("proc-macro",))
    syn = pkg("syn", "syn", "MIT OR Apache-2.0")
    ui = pkg("ui", "unicode-ident", "(MIT OR Apache-2.0) AND Unicode-3.0")
    m = make_meta(
        [eng, pm, syn, ui], ["eng"],
        {"eng": [edge("pm", None)], "pm": [edge("syn", None)], "syn": [edge("ui", None)]},
    )
    assert third_party_licence_problems(m) == [], third_party_licence_problems(m)

    # Direct link from engine crate to unicode-ident fails and reports path
    m_direct = make_meta(
        [eng, pm, syn, ui], ["eng"],
        {"eng": [edge("pm", None), edge("ui", None)], "pm": [edge("syn", None)], "syn": [edge("ui", None)]},
    )
    got = third_party_licence_problems(m_direct)
    assert len(got) == 1 and "unicode-ident" in got[0] and "eng -> unicode-ident" in got[0], got

    # 8. Changed licence expression fails (both disallowed licence and unused exception)
    ui_changed = pkg("ui", "unicode-ident", "(MIT OR Apache-2.0) AND Unicode-4.0")
    m_changed = make_meta(
        [eng, pm, ui_changed], ["eng"],
        {"eng": [edge("pm", None)], "pm": [edge("ui", None)]},
    )
    got = third_party_licence_problems(m_changed)
    assert any("Unicode-4.0" in g for g in got) and any("unused" in g for g in got), got

    # Unused exception fails when nothing uses it
    m_unused = make_meta([eng, mid], ["eng"], {"eng": [edge("mid", None)]})
    got = third_party_licence_problems(m_unused)
    assert len(got) == 1 and "unused" in got[0] and "unicode-ident" in got[0], got

    # 9. "MIT OR GPL-3.0-only" passes on an engine crate; "MIT AND GPL-3.0-only" fails
    or_p = pkg("orp", "or-pkg", "MIT OR GPL-3.0-only")
    and_p = pkg("andp", "and-pkg", "MIT AND GPL-3.0-only")
    m_or = make_meta([eng, or_p], ["eng"], {"eng": [edge("orp", None)]})
    assert third_party_licence_problems(m_or, exceptions={}) == []
    m_and = make_meta([eng, and_p], ["eng"], {"eng": [edge("andp", None)]})
    got = third_party_licence_problems(m_and, exceptions={})
    assert len(got) == 1 and "and-pkg" in got[0], got

    # 10. Workspace member outside crates/ is still a workspace member; third_party/ path crate is tested
    tp_evil = pkg("tp", "evil", "GPL-3.0-only", manifest="/repo/third_party/evil/Cargo.toml")
    m_ws = make_meta([own, ext_ws], ["own", "ext-ws"], {"own": [edge("ext-ws", None)]})
    assert third_party_licence_problems(m_ws, exceptions={}) == []
    m_tp = make_meta([eng, tp_evil], ["eng"], {"eng": [edge("tp", None)]})
    got = third_party_licence_problems(m_tp, exceptions={})
    assert len(got) == 1 and "evil" in got[0], got

    # 11. Proc-macro's own non-excepted bad dependency still fails
    m_pm_bad = make_meta([eng, pm, gpl3], ["eng"], {"eng": [edge("pm", None)], "pm": [edge("gpl3", None)]})
    got = third_party_licence_problems(m_pm_bad, exceptions={})
    assert len(got) == 1 and "evil-gpl3" in got[0], got


def engine_licence_self_test():
    """engine_licence_problems() and engine_crate_licence_problems() on glue files, patches,
    scripts, excluded documents, and engine-class vs own-class crate sources."""
    good = {
        "engine/winemagic/glue.c": "/* SPDX-License-Identifier: LGPL-2.1-or-later */\nint x;\n",
        "engine/winemagic/bridge.mm": "// SPDX-License-Identifier: LGPL-2.1-or-later\nint x;\n",
        "engine/winemagic/helper.cpp": "// SPDX-License-Identifier: LGPL-2.1-or-later\nint x;\n",
        "engine/winemagic/helper.hpp": "// SPDX-License-Identifier: LGPL-2.1-or-later\n",
        "engine/ntmem/vmmate_ntmem.h": "/* SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE) */\n",
        "engine/winemagic/legacy.c": "/* Free software under the GNU Lesser\n * General Public License v2.1 */\n",
        "crates/vmmate-xtajit/pe/wowcpu.spec": "# SPDX-License-Identifier: LGPL-2.1-or-later\n",
        "engine/patches/0001-no-spdx.patch": "diff --git a/a.c b/a.c\n+int x = 1;\n",
        "engine/patches/0003-lgpl.patch": "+ * SPDX-License-Identifier: LGPL-2.1-or-later */\n",
        "engine/patches/0004-lesser.patch": "+/* GNU\n+ * Lesser General Public License */\n",
        "engine/patches/0005-removed-gpl.patch": (
            "--- a/a.c\n+++ b/a.c\n@@ -1,4 +1,2 @@\n"
            "-/* SPDX-License-Identifier: GPL-3.0-or-later */\n"
            "-/* Licensed under the GNU\n- * General Public License */\n"
            "-/* PolyForm Shield */\n"
            "+/* SPDX-License-Identifier: LGPL-2.1-or-later */\n"
        ),
        "engine/media/build.sh": "#!/usr/bin/env bash\n# loads the own (GPL) dylib at run time\n",
        "engine/media/ffmpeg/licence-gate.sh": "#!/usr/bin/env bash\n# SPDX-License-Identifier: LGPL-2.1-or-later\n",
        "engine/entitlements.plist": "<!-- SPDX-License-Identifier: LGPL-2.1-or-later -->\n",
        "engine/README.md": "SPDX-License-Identifier: GPL-3.0-or-later\nGNU General Public License\nPolyForm\n",
        "engine/notices.tsv": "foo\tGPL-3.0-or-later\tGNU General Public License\n",
        "engine/LICENSE": "GNU General Public License\n",
    }
    assert engine_licence_problems(good) == [], engine_licence_problems(good)
    assert not _engine_licence_excluded("engine/media/ffmpeg/licence-gate.sh")
    assert _engine_licence_excluded("engine/LICENSE")

    bad_cases = [
        ("engine/media/ffmpeg/licence-gate.sh", "#!/usr/bin/env bash\n# SPDX-License-Identifier: GPL-3.0-or-later\n", "GPL-3.0-or-later"),
        ("engine/winemagic/glue.c", "/* SPDX-License-Identifier: GPL-3.0-or-later */\n", "GPL-3.0-or-later"),
        ("engine/winemagic/glue.c", "/* SPDX-License-Identifier: LGPL-2.1-or-later OR GPL-3.0-or-later */\n", "OR GPL-3.0-or-later"),
        ("engine/winemagic/glue.c", "/* SPDX-License-Identifier: MIT */\n", "MIT"),
        ("engine/winemagic/glue.c", "int no_header(void) { return 0; }\n", "no LGPL-2.1-or-later"),
        ("engine/x.mm", "int no_header(void) { return 0; }\n", "no LGPL-2.1-or-later"),
        ("engine/x.cpp", "int no_header(void) { return 0; }\n", "no LGPL-2.1-or-later"),
        ("engine/x.cc", "int no_header(void) { return 0; }\n", "no LGPL-2.1-or-later"),
        ("engine/x.hpp", "struct S {};\n", "no LGPL-2.1-or-later"),
        ("engine/winemagic/glue.c", "/* SPDX-License-Identifier: LGPL-2.1-or-later */\n/* GNU\n * General Public License */\n", "non-Lesser"),
        ("engine/winemagic/glue.c", "/* SPDX-License-Identifier: LGPL-2.1-or-later */\n/* PolyForm Shield */\n", "PolyForm"),
        ("engine/patches/0010-bad.patch", "+/* SPDX-License-Identifier: GPL-3.0-or-later */\n", "GPL-3.0-or-later"),
        ("engine/patches/0011-ctx.patch", " /* SPDX-License-Identifier: GPL-3.0-or-later */\n", "GPL-3.0-or-later"),
        ("engine/patches/0002-mit.patch", "+/* SPDX-License-Identifier: MIT */\n+int x = 1;\n", "MIT"),
        ("engine/patches/0012-gpl.patch", "+/* GNU\n+ * General Public License */\n", "non-Lesser"),
        ("engine/patches/0013-hdr.patch", "--- a/x\n-removed\n+/* SPDX-License-Identifier: GPL-3.0-or-later */\n", ":3:"),
    ]
    for path, body, needle in bad_cases:
        got = engine_licence_problems({path: body})
        assert got and any(needle in g for g in got), (path, body, got)

    # Engine-class crate sources: SPDX, non-Lesser GPL / PolyForm text, nested fuzz packages,
    # exclusions (LICENSE, *.md, test data), and own-class crates left untouched.
    crate_lbls = {
        "eng": ("crates/eng", ENGINE_LICENCE, {"class": "engine", "basis": "wine-port", "evidence": "e"}),
        "own": ("crates/own", OWN_LICENCE, {"class": "own", "basis": "own", "evidence": "e"}),
    }
    good_crates = {
        "crates/eng/src/lib.rs": "// SPDX-License-Identifier: LGPL-2.1-or-later\npub fn f() {}\n",
        "crates/eng/src/faudio.rs": "// SPDX-License-Identifier: LGPL-2.1-or-later AND Zlib\n",
        "crates/eng/src/faudio_note.rs": "// SPDX-License-Identifier: LGPL-2.1-or-later AND Zlib (see crates/eng/LICENSE)\n",
        "crates/eng/src/no_line.rs": "pub fn g() {}\n",
        "crates/eng/src/comment.rs": "//! Linked by own (GPL-3.0-or-later) crates as well as Wine.\n",
        "crates/eng/fuzz/fuzz_targets/t.rs": "pub fn fuzz() {}\n",
        "crates/eng/LICENSE": "GNU General Public License\nSPDX-License-Identifier: GPL-3.0-or-later\n",
        "crates/eng/README.md": "SPDX-License-Identifier: GPL-3.0-or-later\nGNU General Public License\n",
        "crates/eng/tests/fixture.json": '{"note": "SPDX-License-Identifier: GPL-3.0-or-later"}\n',
        "crates/eng/testdata/sample.rs": "// SPDX-License-Identifier: GPL-3.0-or-later\n",
        "crates/own/src/lib.rs": "// SPDX-License-Identifier: GPL-3.0-or-later\n// GNU General Public License\n",
    }
    assert engine_crate_licence_problems(good_crates, crate_lbls) == [], (
        engine_crate_licence_problems(good_crates, crate_lbls)
    )

    bad_crate_cases = [
        ("crates/eng/src/color.rs", "// SPDX-License-Identifier: GPL-3.0-or-later\n", "GPL-3.0-or-later"),
        ("crates/eng/src/license.rs", "// SPDX-License-Identifier: GPL-3.0-or-later\n", "GPL-3.0-or-later"),
        ("crates/eng/src/or_gpl.rs", "// SPDX-License-Identifier: LGPL-2.1-or-later OR GPL-3.0-or-later\n", "OR GPL-3.0-or-later"),
        ("crates/eng/src/and_gpl.rs", "// SPDX-License-Identifier: LGPL-2.1-or-later AND GPL-3.0-or-later\n", "AND GPL-3.0-or-later"),
        ("crates/eng/src/or_zlib.rs", "// SPDX-License-Identifier: LGPL-2.1-or-later OR Zlib\n", "OR Zlib"),
        ("crates/eng/src/zlib_only.rs", "// SPDX-License-Identifier: Zlib\n", "Zlib"),
        ("crates/eng/src/and_apache.rs", "// SPDX-License-Identifier: LGPL-2.1-or-later AND Apache-2.0\n", "Apache-2.0"),
        ("crates/eng/src/gpl_note.rs", "// SPDX-License-Identifier: LGPL-2.1-or-later (OR GPL-3.0-or-later)\n", "GPL-3.0-or-later"),
        ("crates/eng/src/gpl_text.rs", "// Licensed under the GNU\n// General Public License v3\n", "non-Lesser"),
        ("crates/eng/src/poly.rs", "// PolyForm Shield\n", "PolyForm"),
        ("crates/eng/fuzz/fuzz_targets/f.rs", "// SPDX-License-Identifier: GPL-3.0-or-later\n", "GPL-3.0-or-later"),
        ("crates/eng/fuzz/Cargo.toml", "# SPDX-License-Identifier: GPL-3.0-or-later\n", "GPL-3.0-or-later"),
    ]
    for path, body, needle in bad_crate_cases:
        got = engine_crate_licence_problems({path: body}, crate_lbls)
        assert got and any(needle in g for g in got), (path, body, got)


def runtime_notices_self_test():
    """rust-notices.py check_runtime_notice_dirs() requires MINGW_W64_DIR and GCC_DIR (with
    SOURCES.tsv), and check_mingw_gcc_versions() requires Homebrew's mingw-w64 GCC matching them."""
    rn = runpy.run_path(os.path.join(ROOT, "scripts", "rust-notices.py"))
    check_dirs = rn["check_runtime_notice_dirs"]
    check_gcc = rn["check_mingw_gcc_versions"]
    mingw_dir = rn["MINGW_W64_DIR"]
    gcc_dir = rn["GCC_DIR"]

    with tempfile.TemporaryDirectory() as t:
        def write(rel, body, mode=0o644):
            p = os.path.join(t, rel)
            os.makedirs(os.path.dirname(p), exist_ok=True)
            with open(p, "w", encoding="utf-8") as f:
                f.write(body)
            os.chmod(p, mode)
            return p

        write("rust-toolchain.toml", '[toolchain]\nchannel = "1.99.0"\n')
        write("engine/install-llvm-mingw.sh", "VER=20261006\n")
        for d in ("rust-std-1.99.0", "llvm-mingw-20261006", mingw_dir, gcc_dir):
            write(f"licenses/{d}/SOURCES.tsv", "# ok\n")
        assert check_dirs(t) == ("1.99.0", "20261006")

        for missing_d in (mingw_dir, gcc_dir):
            tsv = os.path.join(t, "licenses", missing_d, "SOURCES.tsv")
            os.remove(tsv)
            try:
                check_dirs(t)
                assert False, f"check_runtime_notice_dirs accepted missing {missing_d}/SOURCES.tsv"
            except ValueError as e:
                assert missing_d in str(e), e
            write(f"licenses/{missing_d}/SOURCES.tsv", "# ok\n")

        # Absent compiler fails with install instructions
        try:
            check_gcc(compiler="")
            assert False, "check_mingw_gcc_versions accepted missing compiler"
        except ValueError as e:
            assert "mingw-w64" in str(e) and "/opt/homebrew/bin" in str(e), e

        # Stub compiler matching GCC_DIR and MINGW_W64_DIR passes
        gcc_ver = gcc_dir.removeprefix("gcc-").split(".")
        mingw_ver = mingw_dir.removeprefix("mingw-w64-").split(".")
        stub_ok = write(
            "stub-ok.sh",
            "#!/bin/sh\n"
            f"echo '#define __GNUC__ {gcc_ver[0]}'\n"
            f"echo '#define __GNUC_MINOR__ {gcc_ver[1]}'\n"
            f"echo '#define __GNUC_PATCHLEVEL__ {gcc_ver[2]}'\n"
            f"echo '#define __MINGW64_VERSION_MAJOR {mingw_ver[0]}'\n"
            f"echo '#define __MINGW64_VERSION_MINOR {mingw_ver[1]}'\n"
            f"echo '#define __MINGW64_VERSION_BUGFIX {mingw_ver[2]}'\n",
            mode=0o755,
        )
        assert check_gcc(compiler=stub_ok) == (".".join(gcc_ver), ".".join(mingw_ver))

        # Stub compiler with different GCC version fails with update instructions
        stub_bad_gcc = write(
            "stub-bad-gcc.sh",
            "#!/bin/sh\n"
            "echo '#define __GNUC__ 99'\n"
            "echo '#define __GNUC_MINOR__ 1'\n"
            "echo '#define __GNUC_PATCHLEVEL__ 0'\n"
            f"echo '#define __MINGW64_VERSION_MAJOR {mingw_ver[0]}'\n"
            f"echo '#define __MINGW64_VERSION_MINOR {mingw_ver[1]}'\n"
            f"echo '#define __MINGW64_VERSION_BUGFIX {mingw_ver[2]}'\n",
            mode=0o755,
        )
        try:
            check_gcc(compiler=stub_bad_gcc)
            assert False, "check_mingw_gcc_versions accepted mismatched GCC version"
        except ValueError as e:
            assert "gcc-99.1.0" in str(e) and "GCC_DIR" in str(e), e

        # Stub compiler with different mingw-w64 version fails with update instructions
        stub_bad_mingw = write(
            "stub-bad-mingw.sh",
            "#!/bin/sh\n"
            f"echo '#define __GNUC__ {gcc_ver[0]}'\n"
            f"echo '#define __GNUC_MINOR__ {gcc_ver[1]}'\n"
            f"echo '#define __GNUC_PATCHLEVEL__ {gcc_ver[2]}'\n"
            "echo '#define __MINGW64_VERSION_MAJOR 99'\n"
            "echo '#define __MINGW64_VERSION_MINOR 2'\n"
            "echo '#define __MINGW64_VERSION_BUGFIX 3'\n",
            mode=0o755,
        )
        try:
            check_gcc(compiler=stub_bad_mingw)
            assert False, "check_mingw_gcc_versions accepted mismatched mingw-w64 version"
        except ValueError as e:
            assert "mingw-w64-99.2.3" in str(e) and "MINGW_W64_DIR" in str(e), e

        # llvm-mingw clang wrapper fails with PATH instructions
        stub_clang = write("stub-clang.sh", "#!/bin/sh\necho '#define __clang__ 1'\n", mode=0o755)
        try:
            check_gcc(compiler=stub_clang)
            assert False, "check_mingw_gcc_versions accepted clang/llvm-mingw wrapper"
        except ValueError as e:
            assert "llvm-mingw" in str(e) and "/opt/homebrew/bin" in str(e), e


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--write-provenance", action="store_true",
                    help=f"rewrite the generated table in {PROVENANCE_DOC} from the crates' labels")
    ap.add_argument("--publication", action="store_true",
                    help="also fail while any own crate is own-pending or any licensing doc holds a draft marker")
    ap.add_argument("--crate-classes", metavar="ROOT", nargs="?", const=ROOT,
                    help="print every labelled crate under ROOT (default: this checkout), one per line: name, "
                         "directory, class, licence, basis (tab-separated); scripts/engine-source-drop.sh carries "
                         "the engine class")
    args = ap.parse_args()
    if args.crate_classes:
        labels = crate_labels(args.crate_classes)
        bad = label_problems(labels)
        if bad:
            sys.exit("provenance labels:\n" + "\n".join(f"  {b}" for b in bad))
        for name, (d, licence, label) in sorted(labels.items()):
            print(f"{name}\t{d}\t{label['class']}\t{licence}\t{label['basis']}")
        return
    self_test()
    label_self_test()
    review_self_test()
    wine_licence_self_test()
    build_scripts_self_test()
    shipped_self_test()
    third_party_self_test()
    engine_licence_self_test()
    runtime_notices_self_test()
    labels = crate_labels(ROOT)
    bad = member_problems(ROOT, labels) + label_problems(labels)
    if bad:
        sys.exit("provenance labels (docs/licensing/provenance.md):\n" + "\n".join(f"  {b}" for b in bad))
    bad = outside_problems(ROOT, crate_licences(ROOT))
    if bad:
        sys.exit("crates outside the workspace (docs/licensing/provenance.md, \"Crates outside the workspace\"):\n"
                 + "\n".join(f"  {b}" for b in bad))
    bad = wine_licence_problems(ROOT, labels)
    if bad:
        sys.exit("wine-port / own-ported LICENSE notices (docs/licensing/provenance.md):\n"
                 + "\n".join(f"  {b}" for b in bad))
    why = root_licence_problem(ROOT)
    if why:
        sys.exit(why)
    why = provenance_doc(ROOT, labels, write=args.write_provenance)
    if why:
        sys.exit(why)
    bad = forbidden_legal_word_problems(ROOT)
    if bad:
        sys.exit("published files contain counsel/lawyer/attorney wording:\n"
                 + "\n".join(f"  {b}" for b in bad))
    blockers = pending(labels)
    if args.publication:
        if blockers:
            sys.exit(publication_blockers(labels))
        drafts = draft_marker_problems(ROOT)
        if drafts:
            sys.exit("not publishable: draft markers remain:\n" + "\n".join(f"  {d}" for d in drafts))
    old = retired_ids(ROOT)
    if old:
        sys.exit(f"a retired licence id ({', '.join(RETIRED)}) is still named (the own class is {OWN_LICENCE}):\n"
                 + "\n".join(f"  {f}" for f in old))
    known, gone = boundary(ROOT)
    for c in known:
        print(f"licence boundary: known exception {c[1]} in {c[0]}: {KNOWN_STATIC[c]}")
    for c in gone:
        print(f"licence boundary: {c[1]} in {c[0]} no longer linked; remove it from KNOWN_STATIC")
    bad = engine_licence_problems(engine_licence_files(ROOT))
    if bad:
        sys.exit("engine glue and patch licence headers:\n" + "\n".join(f"  {b}" for b in bad))
    bad = engine_crate_licence_problems(engine_crate_licence_files(ROOT, labels), labels)
    if bad:
        sys.exit("engine crate source licence headers:\n" + "\n".join(f"  {b}" for b in bad))
    bad = third_party_licence_problems(cargo_metadata(ROOT))
    if bad:
        sys.exit("third-party crate licences:\n" + "\n".join(f"  {b}" for b in bad))
    n = 0
    for tsv in glob.glob(os.path.join(ROOT, "licenses", "**", "SOURCES.tsv"), recursive=True):
        base = os.path.dirname(tsv)
        for line in open(tsv):
            if not line.strip() or line.startswith("#"):
                continue
            name, f, sha = line.split("\t")[:3]
            d = base if os.path.basename(base) == name else os.path.join(base, name)
            data = open(os.path.join(d, f), "rb").read()
            why = licence_text_problem(data)
            if why:
                sys.exit(f"{d}/{f}: {why} ({tsv})")
            got = hashlib.sha256(data).hexdigest()
            if got != sha:
                sys.exit(f"{d}/{f}: sha256 {got} != {sha} ({tsv})")
            n += 1
    read_shipped = runpy.run_path(os.path.join(ROOT, "scripts", "rust-notices.py"))["read_shipped"]
    try:
        shipped_rows = read_shipped(os.path.join(ROOT, SHIPPED_LIST))
    except (OSError, ValueError) as e:
        sys.exit(f"{SHIPPED_LIST}: {e}")
    bad = build_script_coverage_problems(ROOT)
    if bad:
        sys.exit("build-script coverage (SHIPPED_BUILD_SCRIPTS / NOT_SHIPPING_SCRIPTS):\n"
                 + "\n".join(f"  {b}" for b in bad))
    bad = shipped_problems(ROOT, shipped_rows)
    if bad:
        sys.exit(f"shipped crates ({SHIPPED_LIST}):\n" + "\n".join(f"  {b}" for b in bad))
    with tempfile.TemporaryDirectory() as t:
        r = subprocess.run([sys.executable, "-I", os.path.join(ROOT, "scripts/rust-notices.py"),
                            os.path.join(t, "n")], capture_output=True, text=True)
        if r.returncode:
            sys.exit(r.stderr or r.stdout)
    r_std = subprocess.run([sys.executable, "-I", os.path.join(ROOT, "scripts/rust-std-notices.py"), "--check"],
                           capture_output=True, text=True)
    if r_std.returncode:
        sys.exit(r_std.stderr or r_std.stdout)
    m = third_party_manifests(ROOT)
    engine = sum(1 for _, _, label in labels.values() if label["class"] == "engine")
    pending_note = f"{len(blockers)} own-pending: not publishable yet" if blockers else "0 own-pending"
    print(f"licences ok: {len(labels)} crates labelled ({engine} engine, {len(labels) - engine} own, "
          f"{pending_note}); "
          f"{n} vendored texts match SOURCES.tsv; {m} third_party files match their "
          f"sha256 manifests; {r.stdout.strip()}")


if __name__ == "__main__":
    main()
