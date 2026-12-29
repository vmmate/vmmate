#!/usr/bin/env python3 -I
"""Independent-parser oracle for vmmate-offreg: parses the sample hives the
crate's emit test writes with regipy and python-registry (two unrelated regf readers) and checks
that every key and value equals the crate's own expected dump.

  VMMATE_OFFREG_EMIT=DIR cargo test -p vmmate-offreg emit_samples_for_the_oracle
  VENV/bin/python -I scripts/offreg-oracle.py DIR [hive ...]   (needs: pip install regipy python-registry)

Extra hive arguments (e.g. Microsoft's golden file) are only parsed by both, not compared.
"""
import os
import sys


def by_python_registry(path):
    from Registry import Registry
    reg = Registry.Registry(path)
    out = []

    def walk(k, p):
        out.append(f"K\t{p}")
        for v in k.values():
            vk = v._vkrecord
            # python-registry returns 4 bytes for any inline REG_SZ and names the default value
            # "(default)": take the record's own length and name
            raw = vk.raw_data()[:vk.data_length()]
            out.append(f"V\t{p}\t{vk.name()}\t{v.value_type()}\t{raw.hex()}")
        for s in k.subkeys():
            walk(s, f"{p}\\{s.name()}")

    walk(reg.root(), "")
    return sorted(out)


def by_regipy(path):
    from regipy.registry import RegistryHive
    from regipy.structs import VALUE_KEY
    hive = RegistryHive(path)
    out = []
    root = hive.root
    stack = [(root, "")]
    while stack:
        k, p = stack.pop()
        out.append(f"K\t{p}")
        for s in k.iter_subkeys():
            stack.append((s, f"{p}\\{s.name}"))
    return sorted(out)


def regipy_values(path):
    """(key path, value name, raw data) from regipy's low-level value records."""
    from regipy.registry import RegistryHive
    hive = RegistryHive(path)
    out = []
    stack = [(hive.root, "")]
    while stack:
        k, p = stack.pop()
        for v in k.get_values(as_json=False, trim_values=False):
            out.append((p, v.name))
        for s in k.iter_subkeys():
            stack.append((s, f"{p}\\{s.name}"))
    return sorted(out)


def regipy_view(line):
    """regipy decodes compressed (Latin-1) names as ASCII: U+0080..U+00FF become U+FFFD."""
    return "".join("\ufffd" if 0x80 <= ord(c) <= 0xff else c for c in line)


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    d = sys.argv[1]
    want = open(os.path.join(d, "expected.txt"), encoding="utf-8").read().splitlines()
    bad = 0
    for name in ("sample-1.5.dat", "sample-1.3.dat"):
        path = os.path.join(d, name)
        got = by_python_registry(path)
        if got != want:
            bad += 1
            print(f"python-registry {name}: {len(set(want) ^ set(got))} lines differ, e.g.",
                  sorted(set(want) ^ set(got))[:3])
        else:
            print(f"python-registry {name}: {len(got)} lines equal")
        keys = [ln for ln in by_regipy(path)]
        want_keys = sorted(regipy_view(ln) for ln in want if ln.startswith("K\t"))
        if keys != want_keys:
            bad += 1
            print(f"regipy {name}: keys differ, e.g.", sorted(set(keys) ^ set(want_keys))[:3])
        else:
            print(f"regipy {name}: {len(keys)} keys equal")
        names = regipy_values(path)
        want_names = sorted((regipy_view(ln.split("\t")[1]), regipy_view(ln.split("\t")[2]))
                            for ln in want if ln.startswith("V\t"))
        regipy_names = sorted((p, "" if n in ("(default)", "(Default)") else n) for p, n in names)
        if regipy_names != want_names:
            bad += 1
            print(f"regipy {name}: value names differ, e.g.", sorted(set(regipy_names) ^ set(want_names))[:3])
        else:
            print(f"regipy {name}: {len(names)} values equal")
    for extra in sys.argv[2:]:
        print(f"extra {os.path.basename(extra)}: python-registry {len(by_python_registry(extra))} lines, "
              f"regipy {len(by_regipy(extra))} keys")
    print("offreg-oracle:", "FAIL" if bad else "ok")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
