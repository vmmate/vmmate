#!/usr/bin/env python3
"""Check tracked files or a git tree for any remaining old brand references."""
from __future__ import annotations

import argparse
import contextlib
import io
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile
import threading
from typing import Dict, Iterable, List, Optional, Sequence, Tuple

P1, P2 = "magic", "vm"
OLD = P1 + P2

SCRIPT_DIR = Path(__file__).resolve().parent
DEFAULT_EXCEPTIONS = SCRIPT_DIR / "brand-exceptions.tsv"
MAX_PRINTED = 50

# Text & path patterns: any case, optional separator (-, _, space), and C/Rust char arrays.
TEXT_SEP_RE = re.compile(rf"(?i){P1}(?:{P2}|[-_ ]{P2}(?![A-Za-z0-9]))")
# The short form (first and last two letters), at the start of a name or in a few names with letters before it.
SHORT = P1[0] + P2
SHORT_UP = SHORT.upper()
SHORT_RE = re.compile(
    rf"(?:(?<![A-Za-z0-9])|(?<=\\[nrt0]))(?:{SHORT}|{SHORT_UP}|{SHORT.capitalize()})"
    rf"|\bL{SHORT}_|\bThread{SHORT.capitalize()}|-D{SHORT_UP}_|\b[spv]{SHORT}\b"
)
CHAR_ARRAY_RE = re.compile(
    r"(?i)(?<![A-Za-z0-9_])"
    + r",[ \t]*".join(rf"[Lb]?'{c}'" for c in OLD)
)

# Binary patterns: ASCII bytes (with optional separator) and UTF-16LE (with optional separator).
BIN_ASCII_RE = re.compile(
    rb"(?i)" + P1.encode("ascii") + rb"[-_ ]?" + P2.encode("ascii")
)
def _u16_lit(s: str) -> bytes:
    return b"".join(rb"[" + bytes([ord(c.lower()), ord(c.upper())]) + rb"]\x00" for c in s)

# long enough not to turn up by chance in compressed data; libunistring's list of two-letter language codes
# (MU MV MW MX MY MZ, without separators) holds the short form too
BIN_SHORT_RE = re.compile(f"{SHORT}_[a-z][a-z]|{SHORT_UP}_[A-Z][A-Z]|{SHORT_UP}(?!WMXMYMZ)[A-Z0-9]{{5}}".encode("ascii"))
BIN_UTF16LE_RE = re.compile(_u16_lit(P1) + rb"(?:[-_ ]\x00)?" + _u16_lit(P2))

def _re_bytes_literal(raw: bytes) -> bytes:
    return b"".join(f"\\x{b:02x}".encode("ascii") for b in raw)


def compile_forbid_texts(
    texts: Sequence[str],
) -> List[Tuple[str, str, re.Pattern[bytes], re.Pattern[bytes]]]:
    """Compile non-empty forbidden texts into (text, lower, bytes_re, utf16le_re) tuples."""
    patterns: List[Tuple[str, str, re.Pattern[bytes], re.Pattern[bytes]]] = []
    for text in dict.fromkeys(texts):
        if not text:
            raise ValueError("--forbid-text must be non-empty")
        text_low = text.lower()
        bytes_re = re.compile(re.escape(text.encode("utf-8")), re.IGNORECASE)
        u16_parts: List[bytes] = []
        for ch in text:
            lo, hi = ch.lower(), ch.upper()
            if lo != hi and len(lo) == 1 and len(hi) == 1 and ord(lo) < 128 and ord(hi) < 128:
                u16_parts.append(b"[" + lo.encode("ascii") + hi.encode("ascii") + rb"]\x00")
            elif lo != hi:
                u16_parts.append(
                    b"(?:"
                    + _re_bytes_literal(lo.encode("utf-16-le"))
                    + b"|"
                    + _re_bytes_literal(hi.encode("utf-16-le"))
                    + b")"
                )
            else:
                u16_parts.append(_re_bytes_literal(ch.encode("utf-16-le")))
        patterns.append((text, text_low, bytes_re, re.compile(b"".join(u16_parts))))
    return patterns


