#!/usr/bin/env python3 -I
"""Writes tests/fuzz_seeds/crypto_verify/: seeds for the crypto_verify fuzz body
(tests/fuzz_bodies/crypto_verify.rs) from the Wycheproof vectors in tests/wycheproof/, in its
encoding: a selector byte, three lengths in 4-byte units, the three parts, then the tail (the
signature). Selector % 3: 0 RSA (n, e, digest; ALGS[sel / 3 % 5]), 1 ECDSA on the input's point
(x, y, digest; P-384 when sel & 8), 2 the fixed NUMS keys (digest, r, s). The RSA seeds verify (the
body's whole PKCS#1 path; tests/fuzz_a64.rs checks it); the ECDSA ones carry valid points and
in-range scalars. Rewrites the directory."""
import hashlib
import json
import os
import shutil

HERE = os.path.dirname(os.path.abspath(__file__))
WP = os.path.join(os.path.dirname(HERE), "wycheproof")
# ALGS = [Md5, Sha1, Sha256, Sha384, Sha512]
RSA_SEL = {"SHA-256": 6, "SHA-384": 9, "SHA-512": 12}
HASH = {"SHA-256": hashlib.sha256, "SHA-384": hashlib.sha384, "SHA-512": hashlib.sha512}


def pad4(b):
    return b"\0" * (-len(b) % 4) + b


def seed(sel, parts, tail):
    assert all(len(p) % 4 == 0 and len(p) // 4 < 256 for p in parts)
    return bytes([sel] + [len(p) // 4 for p in parts]) + b"".join(parts) + tail


def tests(name, want=2):
    """The first valid tests (with a message of whole 4-byte units) of a file's first group."""
    g = json.load(open(os.path.join(WP, name)))["testGroups"][0]
    got = [t for t in g["tests"] if t["result"] == "valid" and len(t["msg"]) % 8 == 0][:want]
    return g, got


def main():
    out = os.path.join(HERE, "crypto_verify")
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)
    seeds = []
    for name in ("rsa_signature_2048_sha256_test.json", "rsa_signature_3072_sha384_test.json",
                 "rsa_signature_4096_sha512_test.json"):
        g, ts = tests(name, 1)
        n = bytes.fromhex(g["publicKey"]["modulus"]).lstrip(b"\0")
        e = pad4(bytes.fromhex(g["publicKey"]["publicExponent"]).lstrip(b"\0"))
        for t in ts:
            h = HASH[g["sha"]](bytes.fromhex(t["msg"])).digest()
            seeds.append(seed(RSA_SEL[g["sha"]], [n, e, h], bytes.fromhex(t["sig"])))
    for name, own, nums in (("ecdsa_secp256r1_sha256_p1363_test.json", 1, 2),
                            ("ecdsa_secp384r1_sha384_p1363_test.json", 10, 11)):
        g, ts = tests(name)
        x, y = (bytes.fromhex(g["publicKey"][k]).lstrip(b"\0") for k in ("wx", "wy"))
        size = g["publicKey"]["keySize"] // 8
        x, y = (b"\0" * (size - len(v)) + v for v in (x, y))
        for t in ts:
            h = HASH[g["sha"]](bytes.fromhex(t["msg"])).digest()
            sig = bytes.fromhex(t["sig"])
            r, s = sig[:len(sig) // 2], sig[len(sig) // 2:]
            # the body verifies (digest, r = tail, s = x) on the input's point
            seeds.append(seed(own, [x, y, h], r))
            seeds.append(seed(nums, [h, r, s], sig))
    for i, s in enumerate(seeds):
        with open(os.path.join(out, "seed-%02d" % i), "wb") as f:
            f.write(s)
    print("%d seeds in %s" % (len(seeds), out))


if __name__ == "__main__":
    main()
