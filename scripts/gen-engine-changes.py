#!/usr/bin/env python3 -I
"""Generates engine/CHANGES.md: dated LGPL 2.1 section 2(b) change notices for engine patches.

  scripts/gen-engine-changes.py [--write] [--redate] [--date YYYY-MM-DD] [--root DIR]
  scripts/gen-engine-changes.py --check [--root DIR]
  scripts/gen-engine-changes.py --check-dates [--root DIR]
  scripts/gen-engine-changes.py --selftest [--check] [--check-dates]

Writes engine/CHANGES.md with one Markdown table row per tracked *.patch file under engine/
(engine/patches, engine/patches-arm64, engine/patches-arm64ec, engine/patches-lane if present,
and engine/crypto), ordered numerically within each series.

Each row records:
  - Patch: relative Markdown link from engine/CHANGES.md
  - What it does: first meaningful sentence before the first diff header (or filename slug),
    truncated at 160 characters on a word boundary
  - Files changed: paths from the patch's ---/+++ headers (honouring @@ hunk line counts),
    with (new) / (removed) markers, separated by <br>
  - First date / Last date: YYYY-MM-DD author dates (first = earliest author date of any blob
    in the patch's rename chain across full ancestry; last = earliest author date in full
    ancestry of the patch's present blob in any engine/ path, so merge-train dates and pure
    renumbers/renames never advance it), plus a 12-hex-digit content sha256 prefix in an HTML
    comment inside the last cell so --check works without git history.

History modes:
  - Full git history: dates come from two `git log` passes over engine/:
      1. `git log --raw --no-abbrev -M -m --first-parent -z -- engine` walks each patch's
         linear rename chain on mainline (including merge commits that move lane patches
         from engine/patches-lane/ into engine/patches*) and collects every blob in the chain.
      2. `git log --full-history -m --raw --no-abbrev --no-renames -z -- engine` records the
         earliest author date across the whole ancestry (all parents) for every blob appearing
         in any engine/ path, so a patch written on a side branch keeps its branch author date
         even when merged days later.
  - `--check`: verifies patch coverage, ordering, descriptions, file lists, valid dates
    (first <= last), content sha256 prefixes and formatting, with or without git history. It
    never checks git history dates so a patch dated on its lane day passes after a merge.
  - `--check-dates`: verifies first/last dates against full git history (not in any gate).
  - `--write`: preserves an existing row's dates when its content hash is unchanged (and keeps
    the dates of the matching-hash row when a patch is renumbered/moved) unless `--redate` is
    given; changed or new patches get dates from git history when their blob is committed, else
    today's date (`--date` overrides).
  - Squashed public git repo (root commit already carries engine/CHANGES.md): preserved dates
    from the root commit's engine/CHANGES.md seed patches added in that root commit while
    subsequent commits still update last dates normally.
"""
import argparse
import contextlib
import datetime
import hashlib
import io
import os
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT_REL = os.path.join("engine", "CHANGES.md")

SERIES_META = [
    (
        "engine/patches",
        "Applies to CodeWeavers' `crossover-sources-26.3.0` (`sources/wine`, Wine 11.0) in numeric "
        "order (`0001` is already in CodeWeavers' source; `0002` onward are the main vmmate series; "
        "see `engine/patch-series.sh`).",
    ),
    (
        "engine/patches-arm64",
        "Applies to CodeWeavers' `crossover-sources-26.3.0` (`sources/wine`, Wine 11.0) in numeric "
        "order after `engine/patches` for native macOS arm64 builds (see `engine/patch-series.sh`).",
    ),
    (
        "engine/patches-arm64ec",
        "Applies to CodeWeavers' `crossover-sources-26.3.0` (`sources/wine`, Wine 11.0) in numeric "
        "order after `engine/patches` and `engine/patches-arm64` for ARM64EC/ARM64X builds "
        "(see `engine/patch-series.sh`).",
    ),
    (
        "engine/patches-lane",
        "Applies to CodeWeavers' `crossover-sources-26.3.0` (`sources/wine`, Wine 11.0) in numeric "
        "order after `engine/patches-arm64ec` for temporary lane builds before merge "
        "(see `engine/patch-series.sh`).",
    ),
    (
        "engine/crypto",
        "Applies to upstream GnuTLS 3.8.12 (`gnutls-3.8.12`, built alongside nettle 3.10.2 by "
        "`engine/crypto/build.sh`).",
    ),
]
SERIES_DESC = dict(SERIES_META)
SERIES_ORDER = {d: idx for idx, (d, _) in enumerate(SERIES_META)}

HUNK_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
META_LINE_RE = re.compile(
    r"^(?:From [0-9a-f]{7,}\b|"
    r"(?:From|Date|Message-I[dD]|MIME-Version|Content-Type|Content-Transfer-Encoding|"
    r"SPDX-License-Identifier|Signed-off-by|Reviewed-by|Acked-by|Tested-by|Co-Authored-By):)",
    re.I,
)
SUBJECT_RE = re.compile(r"^Subject:\s*(?:\[PATCH[^\]]*\]\s*)?", re.I)
SEP_LINE_RE = re.compile(r"^[-=*_]{3,}\s*$")
ABBREV_RE = re.compile(
    r"(?:^|\W)(?:e\.g|i\.e|etc|vs|cf|no|fig|approx|incl|excl|dr|mr|ms|st)$",
    re.I,
)
SPACE_TS_RE = re.compile(
    r"\s+(?:\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}.*|"
    r"(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun)\s+(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\s+.*)$"
)
ISO_DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
LINK_RE = re.compile(r"^\[([^\]]+)\]\(([^)]+)\)$")
LAST_CELL_RE = re.compile(r"^(\d{4}-\d{2}-\d{2})\s*<!--\s*sha256:([0-9a-f]{12})\s*-->$")
ZERO_SHA = "0" * 40
GIT_ENV_STRIP = (
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
)


def clean_git_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if k not in GIT_ENV_STRIP}
    if extra:
        env.update(extra)
    return env


def run_git(root: str, args: list[str], *, text: bool = True, check: bool = True):
    return subprocess.run(
        ["git", "-c", "core.quotepath=false"] + args,
        cwd=root,
        env=clean_git_env(),
        capture_output=True,
        text=text,
        check=check,
    )


def detect_git_mode(root: str) -> str:
    """Return 'full', 'shallow', or 'none' for the repository at root."""
    try:
        r = run_git(root, ["rev-parse", "--show-toplevel"], check=False)
    except OSError:
        return "none"
    if r.returncode != 0:
        return "none"
    toplevel = r.stdout.strip()
    if not toplevel or os.path.realpath(toplevel) != os.path.realpath(root):
        return "none"
    sh = run_git(root, ["rev-parse", "--is-shallow-repository"], check=False)
    if sh.returncode == 0 and sh.stdout.strip() == "true":
        return "shallow"
    return "full"


def list_patches(root: str, git_mode: str) -> list[str]:
    """Return repo-relative POSIX paths (engine/...) of all tracked (or on-disk without git) *.patch files."""
    if git_mode != "none":
        r = run_git(root, ["ls-files", "-z", "--", "engine"], text=False)
        paths = [
            p.decode("utf-8", "surrogateescape")
            for p in r.stdout.split(b"\x00")
            if p
        ]
        return [p for p in paths if p.endswith(".patch")]
    eng = os.path.join(root, "engine")
    if not os.path.isdir(eng):
        return []
    found = []
    for dirpath, dirnames, filenames in os.walk(eng):
        dirnames[:] = sorted(d for d in dirnames if not d.startswith("."))
        for fn in sorted(filenames):
            if fn.endswith(".patch"):
                rel = os.path.relpath(os.path.join(dirpath, fn), root).replace(os.sep, "/")
                found.append(rel)
    return found