def scan_forbid_entry(
    path: str,
    data: bytes,
    patterns: Sequence[Tuple[str, str, re.Pattern[bytes], re.Pattern[bytes]]],
    *,
    is_link: bool = False,
) -> List[str]:
    """Scan one file, folder, or symlink for forbidden text (ASCII/UTF-8 and UTF-16LE, case-insensitive)."""
    hits: List[str] = []
    path_low = path.lower()
    path_bytes = os.fsencode(path)

    text_data: Optional[str] = None
    text_low_data: Optional[str] = None
    if not is_link and b"\x00" not in data:
        try:
            text_data = data.decode("utf-8")
        except UnicodeDecodeError:
            text_data = None

    link_text_low: Optional[str] = None
    if is_link:
        try:
            link_text_low = data.decode("utf-8").lower()
        except UnicodeDecodeError:
            link_text_low = None

    for text, text_low, bytes_re, u16_re in patterns:
        if text_low in path_low or bytes_re.search(path_bytes):
            hits.append(f"forbid-text ({text}): {path}:0")

        if is_link:
            if (
                bytes_re.search(data)
                or u16_re.search(data)
                or (link_text_low is not None and text_low in link_text_low)
            ):
                hits.append(f"forbid-text ({text}): {path}:symlink")
        elif text_data is not None:
            if text_low_data is None:
                text_low_data = text_data.lower()
            if text_low in text_low_data or bytes_re.search(data):
                line_hit = False
                for lineno, line in enumerate(text_data.splitlines(), 1):
                    if text_low in line.lower() or bytes_re.search(line.encode("utf-8")):
                        hits.append(f"forbid-text ({text}): {path}:{lineno}")
                        line_hit = True
                if not line_hit:
                    hits.append(f"forbid-text ({text}): {path}:1")
            elif u16_re.search(data):
                hits.append(f"forbid-text ({text}): {path}:binary")
        elif data:
            if bytes_re.search(data) or u16_re.search(data):
                hits.append(f"forbid-text ({text}): {path}:binary")

    return hits


def compile_glob(pattern: str) -> re.Pattern[str]:
    """Compile a path glob where * does not cross / and dir/** matches everything below dir/."""
    out: List[str] = [r"\A"]
    i, n = 0, len(pattern)
    while i < n:
        if pattern[i : i + 3] == "**/":
            out.append(r"(?:.+/)?")
            i += 3
        elif pattern[i : i + 3] == "/**" and i + 3 == n:
            out.append(r"/.+")
            i += 3
        elif pattern[i : i + 4] == "/**/":
            out.append(r"(?:/|/.+/)")
            i += 4
        elif pattern[i : i + 2] == "**":
            out.append(r".*")
            i += 2
        elif pattern[i] == "*":
            out.append(r"[^/]*")
            i += 1
        elif pattern[i] == "?":
            out.append(r"[^/]")
            i += 1
        elif pattern[i] == "[":
            j = i + 1
            if j < n and pattern[j] in "!^":
                j += 1
            if j < n and pattern[j] == "]":
                j += 1
            while j < n and pattern[j] != "]":
                j += 1
            if j >= n:
                out.append(re.escape("["))
                i += 1
            else:
                cls = pattern[i + 1 : j]
                if cls.startswith(("!", "^")):
                    cls = "^/" + cls[1:]
                out.append(f"[{cls}]")
                i = j + 1
        else:
            out.append(re.escape(pattern[i]))
            i += 1
    out.append(r"\Z")
    return re.compile("".join(out))


