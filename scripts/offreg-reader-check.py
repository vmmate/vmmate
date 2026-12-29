#!/usr/bin/env python3
"""Opens vmmate-offreg's test file, and the copies saved for each Windows version, with two
independent open-source readers and compares what they read with what the test file holds.

  VMMATE_OFFREG_EMIT=<dir> cargo test -p vmmate-offreg emit_test_file
  PYTHONPATH=<yarp checkout> python3 scripts/offreg-reader-check.py <dir>/*.dat

Readers: yarp 1.0.33 (https://github.com/msuhanov/yarp, not the PyPI package of that name), run with
no tolerance for minor errors, and python-registry 1.3.1 (PyPI).
"""

import importlib.metadata
import struct
import sys

import yarp
from Registry import Registry as python_registry
from yarp import Registry

# (name, flags without the compressed-name bit, owner, group, allowed SID, access mask)
SYSTEM = "S-1-5-18"
WANT = [
    ("TestRoot", 0x000C, "S-1-5-32-544", SYSTEM, SYSTEM, 0x000F003F),
    ("Empty", 0, SYSTEM, SYSTEM, "S-1-5-32-545", 0x00020019),
]
COMPRESSED_NAME = 0x0020


def sid(b):
    subs = struct.unpack_from(f"<{b[1]}I", b, 8)
    return "-".join(["S", str(b[0]), str(int.from_bytes(b[2:8], "big")), *map(str, subs)])


def security(d):
    owner, group, sacl, dacl = struct.unpack_from("<4I", d, 4)
    assert sacl == 0 and struct.unpack_from("<H", d, dacl + 4)[0] == 1, "one ACE, no SACL"
    mask = struct.unpack_from("<I", d, dacl + 12)[0]
    return sid(d[owner:]), sid(d[group:]), sid(d[dacl + 16 :]), mask


def check_yarp(path):
    with open(path, "rb") as f:
        hive = Registry.RegistryHive(f, tolerate_minor_errors=False)
        hive.walk_everywhere()
        base = hive.registry_file.baseblock
        assert (base.get_major_version(), base.get_minor_version()) == (1, 5)
        root = hive.root_key()
        keys = [root, *root.subkeys()]
        got = [
            (
                k.name(),
                k.key_node.get_flags() & ~COMPRESSED_NAME,
                *security(k.security().descriptor()),
            )
            for k in keys
        ]
        assert got == WANT, got
        assert [(k.subkeys_count(), k.values_count()) for k in keys] == [(1, 0), (0, 0)]


def check_python_registry(path):
    root = python_registry.Registry(path).root()
    subs = root.subkeys()
    assert [root.name(), *(k.name() for k in subs)] == [w[0] for w in WANT]
    assert not root.values() and not subs[0].values() and not subs[0].subkeys()


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    print(f"yarp {yarp.__version__}, python-registry {importlib.metadata.version('python-registry')}")
    for path in sys.argv[1:]:
        check_yarp(path)
        check_python_registry(path)
        print(f"ok {path}")


main()