def patch_sort_key(rel_path: str) -> tuple:
    base = rel_path.rsplit("/", 1)[-1]
    m = re.match(r"^(\d+)-", base)
    if m:
        return (0, int(m.group(1)), base)
    return (1, 0, base)


def group_by_series(patches: list[str]) -> list[tuple[str, list[str]]]:
    groups: dict[str, list[str]] = {}
    for p in patches:
        parent = p.rsplit("/", 1)[0]
        groups.setdefault(parent, []).append(p)
    ordered_dirs = sorted(
        groups.keys(),
        key=lambda d: (SERIES_ORDER.get(d, len(SERIES_ORDER)), d),
    )
    return [(d, sorted(groups[d], key=patch_sort_key)) for d in ordered_dirs]


def md_escape(text: str) -> str:
    return text.replace("|", r"\|").replace("<", "&lt;")


def truncate_words(text: str, limit: int = 160) -> str:
    if len(text) <= limit:
        return text
    budget = limit - 3
    head = text[: budget + 1]
    sp = head.rfind(" ")
    if sp > 0:
        cut = head[:sp].rstrip(" ,;:-")
    else:
        cut = text[:budget]
    if not cut:
        cut = text[:budget]
    return cut + "..."


def _clean_diff_path(raw: str, prefix: str) -> tuple[str, bool]:
    """Strip tab/timestamp and leading a/ or b/. Returns (path, is_dev_null)."""
    p = raw.split("\t", 1)[0]
    p = SPACE_TS_RE.sub("", p).strip()
    if len(p) >= 2 and p[0] == '"' and p[-1] == '"':
        p = p[1:-1]
    if p == "/dev/null":
        return "/dev/null", True
    if p.startswith(prefix):
        p = p[len(prefix) :]
    return p, False


def _slug_description(rel_path: str) -> str:
    base = rel_path.rsplit("/", 1)[-1]
    if base.endswith(".patch"):
        base = base[:-6]
    base = re.sub(r"^\d+-", "", base)
    return re.sub(r"[-_]+", " ", base).strip()


def _first_sentence(paragraph: str) -> str:
    for m in re.finditer(r"[.!?](?=\s|$)", paragraph):
        before = paragraph[: m.start()]
        if ABBREV_RE.search(before):
            continue
        return paragraph[: m.end()].strip()
    return paragraph


def parse_patch(data: bytes, rel_path: str) -> tuple[str, list[str], str]:
    """Parse patch bytes; return (description_md, files_list, sha256_12)."""
    sha12 = hashlib.sha256(data).hexdigest()[:12]
    lines = data.decode("utf-8", "replace").splitlines()

    first_diff: int | None = None
    for i, line in enumerate(lines):
        if line.startswith("diff ") or line.startswith("Index: "):
            first_diff = i
            break
        if line.startswith("--- ") and i + 1 < len(lines) and lines[i + 1].startswith("+++ "):
            first_diff = i
            break

    # Extract changed files from --- / +++ pairs outside hunks, honouring @@ line counts.
    files: list[str] = []
    seen: set[str] = set()
    old_rem = 0
    new_rem = 0
    i = first_diff if first_diff is not None else len(lines)
    while i < len(lines):
        line = lines[i]
        if old_rem > 0 or new_rem > 0:
            if line.startswith("\\ "):
                i += 1
                continue
            if line.startswith("-"):
                old_rem -= 1
                i += 1
                continue
            if line.startswith("+"):
                new_rem -= 1
                i += 1
                continue
            if line.startswith(" ") or line == "":
                old_rem -= 1
                new_rem -= 1
                i += 1
                continue
            # Malformed/short hunk ended early; re-evaluate this line outside hunk state.
            old_rem = 0
            new_rem = 0

        hm = HUNK_RE.match(line)
        if hm:
            old_rem = int(hm.group(2)) if hm.group(2) is not None else 1
            new_rem = int(hm.group(4)) if hm.group(4) is not None else 1
            i += 1
            continue

        if line.startswith("--- ") and i + 1 < len(lines) and lines[i + 1].startswith("+++ "):
            old_p, old_null = _clean_diff_path(line[4:], "a/")
            new_p, new_null = _clean_diff_path(lines[i + 1][4:], "b/")
            if old_null and not new_null:
                entry = f"{new_p} (new)"
            elif new_null and not old_null:
                entry = f"{old_p} (removed)"
            elif old_p == new_p:
                entry = new_p
            else:
                entry = f"{old_p} -> {new_p}"
            if entry not in seen:
                seen.add(entry)
                files.append(entry)
            i += 2
            continue

        i += 1

    # Extract first meaningful sentence before the first diff header, else slug as words.
    pre = lines[:first_diff] if first_diff is not None else lines
    para: list[str] = []
    in_subject = False
    for line in pre:
        if in_subject:
            # RFC 2822 folded Subject continuation line.
            if line[:1] in (" ", "\t") and line.strip():
                para.append(line.strip())
                continue
            break
        s = line.strip()
        if not s:
            if para:
                break
            continue
        if META_LINE_RE.match(s) or SEP_LINE_RE.match(s):
            continue
        sm = SUBJECT_RE.match(s)
        if sm:
            rest = s[sm.end() :].strip()
            if rest:
                para.append(rest)
                in_subject = True
            continue
        para.append(s)

    if para:
        merged = re.sub(r"\s+", " ", " ".join(para)).strip()
        desc = _first_sentence(merged)
    else:
        desc = _slug_description(rel_path)
    desc = truncate_words(re.sub(r"\s+", " ", desc).strip(), 160)
    return md_escape(desc), files, sha12


def format_files_cell(files: list[str]) -> str:
    return "<br>".join(md_escape(f) for f in files)


def git_blob_sha1(data: bytes) -> str:
    h = hashlib.sha1()
    h.update(f"blob {len(data)}\0".encode("ascii"))
    h.update(data)
    return h.hexdigest()


def head_blob_map(root: str) -> dict[str, str]:
    """Return {repo_rel_path: blob_sha1} for HEAD under engine/ (empty if HEAD is unborn)."""
    r = run_git(root, ["rev-parse", "--verify", "-q", "HEAD"], check=False)
    if r.returncode != 0:
        return {}
    ls = run_git(root, ["ls-tree", "-r", "-z", "HEAD", "--", "engine"], text=False)
    blobs: dict[str, str] = {}
    for entry in ls.stdout.split(b"\x00"):
        if not entry:
            continue
        meta, sep, path_b = entry.partition(b"\t")
        if not sep:
            continue
        parts = meta.decode("ascii", "replace").split()
        if len(parts) >= 3 and parts[1] == "blob":
            blobs[path_b.decode("utf-8", "surrogateescape")] = parts[2]
    return blobs