def load_exceptions(path: Path) -> List[Tuple[str, re.Pattern[str]]]:
    if not path.exists():
        return []
    rules: List[Tuple[str, re.Pattern[str]]] = []
    for lineno, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = raw.rstrip("\r\n").split("\t", 1)
        if len(parts) != 2 or not parts[0].strip() or not parts[1].strip():
            raise ValueError(f"{path}:{lineno}: expected <glob>\\t<reason>")
        glob = parts[0].strip()
        rules.append((glob, compile_glob(glob.lstrip("?"))))
    return rules


def scan_entry(path: str, data: bytes) -> List[str]:
    """Scan one file's path and content; return list of 'path:line' hit strings."""
    hits: List[str] = []
    if TEXT_SEP_RE.search(path) or SHORT_RE.search(path):
        hits.append(f"{path}:0")

    if b"\x00" not in data:
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            text = None
    else:
        text = None

    if text is not None:
        has_ca = "'m'" in text or "'M'" in text
        if TEXT_SEP_RE.search(text) or SHORT_RE.search(text) or has_ca:
            for lineno, line in enumerate(text.splitlines(), 1):
                if TEXT_SEP_RE.search(line) or SHORT_RE.search(line) or (has_ca and ("'m'" in line or "'M'" in line) and CHAR_ARRAY_RE.search(line)):
                    hits.append(f"{path}:{lineno}")
    else:
        if BIN_ASCII_RE.search(data) or BIN_SHORT_RE.search(data) or BIN_UTF16LE_RE.search(data):
            hits.append(f"{path}:binary")
    return hits


def check_items(
    items: Sequence[Tuple[str, bytes]],
    exceptions: Sequence[Tuple[str, re.Pattern[str]]],
    *,
    public: bool = False,
) -> Tuple[List[str], List[str]]:
    """Return (hits, stale_globs) across (path, data) entries."""
    matched_rules = [False] * len(exceptions)
    hits: List[str] = []

    for path, data in items:
        excepted = False
        if not public:
            for idx, (_, rx) in enumerate(exceptions):
                if rx.match(path) is not None:
                    matched_rules[idx] = True
                    excepted = True
        if excepted:
            continue
        hits.extend(scan_entry(path, data))

    stale = [] if public else [g for (g, _), hit in zip(exceptions, matched_rules) if not hit and g[0] != "?"]
    return hits, stale


