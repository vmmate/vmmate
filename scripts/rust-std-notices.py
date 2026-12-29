#!/usr/bin/env python3 -I
"""Extract Rust standard-library notices for the shipped targets into licenses/rust-std-<ver>/.

Usage:
  scripts/rust-std-notices.py            write licenses/rust-std-<ver>/ (COPYRIGHT-library.txt,
                                         Apache-2.0.txt, MIT.txt, LLVM-exception.txt,
                                         Unicode-3.0.txt, SOURCES.tsv)
  scripts/rust-std-notices.py --check    when the pinned toolchain's rust-docs are installed,
                                         verify the committed files match a fresh generation
"""
import argparse
import glob
import hashlib
import html
import os
import re
import sys
import tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TOOLCHAIN_TOML = os.path.join(ROOT, "rust-toolchain.toml")
SHIPPED_TSV = os.path.join(ROOT, "scripts", "shipped-crates.tsv")
HOST_TRIPLE = "aarch64-apple-darwin"

# Standard-library rlibs built from rust-lang/rust's own tree (not out-of-tree crates.io
# dependencies). Checked against the HTML out-of-tree section so a crate moving out of tree
# (such as rustc_literal_escaper) is caught instead of silently omitted.
IN_TREE_RLIBS = frozenset({
    "alloc",
    "compiler_builtins",
    "core",
    "panic_abort",
    "panic_unwind",
    "proc_macro",
    "profiler_builtins",
    "rustc_std_workspace_alloc",
    "rustc_std_workspace_core",
    "rustc_std_workspace_std",
    "std",
    "std_detect",
    "sysroot",
    "test",
    "unwind",
})

DOC_LICENSES = (
    "Apache-2.0.txt",
    "MIT.txt",
    "LLVM-exception.txt",
    "Unicode-3.0.txt",
)

_RLIB_RE = re.compile(r"^lib(.+)-[0-9a-f]{16}\.rlib$")
_PKG_TITLE_RE = re.compile(r"^(.+)-(\d+\.\d+\.\d+.*)$")


def read_rust_channel(root=ROOT):
    path = os.path.join(root, "rust-toolchain.toml")
    with open(path, "rb") as f:
        data = tomllib.load(f)
    channel = data.get("toolchain", {}).get("channel")
    if not isinstance(channel, str) or not channel.strip():
        sys.exit(f"rust-std-notices: no toolchain.channel in {path}")
    return channel.strip()


def read_targets(path=SHIPPED_TSV):
    targets = []
    seen = set()
    with open(path, encoding="utf-8") as f:
        for raw in f:
            line = raw.strip()
            if not line or line.startswith("#"):
                continue
            target = line.split("\t", 1)[0]
            if target not in seen:
                seen.add(target)
                targets.append(target)
    if not targets:
        sys.exit(f"rust-std-notices: no targets in {path}")
    return targets


def toolchain_dir(channel):
    rustup_home = os.environ.get("RUSTUP_HOME") or os.path.expanduser("~/.rustup")
    return os.path.join(rustup_home, "toolchains", f"{channel}-{HOST_TRIPLE}")


def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()


def collect_rlibs(tc_dir, targets):
    """Return (sorted unique rlib names, target -> sorted rlib names)."""
    by_target = {}
    all_names = set()
    for target in targets:
        lib_dir = os.path.join(tc_dir, "lib", "rustlib", target, "lib")
        if not os.path.isdir(lib_dir):
            sys.exit(f"rust-std-notices: missing target stdlib directory {lib_dir} "
                     f"(install target {target} for this toolchain)")
        names = []
        for p in sorted(glob.glob(os.path.join(lib_dir, "lib*.rlib"))):
            base = os.path.basename(p)
            m = _RLIB_RE.match(base)
            if not m:
                sys.exit(f"rust-std-notices: unexpected rlib file name {base!r} in {lib_dir}")
            names.append(m.group(1))
        if not names:
            sys.exit(f"rust-std-notices: no lib*.rlib files in {lib_dir}")
        by_target[target] = sorted(set(names))
        all_names.update(names)
    return sorted(all_names), by_target


def _strip_tags(s):
    return html.unescape(re.sub(r"<[^>]+>", "", s)).strip()