def parse_existing_changes(text: str) -> tuple[list[dict[str, str]], list[str]]:
    """Parse table rows from an existing engine/CHANGES.md. Returns (rows, errors)."""
    rows: list[dict[str, str]] = []
    errors: list[str] = []
    for lineno, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line.startswith("|"):
            continue
        # Split on unescaped '|' characters.
        cells: list[str] = []
        buf: list[str] = []
        esc = False
        for ch in line:
            if esc:
                buf.append(ch)
                esc = False
            elif ch == "\\":
                buf.append(ch)
                esc = True
            elif ch == "|":
                cells.append("".join(buf).strip())
                buf = []
            else:
                buf.append(ch)
        if buf:
            cells.append("".join(buf).strip())
        # Leading and trailing '|' produce empty sentinel items at both ends.
        if cells and cells[0] == "":
            cells = cells[1:]
        if cells and cells[-1] == "":
            cells = cells[:-1]
        if not cells:
            continue
        if cells[0] == "Patch" or all(re.fullmatch(r":?-{3,}:?", c) for c in cells):
            continue
        if len(cells) != 5:
            errors.append(f"line {lineno}: expected 5 table columns, got {len(cells)}")
            continue
        lm = LINK_RE.match(cells[0])
        if not lm:
            errors.append(f"line {lineno}: malformed patch link {cells[0]!r}")
            continue
        rel_from_engine = lm.group(2)
        rel_path = "engine/" + rel_from_engine.lstrip("./")
        first_date = cells[3]
        if not ISO_DATE_RE.match(first_date):
            errors.append(f"line {lineno}: malformed first date {first_date!r}")
            continue
        last_m = LAST_CELL_RE.match(cells[4])
        if not last_m:
            errors.append(f"line {lineno}: malformed last date / sha256 comment {cells[4]!r}")
            continue
        last_date, sha12 = last_m.group(1), last_m.group(2)
        try:
            datetime.date.fromisoformat(first_date)
            datetime.date.fromisoformat(last_date)
        except ValueError as e:
            errors.append(f"line {lineno}: invalid calendar date: {e}")
            continue
        rows.append(
            {
                "rel_path": rel_path,
                "desc": cells[1],
                "files_cell": cells[2],
                "first": first_date,
                "last": last_date,
                "sha12": sha12,
            }
        )
    return rows, errors


def root_preserved_rows(root: str) -> tuple[str | None, dict[str, dict[str, str]]]:
    """If the mainline root commit already contained engine/CHANGES.md (squashed public repo),
    return (root_commit_sha, {rel_path: row}). Otherwise return (None, {}).
    """
    r = run_git(root, ["rev-list", "--max-parents=0", "--first-parent", "HEAD"], check=False)
    if r.returncode != 0 or not r.stdout.strip():
        return None, {}
    root_sha = r.stdout.strip().splitlines()[-1]
    cat = run_git(root, ["cat-file", "-p", f"{root_sha}:{OUT_REL}"], check=False)
    if cat.returncode != 0:
        return root_sha, {}
    rows, errs = parse_existing_changes(cat.stdout)
    if errs:
        return root_sha, {}
    return root_sha, {row["rel_path"]: row for row in rows}


def git_patch_dates(
    root: str, committed_patches: list[str], head_blobs: dict[str, str]
) -> dict[str, tuple[str, str]]:
    """Compute {rel_path: (first_date, last_date)} from two git log passes over engine/.

    Pass 1 (`-M -m --first-parent --raw --no-abbrev -z -- engine`): walks each patch's
    rename chain on mainline in linear order and collects every blob SHA-1 in the chain.
    Pass 2 (`--full-history -m --raw --no-abbrev --no-renames -z -- engine`): records the
    earliest author date across the whole ancestry (all parents) of every commit in which
    each blob appears in any engine/ path.

    Then:
      - last = earliest author date of the patch's present blob in whole ancestry
      - first = earliest author date of any blob in the patch's rename chain (first <= last)
    """
    if not committed_patches:
        return {}
    r = run_git(root, ["rev-parse", "--verify", "-q", "HEAD"], check=False)
    if r.returncode != 0:
        return {}

    root_sha, preserved = root_preserved_rows(root)
    cmd_chain = [
        "-c",
        "diff.renameLimit=10000",
        "log",
        "--format=%x1e%H%x00%as%x00",
        "--raw",
        "--no-abbrev",
        "-M",
        "-m",
        "--first-parent",
        "-z",
        "--",
        "engine",
    ]
    raw_chain = run_git(root, cmd_chain, text=False).stdout

    alias = {p: p for p in committed_patches}
    chain_blobs: dict[str, set[str]] = {
        p: ({head_blobs[p]} if p in head_blobs and head_blobs[p] != ZERO_SHA else set())
        for p in committed_patches
    }
    done: set[str] = set()
    fp_first: dict[str, str] = {}
    fp_last: dict[str, str] = {}
    modified_after_root: set[str] = set()
    added_at_root: dict[str, str] = {}  # target -> path at root commit

    for chunk in raw_chain.split(b"\x1e"):
        if not chunk:
            continue
        parts = chunk.split(b"\x00")
        if len(parts) < 2:
            continue
        commit_sha = parts[0].decode("ascii", "replace")
        date = parts[1].decode("ascii", "replace")
        by_new: dict[str, tuple[str, str, str, str, str | None]] = {}
        idx = 2
        n = len(parts)
        while idx < n:
            meta = parts[idx].decode("ascii", "replace").lstrip("\n")
            if not meta:
                idx += 1
                continue
            if not meta.startswith(":"):
                idx += 1
                continue
            fields = meta[1:].split()
            if len(fields) < 5:
                idx += 1
                continue
            old_sha, new_sha, st = fields[2], fields[3], fields[4]
            code = st[0]
            if code in ("R", "C"):
                if idx + 2 >= n:
                    break
                old_p = parts[idx + 1].decode("utf-8", "surrogateescape")
                new_p = parts[idx + 2].decode("utf-8", "surrogateescape")
                by_new[new_p] = (st, old_sha, new_sha, old_p, new_p)
                idx += 3
            else:
                if idx + 1 >= n:
                    break
                p = parts[idx + 1].decode("utf-8", "surrogateescape")
                # Never let a deletion shadow an add/modify/rename for the same key.
                if p not in by_new or code != "D":
                    by_new[p] = (st, old_sha, new_sha, p, None)
                idx += 2

        if not by_new:
            continue

        for target in committed_patches:
            if target in done:
                continue
            cur = alias[target]
            ev = by_new.get(cur)
            if not ev:
                continue
            st, old_sha, new_sha, p1, _p2 = ev
            code = st[0]
            if code in ("M", "T"):
                if new_sha != ZERO_SHA:
                    chain_blobs[target].add(new_sha)
                if old_sha != ZERO_SHA:
                    chain_blobs[target].add(old_sha)
                if target not in fp_last:
                    fp_last[target] = date
                if root_sha and commit_sha != root_sha:
                    modified_after_root.add(target)
                fp_first[target] = date
            elif code == "A":
                if new_sha != ZERO_SHA:
                    chain_blobs[target].add(new_sha)
                if target not in fp_last:
                    fp_last[target] = date
                fp_first[target] = date
                if root_sha and commit_sha == root_sha:
                    added_at_root[target] = cur
                done.add(target)
            elif code in ("R", "C"):
                if new_sha != ZERO_SHA:
                    chain_blobs[target].add(new_sha)
                if old_sha != ZERO_SHA:
                    chain_blobs[target].add(old_sha)
                score = int(st[1:]) if len(st) > 1 and st[1:].isdigit() else 0
                if score < 100:
                    if target not in fp_last:
                        fp_last[target] = date
                    if root_sha and commit_sha != root_sha:
                        modified_after_root.add(target)
                fp_first[target] = date
                alias[target] = p1
            elif code == "D":
                # Reached an older deletion without seeing an Add (stops tracking past a prior lifetime).
                done.add(target)

    # Pass 2: earliest author date of every blob across the whole ancestry in any engine/ path.
    cmd_blobs = [
        "log",
        "--full-history",
        "--format=%x1e%as%x00",
        "-m",
        "--raw",
        "--no-abbrev",
        "--no-renames",
        "-z",
        "--",
        "engine",
    ]
    raw_blobs = run_git(root, cmd_blobs, text=False).stdout
    blob_earliest: dict[str, str] = {}
    for chunk in raw_blobs.split(b"\x1e"):
        if not chunk:
            continue
        parts = chunk.split(b"\x00")
        if not parts:
            continue
        date = parts[0].decode("ascii", "replace")
        idx = 1
        n = len(parts)
        while idx < n:
            meta = parts[idx].decode("ascii", "replace").lstrip("\n")
            if not meta or not meta.startswith(":"):
                idx += 1
                continue
            fields = meta[1:].split()
            if len(fields) < 5:
                idx += 1
                continue
            new_sha, st = fields[3], fields[4]
            code = st[0]
            idx += 3 if code in ("R", "C") else 2
            if code != "D" and new_sha != ZERO_SHA:
                prev_d = blob_earliest.get(new_sha)
                if prev_d is None or date < prev_d:
                    blob_earliest[new_sha] = date

    first: dict[str, str] = {}
    last: dict[str, str] = {}
    for target in committed_patches:
        present_blob = head_blobs.get(target)
        l_date = blob_earliest.get(present_blob) if present_blob else None
        if l_date is None:
            l_date = fp_last.get(target)
        chain_dates = [blob_earliest[b] for b in chain_blobs[target] if b in blob_earliest]
        f_date = min(chain_dates) if chain_dates else fp_first.get(target)
        if f_date is not None and l_date is not None:
            first[target] = min(f_date, l_date)
            last[target] = l_date

    # In a squashed public git repo whose root commit carries engine/CHANGES.md, seed any patch
    # born in that root commit from its preserved dates if its root blob sha256 prefix matches.
    if root_sha and preserved and added_at_root:
        query_items = [(t, rp) for t, rp in added_at_root.items() if rp in preserved]
        if query_items:
            batch_in = "".join(f"{root_sha}:{rp}\n" for _, rp in query_items).encode("utf-8")
            batch = subprocess.run(
                ["git", "-c", "core.quotepath=false", "cat-file", "--batch"],
                input=batch_in,
                cwd=root,
                env=clean_git_env(),
                capture_output=True,
                check=False,
            )
            if batch.returncode == 0:
                buf = batch.stdout
                pos = 0
                for target, root_path in query_items:
                    nl = buf.find(b"\n", pos)
                    if nl < 0:
                        break
                    hdr = buf[pos:nl].decode("ascii", "replace").split()
                    pos = nl + 1
                    if len(hdr) >= 3 and hdr[1] == "blob" and hdr[2].isdigit():
                        size = int(hdr[2])
                        blob_data = buf[pos : pos + size]
                        pos += size + 1  # trailing LF
                        prow = preserved[root_path]
                        if hashlib.sha256(blob_data).hexdigest()[:12] == prow["sha12"]:
                            if target in first:
                                first[target] = min(first[target], prow["first"])
                            else:
                                first[target] = prow["first"]
                            if target not in modified_after_root:
                                last[target] = prow["last"]

    result: dict[str, tuple[str, str]] = {}
    for p in committed_patches:
        if p in first and p in last:
            f_d, l_d = first[p], last[p]
            if f_d > l_d:
                f_d = l_d
            result[p] = (f_d, l_d)
    return result