def _read_exact(stream, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = stream.read(n - len(buf))
        if not chunk:
            raise RuntimeError("unexpected EOF from git cat-file --batch")
        buf.extend(chunk)
    return bytes(buf)


def _cat_file_batch(shas: Iterable[str]) -> Dict[str, bytes]:
    unique = list(dict.fromkeys(shas))
    if not unique:
        return {}
    proc = subprocess.Popen(
        ["git", "cat-file", "--batch"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert proc.stdin is not None and proc.stdout is not None and proc.stderr is not None
    payload = ("\n".join(unique) + "\n").encode("ascii")

    def _feed() -> None:
        try:
            proc.stdin.write(payload)
            proc.stdin.close()
        except BrokenPipeError:
            pass

    t = threading.Thread(target=_feed, daemon=True)
    t.start()

    out: Dict[str, bytes] = {}
    for _ in unique:
        hdr = proc.stdout.readline()
        if not hdr:
            break
        parts = hdr.decode("ascii").rstrip("\n").split(" ")
        if len(parts) < 3 or parts[1] == "missing":
            raise RuntimeError(f"git cat-file missing object: {hdr!r}")
        sha, size = parts[0], int(parts[2])
        data = _read_exact(proc.stdout, size)
        _read_exact(proc.stdout, 1)
        out[sha] = data

    t.join()
    err = proc.stderr.read()
    if proc.wait() != 0:
        raise RuntimeError(err.decode("utf-8", errors="replace"))
    return out


def load_from_tree(
    tree_ref: str,
    exceptions: Sequence[Tuple[str, re.Pattern[str]]],
    *,
    public: bool,
) -> Tuple[List[str], List[str]]:
    r = subprocess.run(["git", "ls-tree", "-r", "-z", tree_ref], capture_output=True, check=True)
    matched_rules = [False] * len(exceptions)
    to_scan: List[Tuple[str, str]] = []

    for rec in r.stdout.split(b"\x00"):
        if not rec:
            continue
        meta, path_b = rec.split(b"\t", 1)
        _, obj_type, sha = meta.decode("ascii").split(" ", 2)
        if obj_type != "blob":
            continue
        path = path_b.decode("utf-8", errors="surrogateescape")
        excepted = False
        if not public:
            for idx, (_, rx) in enumerate(exceptions):
                if rx.match(path) is not None:
                    matched_rules[idx] = True
                    excepted = True
        if not excepted:
            to_scan.append((path, sha))

    blobs = _cat_file_batch(sha for _, sha in to_scan)
    hits: List[str] = []
    for path, sha in to_scan:
        hits.extend(scan_entry(path, blobs[sha]))
    stale = [] if public else [g for (g, _), hit in zip(exceptions, matched_rules) if not hit and g[0] != "?"]
    return hits, stale


def load_from_worktree(
    exceptions: Sequence[Tuple[str, re.Pattern[str]]],
    *,
    public: bool,
) -> Tuple[List[str], List[str]]:
    root = Path(
        subprocess.run(
            ["git", "rev-parse", "--show-toplevel"], capture_output=True, check=True
        ).stdout.decode("utf-8").strip()
    )
    r = subprocess.run(["git", "ls-files", "-z"], cwd=root, capture_output=True, check=True)
    matched_rules = [False] * len(exceptions)
    hits: List[str] = []

    for path_b in r.stdout.split(b"\x00"):
        if not path_b:
            continue
        path = path_b.decode("utf-8", errors="surrogateescape")
        excepted = False
        if not public:
            for idx, (_, rx) in enumerate(exceptions):
                if rx.match(path) is not None:
                    matched_rules[idx] = True
                    excepted = True
        if excepted:
            continue
        full = root / path
        if full.is_symlink():
            data = os.readlink(full).encode("utf-8")
        elif full.is_file():
            data = full.read_bytes()
        else:
            continue
        hits.extend(scan_entry(path, data))

    stale = [] if public else [g for (g, _), hit in zip(exceptions, matched_rules) if not hit and g[0] != "?"]
    return hits, stale


def scan_dir(root: Path, forbid_texts: Sequence[str] = ()) -> List[str]:
    """Every file, folder and link below root (a packaged app): names, link targets and contents."""
    forbid_patterns = compile_forbid_texts(forbid_texts)
    hits: List[str] = []
    for base, dirs, files in os.walk(root):
        for name in sorted(dirs + files):
            full = os.path.join(base, name)
            is_link = os.path.islink(full)
            if is_link:
                data = os.fsencode(os.readlink(full))
            elif os.path.isfile(full):
                with open(full, "rb") as f:
                    data = f.read()
            else:
                data = b""
            rel = os.path.relpath(full, root)
            hits.extend(scan_entry(rel, data))
            if forbid_patterns:
                hits.extend(scan_forbid_entry(rel, data, forbid_patterns, is_link=is_link))
    return hits


def selftest() -> int:
    """Built-in self-test covering text, char arrays, separators, binaries, exceptions, and --public."""
    fails: List[str] = []

    def check(cond: bool, msg: str) -> None:
        if not cond:
            fails.append(msg)

    # 1. Text cases: any case, separators, char arrays.
    char_arr_up = ",".join(f"'{c}'" for c in OLD.upper())
    char_arr_b = ", ".join(f"b'{c}'" for c in OLD)
    char_arr_l = ", ".join(f"L'{c}'" for c in OLD.capitalize())
    text_samples = [
        ("lower", f"use {OLD} now\n".encode(), ["a.txt:1"]),
        ("upper", f"const {OLD.upper()}_X = 1;\n".encode(), ["a.txt:1"]),
        ("mixed", f"hello {P1.capitalize()}{P2.upper()}!\n".encode(), ["a.txt:1"]),
        ("hyphen", f"pkg {P1}-{P2}\n".encode(), ["a.txt:1"]),
        ("underscore", f"sym {P1}_{P2}\n".encode(), ["a.txt:1"]),
        ("space", f'say "{P1.capitalize()} {P2.upper()}"\n'.encode(), ["a.txt:1"]),
        ("char_up", f"WCHAR s[] = {{{char_arr_up}}};\n".encode(), ["a.txt:1"]),
        ("char_b", f"const S: &[u8] = &[{char_arr_b}];\n".encode(), ["a.txt:1"]),
        ("char_l", f"wchar_t s[] = {{{char_arr_l}}};\n".encode(), ["a.txt:1"]),
        ("short_c", f"int {SHORT}_fold(void);\n".encode(), ["a.txt:1"]),
        ("short_env", f'getenv( "\\n{SHORT_UP}_X" );\n'.encode(), ["a.txt:1"]),
        ("short_engine", f"wine-cx26.3-{SHORT}7\n".encode(), ["a.txt:1"]),
        ("other_project", f"Scumm{SHORT_UP} and scumm{SHORT}.exe, x6{SHORT}fSf\n".encode(), []),
        ("clean", b"vmm_fold VMM_X vmmate VMMate VMMATE 'v','m','m','a','t','e'\n", []),
    ]
    for label, data, want in text_samples:
        got = scan_entry("a.txt", data)
        check(got == want, f"{label}: got {got}, want {want}")

    # 2. Path hits.
    check(scan_entry(f"crates/{OLD}/lib.rs", b"ok\n") == [f"crates/{OLD}/lib.rs:0"], "path hit")
    check(scan_entry(f"docs/{P1}-{P2}.md", b"ok\n") == [f"docs/{P1}-{P2}.md:0"], "path sep hit")

    # 3. Binary hits (ASCII + UTF-16LE + clean).
    bin_ascii = b"\x00\x01" + OLD.upper().encode("ascii") + b"\x00"
    bin_u16 = b"\x89PNG\x00" + (P1.capitalize() + P2).encode("utf-16-le") + b"\x00\x00"
    bin_u16_sep = b"\x00" + (P1 + "-" + P2).encode("utf-16-le") + b"\x00"
    bin_clean = b"\x00\x01vmmate\x00" + "VMMate".encode("utf-16-le")
    check(scan_entry("img.bin", bin_ascii) == ["img.bin:binary"], "bin ascii")
    check(scan_entry("res.bin", bin_u16) == ["res.bin:binary"], "bin utf16le")
    check(scan_entry("res2.bin", bin_u16_sep) == ["res2.bin:binary"], "bin utf16le sep")
    check(scan_entry("s.bin", b"\x00" + SHORT_UP.encode() + b"REGM1\x00") == ["s.bin:binary"], "bin short")
    check(scan_entry("ok.bin", bin_clean) == [], "bin clean")
    codes = "".join("M" + c for c in "TUVWXYZ").encode()  # libunistring's language codes
    check(scan_entry("codes.bin", b"\x00" + codes + b"NANDNE\x00") == [], "bin language codes")
    check(scan_entry("codes2.bin", b"\x00" + SHORT_UP.encode() + b"WMXMY\x00") == ["codes2.bin:binary"], "bin short, not the codes")

    # 4. Exceptions, root-only STATE-*.md, stale detection, and --public.
    rules = [
        ("docs/research/**", compile_glob("docs/research/**")),
        ("STATE-*.md", compile_glob("STATE-*.md")),
        ("stale/path/**", compile_glob("stale/path/**")),
        ("?later/a.tsv", compile_glob("later/a.tsv")),
    ]
    corpus = [
        ("docs/research/a/b.md", f"{OLD}\n".encode()),
        ("STATE-foo.md", f"{OLD}\n".encode()),
        ("docs/STATE-bar.md", f"{OLD}\n".encode()),
        ("clean.txt", b"vmmate\n"),
    ]
    hits, stale = check_items(corpus, rules, public=False)
    check(hits == ["docs/STATE-bar.md:1"], f"exceptions hits: {hits}")
    check(stale == ["stale/path/**"], f"stale rules: {stale}")

    pub_hits, pub_stale = check_items(corpus, rules, public=True)
    check(
        pub_hits == ["docs/research/a/b.md:1", "STATE-foo.md:1", "docs/STATE-bar.md:1"],
        f"public hits: {pub_hits}",
    )
    check(pub_stale == [], f"public stale: {pub_stale}")

    # 5. A folder: contents, a folder name and a link target.
    with tempfile.TemporaryDirectory() as td:
        os.makedirs(os.path.join(td, OLD + "-x"))
        os.symlink("../" + OLD, os.path.join(td, "link"))
        Path(td, "ok.txt").write_text("vmmate\n")
        got = sorted(scan_dir(Path(td)))
        check(got == ["link:1", f"{OLD}-x:0"], f"dir: {got}")

    # 6. --forbid-text in --dir mode: ASCII, UTF-16LE, case-insensitive, path, symlink,
    #    repeatable, clean tree, unchanged behaviour without the option, and exceptions ignored.
    forbid = "/Users/anna"
    forbid2 = "/Volumes/Build"
    with tempfile.TemporaryDirectory() as td, tempfile.TemporaryDirectory() as exc_td:
        os.makedirs(os.path.join(td, "sub", "Users", "Anna"))
        Path(td, "ascii.txt").write_text("home = /Users/anna/work\n", encoding="utf-8")
        Path(td, "case.txt").write_text("home = /USERS/ANNA/work\n", encoding="utf-8")
        Path(td, "bin_ascii.bin").write_bytes(b"\x00\x01/Users/anna/bin\x00")
        Path(td, "bin_case_ascii.bin").write_bytes(b"\x00\x01/uSeRs/aNnA/bin\x00")
        Path(td, "bin_u16.bin").write_bytes(b"\x00\x01" + "/Users/anna/dll".encode("utf-16-le") + b"\x00\x00")
        Path(td, "bin_case_u16.bin").write_bytes(b"\x00\x01" + "/USERS/ANNA/dll".encode("utf-16-le") + b"\x00\x00")
        Path(td, "second.txt").write_text("dir = /volumes/build/out\n", encoding="utf-8")
        os.symlink("/Users/Anna/target", os.path.join(td, "link"))

        # Unchanged behaviour without --forbid-text (no old brand -> clean).
        got_none = scan_dir(Path(td))
        check(got_none == [], f"forbid without option: {got_none}")
        with contextlib.redirect_stdout(io.StringIO()):
            rc_plain = main(["--dir", td])
        check(rc_plain == 0, f"cli without forbid: rc={rc_plain}")

        # Repeatable --forbid-text reports its own finding kind naming the text.
        got_forbid = sorted(scan_dir(Path(td), [forbid, forbid2]))
        want_forbid = sorted([
            f"forbid-text ({forbid}): ascii.txt:1",
            f"forbid-text ({forbid}): bin_ascii.bin:binary",
            f"forbid-text ({forbid}): bin_case_ascii.bin:binary",
            f"forbid-text ({forbid}): bin_case_u16.bin:binary",
            f"forbid-text ({forbid}): bin_u16.bin:binary",
            f"forbid-text ({forbid}): case.txt:1",
            f"forbid-text ({forbid}): link:symlink",
            f"forbid-text ({forbid}): sub/Users/Anna:0",
            f"forbid-text ({forbid2}): second.txt:1",
        ])
        check(got_forbid == want_forbid, f"forbid hits: got {got_forbid}, want {want_forbid}")

        # brand-exceptions must not excuse --forbid-text.
        exc_file = Path(exc_td, "exc.tsv")
        exc_file.write_text("**\ttest excuse all\n", encoding="utf-8")
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            rc_exc = main(["--dir", td, "--exceptions", str(exc_file), "--forbid-text", forbid])
        out_exc = buf.getvalue()
        check(
            rc_exc == 1 and f"forbid-text ({forbid}):" in out_exc,
            f"forbid with exceptions: rc={rc_exc} out={out_exc!r}",
        )

    # Clean tree with --forbid-text, plus CLI argument validation.
    with tempfile.TemporaryDirectory() as td:
        Path(td, "ok.txt").write_text("vmmate\n", encoding="utf-8")
        Path(td, "ok.bin").write_bytes(b"\x00vmmate\x00" + "vmmate".encode("utf-16-le") + b"\x00\x00")
        os.symlink("ok.txt", os.path.join(td, "ok_link"))
        got_clean = scan_dir(Path(td), [forbid])
        check(got_clean == [], f"forbid clean: {got_clean}")
        with contextlib.redirect_stdout(io.StringIO()):
            rc_clean = main(["--dir", td, "--forbid-text", forbid])
        check(rc_clean == 0, f"cli forbid clean: rc={rc_clean}")

        empty_rejected = False
        with contextlib.redirect_stderr(io.StringIO()):
            try:
                main(["--dir", td, "--forbid-text", ""])
            except SystemExit as exc:
                empty_rejected = exc.code != 0
        check(empty_rejected, "empty --forbid-text must fail")

        no_dir_rejected = False
        with contextlib.redirect_stderr(io.StringIO()):
            try:
                main(["--forbid-text", forbid])
            except SystemExit as exc:
                no_dir_rejected = exc.code != 0
        check(no_dir_rejected, "--forbid-text without --dir must fail")

    if fails:
        for f in fails:
            print(f"FAIL: {f}", file=sys.stderr)
        return 1
    print("check-brand selftest: ok")
    return 0


def main(argv: Optional[Sequence[str]] = None) -> int:
    if hasattr(signal, "SIGPIPE"):
        signal.signal(signal.SIGPIPE, signal.SIG_DFL)
    parser = argparse.ArgumentParser(prog="check-brand.py")
    parser.add_argument("--tree", help="check files in this git commit/tree instead of working tree")
    parser.add_argument("--dir", help="check every file below this folder (a packaged app), without exceptions")
    parser.add_argument(
        "--forbid-text",
        action="append",
        default=[],
        metavar="TEXT",
        help="in --dir mode, also fail if any content, path, or symlink target contains TEXT (repeatable, non-empty, case-insensitive ASCII/UTF-16LE)",
    )
    parser.add_argument("--exceptions", default=str(DEFAULT_EXCEPTIONS), help="exceptions TSV file")
    parser.add_argument("--public", action="store_true", help="ignore exceptions file")
    parser.add_argument("--selftest", action="store_true", help="run built-in self-tests")
    args = parser.parse_args(argv)

    if args.selftest:
        return selftest()

    if args.forbid_text:
        if not args.dir:
            parser.error("--forbid-text requires --dir")
        for text in args.forbid_text:
            if not text:
                parser.error("--forbid-text requires non-empty text")

    exceptions = [] if (args.public or args.dir) else load_exceptions(Path(args.exceptions))
    if args.dir:
        if not Path(args.dir).is_dir():
            parser.error(f"no folder {args.dir}")
        hits, stale = scan_dir(Path(args.dir), args.forbid_text), []
    elif args.tree:
        hits, stale = load_from_tree(args.tree, exceptions, public=args.public)
    else:
        hits, stale = load_from_worktree(exceptions, public=args.public)

    for h in hits[:MAX_PRINTED]:
        print(h)
    if hits:
        if len(hits) > MAX_PRINTED:
            print(f"... ({len(hits) - MAX_PRINTED} more; total: {len(hits)})")
        else:
            print(f"total: {len(hits)}")

    for g in stale:
        print(f"stale exception: {g}", file=sys.stderr)

    return 1 if (hits or stale) else 0


if __name__ == "__main__":
    sys.exit(main())
