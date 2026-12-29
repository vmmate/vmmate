"""Readers for vmmate-nt's output files (crates/vmmate-nt: stats.rs, trace.rs, shm.rs), shared by
scripts/nt-stats.py, scripts/nt-trace.py and scripts/engine-probes.py. Standard library only.

  <dir>/<pid>-<start>.ntstats   per-thread counters per system call (VMMATE_NT_STATS=<dir>, or the
                                directory <prefix>/.vmmate-ntstats; a count-all file in it counts every call)
  <dir>/<pid>-<start>.nttrace   the A/B tracer's records (VMMATE_NT_TRACE=<dir>, or <prefix>/.vmmate-nttrace)
"""
import array
import os
import struct

STATS_MAGIC = b"VMMNTST1"
TRACE_MAGIC = b"VMMNTTR1"
COUNTERS = ("calls", "rust", "fallback", "vdiff")
ROUTES = {0: "wine", 1: "rust", 2: "rust/fallback", 3: "rust/verify"}
IMAGE_OFF, IMAGE_LEN = 256, 256


def _names(data, off, size):
    used = struct.unpack_from("<I", data, off)[0]
    p, end, out = off + 4, off + 4 + min(used, size - 4), {}
    while p + 3 <= end:
        ident, n = struct.unpack_from("<HB", data, p)
        if p + 3 + n > end:
            break
        out[ident] = data[p + 3:p + 3 + n].decode("ascii", "replace")
        p += 3 + n
    return out


def _image(data):
    raw = data[IMAGE_OFF:IMAGE_OFF + IMAGE_LEN]
    return raw.split(b"\0", 1)[0].decode("ascii", "replace")


STATS_MAX = 64 << 20  # bytes of a counters file read (version 1: 128 rows x 8192 columns x 4 counters = 16 MiB)


def read_stats(path):
    """{'pid', 'image', 'flags', 'count_all', 'names': {id: name}, 'routes': {id: route},
    'counts': {id: [calls, rust, fallback, vdiff]}} summed over every row (thread)."""
    with open(path, "rb") as f:
        head = f.read(64)
        if len(head) < 48 or head[:8] != STATS_MAGIC:
            raise ValueError(f"{path}: not a vmmate-nt counters file")
        rows, cols, counters, rows_off = (struct.unpack_from("<10I", head, 8)[i] for i in (2, 3, 4, 8))
        f.seek(0)
        data = f.read(min(rows_off + rows * cols * counters * 4, STATS_MAX))  # the file is longer (sparse padding)
    return parse_stats(data, path)


def parse_stats(data, path="?"):
    """read_stats on the bytes of a counters file (also a live one, read while its process runs: rows are
    plain per-thread stores, so a snapshot is exact per counter up to the read's moment). The header comes
    from the process that wrote it (a guest process): its offsets and sizes are checked against the data."""
    if len(data) < 48 or data[:8] != STATS_MAGIC:
        raise ValueError(f"{path}: not a vmmate-nt counters file")
    (version, pid, rows, cols, counters, names_off, names_size, routes_off, rows_off,
     flags) = struct.unpack_from("<10I", data, 8)
    if version != 1:
        raise ValueError(f"{path}: counters version {version}")
    if not (0 < counters <= 16 and 0 < cols <= 1 << 16 and 0 < rows <= 4096) \
            or rows_off + rows * cols * counters * 4 > len(data) or routes_off + cols > len(data) \
            or names_off + max(names_size, 4) > len(data) or names_size < 4:
        raise ValueError(f"{path}: counters header out of range (or file short)")
    a = array.array("I")
    a.frombytes(data[rows_off:rows_off + rows * cols * counters * 4])
    if a.itemsize != 4:
        raise RuntimeError("array 'I' is not 32-bit here")
    stride = cols * counters
    acc = None
    for r in range(rows):  # rows summed element-wise (a Python loop per non-empty row; a live file has 16 MiB of rows, mostly empty)
        row = a[r * stride:(r + 1) * stride]
        if not any(row):
            continue
        acc = list(row) if acc is None else [x + y for x, y in zip(acc, row)]
    totals = {}
    for j, v in enumerate(acc or ()):
        if v:
            totals.setdefault(j // counters, [0] * counters)[j % counters] += v
    routes = {i: data[routes_off + i] for i in range(cols) if data[routes_off + i]}
    return {"path": path, "pid": pid, "image": _image(data), "flags": flags, "count_all": bool(flags & 1),
            "routing": bool(flags & 2), "names": _names(data, names_off, names_size), "routes": routes,
            "counts": totals}


def stats_files(dirs):
    for d in dirs:
        if os.path.isfile(d):
            yield d
            continue
        for f in sorted(os.listdir(d)) if os.path.isdir(d) else []:
            if f.endswith(".ntstats"):
                yield os.path.join(d, f)


def name_of(rec, ident):
    return rec["names"].get(ident) or f"{ident >> 12}:{ident & 0xfff:03x}"


def read_trace(path):
    """{'pid', 'image', 'names', 'timebase': (numer, denom), 't0', 'dropped', 'threads': {tid: [records]}}.
    A record: ('enter', id, depth, ticks, [args]) or ('exit', id, depth, ticks, ret); per thread in order."""
    with open(path, "rb") as f:
        head = f.read(64)
        if len(head) < 64 or head[:8] != TRACE_MAGIC:
            raise ValueError(f"{path}: not a vmmate-nt trace")
        (version, pid, chunk_size, chunks, next_chunk, names_off, names_size, chunks_off, numer,
         denom) = struct.unpack_from("<10I", head, 8)
        f.seek(0)
        data = f.read(chunks_off + min(next_chunk, chunks) * chunk_size)  # only the claimed chunks
    if version != 1:
        raise ValueError(f"{path}: trace version {version}")
    t0, dropped = struct.unpack_from("<QQ", data, 48)
    per_thread = {}
    for c in range(min(next_chunk, chunks)):
        base = chunks_off + c * chunk_size
        magic, seq, tid, used = struct.unpack_from("<4sIQI", data, base)
        if magic != b"NTCH":
            continue
        per_thread.setdefault(tid, []).append((seq, base, min(used, chunk_size)))
    threads = {}
    for tid, parts in per_thread.items():
        recs = []
        for _, base, used in sorted(parts):
            p, end = base + 32, base + used
            while p + 16 <= end:
                w0, ticks = struct.unpack_from("<QQ", data, p)
                kind, nargs, ident, depth = w0 & 0xff, (w0 >> 8) & 0xff, (w0 >> 16) & 0xffff, w0 >> 32
                if kind == 1:
                    args = list(struct.unpack_from(f"<{nargs}Q", data, p + 16))
                    recs.append(("enter", ident, depth, ticks, args))
                    p += 16 + 8 * nargs
                elif kind == 2:
                    recs.append(("exit", ident, depth, ticks, struct.unpack_from("<Q", data, p + 16)[0]))
                    p += 24
                else:
                    break
        threads[tid] = recs
    return {"path": path, "pid": pid, "image": _image(data), "names": _names(data, names_off, names_size),
            "timebase": (numer, denom or 1), "t0": t0, "dropped": dropped, "threads": threads}


def trace_files(dirs):
    for d in dirs:
        if os.path.isfile(d):
            yield d
            continue
        for f in sorted(os.listdir(d)) if os.path.isdir(d) else []:
            if f.endswith(".nttrace"):
                yield os.path.join(d, f)