def render_changes(series_rows: list[tuple[str, list[dict[str, str]]]]) -> str:
    lines = [
        "# Engine source changes",
        "",
        "<!-- Generated by scripts/gen-engine-changes.py; do not edit. -->",
        "",
        "Dated notice of changes to Wine and the other LGPL engine sources (LGPL 2.1 section 2(b)).",
        "",
        "- **Base Wine source:** CodeWeavers' `crossover-sources-26.3.0` (Wine 11.0).",
        "- **Other patched LGPL sources:** upstream GnuTLS 3.8.12 (`engine/crypto/build.sh`).",
        "- **Changed by:** Oleg Kozynenko and the VMMate contributors.",
        "- **Application order:** each patch applies in the order listed within its series, and "
        "series apply in the order below.",
        "- **Dates:** first appearance and latest content change (YYYY-MM-DD), taken from the "
        "private development history (pure renumbers/renames do not advance the last date).",
        "",
        "Generated by `scripts/gen-engine-changes.py`; do not edit by hand.",
        "",
    ]
    for series_dir, rows in series_rows:
        desc = SERIES_DESC.get(
            series_dir,
            f"Applies to the upstream source for `{series_dir}` in the listed order.",
        )
        lines.append(f"## {series_dir}")
        lines.append("")
        lines.append(desc)
        lines.append("")
        lines.append("| Patch | What it does | Files changed | First date | Last date |")
        lines.append("| --- | --- | --- | --- | --- |")
        for row in rows:
            rel_from_engine = row["rel_path"].removeprefix("engine/")
            base = row["rel_path"].rsplit("/", 1)[-1]
            lines.append(
                f"| [{base}]({rel_from_engine}) | {row['desc']} | {row['files_cell']} "
                f"| {row['first']} | {row['last']} <!-- sha256:{row['sha12']} --> |"
            )
        lines.append("")
    return "\n".join(lines)


def collect_patches(root: str, git_mode: str) -> tuple[list[tuple[str, list[str]]], dict[str, dict[str, str]]]:
    patches = list_patches(root, git_mode)
    series = group_by_series(patches)
    parsed: dict[str, dict[str, str]] = {}
    for _, paths in series:
        for p in paths:
            abs_p = os.path.join(root, p)
            if not os.path.isfile(abs_p):
                raise RuntimeError(f"tracked patch missing on disk: {p}")
            with open(abs_p, "rb") as f:
                data = f.read()
            desc, files, sha12 = parse_patch(data, p)
            parsed[p] = {
                "rel_path": p,
                "desc": desc,
                "files_cell": format_files_cell(files),
                "sha12": sha12,
                "blob_sha1": git_blob_sha1(data),
            }
    return series, parsed


def load_existing_map(out_path: str) -> tuple[str | None, list[dict[str, str]], list[str]]:
    if not os.path.isfile(out_path):
        return None, [], []
    with open(out_path, encoding="utf-8") as f:
        text = f.read()
    rows, errs = parse_existing_changes(text)
    return text, rows, errs


def cmd_write(root: str, today: str, *, redate: bool = False) -> int:
    git_mode = detect_git_mode(root)
    if redate and git_mode != "full":
        print(f"FAIL: --redate requires full git history (history={git_mode})", file=sys.stderr)
        return 1

    series, parsed = collect_patches(root, git_mode)
    out_path = os.path.join(root, OUT_REL)
    _, existing_rows, _ = load_existing_map(out_path)
    existing_by_path = {r["rel_path"]: r for r in existing_rows}
    existing_by_sha12: dict[str, dict[str, str]] = {}
    for r in existing_rows:
        s = r["sha12"]
        if s not in existing_by_sha12 or (r["first"], r["last"]) < (
            existing_by_sha12[s]["first"],
            existing_by_sha12[s]["last"],
        ):
            existing_by_sha12[s] = r

    head_blobs: dict[str, str] = {}
    git_dates: dict[str, tuple[str, str]] = {}
    if git_mode == "full":
        head_blobs = head_blob_map(root)
        if redate:
            need_history = [p for p in parsed if p in head_blobs]
        else:
            need_history = [
                p
                for p, info in parsed.items()
                if p in head_blobs
                and not (
                    (p in existing_by_path and existing_by_path[p]["sha12"] == info["sha12"])
                    or info["sha12"] in existing_by_sha12
                )
            ]
        if need_history:
            git_dates = git_patch_dates(root, need_history, head_blobs)

    series_rows: list[tuple[str, list[dict[str, str]]]] = []
    for series_dir, paths in series:
        rows: list[dict[str, str]] = []
        for p in paths:
            info = dict(parsed[p])
            prev = existing_by_path.get(p)
            by_hash = existing_by_sha12.get(info["sha12"])
            if not redate and prev and prev["sha12"] == info["sha12"]:
                first_d, last_d = prev["first"], prev["last"]
            elif not redate and by_hash is not None:
                first_d, last_d = by_hash["first"], by_hash["last"]
            elif git_mode == "full" and p in head_blobs:
                g_first, g_last = git_dates.get(p, (today, today))
                if info["blob_sha1"] == head_blobs[p]:
                    first_d, last_d = g_first, g_last
                else:
                    first_d = prev["first"] if (not redate and prev) else g_first
                    last_d = today
            else:
                if not redate and prev:
                    first_d, last_d = prev["first"], today
                else:
                    first_d, last_d = today, today
            if first_d > last_d:
                first_d = last_d
            info["first"] = first_d
            info["last"] = last_d
            rows.append(info)
        series_rows.append((series_dir, rows))

    content = render_changes(series_rows)
    os.makedirs(os.path.dirname(out_path), exist_ok=True)
    with open(out_path, "w", encoding="utf-8", newline="\n") as f:
        f.write(content)
    total = sum(len(rs) for _, rs in series_rows)
    mode_tag = f"history={git_mode}, redate" if redate else f"history={git_mode}"
    print(f"wrote {out_path} ({total} patches, {mode_tag})")
    return 0