def _parse_in_tree(text):
    """Extract the intro paragraphs and full In-tree files section from COPYRIGHT-library.html."""
    i_short = text.find('<h2 id="short-version">')
    i_in = text.find('<h2 id="in-tree-files">')
    i_out = text.find('<h2 id="out-of-tree-dependencies">')
    if i_short < 0 or i_in < 0 or i_out < 0 or not (i_short < i_in < i_out):
        sys.exit("rust-std-notices: unexpected section layout in COPYRIGHT-library.html")

    intro_html = text[i_short:i_in]
    in_tree_html = text[i_in:i_out]

    lines = []
    # Short and longer version
    parts = re.split(r"(<h2[^>]*>.*?</h2>)", intro_html, flags=re.S)
    for part in parts:
        if not part.strip():
            continue
        if part.startswith("<h2"):
            heading = _strip_tags(part)
            lines.append(heading)
            lines.append("-" * len(heading))
        else:
            # Split by paragraphs or raw text
            ps = re.findall(r"<p>(.*?)</p>", part, re.S)
            if ps:
                for p in ps:
                    lines.append(" ".join(_strip_tags(p).split()))
                    lines.append("")
            else:
                plain = " ".join(_strip_tags(part).split())
                if plain:
                    lines.append(plain)
                    lines.append("")

    # In-tree files: walk nested <div ...> blocks preserving indentation
    lines.append("In-tree files")
    lines.append("-------------")
    m_lead = re.search(r"<p>(.*?)</p>", in_tree_html, re.S)
    if m_lead:
        lines.append(" ".join(_strip_tags(m_lead.group(1)).split()))
        lines.append("")

    # Tokenize div open/close and <p>...</p> elements inside in_tree_html
    body = in_tree_html[m_lead.end():] if m_lead else in_tree_html
    tok_re = re.compile(r"(<div\b[^>]*>|</div>|<p>.*?</p>)", re.S)
    depth = 0
    for m in tok_re.finditer(body):
        tok = m.group(1)
        if tok.startswith("<div"):
            depth += 1
        elif tok == "</div>":
            depth = max(0, depth - 1)
            lines.append("")
        else:
            content = " ".join(_strip_tags(tok).split())
            if content:
                indent = "  " * max(0, depth - 1)
                lines.append(f"{indent}{content}")

    # Collapse multiple blank lines
    out = []
    for ln in lines:
        if ln == "" and (not out or out[-1] == ""):
            continue
        out.append(ln)
    return "\n".join(out).rstrip() + "\n"


def _parse_out_of_tree(text, source_name):
    """Parse out-of-tree dependency blocks from a Rust COPYRIGHT*.html file.
    Returns norm_name -> list of dicts (title, url, authors, license, notices, source_name)."""
    i_out = text.find('<h2 id="out-of-tree-dependencies">')
    if i_out < 0:
        sys.exit(f"rust-std-notices: no out-of-tree-dependencies section in {source_name}")
    sec = text[i_out:]
    h3s = list(re.finditer(r"<h3>(.*?)</h3>", sec, re.S))
    pkgs = {}
    for idx, m in enumerate(h3s):
        raw_title = _strip_tags(m.group(1)).lstrip("📦").strip()
        m_nv = _PKG_TITLE_RE.match(raw_title)
        if not m_nv:
            continue
        crate_name = m_nv.group(1)
        norm = crate_name.replace("-", "_")
        start = m.end()
        end = h3s[idx + 1].start() if idx + 1 < len(h3s) else len(sec)
        chunk = sec[start:end]

        def field(label):
            fm = re.search(rf"<p><b>{re.escape(label)}:</b>(.*?)</p>", chunk, re.S)
            return " ".join(_strip_tags(fm.group(1)).split()) if fm else ""

        notices = []
        for dm in re.finditer(
            r"<details>\s*<summary><code>(.*?)</code></summary>\s*<pre>(.*?)</pre>\s*</details>",
            chunk, re.S,
        ):
            fname = _strip_tags(dm.group(1))
            body = html.unescape(dm.group(2)).strip("\r\n")
            notices.append((fname, body))

        pkgs.setdefault(norm, []).append({
            "title": raw_title,
            "url": field("URL"),
            "authors": field("Authors"),
            "license": field("License"),
            "notices": notices,
            "source_name": source_name,
        })
    return pkgs


