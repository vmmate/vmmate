#!/usr/bin/env python3 -I
"""Compare the font metrics helper with an index of the old controller (04ce0999c), file by file.

docs/specs/font-metrics-helper.md section 8: per file, the helper's answer must equal the old
index's contents: in-process or faces, then per face the type, the declared face count, the 80
metrics bytes (or none) and, for types 2 and 3, the payload bytes. The old index (VMMFIDX1,
docs/specs/controller-font-index.md section 4.2) names its files: the data font directory and
its file names, and the host files' absolute paths. This sends every one of them to the helper
in one batch (empty environment, as the controller starts it) and reports each difference.

Classes of difference:
  differs       the old index has faces and the helper answers otherwise: a failure
  limit         the old index has faces the contract cannot carry (a payload over 64 KiB, so the
                helper answers in-process, which is always correct): reported, not a failure
  outside       the old index left the file in-process and the helper has faces: the old
                controller refused host files outside the sandbox's system locations, which the
                new controller never sends (FONT-1): reported, not a failure

Usage: compare-index.py <old.index> <vmmate-fontmetrics> [--sfnt-check]
Exit status 0 when nothing differs, 1 otherwise.
"""
import hashlib
import struct
import subprocess
import sys
import time


def u32(b, at):
    return struct.unpack_from("<I", b, at)[0]


def read_index(path):
    c = open(path, "rb").read()
    if c[:8] != b"VMMFIDX1":
        sys.exit(f"{path}: not an VMMFIDX1 index")
    w = [u32(c, 8 + 4 * i) for i in range(10)]
    total, version, dir_off, data_n, data_off, host_n, host_off, metrics_n, metrics_off, msize = w
    if total != len(c) or version != 1 or msize != 80:
        sys.exit(f"{path}: header {w}")
    data_dir = c[dir_off:c.index(b"\0", dir_off)].decode()
    metrics = [c[metrics_off + 80 * i:metrics_off + 80 * (i + 1)] for i in range(metrics_n)]
    files = []

    def records(at, n, host):
        for _ in range(n):
            ln, kind, count, name_len = (u32(c, at + 4 * i) for i in range(4))
            name = c[at + 16:at + 16 + name_len].decode("utf-8", "surrogateescape")
            path = name if host else f"{data_dir}/{name}"
            f = at + 16 + name_len + 1
            f += (-f) % 4
            faces = []
            for _ in range(count):
                flen, ty, declared, mi, plen = (u32(c, f + 4 * i) for i in range(5))
                faces.append((ty, declared, None if mi == 0xFFFFFFFF else metrics[mi], c[f + 20:f + 20 + plen]))
                f += flen
            files.append((path, kind, faces))
            at += ln
        return at

    records(data_off, data_n, False)
    records(host_off, host_n, True)
    return data_dir, files


def read_responses(out, n):
    """n responses of section 4, or sys.exit on a format error."""
    at, res = 0, []
    for i in range(n):
        if out[at:at + 4] != b"MFM1":
            sys.exit(f"response {i}: bad magic at byte {at}")
        status, count = u32(out, at + 4), u32(out, at + 8)
        at += 12
        faces = []
        for _ in range(count):
            ln, ty, declared, sfnt, has = (u32(out, at + 4 * k) for k in range(5))
            plen = u32(out, at + 100)
            faces.append((ty, declared, out[at + 20:at + 100] if has else None, out[at + 104:at + 104 + plen], sfnt))
            at += ln
        res.append((status, faces))
    if at != len(out):
        sys.exit(f"{len(out) - at} bytes after the last response")
    return res


def font3_offset(path, index):
    with open(path, "rb") as f:
        head = f.read(16 + 4 * index)
    if head[:4] == b"ttcf":
        return struct.unpack_from(">I", head, 12 + 4 * index)[0]
    return 0


def main():
    if len(sys.argv) not in (3, 4):
        sys.exit(__doc__)
    data_dir, files = read_index(sys.argv[1])
    helper = sys.argv[2]
    sfnt_check = sys.argv[3:] == ["--sfnt-check"]
    version = subprocess.run([helper, "--version"], env={}, capture_output=True, check=True).stdout.decode().strip()
    req = b"".join(struct.pack("<I", len(p.encode("utf-8", "surrogateescape"))) + p.encode("utf-8", "surrogateescape") for p, _, _ in files)
    t = time.monotonic()
    run = subprocess.run([helper, "--batch", "1"], input=req, env={}, capture_output=True)
    took = time.monotonic() - t
    if run.returncode != 0:
        sys.exit(f"helper exit status {run.returncode}: {run.stderr.decode(errors='replace')[:2000]}")
    res = read_responses(run.stdout, len(files))
    counts = {"files": len(files), "old kind 1": 0, "helper status 1": 0, "old faces with metrics": 0,
              "helper faces with metrics": 0, "type 1": 0, "type 2": 0, "type 3": 0}
    classes = {"differs": [], "limit": [], "outside": [], "sfnt": []}
    for (path, kind, old), (status, new) in zip(files, res):
        counts["old kind 1"] += kind == 1
        counts["helper status 1"] += status == 1
        counts["old faces with metrics"] += sum(f[2] is not None for f in old)
        counts["helper faces with metrics"] += sum(f[2] is not None for f in new)
        for f in new:
            counts[f"type {f[0]}"] += 1
        if kind == 0:
            if status != 0:
                classes["outside"].append(path)
            continue
        if status == 0 and any(f[0] != 1 and len(f[3]) > 65536 for f in old):
            classes["limit"].append(path)
            continue
        if status != 1 or len(new) != len(old):
            classes["differs"].append(f"{path}: old {len(old)} faces, helper status {status} with {len(new)}")
            continue
        for i, (o, n) in enumerate(zip(old, new)):
            what = [k for k, a, b in (("type", o[0], n[0]), ("declared", o[1], n[1]), ("metrics", o[2], n[2]),
                                       ("payload", o[3] if o[0] != 1 else b"", n[3])) if a != b]
            if what:
                classes["differs"].append(f"{path} face {i}: {', '.join(what)}")
            if sfnt_check and n[0] == 1 and n[4] != font3_offset(path, i):
                classes["sfnt"].append(f"{path} face {i}: sfnt offset {n[4]}")
    print(f"index: {sys.argv[1]}; data fonts: {data_dir or '(none)'}")
    print(f"helper: {version}; {len(files)} files in {took:.2f} s; output sha256 {hashlib.sha256(run.stdout).hexdigest()}")
    print("; ".join(f"{k} {v}" for k, v in counts.items()))
    for k, v in classes.items():
        print(f"{k}: {len(v)}")
        for line in v[:200]:
            print(f"  {line}")
    if run.stderr:
        print("helper stderr:\n" + run.stderr.decode(errors="replace")[:4000])
    sys.exit(1 if classes["differs"] or classes["sfnt"] else 0)


if __name__ == "__main__":
    main()