def cmd_check(root: str) -> int:
    git_mode = detect_git_mode(root)
    out_path = os.path.join(root, OUT_REL)
    old_text, existing_rows, parse_errs = load_existing_map(out_path)
    if old_text is None:
        print(f"FAIL: {OUT_REL} is missing; run scripts/gen-engine-changes.py --write", file=sys.stderr)
        return 1

    errors: list[str] = list(parse_errs)
    series, parsed = collect_patches(root, git_mode)
    expected_order = [p for _, paths in series for p in paths]
    expected_set = set(expected_order)

    seen_rows: dict[str, dict[str, str]] = {}
    row_order: list[str] = []
    for r in existing_rows:
        rp = r["rel_path"]
        if rp in seen_rows:
            errors.append(f"duplicate row for {rp}")
            continue
        seen_rows[rp] = r
        row_order.append(rp)

    missing = [p for p in expected_order if p not in seen_rows]
    surplus = [p for p in row_order if p not in expected_set]
    if missing:
        errors.append(f"missing row(s) for {len(missing)} patch(es): {', '.join(missing[:5])}")
    if surplus:
        errors.append(f"surplus row(s) without patch file: {', '.join(surplus[:5])}")
    if not missing and not surplus and row_order != expected_order:
        errors.append("row order does not match expected series/numeric order")

    series_rows: list[tuple[str, list[dict[str, str]]]] = []
    for series_dir, paths in series:
        rows: list[dict[str, str]] = []
        for p in paths:
            info = dict(parsed[p])
            row = seen_rows.get(p)
            if not row:
                continue
            if row["sha12"] != info["sha12"]:
                errors.append(
                    f"{p}: content changed since dated (row sha256 {row['sha12']} != current {info['sha12']})"
                )
            if row["files_cell"] != info["files_cell"]:
                errors.append(f"{p}: files changed column does not match patch diff")
            if row["desc"] != info["desc"]:
                errors.append(f"{p}: description column does not match patch preamble/slug")
            if row["first"] > row["last"]:
                errors.append(f"{p}: first date {row['first']} is after last date {row['last']}")
            info["first"] = row["first"]
            info["last"] = row["last"]
            rows.append(info)
        series_rows.append((series_dir, rows))

    if not errors:
        expected_text = render_changes(series_rows)
        if old_text != expected_text:
            errors.append(f"{OUT_REL} formatting or header differs from generator output")

    if errors:
        for e in errors[:20]:
            print(f"FAIL: {e}", file=sys.stderr)
        if len(errors) > 20:
            print(f"FAIL: ... and {len(errors) - 20} more error(s)", file=sys.stderr)
        print("Run scripts/gen-engine-changes.py --write to update engine/CHANGES.md.", file=sys.stderr)
        return 1

    print(f"engine/CHANGES.md up to date ({len(expected_order)} patches)")
    return 0


def cmd_check_dates(root: str) -> int:
    git_mode = detect_git_mode(root)
    if git_mode != "full":
        print(f"FAIL: --check-dates requires full git history (history={git_mode})", file=sys.stderr)
        return 1

    out_path = os.path.join(root, OUT_REL)
    old_text, existing_rows, parse_errs = load_existing_map(out_path)
    if old_text is None:
        print(f"FAIL: {OUT_REL} is missing; run scripts/gen-engine-changes.py --write --redate", file=sys.stderr)
        return 1

    errors: list[str] = list(parse_errs)
    series, parsed = collect_patches(root, git_mode)
    expected_order = [p for _, paths in series for p in paths]

    seen_rows: dict[str, dict[str, str]] = {}
    for r in existing_rows:
        rp = r["rel_path"]
        if rp in seen_rows:
            errors.append(f"duplicate row for {rp}")
            continue
        seen_rows[rp] = r

    head_blobs = head_blob_map(root)
    committed = [p for p in expected_order if p in head_blobs]
    git_dates = git_patch_dates(root, committed, head_blobs)

    for p in expected_order:
        row = seen_rows.get(p)
        if not row:
            errors.append(f"missing row for {p}")
            continue
        if row["first"] > row["last"]:
            errors.append(f"{p}: first date {row['first']} is after last date {row['last']}")
        if p in head_blobs:
            if p not in git_dates:
                errors.append(f"{p}: could not determine git history dates")
                continue
            g_first, g_last = git_dates[p]
            if row["first"] != g_first:
                errors.append(f"{p}: first date {row['first']} != git history {g_first}")
            if parsed[p]["blob_sha1"] == head_blobs[p] and row["last"] != g_last:
                errors.append(f"{p}: last date {row['last']} != git history {g_last}")

    if errors:
        for e in errors[:20]:
            print(f"FAIL: {e}", file=sys.stderr)
        if len(errors) > 20:
            print(f"FAIL: ... and {len(errors) - 20} more error(s)", file=sys.stderr)
        print("Run scripts/gen-engine-changes.py --write --redate to update dates in engine/CHANGES.md.", file=sys.stderr)
        return 1

    print(f"engine/CHANGES.md dates match git history ({len(committed)} committed patches)")
    return 0


def _git_test_commit(repo: str, date: str, message: str) -> None:
    dt = f"{date}T12:00:00+00:00"
    env = clean_git_env({"GIT_AUTHOR_DATE": dt, "GIT_COMMITTER_DATE": dt})
    subprocess.run(
        [
            "git",
            "-c",
            "user.name=Selftest Author",
            "-c",
            "user.email=selftest@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            message,
        ],
        cwd=repo,
        env=env,
        check=True,
        capture_output=True,
        text=True,
    )


def _write_text(path: str, content: str) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write(content)


def _quiet_call(fn, *args, **kwargs):
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
        rc = fn(*args, **kwargs)
    return rc, buf.getvalue()