def generate(tc_dir, channel, targets):
    """Return (copyright_txt_bytes, license_files_dict, sources_tsv_bytes)."""
    lib_html_path = os.path.join(tc_dir, "share", "doc", "rust", "COPYRIGHT-library.html")
    full_html_path = os.path.join(tc_dir, "share", "doc", "rust", "COPYRIGHT.html")
    lic_dir = os.path.join(tc_dir, "share", "doc", "rust", "licenses")

    if not os.path.isfile(lib_html_path):
        sys.exit(f"rust-std-notices: missing {lib_html_path} (install rust-docs for toolchain {channel})")
    lib_html_bytes = open(lib_html_path, "rb").read()
    lib_html_sha = sha256_bytes(lib_html_bytes)
    lib_html_text = lib_html_bytes.decode("utf-8")

    rlib_names, by_target = collect_rlibs(tc_dir, targets)
    in_tree_section = _parse_in_tree(lib_html_text)
    lib_pkgs = _parse_out_of_tree(lib_html_text, "share/doc/rust/COPYRIGHT-library.html")

    # Guard: an IN_TREE_RLIBS entry that now appears in COPYRIGHT-library.html out-of-tree deps
    # must be removed from IN_TREE_RLIBS so its third-party notice is included.
    moved_out = sorted(n for n in IN_TREE_RLIBS if n in lib_pkgs)
    if moved_out:
        sys.exit("rust-std-notices: IN_TREE_RLIBS names crate(s) listed as out-of-tree in "
                 f"COPYRIGHT-library.html: {', '.join(moved_out)}")

    dep_rlibs = [n for n in rlib_names if n not in IN_TREE_RLIBS]
    missing_from_lib = [n for n in dep_rlibs if n not in lib_pkgs]

    full_pkgs = {}
    full_html_sha = None
    fallback_used = []
    if missing_from_lib:
        if os.path.isfile(full_html_path):
            full_html_bytes = open(full_html_path, "rb").read()
            full_html_sha = sha256_bytes(full_html_bytes)
            full_pkgs = _parse_out_of_tree(full_html_bytes.decode("utf-8"), "share/doc/rust/COPYRIGHT.html")
        still_missing = [n for n in missing_from_lib if n not in full_pkgs]
        if still_missing:
            sys.exit("rust-std-notices: dependency rlib(s) have no entry in COPYRIGHT-library.html "
                     f"(or COPYRIGHT.html): {', '.join(still_missing)}")
        fallback_used = missing_from_lib

    # Build COPYRIGHT-library.txt
    out = []
    out.append(f"Rust Standard Library {channel} — Copyright and Licence Notices")
    out.append("=" * 72)
    out.append("")
    out.append(f"Rust version: {channel}")
    out.append(f"Source file:  share/doc/rust/COPYRIGHT-library.html (component rust-docs of toolchain {channel})")
    out.append(f"Source sha256: {lib_html_sha}")
    if fallback_used:
        out.append(f"Fallback file: share/doc/rust/COPYRIGHT.html (for std backtrace dependency rlibs omitted from")
        out.append(f"               COPYRIGHT-library.html: {', '.join(fallback_used)})")
        out.append(f"Fallback sha256: {full_html_sha}")
    out.append(f"Targets ({len(targets)}): {', '.join(targets)}")
    out.append(f"In-tree rlibs ({len(IN_TREE_RLIBS)}): {', '.join(sorted(IN_TREE_RLIBS))}")
    out.append(f"Out-of-tree dependency rlibs ({len(dep_rlibs)}): {', '.join(dep_rlibs)}")
    out.append("Generated by: scripts/rust-std-notices.py")
    out.append("")
    out.append("LLVM compiler-rt in compiler_builtins and profiler_builtins")
    out.append("-----------------------------------------------------------")
    out.append(
        "The in-tree compiler_builtins and profiler_builtins rlibs incorporate code from LLVM's "
        "compiler-rt runtime library (Apache-2.0 WITH LLVM-exception; some parts dual-licensed under "
        "MIT). The Apache-2.0.txt, MIT.txt, LLVM-exception.txt and Unicode-3.0.txt licence texts "
        "from share/doc/rust/licenses/ are carried alongside this file."
    )
    out.append("")
    out.append(in_tree_section.rstrip())
    out.append("")
    out.append("Out-of-tree dependencies")
    out.append("------------------------")
    out.append("")

    for rlib in dep_rlibs:
        entries = lib_pkgs.get(rlib) or full_pkgs[rlib]
        for entry in entries:
            out.append("=" * 72)
            out.append(f"Package: {entry['title']} (rlib: {rlib})")
            if entry["source_name"] != "share/doc/rust/COPYRIGHT-library.html":
                out.append(f"Notice source: {entry['source_name']}")
            if entry["url"]:
                out.append(f"URL: {entry['url']}")
            if entry["authors"]:
                out.append(f"Authors: {entry['authors']}")
            out.append(f"License: {entry['license']}")
            if not entry["notices"]:
                sys.exit(f"rust-std-notices: package {entry['title']} has no notice texts in HTML")
            for fname, body in entry["notices"]:
                out.append("")
                out.append(f"--- {entry['title']}/{fname} ---")
                out.append(body)
            out.append("")

    txt_bytes = ("\n".join(out).rstrip() + "\n").encode("utf-8")

    lic_files = {}
    for fn in DOC_LICENSES:
        src = os.path.join(lic_dir, fn)
        if not os.path.isfile(src):
            sys.exit(f"rust-std-notices: missing {src}")
        lic_files[fn] = open(src, "rb").read()

    dir_name = f"rust-std-{channel}"
    tsv_lines = [
        f"# Rust standard library {channel}: component rust-docs of toolchain {channel}-{HOST_TRIPLE}.",
        f"# COPYRIGHT-library.txt is generated by scripts/rust-std-notices.py from share/doc/rust/COPYRIGHT-library.html",
    ]
    if fallback_used:
        tsv_lines.append(
            f"# (with share/doc/rust/COPYRIGHT.html fallback for {', '.join(fallback_used)}, which COPYRIGHT-library.html omits)."
        )
    tsv_lines.append("# Columns: name, file, sha256, source.")
    tsv_lines.append(
        f"{dir_name}\tCOPYRIGHT-library.txt\t{sha256_bytes(txt_bytes)}\t"
        f"component rust-docs of toolchain {channel}; generated by scripts/rust-std-notices.py "
        f"from share/doc/rust/COPYRIGHT-library.html (sha256 {lib_html_sha})"
    )
    for fn in DOC_LICENSES:
        tsv_lines.append(
            f"{dir_name}\t{fn}\t{sha256_bytes(lic_files[fn])}\t"
            f"component rust-docs of toolchain {channel} (share/doc/rust/licenses/{fn})"
        )
    tsv_bytes = ("\n".join(tsv_lines) + "\n").encode("utf-8")
    return txt_bytes, lic_files, tsv_bytes


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--check", action="store_true",
                    help="compare committed files against a fresh run when the toolchain is installed")
    args = ap.parse_args()

    channel = read_rust_channel(ROOT)
    targets = read_targets(SHIPPED_TSV)
    tc_dir = toolchain_dir(channel)
    out_dir = os.path.join(ROOT, "licenses", f"rust-std-{channel}")
    lib_html_path = os.path.join(tc_dir, "share", "doc", "rust", "COPYRIGHT-library.html")

    if args.check:
        if not os.path.isfile(lib_html_path):
            print(f"rust-std-notices: toolchain {channel} rust-docs not installed at {tc_dir}; skipping --check")
            return
        txt_bytes, lic_files, tsv_bytes = generate(tc_dir, channel, targets)
        expected = {"COPYRIGHT-library.txt": txt_bytes, **lic_files, "SOURCES.tsv": tsv_bytes}
        bad = []
        for fn, want in expected.items():
            p = os.path.join(out_dir, fn)
            if not os.path.isfile(p):
                bad.append(f"{os.path.relpath(p, ROOT)}: missing")
            elif open(p, "rb").read() != want:
                bad.append(f"{os.path.relpath(p, ROOT)}: differs from fresh generation (run scripts/rust-std-notices.py)")
        if bad:
            sys.exit("rust-std-notices --check failed:\n  " + "\n  ".join(bad))
        print(f"rust-std-notices: OK (licenses/rust-std-{channel} matches toolchain {channel})")
        return

    txt_bytes, lic_files, tsv_bytes = generate(tc_dir, channel, targets)
    os.makedirs(out_dir, exist_ok=True)
    for fn, data in (("COPYRIGHT-library.txt", txt_bytes), *lic_files.items(), ("SOURCES.tsv", tsv_bytes)):
        with open(os.path.join(out_dir, fn), "wb") as f:
            f.write(data)
    print(f"wrote {os.path.relpath(out_dir, ROOT)}/: COPYRIGHT-library.txt ({len(txt_bytes)} bytes), "
          f"{len(lic_files)} licence texts, SOURCES.tsv")


if __name__ == "__main__":
    main()
