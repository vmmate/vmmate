#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""check-unix-funcs.py: the engine's dnsapi unix-call enum matches vmmate-dnsapi's tables.

ntdll.so indexes a unix library's __wine_unix_call_funcs without a bounds check, so a dnsapi.dll whose
enum unix_funcs (dlls/dnsapi/dnsapi.h) has more calls than crates/vmmate-dnsapi/src/unix.rs serves would
jump past our tables, and a reordered enum would call the wrong entry. Passes when the header's call names
are, in order, a prefix of unix.rs FUNC_NAMES (our tables may carry later slots, forwarded to Wine's own
library: Wine 11.20's unix_get_hostinfo, upstream 67836809).

  check-unix-funcs.py <dnsapi.h> [unix.rs]   exit 1 on a mismatch
  check-unix-funcs.py --selftest
"""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.realpath(__file__)))
UNIX_RS = os.path.join(ROOT, "src", "unix.rs")


def header_names(text):
    m = re.search(r"enum\s+unix_funcs\s*\{([^}]*)\}", text)
    if not m:
        raise ValueError("no enum unix_funcs")
    names = [n.strip() for n in re.sub(r"/\*.*?\*/", "", m.group(1), flags=re.S).split(",")]
    names = [n for n in names if n]
    if not names or names[-1] != "unix_funcs_count":
        raise ValueError("enum unix_funcs does not end with unix_funcs_count")
    return names[:-1]


def our_names(text):
    m = re.search(r"pub const FUNC_NAMES: \[&str; (\d+)\] = \[([^\]]*)\]", text)
    if not m:
        raise ValueError("no FUNC_NAMES in unix.rs")
    names = re.findall(r'"([a-z_0-9]+)"', m.group(2))
    if len(names) != int(m.group(1)):
        raise ValueError("FUNC_NAMES length mismatch")
    return names


def check(header_text, rs_text):
    h, ours = header_names(header_text), our_names(rs_text)
    if h != ours[: len(h)]:
        return f"engine dnsapi.h unix_funcs {h} is not a prefix of vmmate-dnsapi's {ours}"
    return None


def selftest():
    rs = 'pub const FUNC_NAMES: [&str; 5] = ["unix_get_searchlist", "unix_get_serverlist", "unix_set_serverlist", "unix_query", "unix_get_hostinfo"];'
    base = "unix_get_searchlist,\n unix_get_serverlist,\n unix_set_serverlist,\n unix_query,\n"
    cases = [
        ("11.18", "enum unix_funcs\n{\n " + base + " unix_funcs_count\n};", True),
        ("11.20", "enum unix_funcs {" + base + " unix_get_hostinfo, unix_funcs_count };", True),
        ("a sixth call", "enum unix_funcs {" + base + " unix_get_hostinfo, unix_new, unix_funcs_count };", False),
        ("reordered", "enum unix_funcs { unix_query, unix_get_searchlist, unix_get_serverlist, unix_set_serverlist, unix_funcs_count };", False),
        ("no count", "enum unix_funcs {" + base + "};", False),
    ]
    bad = 0
    for name, hdr, ok in cases:
        try:
            got = check(hdr, rs) is None
        except ValueError:
            got = False
        if got != ok:
            print(f"selftest FAIL: {name}: expected {'pass' if ok else 'fail'}")
            bad += 1
    print("check-unix-funcs selftest:", "FAIL" if bad else "ok")
    return 1 if bad else 0


def main(argv):
    if argv[1:] == ["--selftest"]:
        return selftest()
    if len(argv) not in (2, 3):
        print(__doc__)
        return 2
    rs = argv[2] if len(argv) == 3 else UNIX_RS
    try:
        err = check(open(argv[1]).read(), open(rs).read())
    except (OSError, ValueError) as e:
        err = str(e)
    if err:
        print("FAIL", err)
        return 1
    print("ok: engine dnsapi unix_funcs match vmmate-dnsapi's tables")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