def cmd_selftest() -> int:
    with tempfile.TemporaryDirectory(prefix="gen-engine-changes-selftest.") as tmp:
        repo = os.path.join(tmp, "repo")
        os.makedirs(repo)
        subprocess.run(
            ["git", "init", "-q", "-b", "main"],
            cwd=repo,
            env=clean_git_env(),
            check=True,
            capture_output=True,
        )

        # 0001: added patch with preamble and hunk lines starting with "-- a/x", "++ b/x",
        # "--- a/fake.c", "+++ b/fake.c" that must NOT be mistaken for diff headers.
        p_added = (
            "ntdll: handle tricky hunk markers cleanly. Second sentence is ignored.\n\n"
            "--- a/dlls/foo/bar.c\t2026-01-10 00:00:00 +0000\n"
            "+++ b/dlls/foo/bar.c\t2026-01-10 00:00:00 +0000\n"
            "@@ -1,4 +1,4 @@\n"
            " keep\n"
            "-- a/x\n"
            "--- a/fake.c\n"
            "++ b/x\n"
            "+++ b/fake.c\n"
            " tail\n"
        )
        # 0002: no preamble (tests slug fallback); later changed with new-file and removed-file diffs.
        p_changed_v1 = (
            "--- a/dlls/foo/keep.c\n"
            "+++ b/dlls/foo/keep.c\n"
            "@@ -1,2 +1,2 @@\n"
            "-old\n"
            "+new\n"
            " ctx\n"
        )
        # 0003: will be pure-renamed (R100) to 0006-renamed-only.patch.
        p_rename_only = (
            "From: test <ignored@example.invalid>\n"
            "Subject: [PATCH] kernelbase: pure rename keeps last date\n\n"
            "--- a/dlls/kernelbase/a.c\n"
            "+++ b/dlls/kernelbase/a.c\n"
            "@@ -1,2 +1,2 @@\n"
            "-one\n"
            "+two\n"
            " end\n"
        )
        # 0004: will be renamed-and-changed (R<100) to 0007-renamed-changed.patch.
        p_rename_edit_v1 = (
            "win32u: renamed and edited patch.\n\n"
            "--- a/dlls/win32u/r.c\n"
            "+++ b/dlls/win32u/r.c\n"
            "@@ -1,6 +1,6 @@\n"
            " line1\n"
            " line2\n"
            " line3\n"
            " line4\n"
            "-line5\n"
            "+line5a\n"
            " line6\n"
        )
        # 0005: will be deleted in commit 2 and re-added in commit 3.
        p_readded_v1 = (
            "Old incarnation that should be ignored after delete.\n\n"
            "--- a/dlls/old/x.c\n"
            "+++ b/dlls/old/x.c\n"
            "@@ -1,1 +1,1 @@\n"
            "-a\n"
            "+b\n"
        )

        _write_text(os.path.join(repo, "engine/patches/0001-added.patch"), p_added)
        _write_text(os.path.join(repo, "engine/patches/0002-changed-later.patch"), p_changed_v1)
        _write_text(os.path.join(repo, "engine/patches/0003-oldname.patch"), p_rename_only)
        _write_text(os.path.join(repo, "engine/patches/0004-oldedit.patch"), p_rename_edit_v1)
        _write_text(os.path.join(repo, "engine/patches/0005-readded.patch"), p_readded_v1)
        run_git(repo, ["add", "engine"])
        _git_test_commit(repo, "2026-01-10", "commit 1: initial patches")

        # Commit 2 (2026-01-15): modify 0002 (with new file & removed file diffs) and delete 0005.
        p_changed_v2 = (
            "--- /dev/null\t2026-01-15 00:00:00 +0000\n"
            "+++ b/dlls/foo/added.c\t2026-01-15 00:00:00 +0000\n"
            "@@ -0,0 +1,1 @@\n"
            "+int added = 1;\n"
            "--- a/dlls/foo/gone.c\t2026-01-15 00:00:00 +0000\n"
            "+++ /dev/null\t2026-01-15 00:00:00 +0000\n"
            "@@ -1,1 +0,0 @@\n"
            "-int gone = 1;\n"
        )
        _write_text(os.path.join(repo, "engine/patches/0002-changed-later.patch"), p_changed_v2)
        run_git(repo, ["rm", "-q", "engine/patches/0005-readded.patch"])
        run_git(repo, ["add", "engine/patches/0002-changed-later.patch"])
        _git_test_commit(repo, "2026-01-15", "commit 2: edit 0002, delete 0005")

        # Commit 3 (2026-01-20): pure rename 0003->0006, rename+edit 0004->0007, re-add 0005, add crypto.
        run_git(repo, ["mv", "engine/patches/0003-oldname.patch", "engine/patches/0006-renamed-only.patch"])
        run_git(repo, ["mv", "engine/patches/0004-oldedit.patch", "engine/patches/0007-renamed-changed.patch"])
        _write_text(
            os.path.join(repo, "engine/patches/0007-renamed-changed.patch"),
            p_rename_edit_v1.replace("+line5a", "+line5b"),
        )
        p_readded_v2 = (
            "SPDX-License-Identifier: LGPL-2.1-or-later\n"
            "Re-added patch with a|b and a<b escapes.\n\n"
            "--- a/dlls/new/y.c\n"
            "+++ b/dlls/new/y.c\n"
            "@@ -1,1 +1,1 @@\n"
            "-c\n"
            "+d\n"
        )
        _write_text(os.path.join(repo, "engine/patches/0005-readded.patch"), p_readded_v2)
        p_crypto = (
            "GnuTLS test patch.\n\n"
            "--- a/lib/caps.c\n"
            "+++ b/lib/caps.c\n"
            "@@ -1,1 +1,1 @@\n"
            "-0\n"
            "+1\n"
        )
        _write_text(os.path.join(repo, "engine/crypto/test-caps.patch"), p_crypto)
        run_git(repo, ["add", "engine"])
        _git_test_commit(repo, "2026-01-20", "commit 3: renames, re-add, crypto")

        # Commit 4 (written on side branch 2026-01-25, merged 2026-01-28): lane patch renumbered at merge.
        # Dates must come from the side branch (2026-01-25), not the merge commit (2026-01-28).
        run_git(repo, ["checkout", "-q", "-b", "lane-test"])
        p_lane = (
            "arm64ec: lane patch moved at merge.\n\n"
            "--- a/dlls/ntdll/ec.c\n"
            "+++ b/dlls/ntdll/ec.c\n"
            "@@ -1,1 +1,1 @@\n"
            "-old\n"
            "+new\n"
        )
        _write_text(os.path.join(repo, "engine/patches-lane/0001-lane.patch"), p_lane)
        run_git(repo, ["add", "engine/patches-lane/0001-lane.patch"])
        _git_test_commit(repo, "2026-01-25", "lane: add patch")
        run_git(repo, ["checkout", "-q", "main"])
        run_git(repo, ["merge", "-q", "--no-ff", "--no-commit", "lane-test"])
        os.makedirs(os.path.join(repo, "engine/patches-arm64ec"), exist_ok=True)
        run_git(repo, ["mv", "engine/patches-lane/0001-lane.patch", "engine/patches-arm64ec/0001-merged.patch"])
        _git_test_commit(repo, "2026-01-28", "merge lane-test and renumber")

        # Generate and check full-history rows.
        rc, out = _quiet_call(cmd_write, repo, "2026-02-01", redate=True)
        assert rc == 0, f"write --redate in full repo failed: {out}"
        rc, out = _quiet_call(cmd_check, repo)
        assert rc == 0, f"check in full repo failed: {out}"
        rc, out = _quiet_call(cmd_check_dates, repo)
        assert rc == 0, f"check-dates in full repo failed: {out}"

        changes_path = os.path.join(repo, OUT_REL)
        text = open(changes_path, encoding="utf-8").read()
        assert "@" not in text, "email address leaked into CHANGES.md"
        assert tmp not in text, "local path leaked into CHANGES.md"

        rows, errs = parse_existing_changes(text)
        assert not errs, f"parse errors: {errs}"
        by_path = {r["rel_path"]: r for r in rows}

        r1 = by_path["engine/patches/0001-added.patch"]
        assert (r1["first"], r1["last"]) == ("2026-01-10", "2026-01-10"), r1
        assert r1["files_cell"] == "dlls/foo/bar.c", f"hunk line leaked into files: {r1['files_cell']!r}"
        assert r1["desc"] == "ntdll: handle tricky hunk markers cleanly.", r1["desc"]

        r2 = by_path["engine/patches/0002-changed-later.patch"]
        assert (r2["first"], r2["last"]) == ("2026-01-10", "2026-01-15"), r2
        assert r2["desc"] == "changed later", r2["desc"]
        assert r2["files_cell"] == "dlls/foo/added.c (new)<br>dlls/foo/gone.c (removed)", r2["files_cell"]

        r5 = by_path["engine/patches/0005-readded.patch"]
        assert (r5["first"], r5["last"]) == ("2026-01-20", "2026-01-20"), r5
        assert r5["desc"] == r"Re-added patch with a\|b and a&lt;b escapes.", r5["desc"]
        assert r5["files_cell"] == "dlls/new/y.c", r5["files_cell"]

        r6 = by_path["engine/patches/0006-renamed-only.patch"]
        assert (r6["first"], r6["last"]) == ("2026-01-10", "2026-01-10"), r6
        assert r6["desc"] == "kernelbase: pure rename keeps last date", r6["desc"]

        r7 = by_path["engine/patches/0007-renamed-changed.patch"]
        assert (r7["first"], r7["last"]) == ("2026-01-10", "2026-01-20"), r7

        rm = by_path["engine/patches-arm64ec/0001-merged.patch"]
        assert (rm["first"], rm["last"]) == ("2026-01-25", "2026-01-25"), rm

        rc_row = by_path["engine/crypto/test-caps.patch"]
        assert (rc_row["first"], rc_row["last"]) == ("2026-01-20", "2026-01-20"), rc_row

        # --check-dates must fail on a wrong date while --check ignores history dates.
        tampered_last = text.replace("2026-01-15", "2026-01-16", 1)
        _write_text(changes_path, tampered_last)
        rc, out = _quiet_call(cmd_check, repo)
        assert rc == 0, f"--check rejected a valid date differing from git history: {out}"
        rc, out = _quiet_call(cmd_check_dates, repo)
        assert rc != 0 and "last date" in out, f"tampered last date passed --check-dates: {out}"

        # Plain --write preserves existing dates for unchanged hashes; --write --redate restores history dates.
        rc, out = _quiet_call(cmd_write, repo, "2026-02-01")
        assert rc == 0, out
        assert open(changes_path, encoding="utf-8").read() == tampered_last, (
            "--write without --redate altered dates of an unchanged row"
        )
        rc, out = _quiet_call(cmd_write, repo, "2026-02-01", redate=True)
        assert rc == 0, out
        assert open(changes_path, encoding="utf-8").read() == text, (
            "--write --redate did not restore dates from git history"
        )

        # --check-dates must also fail on a wrong first date.
        _write_text(changes_path, text.replace("| 2026-01-10 | 2026-01-15", "| 2026-01-11 | 2026-01-15", 1))
        rc, out = _quiet_call(cmd_check_dates, repo)
        assert rc != 0 and "first date" in out, f"tampered first date passed --check-dates: {out}"
        _write_text(changes_path, text)

        # Renumbered patch (same hash, other number) keeps the dates of the row with its hash under --write.
        run_git(repo, ["mv", "engine/patches/0006-renamed-only.patch", "engine/patches/0009-renamed-only.patch"])
        rc, out = _quiet_call(cmd_write, repo, "2026-02-05")
        assert rc == 0, out
        rows_ren, _ = parse_existing_changes(open(changes_path, encoding="utf-8").read())
        by_ren = {r["rel_path"]: r for r in rows_ren}
        assert "engine/patches/0009-renamed-only.patch" in by_ren, by_ren
        assert (
            by_ren["engine/patches/0009-renamed-only.patch"]["first"],
            by_ren["engine/patches/0009-renamed-only.patch"]["last"],
        ) == ("2026-01-10", "2026-01-10"), by_ren["engine/patches/0009-renamed-only.patch"]
        rc, out = _quiet_call(cmd_check, repo)
        assert rc == 0, f"--check failed after renumbering + --write: {out}"
        # Restore 0009 -> 0006.
        run_git(repo, ["mv", "engine/patches/0009-renamed-only.patch", "engine/patches/0006-renamed-only.patch"])
        rc, out = _quiet_call(cmd_write, repo, "2026-02-05")
        assert rc == 0, out
        assert open(changes_path, encoding="utf-8").read() == text

        # Side branch commits a new patch + CHANGES.md on its lane day, then merges on a later day:
        # --check must pass after the merge and --check-dates must see the side-branch date.
        run_git(repo, ["add", OUT_REL])
        _git_test_commit(repo, "2026-01-28", "commit initial CHANGES.md")
        run_git(repo, ["checkout", "-q", "-b", "lane-dated"])
        p_lane2 = (
            "ntdll: dated on side branch before merge.\n\n"
            "--- a/dlls/ntdll/side.c\n"
            "+++ b/dlls/ntdll/side.c\n"
            "@@ -1,1 +1,1 @@\n"
            "-0\n"
            "+1\n"
        )
        _write_text(os.path.join(repo, "engine/patches-arm64ec/0002-side-dated.patch"), p_lane2)
        run_git(repo, ["add", "engine/patches-arm64ec/0002-side-dated.patch"])
        rc, out = _quiet_call(cmd_write, repo, "2026-01-29")
        assert rc == 0, out
        run_git(repo, ["add", OUT_REL])
        _git_test_commit(repo, "2026-01-29", "lane-dated: add patch and update CHANGES.md")
        run_git(repo, ["checkout", "-q", "main"])
        # Advance main on 2026-01-30 so the merge is non-fast-forward on a later day (2026-02-03).
        _write_text(os.path.join(repo, "README.md"), "main bump\n")
        run_git(repo, ["add", "README.md"])
        _git_test_commit(repo, "2026-01-30", "main: unrelated commit")
        run_git(repo, ["merge", "-q", "--no-ff", "--no-commit", "lane-dated"])
        _git_test_commit(repo, "2026-02-03", "merge lane-dated days later")
        rc, out = _quiet_call(cmd_check, repo)
        assert rc == 0, f"--check failed after merging side branch on a later day: {out}"
        rc, out = _quiet_call(cmd_check_dates, repo)
        assert rc == 0, f"--check-dates failed after merging side branch on a later day: {out}"
        rows_m, _ = parse_existing_changes(open(changes_path, encoding="utf-8").read())
        rm2 = {r["rel_path"]: r for r in rows_m}["engine/patches-arm64ec/0002-side-dated.patch"]
        assert (rm2["first"], rm2["last"]) == ("2026-01-29", "2026-01-29"), rm2

        # Uncommitted edit gets --date in --write and keeps first date.
        p1_path = os.path.join(repo, "engine/patches/0001-added.patch")
        _write_text(p1_path, p_added + "\n")
        rc, out = _quiet_call(cmd_write, repo, "2026-02-05")
        assert rc == 0, out
        rows_u, _ = parse_existing_changes(open(changes_path, encoding="utf-8").read())
        ru = {r["rel_path"]: r for r in rows_u}["engine/patches/0001-added.patch"]
        assert (ru["first"], ru["last"]) == ("2026-01-10", "2026-02-05"), ru
        rc, out = _quiet_call(cmd_check, repo)
        assert rc == 0, f"check after writing uncommitted edit failed: {out}"
        # Restore clean repo.
        _write_text(p1_path, p_added)
        rc, out = _quiet_call(cmd_write, repo, "2026-02-05")
        assert rc == 0, out
        rc, out = _quiet_call(cmd_check, repo)
        assert rc == 0, out
        rc, out = _quiet_call(cmd_check_dates, repo)
        assert rc == 0, out

        # Copy without .git: check-without-history mode must pass and preserve dates.
        nogit = os.path.join(tmp, "nogit")
        shutil.copytree(repo, nogit, ignore=shutil.ignore_patterns(".git"))
        assert detect_git_mode(nogit) == "none"
        rc, out = _quiet_call(cmd_check, nogit)
        assert rc == 0, f"check-without-history failed on clean copy: {out}"
        rc, out = _quiet_call(cmd_check_dates, nogit)
        assert rc != 0 and "full git history" in out, f"--check-dates succeeded without git: {out}"
        rc, out = _quiet_call(cmd_write, nogit, "2026-03-01", redate=True)
        assert rc != 0 and "full git history" in out, f"--write --redate succeeded without git: {out}"

        nogit_changes = os.path.join(nogit, OUT_REL)
        orig_nogit_text = open(nogit_changes, encoding="utf-8").read()
        # --write without history keeps all dates when hashes match.
        rc, out = _quiet_call(cmd_write, nogit, "2026-03-01")
        assert rc == 0, out
        assert open(nogit_changes, encoding="utf-8").read() == orig_nogit_text, (
            "--write without history altered dates of unchanged patches"
        )

        # 1. Changed patch must fail check-without-history.
        nogit_p1 = os.path.join(nogit, "engine/patches/0001-added.patch")
        _write_text(nogit_p1, p_added + "# touched\n")
        rc, out = _quiet_call(cmd_check, nogit)
        assert rc != 0 and "content changed" in out, f"changed patch passed check-without-history: {out}"
        # And --write without history updates only the changed patch's last date (preserving first).
        rc, out = _quiet_call(cmd_write, nogit, "2026-03-01")
        assert rc == 0, out
        rows_ng, _ = parse_existing_changes(open(nogit_changes, encoding="utf-8").read())
        by_ng = {r["rel_path"]: r for r in rows_ng}
        assert (by_ng["engine/patches/0001-added.patch"]["first"], by_ng["engine/patches/0001-added.patch"]["last"]) == (
            "2026-01-10",
            "2026-03-01",
        )
        assert (by_ng["engine/patches/0002-changed-later.patch"]["first"], by_ng["engine/patches/0002-changed-later.patch"]["last"]) == (
            "2026-01-10",
            "2026-01-15",
        )
        rc, out = _quiet_call(cmd_check, nogit)
        assert rc == 0, out
        # Restore nogit.
        _write_text(nogit_p1, p_added)
        _write_text(nogit_changes, orig_nogit_text)
        rc, out = _quiet_call(cmd_check, nogit)
        assert rc == 0, out

        # 2. Missing row must fail check-without-history.
        dropped = "\n".join(
            l for l in orig_nogit_text.splitlines() if "0006-renamed-only.patch" not in l
        ) + "\n"
        _write_text(nogit_changes, dropped)
        rc, out = _quiet_call(cmd_check, nogit)
        assert rc != 0 and "missing row" in out, f"missing row passed check-without-history: {out}"
        _write_text(nogit_changes, orig_nogit_text)

        # 3. Surplus row must fail check-without-history.
        surplus_row = (
            "| [9999-ghost.patch](patches/9999-ghost.patch) | ghost | dlls/x.c "
            "| 2026-01-10 | 2026-01-10 <!-- sha256:000000000000 --> |"
        )
        _write_text(nogit_changes, orig_nogit_text + surplus_row + "\n")
        rc, out = _quiet_call(cmd_check, nogit)
        assert rc != 0 and "surplus row" in out, f"surplus row passed check-without-history: {out}"

        # 4. Squashed 1-commit public git repo preserves root CHANGES.md dates and updates modified patches.
        pub = os.path.join(tmp, "public")
        shutil.copytree(repo, pub, ignore=shutil.ignore_patterns(".git"))
        subprocess.run(
            ["git", "init", "-q", "-b", "main"],
            cwd=pub,
            env=clean_git_env(),
            check=True,
            capture_output=True,
        )
        run_git(pub, ["add", "engine"])
        _git_test_commit(pub, "2026-04-01", "initial public import")
        rc, out = _quiet_call(cmd_check, pub)
        assert rc == 0, f"check failed in squashed public repo: {out}"
        _write_text(os.path.join(pub, "engine/patches/0001-added.patch"), p_added + "# pub edit\n")
        run_git(pub, ["add", "engine/patches/0001-added.patch"])
        _git_test_commit(pub, "2026-04-10", "public follow-up edit")
        rc, out = _quiet_call(cmd_write, pub, "2026-04-10")
        assert rc == 0, out
        rows_pub, _ = parse_existing_changes(open(os.path.join(pub, OUT_REL), encoding="utf-8").read())
        by_pub = {r["rel_path"]: r for r in rows_pub}
        assert (by_pub["engine/patches/0001-added.patch"]["first"], by_pub["engine/patches/0001-added.patch"]["last"]) == (
            "2026-01-10",
            "2026-04-10",
        ), by_pub["engine/patches/0001-added.patch"]
        assert (by_pub["engine/patches/0002-changed-later.patch"]["first"], by_pub["engine/patches/0002-changed-later.patch"]["last"]) == (
            "2026-01-10",
            "2026-01-15",
        ), by_pub["engine/patches/0002-changed-later.patch"]
        rc, out = _quiet_call(cmd_check, pub)
        assert rc == 0, f"check failed after public follow-up commit: {out}"
        rc, out = _quiet_call(cmd_check_dates, pub)
        assert rc == 0, f"check-dates failed after public follow-up commit: {out}"

    print("gen-engine-changes selftest: ok")
    return 0


def parse_args(argv: list[str]) -> argparse.Namespace:
    ap = argparse.ArgumentParser(description="Generate or verify engine/CHANGES.md.")
    ap.add_argument("--write", action="store_true", help="Write engine/CHANGES.md (default if no mode given)")
    ap.add_argument("--redate", action="store_true", help="With --write, recompute all dates from full git history")
    ap.add_argument("--check", action="store_true", help="Verify rows, file lists and content hashes (no history needed)")
    ap.add_argument("--check-dates", action="store_true", help="Verify first/last dates against full git history")
    ap.add_argument("--selftest", action="store_true", help="Run self-tests in a temporary git repo")
    ap.add_argument("--date", help="Override today's date (YYYY-MM-DD) for --write")
    ap.add_argument("--root", default=ROOT, help="Repository root directory")
    args = ap.parse_args(argv)
    if args.date is not None:
        if not ISO_DATE_RE.match(args.date):
            ap.error(f"--date must be YYYY-MM-DD, got {args.date!r}")
        try:
            datetime.date.fromisoformat(args.date)
        except ValueError as e:
            ap.error(f"--date invalid: {e}")
    if args.write and (args.check or args.check_dates):
        ap.error("--write cannot be combined with --check or --check-dates")
    if not (args.write or args.check or args.check_dates or args.selftest):
        args.write = True
    if args.redate and not args.write:
        ap.error("--redate can only be used with --write")
    return args


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    if args.selftest:
        rc = cmd_selftest()
        if rc != 0:
            return rc
    if args.write:
        today = args.date or datetime.date.today().isoformat()
        return cmd_write(args.root, today, redate=args.redate)
    if args.check:
        rc = cmd_check(args.root)
        if rc != 0:
            return rc
    if args.check_dates:
        return cmd_check_dates(args.root)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
