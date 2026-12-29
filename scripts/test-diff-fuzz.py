#!/usr/bin/env python3 -I
"""Unit tests for scripts/diff-fuzz.py's driver logic (no engine, no environment): the per-face proof, a probe
dying after its last finished case, the budget inside minimisation, the per-chunk apps lock. The probe side
(dfz.h's handle table) checks itself with `dfz_<t>.exe selftest`, which every Env runs before its first case.

usage: test-diff-fuzz.py   exit 0 when every test passes
"""
import contextlib
import importlib.util
import io
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import types
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
WIC_DATA = os.path.join(HERE, "..", "crates", "vmmate-wic", "tests", "difffuzz_regress")


def read_test_data(name):
    with open(os.path.join(WIC_DATA, name), "rb") as f:
        return f.read()

spec = importlib.util.spec_from_file_location("diff_fuzz", os.path.join(HERE, "diff-fuzz.py"))
df = importlib.util.module_from_spec(spec)
spec.loader.exec_module(df)

T_STATS = {"stats": ["bcrypt"]}
T_LOG = {"stats": [], "proof_log": "x"}


class Proof(unittest.TestCase):
    def test_every_face_must_run_ours(self):
        rust = {"ours/aarch64/bcrypt": [10, 0], "ours/arm64ec/bcrypt": [0, 0],
                "oracle/aarch64/bcrypt": [0, 9], "oracle/arm64ec/bcrypt": [0, 9]}
        _, ok = df.proof_check(T_STATS, rust, ["aarch64", "arm64ec"])
        self.assertFalse(ok, "a face whose set served nothing in Rust passed because another face did")
        rust["ours/arm64ec/bcrypt"] = [3, 0]
        text, ok = df.proof_check(T_STATS, rust, ["aarch64", "arm64ec"])
        self.assertTrue(ok, text)

    def test_oracle_rust_on_one_face_fails(self):
        rust = {"ours/aarch64/bcrypt": [10, 0], "ours/arm64ec/bcrypt": [10, 0],
                "oracle/aarch64/bcrypt": [0, 9], "oracle/arm64ec/bcrypt": [1, 9]}
        self.assertFalse(df.proof_check(T_STATS, rust, ["aarch64", "arm64ec"])[1])

    def test_other_modules_do_not_count(self):
        rust = {"ours/aarch64/bcrypt": [1, 0], "oracle/aarch64/ucrtbase": [500, 0]}
        self.assertTrue(df.proof_check(T_STATS, rust, ["aarch64"])[1])

    def test_log_proof_per_face(self):
        rust = {"ours/aarch64/log": 3, "ours/arm64ec/log": 0}
        self.assertFalse(df.proof_check(T_LOG, rust, ["aarch64", "arm64ec"])[1])
        rust["ours/arm64ec/log"] = 1
        self.assertTrue(df.proof_check(T_LOG, rust, ["aarch64", "arm64ec"])[1])
        rust["oracle/arm64ec/log"] = 1
        self.assertFalse(df.proof_check(T_LOG, rust, ["aarch64", "arm64ec"])[1])


def fake_env(outputs):
    """An Env whose probe returns the given outputs in turn (recording its args)."""
    e = types.SimpleNamespace(exit_crash=[], calls=[])

    def probe(face, arm, args, tag):
        e.calls.append(args)
        return outputs.pop(0), "Unhandled exception: page fault\n  0 0x0000dead in foo"
    e.probe = probe
    e.note_exit_crash = types.MethodType(df.Env.note_exit_crash, e)
    e._parked_hang = types.MethodType(df.Env._parked_hang, e)
    return e


class ExitCrash(unittest.TestCase):
    def test_parse(self):
        res, recs = {}, {}
        self.assertEqual(df.parse("B 1\nC 1 aa\nB 2\nC 2 bb\n", res, recs), (2, True))
        self.assertEqual(df.parse("B 1\nC 1 aa\nB 2\n", {}, {}), (2, False))
        self.assertEqual(df.parse("", {}, {}), (None, False))
        self.assertEqual(res, {1: "aa", 2: "bb"})

    def test_gen_death_after_last_case_keeps_hashes(self):
        e = fake_env(["B 0\nC 0 aa\nB 1\nC 1 bb\nB 2\nC 2 cc\n"])  # all three ran, no "done"
        res, _ = df.Env.run_gen(e, "aarch64", "ours", 1, 0, 3, "t")
        self.assertEqual(res, {0: "aa", 1: "bb", 2: "cc"})
        self.assertEqual(len(e.exit_crash), 1)
        self.assertEqual(e.exit_crash[0][:2], ("ours", "aarch64"))

    def test_gen_death_between_cases_continues(self):
        e = fake_env(["B 0\nC 0 aa\n", "B 1\nC 1 bb\ndone\n"])
        res, _ = df.Env.run_gen(e, "aarch64", "ours", 1, 0, 2, "t")
        self.assertEqual(res, {0: "aa", 1: "bb"})
        self.assertEqual(e.calls[1], ["gen", "1", "1", "1"])
        self.assertEqual(len(e.exit_crash), 1)

    def test_gen_crash_in_a_case_is_the_case(self):
        e = fake_env(["B 0\nC 0 aa\nB 1\n", "B 2\nC 2 cc\ndone\n"])
        res, _ = df.Env.run_gen(e, "aarch64", "ours", 1, 0, 3, "t")
        self.assertEqual(res, {0: "aa", 1: "CRASH", 2: "cc"})
        self.assertEqual(e.exit_crash, [])

    def test_replay_death_after_last_case(self):
        e = fake_env(["B 5\nC 5 aa\nB 9\nC 9 bb\n"])
        e.drive_c = tempfile.mkdtemp()
        res, _ = df.Env.run_cases(e, "aarch64", "oracle", [(5, b"\1"), (9, b"\2")])
        self.assertEqual(res, {5: "aa", 9: "bb"})
        self.assertEqual(len(e.exit_crash), 1)

    def test_classes(self):
        st = {"classes": {}}
        df.record_exit_crashes(st, [("ours", "aarch64", "bt"), ("oracle", "arm64ec", "bt")], "bcrypt")
        self.assertEqual(st["classes"], {"exit-crash-ours": 1, "exit-crash-oracle": 1})
        self.assertEqual(df.open_count(st["classes"]), 1)


class RegressVerdict(unittest.TestCase):
    """An "agree" entry guards a fixed oracle bug: only agreement passes; the other notes keep their rules."""

    def test_agree_entries_need_agreement(self):
        self.assertEqual(df.regress_verdict("agree", "agree crash-oracle aarch64 ..."), ("PASS", True))
        for cls in ("crash-oracle", "exit-crash-oracle", "known:bcrypt-iv-length", "mismatch", "known:crash-both"):
            self.assertEqual(df.regress_verdict(cls, "agree crash-oracle aarch64 ..."), ("FAIL", False), cls)

    def test_both_arms_dying_is_no_agreement(self):
        for a, b in (("CRASH", "CRASH"), ("CRASH-hang", "CRASH-hang"), ("CRASH", "CRASH-hang")):
            cls, _ = df.regress_class("bcrypt", a, b, b"")
            self.assertEqual(cls, "known:crash-both", (a, b))
            self.assertEqual(df.regress_verdict(cls, "agree crash-oracle aarch64"), ("FAIL", False), (a, b))
            self.assertEqual(df.regress_verdict(cls, "known crash-oracle aarch64"), ("KNOWN", True), (a, b))
        self.assertEqual(df.regress_class("bcrypt", "C 1 x", "C 1 x", b""), ("agree", ""))
        self.assertEqual(df.regress_class("bcrypt", "CRASH", "C 1 x", b"")[0], "crash-oracle")

    def test_other_notes(self):
        self.assertEqual(df.regress_verdict("crash-oracle", "known crash-oracle aarch64"), ("ORACLE", True))
        self.assertEqual(df.regress_verdict("known:bcrypt-iv-length", "known x"), ("KNOWN", True))
        self.assertEqual(df.regress_verdict("mismatch", "known x"), ("FAIL", False))
        self.assertEqual(df.regress_verdict("mismatch", "open x"), ("OPEN", True))
        self.assertEqual(df.regress_verdict("agree", "open x"), ("XPASS", True))


class WicGuardClass(unittest.TestCase):
    """known:wic-guard-size-class excuses the guard's refusal at create only for a file in the rule's class, with
    ours' record the oracle's up to the decoder (Linux Wine 9.0 seed 6 case 1454; wic seed 7 case 389)."""

    @staticmethod
    def bmp(w, h, bpp, comp, hdr=40):
        d = hdr.to_bytes(4, "little") + w.to_bytes(4, "little", signed=True) + h.to_bytes(4, "little", signed=True)
        d += (1).to_bytes(2, "little") + bpp.to_bytes(2, "little") + comp.to_bytes(4, "little")
        return b"\0" * 4 + b"BM" + bytes(12) + d.ljust(hdr, b"\0")

    def cls(self, oracle, ours, data, target="wic"):
        return df.classify(target, oracle, ours, data)[0]

    def test_refusal_in_the_class(self):
        o = "init 0;decoder 0;container 0 cdd2197f;bmpc 0;frames 0 1;frame 0;size 0 460973349x16640966;"
        u = "init 0;decoder 80004005;"
        for target in ("wic", "wicg"):
            self.assertEqual(self.cls(o, u, self.bmp(460973349, -16640966, 24, 0), target), "known:wic-guard-size-class")
        self.assertEqual(self.cls("init 0;decoder 88982f60;", u, self.bmp(37, 2147483647, 4, 0)),
                         "known:wic-guard-size-class")

    def test_no_frame_or_small_frame_is_a_finding(self):
        o, u = "init 0;decoder 0;container 0 cdd2197f;", "init 0;decoder 80004005;"
        self.assertEqual(self.cls(o, u, self.bmp(-636026880, 3, 58356, 443251276)), "mismatch")
        self.assertEqual(self.cls(o, u, self.bmp(-16, 2, 32, 0, hdr=41)), "mismatch")
        self.assertEqual(self.cls(o, u, self.bmp(37, 23, 24, 0)), "mismatch")

    def test_other_differences_are_not_excused(self):
        data = self.bmp(460973349, 2, 24, 0)
        self.assertEqual(self.cls("init 1;decoder 0;", "init 0;decoder 80004005;", data), "mismatch")
        self.assertEqual(self.cls("init 0;decoder 0;", "init 0;decoder 88982f60;", data), "mismatch")
        self.assertEqual(self.cls("init 0;decoder 80004005;container 0 x;", "init 0;decoder 80004005;", data), "mismatch")

    def test_the_oracle_s_answer_after_the_decoder_counts(self):
        """No decoder item in the oracle's record, or Wine copying the whole frame, is a
        mismatch even for a file in the class."""
        data, u = self.bmp(460973349, 2, 24, 0), "init 0;decoder 80004005;"
        self.assertEqual(self.cls("init 0;", u, data), "mismatch")
        whole = "init 0;decoder 0;container 0 cdd2197f;frame 0;size 0 460973349x2;conv copy 0,0 460973349x2 b24 s1 n1 = 0;"
        self.assertEqual(self.cls(whole, u, data), "mismatch")
        self.assertEqual(self.cls(whole.replace("= 0;", "= 80070057;"), u, data), "known:wic-guard-size-class")

    def test_ico_entries(self):
        def ico(*imgs):
            f, off = bytearray(b"\0\0\1\0" + len(imgs).to_bytes(2, "little")), 6 + 16 * len(imgs)
            for img in imgs:
                f += bytes(8) + len(img).to_bytes(4, "little") + off.to_bytes(4, "little")
                off += len(img)
            return b"\0" * 4 + bytes(f) + b"".join(imgs)
        ok = self.bmp(16, 32, 32, 0)[18:]
        wrap = self.bmp(-16, 4, 1, 0)[18:]
        png = b"\x89PNG\r\n\x1a\n" + bytes(8) + (1 << 16).to_bytes(4, "big") + (1 << 14).to_bytes(4, "big")
        o, u = "init 0;decoder 0;container 0 b2363baa;", "init 0;decoder 80004005;"
        self.assertEqual(self.cls(o, u, ico(ok, wrap)), "known:wic-guard-size-class")
        self.assertEqual(self.cls(o, u, ico(ok, png)), "known:wic-guard-size-class")
        self.assertEqual(self.cls(o, u, ico(ok, ok)), "mismatch")


class BcryptRules(unittest.TestCase):
    """The bcrypt known rules explain only the documented differences, and each rejects a wrong answer of ours."""

    def cls(self, oracle, ours):
        return df.classify("bcrypt", ";".join(oracle) + ";", ";".join(ours) + ";")[0]

    @staticmethod
    def buf(name, size, data):
        data = data + b"\xcd" * (size - len(data))
        chg = sum(1 for c in data if c != 0xcd)
        return f"{name}[{size}] chg={chg}{{}} #{df._fnv(data):016x}"

    def test_iv_length(self):
        o = ["enc h3 mCBC in 48 iv 15 out 65 fl 0 auth 0 v0 n0 t0 = 0 got=30", "out[65] chg=48{0-47} #a",
             "iv[15] chg=15 #b"]
        u = ["enc h3 mCBC in 48 iv 15 out 65 fl 0 auth 0 v0 n0 t0 = c000000d got=30", "out[65] chg=0{} #c",
             "iv[15] chg=15 #d"]
        self.assertEqual(self.cls(o, u), "known:bcrypt-crypt-buffers+bcrypt-iv-length")
        # a 16-byte IV is the block length: any difference there is a finding
        self.assertEqual(self.cls([o[0].replace("iv 15", "iv 16")], [u[0].replace("iv 15", "iv 16")]), "mismatch")
        # a GCM or unknown-mode key does not read the IV: not this rule
        for m in ("mGCM", "m-", "mECB"):
            self.assertEqual(self.cls([o[0].replace("mCBC", m)], [u[0].replace("mCBC", m)]), "mismatch")
        # ours wrong: a success, another status, or no *pcbResult
        for bad in (" = 0 got=30", " = c0000206 got=30", " = c000000d got=cccccccc"):
            self.assertEqual(self.cls([o[0]], [u[0].replace(" = c000000d got=30", bad)]), "mismatch")
        # the buffers of an agreeing call are compared
        self.assertEqual(self.cls([o[0].replace(" = 0 ", " = c000000d "), o[1]], [u[0], u[1]]), "mismatch")

    def test_auth_info_version(self):
        o = ["enc h3 mGCM in 47 iv-null 0 out 63 fl 0 auth 1 v141 n12 t15 = 0 got=2f"]
        u = ["enc h3 mGCM in 47 iv-null 0 out 63 fl 0 auth 1 v141 n12 t15 = c000000d got=cccccccc"]
        self.assertEqual(self.cls(o, u), "known:bcrypt-auth-info-version")
        self.assertEqual(self.cls([o[0].replace(" v141 ", " v1 ")], [u[0].replace(" v141 ", " v1 ")]), "mismatch")
        self.assertEqual(self.cls([o[0].replace("mGCM", "mCBC")], [u[0].replace("mGCM", "mCBC")]), "mismatch")
        self.assertEqual(self.cls(o, [u[0].replace("got=cccccccc", "got=2f")]), "mismatch")  # ours wrote first

    def test_export_asym(self):
        o = ["export h3 RSAPUBLICBLOB 0 = c0000008 got=cccccccc"]
        self.assertEqual(self.cls(o, [o[0].replace("c0000008", "c00000bb")]), "known:bcrypt-export-asym")
        self.assertEqual(self.cls(o, [o[0].replace("c0000008", "c0000002")]), "mismatch")
        self.assertEqual(self.cls(o, [o[0].replace("c0000008 got=cccccccc", "c00000bb got=10")]), "mismatch")
        n = ["export h3 NoSuchBlob 0 = c0000008 got=cccccccc"]
        self.assertEqual(self.cls(n, [n[0].replace("c0000008", "c00000bb")]), "mismatch")

    def test_key_strength(self):
        k, g = "symkey 0 alg h2 sec 24 obj 0 = 0 h3", "getprop h3 KeyStrength 138 = 0 got=4"
        wine = self.buf("prop", 138, (128).to_bytes(4, "little"))
        ours = self.buf("prop", 138, (192).to_bytes(4, "little"))
        self.assertEqual(self.cls([k, g, wine], [k, g, ours]), "known:bcrypt-key-strength")
        # ours wrong: 256 for a 24-byte key
        self.assertEqual(self.cls([k, g, wine], [k, g, self.buf("prop", 138, (256).to_bytes(4, "little"))]),
                         "mismatch")
        p = "genpair 1 alg h2 512 = 0 h3"  # an asymmetric key's strength is compared
        self.assertEqual(self.cls([p, g, wine], [p, g, ours]), "mismatch")

    def test_gcm_wipe(self):
        d = "dec h3 mGCM in 3 iv 0 out 64 fl 0 auth 1 v1 n12 t15 = c000a002 got=3"
        wine = self.buf("out", 64, b"abc")
        self.assertEqual(self.cls([d, wine], [d, self.buf("out", 64, b"\0\0\0")]), "known:bcrypt-gcm-wipe")
        # ours wrong: plaintext left (a leak), a partial wipe, or the wipe on a call that succeeded
        self.assertEqual(self.cls([d, wine], [d, self.buf("out", 64, b"abd")]), "mismatch")
        self.assertEqual(self.cls([d, wine], [d, self.buf("out", 64, b"\0\0c")]), "mismatch")
        ok = d.replace("c000a002", "0")
        self.assertEqual(self.cls([ok, wine], [ok, self.buf("out", 64, b"\0\0\0")]), "mismatch")

    def test_bad_padding_wipe(self):
        d = "dec h3 mECB in 32 iv-null 0 out 64 fl 1 auth 0 v0 n0 t0 = c0000001 got=20"
        wine = self.buf("out", 64, b"p" * 16)
        self.assertEqual(self.cls([d, wine], [d, self.buf("out", 64, b"\0" * 16)]), "known:bcrypt-bad-padding-wipe")
        # ours wrong: the body left, or the last block written too
        self.assertEqual(self.cls([d, wine], [d, self.buf("out", 64, b"q" * 16)]), "mismatch")
        self.assertEqual(self.cls([d, wine], [d, self.buf("out", 64, b"\0" * 17)]), "mismatch")
        ok = d.replace("c0000001", "0")
        self.assertEqual(self.cls([ok, wine], [ok, self.buf("out", 64, b"\0" * 16)]), "mismatch")

    def test_hmac_secret(self):
        h = "nohmac hash 0 alg h1 obj 0 sec 16 fl 0"
        self.assertEqual(self.cls([h + " = 0"], [h + " = c000000d"]), "known:bcrypt-hmac-secret")
        a = "nohmac hash 0 alg h2 obj 0 sec 16 fl 20"  # a non-hash provider: older Wine's NOT_IMPLEMENTED
        self.assertEqual(self.cls([a + " = c0000002"], [a + " = c000000d"]), "known:bcrypt-hmac-secret")
        # ours wrong: a success, another status; a call without the mark is compared
        self.assertEqual(self.cls([h + " = c000000d"], [h + " = 0"]), "mismatch")
        self.assertEqual(self.cls([h + " = 0"], [h + " = c0000008"]), "mismatch")
        p = h[len("nohmac "):] + " = 0 h3"
        self.assertEqual(self.cls([p], [p.replace(" = 0 h3", " = c000000d h0")]), "mismatch")
        b = "nohmac bhash h1 sec 16 in 64 out 32"
        wine, ours = self.buf("digest", 32, b"d" * 32), self.buf("digest", 32, b"")
        self.assertEqual(self.cls([b + " = 0", wine], [b + " = c000000d", ours]), "known:bcrypt-hmac-secret")
        # ours wrote the digest anyway: a finding
        self.assertEqual(self.cls([b + " = 0", wine], [b + " = c000000d", self.buf("digest", 32, b"e")]), "mismatch")
        # a digest after an unmarked one-shot is compared
        u = "bhash h1 sec 16 in 64 out 32"
        self.assertEqual(self.cls([u + " = 0", wine], [u + " = c000000d", ours]), "mismatch")

    def test_finished_hash(self):
        mk, f, c = "ensure hash 8 = 0 h3", "finish h3 32 = 0", "capi h3 h0 31 = 0"
        self.assertEqual(self.cls([mk, f, "digest[32] #x", c, "key[31] #a"], [mk, f, "digest[32] #x", c, "key[31] #b"]),
                         "known:bcrypt-finished-hash")
        self.assertEqual(self.cls([mk, c, "key[31] #a"], [mk, c, "key[31] #b"]), "mismatch")  # first use
        r = "hash 0 alg h1 obj 0 sec 16 fl 20 = 0 h3"  # reusable: defined after a finish
        self.assertEqual(self.cls([r, f, "digest[32] #x", c, "key[31] #a"], [r, f, "digest[32] #x", c, "key[31] #b"]),
                         "mismatch")
        c1 = "capi h3 h0 1 = 0"  # a derivation spends the hash: Windows refuses the next call (bcrypt-spent-hash)
        self.assertEqual(self.cls([mk, c1, "key[1] #k", c, "key[31] #a"], [mk, c1, "key[1] #k", c, "key[31] #b"]),
                         "mismatch")
        for op in ("open 1 SHA256 20 = 0 h2", "open 1 SHA256 ff0028 = 0 h2"):  # reusable provider (bit 0x20)
            h = "hash 0 alg h2 obj 0 sec 16 fl 0 = 0 h3"
            self.assertEqual(self.cls([op, h, f, "digest[32] #x", c, "key[31] #a"],
                                      [op, h, f, "digest[32] #x", c, "key[31] #b"]), "mismatch")
        op = "open 0 SHA256 20 = 0 h2"  # ensure hash on a reusable slot-0 provider
        self.assertEqual(self.cls([op, mk, f, "digest[32] #x", c, "key[31] #a"],
                                  [op, mk, f, "digest[32] #x", c, "key[31] #b"]), "mismatch")
        h = "hash 0 alg h2 obj 0 sec 16 fl 0 = 0 h3"
        self.assertEqual(self.cls(["open 1 SHA256 8 = 0 h2", h, f, "digest[32] #x", c, "key[31] #a"],
                                  ["open 1 SHA256 8 = 0 h2", h, f, "digest[32] #x", c, "key[31] #b"]),
                         "known:bcrypt-finished-hash")
        dt = "data h3 64 = 0"  # finish, data, finish: still finished (BC3: seed 1 case 4766, seed 2 case 12317)
        self.assertEqual(self.cls([mk, f, "digest[32] #x", dt, c, "key[31] #a"],
                                  [mk, f, "digest[32] #x", dt, c, "key[31] #b"]), "known:bcrypt-finished-hash")
        self.assertEqual(self.cls([mk, f, "digest[32] #x", dt, f, "digest[32] #a"],
                                  [mk, f, "digest[32] #x", dt, f, "digest[32] #b"]), "known:bcrypt-finished-hash")
        self.assertEqual(self.cls([r, f, "digest[32] #x", dt, c, "key[31] #a"],
                                  [r, f, "digest[32] #x", dt, c, "key[31] #b"]), "mismatch")  # reusable

    def test_spent_hash(self):
        """BC3: after BCryptDeriveKeyCapi a non-reusable hash answers STATUS_INVALID_HANDLE (Wine's
        test_DeriveKeyCapi, todo_wine); ours must refuse and write nothing."""
        mk, c1 = "ensure hash 8 = 0 h3", "capi h3 h0 1 = 0"
        pre = [mk, c1, "key[1] #k"]
        unwritten = self.buf("key", 31, b"")
        for call in ("data h3 64 = 0", "capi h3 h0 31 = 0", "finish h3 32 = 0"):
            refused = call[:-1] + "c0000008"
            item = unwritten if call.startswith("capi") else self.buf("digest", 32, b"")
            wine = "key[31] #w" if call.startswith("capi") else "digest[32] #w"
            if call.startswith("data"):
                self.assertEqual(self.cls(pre + [call], pre + [refused]), "known:bcrypt-spent-hash")
            else:
                self.assertEqual(self.cls(pre + [call, wine], pre + [refused, item]), "known:bcrypt-spent-hash")
                # ours wrote the buffer anyway, or answered success: a finding
                self.assertEqual(self.cls(pre + [call, wine], pre + [refused, wine + "x"]), "mismatch")
            self.assertEqual(self.cls(pre + [call], pre + [call[:-1] + "c000000d"]), "mismatch")
        # data after the derivation does not make it usable again (seed 2 case 8071, seed 3 case 13238)
        d, d8 = "data h3 1 = 0", "data h3 1 = c0000008"
        self.assertEqual(self.cls(pre + [d, "capi h3 h0 31 = 0", "key[31] #w"],
                                  pre + [d8, "capi h3 h0 31 = c0000008", unwritten]), "known:bcrypt-spent-hash")
        # a reusable hash or a live one is not spent
        r = "hash 0 alg h1 obj 0 sec 16 fl 20 = 0 h3"
        self.assertEqual(self.cls([r, c1, "key[1] #k", d], [r, c1, "key[1] #k", d8]), "mismatch")
        self.assertEqual(self.cls([mk, d], [mk, d8]), "mismatch")
        # a duplicate of a spent hash is spent
        dup = "duphash h3 obj 0 = 0 h4"
        self.assertEqual(self.cls(pre + [dup, "data h4 2 = 0"], pre + [dup, "data h4 2 = c0000008"]),
                         "known:bcrypt-spent-hash")

    def test_gcm_empty_nonce(self):
        """BC3 r4 (seed 1 case 15084): AES-256-GCM decrypt with cbNonce 0: the oracle runs with no IV (c000a002, output
        written), ours refuses (c000000d) and must leave the output unwritten."""
        k = "ensure key 32 = 0 h3"
        call = "dec h3 mGCM in 33 iv-null 0 out 50 fl 0 auth 1 v1 n0 t16"
        o, u = call + " = c000a002 got=21", call + " = c000000d got=21"
        wo, uo = "out[50] chg=33{0-32} #a", "out[50] chg=0{} #b"
        self.assertEqual(self.cls([k, o, wo], [k, u, uo]), "known:bcrypt-crypt-buffers+bcrypt-gcm-empty-nonce")
        self.assertEqual(self.cls([k, o, wo], [k, u, "out[50] chg=33{0-32} #c"]), "mismatch")
        self.assertEqual(self.cls([k, o], [k, call + " = 0 got=21"]), "mismatch")
        n12 = call.replace(" n0 ", " n12 ")
        self.assertEqual(self.cls([k, n12 + " = c000a002 got=21"], [k, n12 + " = c000000d got=21"]), "mismatch")
        # encrypt: the oracle succeeds and writes the tag; ours' tag and iv must be unwritten too (REV-bc3k LOW 4, 5)
        enc = call.replace("dec ", "enc ")
        eo, eu = enc + " = 0 got=21", enc + " = c000000d got=21"
        wt, ut = "tag[16] chg=16{0-15} #a", "tag[16] chg=0{} #b"
        self.assertEqual(self.cls([k, eo, wo, wt], [k, eu, uo, ut]), "known:bcrypt-crypt-buffers+bcrypt-gcm-empty-nonce")
        self.assertEqual(self.cls([k, eo, wo, wt], [k, eu, uo, "tag[16] chg=16{0-15} #c"]), "mismatch")
        wi, ui = "iv[16] chg=16{0-15} #a", "iv[16] chg=0{} #b"
        self.assertEqual(self.cls([k, eo, wi], [k, eu, ui]), "known:bcrypt-crypt-buffers+bcrypt-gcm-empty-nonce")
        self.assertEqual(self.cls([k, eo, wi], [k, eu, "iv[16] chg=16{0-15} #c"]), "mismatch")

    def test_gcm_aes192_empty_nonce(self):
        """BC3 (seed 1 case 11062): AES-192-GCM with cbNonce 0: the oracle refuses the key size (c00000bb), ours the
        empty nonce (c000000d, SP 800-38D needs an IV); a success of ours there is a finding."""
        k = "ensure key 24 = 0 h3"
        call = "dec h3 mGCM in 0 iv-null 0 out 16 fl 0 auth 1 v1 n0 t16"
        o, u = call + " = c00000bb got=0", call + " = c000000d got=0"
        self.assertEqual(self.cls([k, o], [k, u]), "known:bcrypt-gcm-aes192")
        self.assertEqual(self.cls([k, o], [k, call + " = 0 got=0"]), "mismatch")
        # ours refused: its output and tag must be unwritten, or the item is a finding
        c16 = "dec h3 mGCM in 16 iv-null 0 out 16 fl 0 auth 1 v1 n0 t16"
        o16, u16 = c16 + " = c00000bb got=10", c16 + " = c000000d got=10"
        wo, wt = "out[16] chg=16{0-15} #a", "tag[16] chg=16{0-15} #b"
        un, ut = "out[16] chg=0{} #c", "tag[16] chg=0{} #d"
        self.assertEqual(self.cls([k, o16, wo, wt], [k, u16, un, ut]),
                         "known:bcrypt-crypt-buffers+bcrypt-gcm-aes192")
        self.assertEqual(self.cls([k, o16, wo, wt], [k, u16, "out[16] chg=16{0-15} #e", ut]), "mismatch")
        self.assertEqual(self.cls([k, o16, wo, wt], [k, u16, un, "tag[16] chg=16{0-15} #f"]), "mismatch")
        n12 = call.replace(" n0 ", " n12 ")
        self.assertEqual(self.cls([k, n12 + " = c00000bb got=0"], [k, n12 + " = c000000d got=0"]), "mismatch")
        self.assertEqual(self.cls([k.replace(" 24 ", " 16 "), o], [k.replace(" 24 ", " 16 "), u]), "mismatch")


class WicRules(unittest.TestCase):
    """The WIC rules of block F1 explain only the documented differences, and each rejects a wrong answer of ours."""

    BMP = ["init 0", "decoder 0", "container 0 cdd2197f", "frames 0 1", "frame 0", "size 0 37x23"]

    def cls(self, oracle, ours, data=None):
        return df.classify("wic", ";".join(oracle) + ";", ";".join(ours) + ";", data)[0]

    def conv(self, fmt, copy_o, copy_u, head=None):
        h = (head or self.BMP) + [f"format 0 {fmt}", "res 0 72.01 72.01", "convinit 2 0"]
        tail = ["conv px -", "conv tail 0"]
        return h + [copy_o] + tail, h + [copy_u] + tail

    def test_conv_source_error(self):
        c = "conv copy 0,0 37x23 b24 s111 n2553 = "
        eof = self.BMP[:3] + ["bmpc 0", "bmpeof 1"] + self.BMP[3:]
        for hr in ("80004005", "80070057"):
            self.assertEqual(self.cls(*self.conv("ff353d02", c + "88982f81", c + hr, eof)),
                             "known:wic-conv-source-error")
        sub = "conv copy 16,0 5x3 b24 s15 n45 = "
        self.assertEqual(self.cls(*self.conv("ff353d02", sub + "88982f81", sub + "80004005")),
                         "known:wic-conv-source-error")
        # E_INVALIDARG (ours' converter maps its own failures to it) only when the pixels run past the end of
        # the file (Wine's decoder serves the frame): a complete file, or no bmpeof item, is a finding
        whole = self.BMP[:3] + ["bmpc 0", "bmpeof 0"] + self.BMP[3:]
        for head in (whole, self.BMP):
            self.assertEqual(self.cls(*self.conv("ff353d02", c + "88982f81", c + "80070057", head)), "mismatch")
        self.assertEqual(self.cls(*self.conv("ff353d02", c + "88982f81", c + "80004005", whole)),
                         "known:wic-conv-source-error")
        # a rectangle outside the frame (seed-2 case 353: height 0, row 0 copied): E_INVALIDARG is explained
        # without bmpeof; inside the frame, or with the arms' sizes differing, it stays a finding
        zero = self.BMP[:3] + ["bmpc 0", "bmpeof 0", "frames 0 1", "frame 0", "size 0 16777253x0"]
        out = "conv copy 80,0 2x1 b24 s12 n12 = "
        self.assertEqual(self.cls(*self.conv("ff3548e7", out + "88982f81", out + "80070057", zero)),
                         "known:wic-conv-source-error")
        right = "conv copy 36,0 2x1 b24 s12 n12 = "
        self.assertEqual(self.cls(*self.conv("ff353d02", right + "88982f81", right + "80070057", whole)),
                         "known:wic-conv-source-error")
        inside = "conv copy 35,0 2x1 b24 s12 n12 = "
        self.assertEqual(self.cls(*self.conv("ff353d02", inside + "88982f81", inside + "80070057", whole)), "mismatch")
        o, u = self.conv("ff353d02", right + "88982f81", right + "80070057", whole)
        u = [s.replace("size 0 37x23", "size 0 40x23") for s in u]
        self.assertEqual(self.cls(o, u), "mismatch")
        # ours wrong: another error, or E_INVALIDARG on a call whose stride is too small (ours' own check)
        for hr in ("88982f60", "8007000e", "80070057"):
            bad = "conv copy 0,0 37x23 b24 s110 n2553 = " if hr == "80070057" else c
            self.assertEqual(self.cls(*self.conv("ff353d02", bad + "88982f81", bad + hr, eof)), "mismatch")
        # not a BMP (ours' own decoder), not 24bppBGR, not Wine's missing path: findings
        png = ["init 0", "decoder 0", "container 0 1b7cfaf4", "frames 0 1", "frame 0", "size 0 37x23"]
        self.assertEqual(self.cls(*self.conv("ff353d02", c + "88982f81", c + "80004005", png)), "mismatch")
        # a rectangle outside the frame is explained for any container (BP4d seed 74 case 3733: a GIF frame Wine
        # reports as 0x23, copied at 0,22 1x1 from 8bppIndexed); E_FAIL there, or E_INVALIDARG inside, is a finding
        gif = ["init 0", "decoder 0", "container 0 871a05c7", "frames 0 1", "frame 0", "size 0 0x23"]
        row22 = "conv copy 0,22 1x1 b24 s9 n9 = "
        self.assertEqual(self.cls(*self.conv("ff354068", row22 + "88982f81", row22 + "80070057", gif)),
                         "known:wic-conv-source-error")
        self.assertEqual(self.cls(*self.conv("ff354068", row22 + "88982f81", row22 + "80004005", gif)), "mismatch")
        gif37 = gif[:-1] + ["size 0 37x23"]
        self.assertEqual(self.cls(*self.conv("ff354068", row22 + "88982f81", row22 + "80070057", gif37)), "mismatch")
        c32 = "conv copy 0,0 37x23 b32 s148 n3404 = "
        self.assertEqual(self.cls(*self.conv("ff353d02", c32 + "88982f81", c32 + "80004005")), "mismatch")
        self.assertEqual(self.cls(*self.conv("ff353d02", c + "80004005", c + "80070057")), "mismatch")
        # the px item after a copy both arms made is compared
        o, u = self.conv("ff353d02", c + "0", c + "0")
        o[-2], u[-2] = "conv px #1 g=1", "conv px #2 g=1"
        self.assertEqual(self.cls(o, u), "mismatch")

    def test_bmp_rle_uninit(self):
        c = "conv copy 0,0 37x23 b24 s117 n2690 = 0"
        head = self.BMP[:3] + ["bmpc 1"] + self.BMP[3:]
        o, u = self.conv("ff353636", c, c, head)
        o[-2], u[-2] = "conv px #1454 g=70,72", "conv px #042d g=78,69"
        # seed 6 case 983: deltas and end-of-line codes skip 74 pixels Wine never writes
        skips = b"\0\0\0\0" + read_test_data("bmp-rle8-s6-983.bmp")
        self.assertEqual(self.cls(o, u, skips), "known:wic-bmp-rle-uninit")
        rle4 = [[x.replace("bmpc 1", "bmpc 2") for x in r] for r in (o, u)]
        self.assertEqual(self.cls(*rle4, skips), "known:wic-bmp-rle-uninit")
        # an uncompressed or bitfields BMP is ours' decoder: its pixels are compared
        for comp in ("bmpc 0", "bmpc 3"):
            self.assertEqual(self.cls(*[[x.replace("bmpc 1", comp) for x in r] for r in (o, u)], skips), "mismatch")
        # an RLE file Wine writes whole, or no case bytes: compared (ours decodes RLE under VMMATE_WIC2)
        whole = bytearray(skips)
        whole[4 + 1078:] = bytes([37, 1, 0, 0] * 23 + [0, 1])
        self.assertEqual(self.cls(o, u, bytes(whole)), "mismatch")
        self.assertEqual(self.cls(o, u), "mismatch")
        # an index past ClrUsed (Wine's stack palette) is unwritten too
        past = bytearray(whole)
        past[4 + 46:4 + 50] = (4).to_bytes(4, "little")
        past[4 + 1078 + 1] = 9
        self.assertEqual(self.cls(o, u, bytes(past)), "known:wic-bmp-rle-uninit")
        # the copies must be the same call and succeed on both arms
        o2, u2 = list(o), list(u)
        u2[-3] = c.replace("= 0", "= 80004005")
        u2[-2] = "conv px -"
        self.assertEqual(self.cls(o2, u2, skips), "mismatch")

    def test_ico_pal_uninit(self):
        # seed 6 case 17925: an 8-bit ICO entry with ClrUsed 16 and indices up to 252 (Wine's converter reads its
        # stack colors[] there)
        data = bytes.fromhex("50fd3087") + read_test_data("ico-s6-17925.ico")
        head = ["init 0", "decoder 0", "container 0 b2363baa", "frames 0 3", "frame 0", "size 0 16x16",
                "format 0 ff3537e9", "res 0 96.00 96.00", "convinit 0 0", "conv copy 0,0 16x16 b32 s64 n1024 = 0"]
        o, u = head + ["conv px #1 g=1", "conv tail 0"], head + ["conv px #2 g=2", "conv tail 0"]
        self.assertEqual(self.cls(o, u, data), "known:wic-ico-pal-uninit")
        # every index inside the palette: compared
        clean = bytearray(data)
        for k in range(256):
            clean[4 + 54 + 104 + k] &= 15
        self.assertEqual(self.cls(o, u, bytes(clean)), "mismatch")
        self.assertEqual(self.cls(o, u), "mismatch")
        # the copies must be the same call and succeed
        u2 = list(u)
        u2[-3] = "conv copy 0,0 16x16 b32 s64 n1024 = 80004005"
        self.assertEqual(self.cls(o, u2, data), "mismatch")

    def test_wic2_target_is_wic_with_the_switch(self):
        w, w2 = df.TARGETS["wic"], df.TARGETS["wic2"]
        self.assertEqual(w2["ours"], {"VMMATE_WIC": "1", "VMMATE_WIC2": "1"})
        # the module serves a process only when VMMATE_WIC=1 reaches it
        self.assertEqual(w["ours"], {"VMMATE_WIC": "1"})
        self.assertEqual((w["module_level"], w2["module_level"]), ("full", "full+wic2"))
        own = ("ours", "ours_reaches_wine", "known_input", "level", "module_level")
        self.assertEqual({k: v for k, v in w2.items() if k not in own}, {k: v for k, v in w.items() if k not in own})
        self.assertIn("VMMATE_WIC2", w2["level"])
        self.assertTrue(w["ours_reaches_wine"] and not w2["ours_reaches_wine"])
        # wic2 claims no known_input: ours decodes these containers itself, and the forwarded
        # remainder's layouts are not modelled, so a Wine bug on them is an open class, not excused
        self.assertEqual(w2["known_input"], [])
        self.assertTrue(w["known_input"])

    def test_wicg_target_is_wic_at_the_guard_level(self):
        w, g = df.TARGETS["wic"], df.TARGETS["wicg"]
        self.assertEqual(g["ours"], {"VMMATE_WIC_GUARD": "1"})
        self.assertIn("VMMATE_WIC_GUARD", g["pass_env"])
        self.assertNotIn("VMMATE_WIC_GUARD", w["pass_env"])  # a full-module run cannot pick the level up
        self.assertTrue(g["level"].startswith("guard-only") and w["level"].startswith("full"))
        self.assertEqual(g["module_level"], "guard-only")
        same = ("ours", "level", "pass_env", "module_level")
        self.assertEqual({k: v for k, v in g.items() if k not in same}, {k: v for k, v in w.items() if k not in same})

    def test_gif_lastpixel_uninit(self):
        def gif(w):
            # one image, LZW minimum code size 2: clear, index 0, EOF (3-bit codes 4, 0, 5)
            return (b"GIF89a" + w.to_bytes(2, "little") + b"\x01\x00\x80\x00\x00" + b"\0\0\0\xff\xff\xff"
                    + b"\x2c\0\0\0\0" + w.to_bytes(2, "little") + b"\x01\x00\x00\x02\x02\x44\x01\x00\x3b")
        head = ["init 0", "decoder 0", "container 0 871a05c7", "frames 0 1", "frame 0", "size 0 2x1",
                "format 0 ff354068", "res 0 96.00 96.00", "convinit 1 0", "conv copy 0,0 2x1 b32 s8 n8 = 0"]
        o, u = head + ["conv px #1 g=1", "conv tail 0"], head + ["conv px #2 g=2", "conv tail 0"]
        # 2x1: the EOF code arrives after one pixel, the last is never written
        self.assertIs(df._wic_gif_last_unwritten(b"\0\0\0\0" + gif(2)), True)
        self.assertEqual(self.cls(o, u, b"\0\0\0\0" + gif(2)), "known:wic-gif-lastpixel-uninit")
        # 1x1: every pixel written (the EOF code is never read), compared
        self.assertIs(df._wic_gif_last_unwritten(b"\0\0\0\0" + gif(1)), False)
        self.assertEqual(self.cls(o, u, b"\0\0\0\0" + gif(1)), "mismatch")
        # seed 6 case 1632 (arm64ec): 37x23, its EOF code one pixel early
        self.assertIs(df._wic_gif_last_unwritten(bytes.fromhex("b64c6aed") + read_test_data("gif-s6-1632.gif")), True)


class WicSmallCopies(unittest.TestCase):
    """A copy under 16 bytes records each byte as its own run (dfz_wic.c), so wic-jpeg-lossy judges it byte by
    byte; before, such copies had an empty g= and stayed open (seed-2 cases 766 and 1310)."""

    HEAD = WicRules.BMP[:2] + ["container 0 c814ee75"] + WicRules.BMP[3:] + ["format 0 ff3532d0",
                                                                             "res 0 96.00 96.00"]
    C = "native copy 7,16 1x1 b24 s7 n6 = 0"

    def cls(self, go, gu, c=None):
        o = self.HEAD + [c or self.C, "native px #1 g=" + go, "native tail 0"]
        u = self.HEAD + [c or self.C, "native px #2 g=" + gu, "native tail 0"]
        return df.classify("wic", ";".join(o) + ";", ";".join(u) + ";")[0]

    def test_bytes_within_4_are_lossy(self):
        self.assertEqual(self.cls("22,215,158,205,205,205", "18,216,158,205,205,205"), "known:wic-jpeg-lossy")

    def test_must_not_hide(self):
        # one byte 5 off, a padding byte ours wrote, a byte missing, or no values (an old probe): open
        self.assertEqual(self.cls("22,215,158,205,205,205", "17,216,158,205,205,205"), "mismatch")
        self.assertEqual(self.cls("22,215,158,205,205,205", "22,215,158,0,205,205"), "mismatch")
        self.assertEqual(self.cls("22,215,158,205,205,205", "22,215,158,205,205"), "mismatch")
        self.assertEqual(self.cls("", ""), "mismatch")
        # not a JPEG: compared exactly
        o = [x.replace("c814ee75", "1b7cfaf4") for x in self.HEAD]
        self.assertEqual(df.classify("wic", ";".join(o + [self.C, "native px #1 g=1,2,3", "native tail 0"]) + ";",
                                     ";".join(o + [self.C, "native px #2 g=1,2,4", "native tail 0"]) + ";")[0],
                         "mismatch")

    def test_reference_runs_per_byte(self):
        img = (2, 3, bytes([10, 20, 30, 40, 50, 60]))
        m = df._WIC_COPY.match("native copy 1,0 1x1 b24 s7 n6 = 0")
        self.assertEqual(df._wic_ref_means(img, "native", None, m), [60, 50, 40, 0xcd, 0xcd, 0xcd])
        empty = df._WIC_COPY.match("native copy 0,0 1x1 b24 s3 n0 = 0")
        self.assertIsNone(df._wic_ref_means(img, "native", None, empty))


class SummaryLevel(unittest.TestCase):
    """The OURS line names the level the module wrote on each face, and a finished run whose ours
    arm wrote none, or another level, fails."""

    def finish(self, target, levels, status="done", faces=("aarch64", "arm64ec")):
        import contextlib, io, tempfile
        st = {"classes": {}, "findings": [], "cursor": {f: 1 for f in faces}, "execs": 1, "agree": 1,
              "levels": levels}
        out = io.StringIO()
        with contextlib.redirect_stdout(out), self.assertRaises(SystemExit) as ex:
            df.finish(target, st, tempfile.gettempdir(), status, 6, list(faces), 1, "proof")
        line = next(l for l in out.getvalue().splitlines() if l.startswith("DIFF-FUZZ OURS"))
        return ex.exception.code, line

    def test_summary_names_the_observed_level(self):
        for target, name, env in (("wicg", "guard-only", "ours_env=VMMATE_WIC_GUARD=1"),
                                  ("wic", "full", "ours_env=VMMATE_WIC=1"),
                                  ("wic2", "full+wic2", "ours_env=VMMATE_WIC=1,VMMATE_WIC2=1")):
            code, line = self.finish(target, {"ours/aarch64": [name], "ours/arm64ec": [name],
                                              "oracle/aarch64": ["wine (VMMATE_WINDOWSCODECS_WINE)"]})
            self.assertEqual(code, 0, line)
            self.assertIn(env, line)
            self.assertIn(f"observed=aarch64:{name};arm64ec:{name}", line)

    def test_a_missing_or_other_level_fails_a_finished_run(self):
        for levels in ({"ours/aarch64": ["guard-only"]},
                       {"ours/aarch64": ["guard-only"], "ours/arm64ec": ["full"]},
                       {"ours/aarch64": ["guard-only"], "ours/arm64ec": ["guard-only", "full"]},
                       {"ours/aarch64": ["guard-only"], "ours/arm64ec": ["wine (neither VMMATE_WIC=1 nor "
                                                                         "VMMATE_WIC_GUARD=1)"]}):
            code, line = self.finish("wicg", levels)
            self.assertEqual(code, 1, line)
        code, line = self.finish("wicg", {}, status="paused")
        self.assertEqual(code, 75, "a paused run stays paused")
        self.assertIn("observed=aarch64:missing;arm64ec:missing", line)

    def test_targets_without_a_module_level_are_not_checked(self):
        code, line = self.finish("msgq", {}, faces=("i386",))
        self.assertEqual(code, 0)
        self.assertIn("observed=n/a", line)

    def test_read_levels_reads_the_module_s_files(self):
        import tempfile
        d = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, d, True)
        for n, body in (("windowscodecs-aarch64-1.level", "level=full\n"),
                        ("windowscodecs-aarch64-2.level", "level=full\n"),
                        ("windowscodecs-aarch64-3.modstats", "level=nope\n")):
            with open(os.path.join(d, n), "w") as f:
                f.write(body)
        self.assertEqual(df.read_levels(d), {"full"})
        self.assertEqual(df.read_levels(os.path.join(d, "none")), set())


class ProbeEnv(unittest.TestCase):
    def test_pass_env_reaches_the_probe(self):
        t = df.TARGETS["wic"]
        base = {"HOME": "/h", "VMMATE_OTHER": "1"}
        e = df.probe_env(t, "/p", {"E": "1"}, {**base, "VMMATE_WIC_IMAGEIO_MIN": "0"})
        self.assertEqual(e["VMMATE_WIC_IMAGEIO_MIN"], "0")
        self.assertEqual((e["WINEPREFIX"], e["E"]), ("/p", "1"))
        self.assertNotIn("VMMATE_OTHER", e)  # only the target's names
        self.assertNotIn("VMMATE_WIC_IMAGEIO_MIN", df.probe_env(t, "/p", {}, base))
        self.assertNotIn("VMMATE_WIC_IMAGEIO_MIN", df.probe_env(df.TARGETS["gdi"], "/p", {},
                                                                {**base, "VMMATE_WIC_IMAGEIO_MIN": "0"}))

    def test_bcrypt_serve_reaches_the_probe(self):
        t = df.TARGETS["bcrypt"]
        e = df.probe_env(t, "/p", {}, {"HOME": "/h", "VMMATE_BCRYPT_SERVE": "aes,hash"})
        self.assertEqual(e["VMMATE_BCRYPT_SERVE"], "aes,hash")
        self.assertEqual(t["oracle"], {"VMMATE_BCRYPT_WINE": "*"})
        self.assertNotIn("VMMATE_BCRYPT_SERVE", df.probe_env(t, "/p", {}, {"HOME": "/h"}))


class WicJpegIjg(unittest.TestCase):
    """wic-jpeg-ijg-upsampling explains a JPEG pixel difference only with host evidence: IJG djpeg within 1 of the
    oracle and libjpeg-turbo's djpeg within 1 of ours, for the same successful copy."""

    HEAD = ["init 0", "decoder 0", "container 0 c814ee75", "frames 0 1", "frame 0", "size 0 16x16",
            "format 0 ff3532d0", "res 0 72.00 72.00"]
    C = "native copy 2,3 6x4 b24 s23 n91 = 0"
    IJG = [166, 97, 160, 185, 206, 114, 40, 51, 164, 70, 43, 80, 118, 189, 46, 88]
    TURBO = [173, 103, 160, 192, 209, 120, 37, 49, 164, 69, 38, 71, 103, 187, 43, 81]

    def setUp(self):
        self.hook = df.TARGETS["wic"]["evidence"]
        self.ev = None

    def tearDown(self):
        df.TARGETS["wic"]["evidence"] = self.hook

    def px(self, g, h="1"):
        return f"native px #{h} g=" + ",".join(map(str, g))

    def recs(self, go, gu, copy_o=None, copy_u=None, head=None):
        h = head or self.HEAD
        return (h + [copy_o or self.C, self.px(go, "1"), "native tail 0"],
                h + [copy_u or self.C, self.px(gu, "2"), "native tail 0"])

    def cls(self, o, u, ijg=None, turbo=None, j=9):
        ev = ([f"@ref {j} ijg g=" + ",".join(map(str, ijg))] if ijg else []) + \
            ([f"@ref {j} turbo g=" + ",".join(map(str, turbo))] if turbo else [])
        df.TARGETS["wic"]["evidence"] = lambda data, a, b: ev
        return df.classify("wic", ";".join(o) + ";", ";".join(u) + ";", b"case")[0]

    def test_explained_with_both_references(self):
        o, u = self.recs(self.IJG, self.TURBO)
        self.assertEqual(self.cls(o, u, self.IJG, self.TURBO), "known:wic-jpeg-ijg-upsampling")
        off1 = [v + 1 for v in self.IJG]
        self.assertEqual(self.cls(o, u, off1, [v - 1 for v in self.TURBO]), "known:wic-jpeg-ijg-upsampling")
        _, detail = df.classify("wic", ";".join(o) + ";", ";".join(u) + ";", b"case")
        self.assertIn("@ref 9 ijg g=", detail)  # the evidence is recorded with the class
        self.assertIn("@ref 9 turbo g=", detail)

    def test_must_not_hide(self):
        o, u = self.recs(self.IJG, self.TURBO)
        # ours 2 levels off libjpeg-turbo in one run, or the oracle 2 off IJG: open
        bad = list(self.TURBO)
        bad[5] += 2
        self.assertEqual(self.cls(*self.recs(self.IJG, bad), self.IJG, self.TURBO), "mismatch")
        self.assertEqual(self.cls(o, u, [v + 2 for v in self.IJG], self.TURBO), "mismatch")
        # one reference missing (no djpeg on the host), swapped, or for another item: open
        self.assertEqual(self.cls(o, u, self.IJG, None), "mismatch")
        self.assertEqual(self.cls(o, u, None, self.TURBO), "mismatch")
        self.assertEqual(self.cls(o, u, self.TURBO, self.IJG), "mismatch")
        self.assertEqual(self.cls(o, u, self.IJG, self.TURBO, j=7), "mismatch")
        # no evidence at all, even when ours equals libjpeg-turbo's numbers: open
        self.assertEqual(self.cls(o, u), "mismatch")
        # a probe record carrying "@ref" items is not evidence
        df.TARGETS["wic"]["evidence"] = lambda data, a, b: []
        spoof = [f"@ref 9 ijg g={','.join(map(str, self.IJG))}", f"@ref 9 turbo g={','.join(map(str, self.TURBO))}"]
        self.assertEqual(df.classify("wic", ";".join(o + spoof) + ";", ";".join(u + spoof) + ";", b"c")[0],
                         "mismatch")
        # the copies differ or failed, a different item tag, or not a JPEG: open
        self.assertEqual(self.cls(*self.recs(self.IJG, self.TURBO, copy_u=self.C.replace("s23", "s24")),
                                  self.IJG, self.TURBO), "mismatch")
        o2, u2 = self.recs(self.IJG, self.TURBO)
        u2[-2] = u2[-2].replace("native px", "conv px")
        self.assertEqual(self.cls(o2, u2, self.IJG, self.TURBO), "mismatch")
        png = [x.replace("c814ee75", "1b7cfaf4") for x in self.HEAD]
        self.assertEqual(self.cls(*self.recs(self.IJG, self.TURBO, head=png), self.IJG, self.TURBO), "mismatch")

    def test_small_copies(self):
        # a copy under 32 bytes: each run mean is one sample, ours may be 2 off libjpeg-turbo (not 3), the
        # oracle still within 1 of IJG; the averaged copy above keeps 1 (test_must_not_hide)
        c = "native copy 2,3 2x1 b24 s6 n6 = 0"
        ijg, turbo = [51, 0, 0, 80, 7, 3], [57, 0, 0, 83, 7, 1]
        o, u = self.recs(ijg, [57, 0, 0, 83, 6, 3], copy_o=c, copy_u=c)
        self.assertEqual(self.cls(o, u, ijg, turbo), "known:wic-jpeg-ijg-upsampling")
        o, u = self.recs(ijg, [57, 0, 0, 83, 6, 4], copy_o=c, copy_u=c)
        self.assertEqual(self.cls(o, u, ijg, turbo), "mismatch")
        o, u = self.recs([51, 0, 0, 82, 7, 3], turbo, copy_o=c, copy_u=c)
        self.assertEqual(self.cls(o, u, ijg, turbo), "mismatch")

    def test_two_sample_runs(self):
        # WIC-S92-8820 (Mac seed 92 case 8820, aarch64 and arm64ec): a 5x2 copy of 40 bytes, two samples per run;
        # ours 2 off libjpeg-turbo in run 11 (samples 2 and 1 off), the oracle equal to IJG djpeg
        c = "native copy 30,21 5x2 b24 s20 n40 = 0"
        ijg = [2, 17, 16, 17, 32, 15, 17, 118, 205, 205, 2, 18, 17, 17, 33, 16]
        turbo = [1, 21, 15, 12, 32, 15, 17, 118, 205, 205, 2, 21, 16, 14, 33, 16]
        ours = [1, 21, 16, 13, 32, 15, 17, 118, 205, 205, 2, 23, 17, 14, 33, 16]
        o, u = self.recs(ijg, ours, copy_o=c, copy_u=c)
        self.assertEqual(self.cls(o, u, ijg, turbo), "known:wic-jpeg-ijg-upsampling")
        # 3 off libjpeg-turbo, or the oracle 2 off IJG: open
        bad = list(ours)
        bad[11] += 1
        self.assertEqual(self.cls(*self.recs(ijg, bad, copy_o=c, copy_u=c), ijg, turbo), "mismatch")
        one = list(ijg)
        one[11] += 2
        self.assertEqual(self.cls(o, u, one, turbo), "mismatch")
        # a run where IJG and libjpeg-turbo agree (here the stride padding, 205) keeps 1
        pad = list(ours)
        pad[8] += 2
        self.assertEqual(self.cls(*self.recs(ijg, pad, copy_o=c, copy_u=c), ijg, turbo), "mismatch")
        # 32 and 47 bytes are two-sample copies; from 48 bytes (three samples per run) the tolerance is 1 again
        for n, want in ((32, "known:wic-jpeg-ijg-upsampling"), (47, "known:wic-jpeg-ijg-upsampling"),
                        (48, "mismatch")):
            cn = f"native copy 30,21 5x2 b24 s24 n{n} = 0"
            o, u = self.recs(ijg, ours, copy_o=cn, copy_u=cn)
            self.assertEqual(self.cls(o, u, ijg, turbo), want, n)

    def test_reference_layouts(self):
        # a 4x2 RGB image: pixel (x, y) = (10x+y, 100+x, 200-y)
        px = bytes(v for y in range(2) for x in range(4) for v in (10 * x + y, 100 + x, 200 - y))
        img = (4, 3, px)
        m = df._WIC_COPY.match("native copy 1,0 2x2 b24 s8 n16 = 0")
        g = df._wic_ref_means(img, "native", None, m)  # BGR, 2 bytes of 0xcd padding per row, run of 1 byte
        self.assertEqual(g, [200, 101, 10, 200, 102, 20, 0xcd, 0xcd, 199, 101, 11, 199, 102, 21, 0xcd, 0xcd])
        m = df._WIC_COPY.match("conv copy 0,1 1x1 b32 s4 n16 = 0")
        self.assertEqual(df._wic_ref_means(img, "conv", "1", m)[:5], [199, 100, 1, 255, 0xcd])
        gray = (2, 1, bytes([7, 9]))
        m = df._WIC_COPY.match("conv copy 0,0 2x1 b24 s6 n16 = 0")
        self.assertEqual(df._wic_ref_means(gray, "conv", "2", m)[:7], [7, 7, 7, 9, 9, 9, 0xcd])
        # colour to 8bppGray: Wine's converter math on both arms (BT.709 weights, then the sRGB curve):
        # pixel (0, 0) = RGB (0, 100, 200) -> 85.96 / 255 -> 157
        m = df._WIC_COPY.match("conv copy 0,0 1x1 b8 s16 n16 = 0")
        self.assertEqual(df._wic_ref_means(img, "conv", "3", m)[:2], [157, 0xcd])
        self.assertEqual([df._wine_gray(v, v, v) for v in (0, 1, 128, 255)], [0, 13, 188, 255])
        # unmodelled: 64bpp, CMYK-sized natives
        for tag, conv, c in (("conv", "4", "conv copy 0,0 1x1 b64 s16 n16 = 0"),
                             ("native", None, "native copy 0,0 1x1 b32 s16 n16 = 0")):
            self.assertIsNone(df._wic_ref_means(img, tag, conv, df._WIC_COPY.match(c)), c)

    @unittest.skipUnless(df._wic_djpeg("ijg") and df._wic_djpeg("turbo") and df.shutil.which("cjpeg"),
                         "IJG djpeg (scripts/ijg-djpeg.sh), libjpeg-turbo's djpeg and cjpeg")
    def test_host_evidence(self):
        w = h = 16
        ppm = b"P6 16 16 255\n" + bytes(v for y in range(h) for x in range(w)
                                       for v in ((x * 37) % 256, (y * 53) % 256, ((x ^ y) * 29) % 256))
        jpeg = df.subprocess.run(["cjpeg", "-sample", "2x2"], input=ppm, capture_output=True).stdout
        self.assertTrue(jpeg.startswith(b"\xff\xd8"))
        c = "native copy 3,5 5x3 b24 s16 n48 = 0"
        a = self.HEAD + [c, "native px #1 g=0", "native tail 0"]
        b = self.HEAD + [c, "native px #2 g=0", "native tail 0"]
        ev = df._wic_evidence(b"\0\0\0\0" + jpeg, a, b)
        self.assertEqual([e.split(" g=")[0] for e in ev], ["@ref 9 ijg", "@ref 9 turbo"])
        ijg, turbo = (e.split("g=")[1].split(",") for e in ev)
        self.assertNotEqual(ijg, turbo)  # the two upsamplers differ on this 4:2:0 frame
        o = self.HEAD + [c, "native px #1 g=" + ",".join(ijg), "native tail 0"]
        u = self.HEAD + [c, "native px #2 g=" + ",".join(turbo), "native tail 0"]
        self.assertEqual(df.classify("wic", ";".join(o) + ";", ";".join(u) + ";", b"\0\0\0\0" + jpeg)[0],
                         "known:wic-jpeg-ijg-upsampling")
        self.assertEqual(df.classify("wic", ";".join(u) + ";", ";".join(o) + ";", b"\0\0\0\0" + jpeg)[0],
                         "mismatch")


class Budget(unittest.TestCase):
    def tearDown(self):
        df.DEADLINE[0] = None

    def test_minimisation_stops_at_the_deadline(self):
        df.DEADLINE[0] = time.time() - 1
        self.assertIsNone(df.still(None, "aarch64", "bcrypt", [b"x"], "sig"))  # env never touched
        self.assertEqual(df.ddmin(None, "aarch64", "bcrypt", b"abcdef", "sig", 12), b"abcdef")


class Lock(unittest.TestCase):
    def setUp(self):
        self.old_here, self.old_env = df.HERE, os.environ.pop("VMMATE_LOCK_APPS", None)
        df.HERE = tempfile.mkdtemp()
        self.marker = os.path.join(df.HERE, "rc")

    def tearDown(self):
        df.HERE = self.old_here
        if self.old_env is not None:
            os.environ["VMMATE_LOCK_APPS"] = self.old_env

    def fake_with_lock(self, body):
        p = os.path.join(df.HERE, "with-lock.sh")
        with open(p, "w") as f:
            f.write("#!/bin/bash\n" + body)
        os.chmod(p, os.stat(p).st_mode | stat.S_IXUSR)

    def test_held_for_the_block_only(self):
        # the fake lock runs its command, then records that the command ended
        self.fake_with_lock(f'shift; "$@"; echo released > {self.marker}\n')
        with df.AppsLock({}):
            time.sleep(0.2)
            self.assertFalse(os.path.exists(self.marker), "released before the block ended")
        self.assertTrue(os.path.exists(self.marker), "still held after the block")

    def test_wait_limit_pauses(self):
        self.fake_with_lock("echo 'lock: apps: gave up'; exit 75\n")
        with self.assertRaises(df.Pause):
            with df.AppsLock({}):
                pass

    def test_skipped(self):
        self.fake_with_lock(f"echo ran > {self.marker}; exit 1\n")
        with df.AppsLock({"no_lock": True}):
            pass
        os.environ["VMMATE_LOCK_APPS"] = "token"
        try:
            with df.AppsLock({}):
                pass
        finally:
            del os.environ["VMMATE_LOCK_APPS"]
        self.assertFalse(os.path.exists(self.marker))


class Watch(unittest.TestCase):
    """The host watchdog (2026-11-04: oracle probes spinning in the fault path cost 600 s each)."""

    def run_child(self, code, stall=1, start=2, total=30):
        d = tempfile.mkdtemp()
        out = os.path.join(d, "o")
        with open(out, "w") as fo:
            p = df.subprocess.Popen([sys.executable, "-I", "-c", code], stdout=fo)
            t0 = time.monotonic()
            why = df.watch(p, out, stall, start, total)
        return why, time.monotonic() - t0, p

    def test_exits_normally(self):
        why, _, p = self.run_child("print('B 1', flush=True)")
        self.assertIsNone(why)
        self.assertEqual(p.returncode, 0)

    def test_stall_after_output_is_killed(self):
        why, took, p = self.run_child("import time; print('B 1', flush=True); time.sleep(60)")
        self.assertIn("no output", why)
        self.assertLess(took, 10)
        self.assertIsNotNone(p.returncode)

    def test_silent_start_gets_the_longer_bound(self):
        why, took, _ = self.run_child("import time; time.sleep(60)", stall=1, start=3)
        self.assertIn("no output", why)
        self.assertGreaterEqual(took, 3)

    def test_total_bound(self):
        why, _, _ = self.run_child("import time\nwhile 1: print('x', flush=True); time.sleep(0.2)", total=2)
        self.assertIn("ran", why)


class HostStall(unittest.TestCase):
    def tearDown(self):
        for k in ("DFZ_HOST_STALL", "DFZ_CASE_SECS"):
            os.environ.pop(k, None)

    def test_clamped_to_the_case_watchdog(self):
        os.environ["DFZ_HOST_STALL"] = "3"
        self.assertEqual(df.host_stall(), 15)
        os.environ["DFZ_CASE_SECS"] = "40"
        self.assertEqual(df.host_stall(), 45)
        os.environ["DFZ_HOST_STALL"] = "90"
        self.assertEqual(df.host_stall(), 90)
        del os.environ["DFZ_HOST_STALL"], os.environ["DFZ_CASE_SECS"]
        self.assertEqual(df.host_stall(), df.STALL_S)


class LockDeadline(unittest.TestCase):
    def tearDown(self):
        df.DEADLINE[0] = None
        os.environ.pop("LK_DEADLINE", None)

    def test_budget_bounds_the_wait(self):
        df.DEADLINE[0] = 2000000000.5
        os.environ.pop("LK_DEADLINE", None)
        self.assertEqual(df.lock_env()["LK_DEADLINE"], "2000000000")
        os.environ["LK_DEADLINE"] = "1900000000"  # the caller's earlier bound stays
        self.assertEqual(df.lock_env()["LK_DEADLINE"], "1900000000")
        os.environ["LK_DEADLINE"] = "2100000000"
        self.assertEqual(df.lock_env()["LK_DEADLINE"], "2000000000")

    def test_no_budget_no_bound(self):
        os.environ.pop("LK_DEADLINE", None)
        self.assertNotIn("LK_DEADLINE", df.lock_env())


FAKE_WINESERVER = """#!/bin/bash
# a stand-in wineserver for RouteServer: one server per FAKE_DIR (pid file = Wine's prefix lock); -k signals it and
# returns at once, the server lingers FAKE_LINGER seconds before it lets the prefix go (the race the Mac saw)
pidf="$FAKE_DIR/pid"
alive() { [ -f "$pidf" ] && kill -0 "$(cat "$pidf")" 2>/dev/null; }
case "$1" in
  -k) alive && kill -TERM "$(cat "$pidf")"; exit 0 ;;
  -w) while alive; do sleep 0.05; done; exit 0 ;;
  -f) alive && exit 2
      [ -n "$FAKE_NOLOCK" ] && while :; do sleep 0.05; done
      echo $$ >"$pidf"
      printf '%s|%s\\n' "$VMMATE_NT_ON" "$VMMATE_NT_OFF" >"$FAKE_DIR/env-$$"
      trap 'sleep "$FAKE_LINGER"; rm -f "$pidf"; exit 0' TERM
      while :; do sleep 0.05; done ;;
esac
exit 1
"""


FAKE_WINE = """#!/bin/bash
# a stand-in wine: like Wine's loader it starts a wineserver with its own environment when none holds the prefix
pidf="$FAKE_DIR/pid"
alive() { [ -f "$pidf" ] && kill -0 "$(cat "$pidf")" 2>/dev/null; }
if ! alive; then
  "$(dirname "$0")/wineserver" -f -p &
  for i in $(seq 250); do alive && break; sleep 0.02; done
fi
echo "holder=$(cat "$FAKE_DIR/env-$(cat "$pidf")")" >&2
[ -n "$FAKE_SELFTEST_FAIL" ] && { echo "selftest broken"; exit 1; }
echo "selftest ok"
"""


class RouteServerShape(unittest.TestCase):
    """The msgq route proof (proof_log) can fail only for a real fallback: the wineserver both arms share is the
    driver's, started with server_env (no arm's switch) after the old one is gone. The old shape, a server started by
    the oracle arm's first probe (VMMATE_NT_ON=msgq VMMATE_NT_OFF=msgq), ran without msgq: no local post, for the
    harness (ref1 r47-r50)."""

    def setUp(self):
        self.dir = tempfile.mkdtemp(prefix="dfz-route-")
        self.bin = os.path.join(self.dir, "wineserver")
        with open(self.bin, "w") as f:
            f.write(FAKE_WINESERVER)
        os.chmod(self.bin, stat.S_IRWXU)
        self.base = {"PATH": "/usr/bin:/bin", "WINEPREFIX": self.dir, "FAKE_DIR": self.dir, "FAKE_LINGER": "0"}
        self.procs = []

    def tearDown(self):
        for p in self.procs:
            p.kill()
            p.wait()
        for f in os.listdir(self.dir):
            if f.startswith("env-"):
                try:
                    os.kill(int(f[4:]), 9)
                except ProcessLookupError:
                    pass
        shutil.rmtree(self.dir, ignore_errors=True)

    def holder_env(self):
        with open(os.path.join(self.dir, "pid")) as f:
            pid = f.read().strip()
        with open(os.path.join(self.dir, f"env-{pid}")) as f:
            return f.read().strip()

    def old_server(self, env, linger):
        """A server another process started with `env` (as the oracle arm's first probe did)."""
        self.procs.append(subprocess.Popen([self.bin, "-f", "-p"], env={**self.base, **env, "FAKE_LINGER": str(linger)}))
        for _ in range(250):
            if os.path.exists(os.path.join(self.dir, "pid")):
                return
            time.sleep(0.02)
        self.fail("the stand-in server did not start")

    def test_old_shape_kills_msgq(self):
        t = df.TARGETS["msgq"]
        old = {"VMMATE_NT_ON": "msgq", "VMMATE_NT_OFF": "msgq"}  # the old oracle arm shape
        self.assertIn("msgq", df.server_kills({**self.base, **old}))
        self.assertIn("msgq", df.server_kills({**self.base, **t["oracle"]}))
        self.assertEqual(df.server_kills(df.server_env(t, self.base)), [])
        self.assertEqual(df.server_kills({"VMMATE_NT": "0"}), sorted(df.SERVER_FEATURES))
        self.assertEqual(df.server_kills({"VMMATE_NT_WAIT": "0"}), ["msgq"])
        self.assertEqual(df.server_kills({"VMMATE_NT_OFF": "all"}), sorted(df.SERVER_FEATURES))
        self.assertEqual(df.server_kills({"VMMATE_NT_OFF": "NtClose,hitcache names"}), ["hitcache", "names"])

    def test_no_arm_switch_reaches_the_server(self):
        for name, t in df.TARGETS.items():
            senv = df.server_env(t, self.base)
            for arm in ("oracle", "ours"):
                for k in t[arm]:
                    self.assertTrue(k not in senv or k in t.get("server", {}), (name, arm, k))
            self.assertEqual([n for n in df.server_kills(senv) if n in t.get("server_needs", [])], [], name)

    def test_naive_restart_loses_the_race(self):
        """The old shape's start: `wineserver -k` returns while the old server still holds the prefix, so a server
        started at once exits, and the next probe would start one with its own arm's environment."""
        self.old_server({"VMMATE_NT_ON": "msgq", "VMMATE_NT_OFF": "msgq"}, linger=1)
        subprocess.run([self.bin, "-k"], env=self.base, check=True)
        r = subprocess.run([self.bin, "-f", "-p"], env=self.base, timeout=10)
        self.assertEqual(r.returncode, 2)
        self.assertEqual(self.holder_env(), "msgq|msgq")

    def test_start_waits_for_the_old_server(self):
        self.old_server({"VMMATE_NT_ON": "msgq", "VMMATE_NT_OFF": "msgq"}, linger=1)
        s = df.RouteServer(self.bin, self.base, wait_s=20)
        s.start()
        self.assertIsNone(s.p.poll())
        self.assertEqual(self.holder_env(), "|")
        s.p.kill()
        s.p.wait()
        os.remove(os.path.join(self.dir, "pid"))
        s.ensure()
        self.assertEqual((s.restarts, self.holder_env()), (1, "|"))
        s.stop()
        self.assertFalse(os.path.exists(os.path.join(self.dir, "pid")))

    def test_old_server_that_never_exits_stops_the_run(self):
        self.old_server({"VMMATE_NT_OFF": "msgq"}, linger=30)
        s = df.RouteServer(self.bin, self.base, wait_s=1)
        with self.assertRaisesRegex(RuntimeError, "did not exit"):
            s.start()

    def test_stop_timeout_kills_our_own_server(self):
        s = df.RouteServer(self.bin, {**self.base, "FAKE_LINGER": "30"}, wait_s=1)
        s.start()
        pid = s.p.pid
        with self.assertRaisesRegex(RuntimeError, "did not exit"):
            s.stop()
        self.assertIsNone(s.p)
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)

    def test_start_timeout_kills_our_own_server(self):
        s = df.RouteServer(self.bin, {**self.base, "FAKE_NOLOCK": "1"}, wait_s=1)
        with self.assertRaisesRegex(RuntimeError, "did not hold"):
            s.start()
        self.assertIsNone(s.p)
        self.assertFalse(os.path.exists(os.path.join(self.dir, "pid")))

    def test_server_persistence_is_bounded(self):
        s = df.RouteServer(self.bin, self.base, wait_s=20)
        seen = []
        real = subprocess.Popen
        try:
            subprocess.Popen = lambda args, *a, **kw: seen.append(list(args)) or real(args, *a, **kw)
            s.start()
        finally:
            subprocess.Popen = real
        s.stop()
        self.assertEqual([a for a in seen if "-f" in a], [[self.bin, "-f", f"-p{df.SERVER_PERSIST_S}"]])

    def env(self, **extra):
        """An Env as __init__ leaves it before serve(), with stand-in wine and wineserver (no engine)."""
        wine = os.path.join(self.dir, "wine")
        with open(wine, "w") as f:
            f.write(FAKE_WINE)
        os.chmod(wine, stat.S_IRWXU)
        e = object.__new__(df.Env)
        e.t, e.name, e.o = df.TARGETS["msgq"], "msgq", {}
        e.wine, e.exe, e.run_env = wine, {"aarch64": "dfz_msgq_a64.exe"}, {**self.base, **extra}
        e.drive_c, e.work = os.path.join(self.dir, "drive_c"), os.path.join(self.dir, "work")
        os.makedirs(e.drive_c)
        os.makedirs(e.work)
        return e

    def selftest_holder(self, e):
        with open(os.path.join(e.work, "selftest.err")) as f:
            return f.read().strip()

    def test_env_serves_the_selftest_on_the_drivers_server(self):
        """Env's own start path: the oracle's first probe (VMMATE_NT_OFF=msgq) finds the driver's server, started
        with server_env, already holding the prefix."""
        e = self.env()
        e.serve("aarch64")
        self.assertEqual(self.selftest_holder(e), "holder=|")
        e.server.stop()

    def test_old_wiring_hands_the_server_to_the_oracle(self):
        """What the assertion above catches: the old start (kill, then the oracle's selftest starts the server)
        leaves the oracle's switches on the server both arms use."""
        e = self.env()
        old = df.RouteServer.start
        try:
            df.RouteServer.start = lambda s: s._run("-k", timeout=s.wait_s)
            e.serve("aarch64")
        finally:
            df.RouteServer.start = old
        self.assertEqual(self.selftest_holder(e), "holder=|msgq")
        self.assertNotEqual(self.selftest_holder(e), "holder=|")

    def test_failed_selftest_stops_the_server(self):
        e = self.env(FAKE_SELFTEST_FAIL="1")
        with self.assertRaisesRegex(SystemExit, "selftest failed"):
            e.serve("aarch64")
        self.assertIsNone(e.server.p)
        self.assertFalse(os.path.exists(os.path.join(self.dir, "pid")))

    def test_pause_during_the_selftest_stops_the_server(self):
        e = self.env()

        def term(*_):
            self.assertIsNotNone(e.server.p)
            raise df.Pause()
        e.probe = term
        with self.assertRaises(df.Pause):
            e.serve("aarch64")
        self.assertIsNone(e.server.p)
        self.assertFalse(os.path.exists(os.path.join(self.dir, "pid")))


def fake_driver(outputs):
    """An Env for the driver path (run_chunk, Env.replay, cmd_regress's replays): the probe answers with the given
    (stdout, kill) pairs in turn; a kill is what watch() gave (None: the probe exited by itself)."""
    e = types.SimpleNamespace(exit_crash=[], calls=[], last_kill=None, lost_why={}, inflight={},
                              drive_c=tempfile.mkdtemp())

    def probe(face, arm, args, tag):
        out, e.last_kill, *parked = outputs.pop(0)
        e.last_parked = parked[0] if parked else []
        e.calls.append((arm, args[0], tag))
        return out, ""
    e.probe = probe
    for name in ("note_exit_crash", "run_cases", "run_gen", "replay", "dump_range", "dump", "_parked_hang"):
        setattr(e, name, types.MethodType(getattr(df.Env, name), e))
    return e


PARKED = "no output for 4164 s"


class ParkedHang(unittest.TestCase):
    """BP4c msgq seed 74 case 13184 (2026-11-17): the queue runner parked the job for 2394 s while ours' generation
    probe ran the case; on resume the probe's own watchdog (wall time) ended it with "H 13184", which became
    unstable-ours. A watchdog hang in a probe watch() saw parked runs once more; a second one stands."""

    def test_watch_reports_its_gaps(self):
        d = tempfile.mkdtemp()
        out = os.path.join(d, "o")
        gaps = []
        with open(out, "w") as fo:
            p = df.subprocess.Popen([sys.executable, "-I", "-c", "import time; time.sleep(2.5)"], stdout=fo)
            self.assertIsNone(df.watch(p, out, 30, 30, 60, park_gap=0.5, gaps=gaps))
        self.assertTrue(gaps and all(g > 0.5 for g in gaps))

    def test_gen_runs_a_parked_hang_again(self):
        e = fake_driver([("B 5\nC 5 aa\nB 6\n\nH 6\n", None, [2394.0]), ("B 6\nC 6 bb\ndone\n", None)])
        with contextlib.redirect_stdout(io.StringIO()) as o:
            res, _ = e.run_gen("aarch64", "ours", 74, 5, 2, "gen")
        self.assertEqual(res, {5: "aa", 6: "bb"})
        self.assertIn("case 6's watchdog hang came after a park of 2394 s", o.getvalue())

    def test_a_hang_without_a_park_or_twice_stands(self):
        e = fake_driver([("B 5\nC 5 aa\nB 6\n\nH 6\n", None)])
        res, _ = e.run_gen("aarch64", "ours", 74, 5, 2, "gen")
        self.assertEqual(res, {5: "aa", 6: "CRASH-hang"})
        e = fake_driver([("B 6\n\nH 6\n", None, [100.0]), ("B 6\n\nH 6\n", None, [100.0])])
        with contextlib.redirect_stdout(io.StringIO()):
            res, _ = e.run_gen("aarch64", "ours", 74, 6, 1, "gen")
        self.assertEqual(res, {6: "CRASH-hang"})

    def test_replay_runs_a_parked_hang_again(self):
        e = fake_driver([("B 5\n\nH 5\n", None, [50.0]), ("B 5\nC 5 aa\nR 5 x = 1;\ndone\n", None)])
        with contextlib.redirect_stdout(io.StringIO()):
            res, recs = e.run_cases("aarch64", "ours", [(5, b"\1")], verbose=True)
        self.assertEqual((res, recs), ({5: "aa"}, {5: "x = 1;"}))


class ReplayLost(unittest.TestCase):
    """msgq seed 4, i386 chunk 0 (attempt 3, 2026-11-13): ours' replay was killed across a park before its first
    case, and run_chunk compared the oracle's records with ours' gen hashes: ten bogus signatures."""

    def setUp(self):
        self.saved = []
        self.orig = df.save_regression
        df.save_regression = lambda *a: self.saved.append(a) or True

    def tearDown(self):
        df.save_regression = self.orig

    def test_a_batch_lost_before_its_first_case_runs_once_more(self):
        e = fake_driver([("", PARKED), ("B 5\nC 5 aa\nR 5 x = 1;\nB 9\nC 9 bb\nR 9 y = 2;\ndone\n", None)])
        res, recs, lost = e.replay("i386", "ours", [(5, b"\1"), (9, b"\2")])
        self.assertEqual((recs, lost), ({5: "x = 1;", 9: "y = 2;"}, {}))
        self.assertEqual([c[2] for c in e.calls], ["replay-i386-ours-0", "replay-again-i386-ours-0"])

    def test_still_lost_names_the_kill(self):
        e = fake_driver([("", PARKED), ("", PARKED)])
        _, recs, lost = e.replay("i386", "ours", [(5, b"\1")])
        self.assertEqual(recs, {})
        self.assertEqual(lost, {5: f"killed ({PARKED})"})

    def chunk(self, ours_replays, oracle_rec="post 400 = 1 le=0;"):
        """run_chunk over cases 0 and 1, which differ in gen on case 1 only."""
        e = fake_driver([("B 0\nC 0 aa\nB 1\nC 1 bb\ndone\n", None), ("B 0\nC 0 aa\nB 1\nC 1 cc\ndone\n", None),
                         ("X 0 00\nX 1 0102\n", None), (f"B 1\nC 1 bb\nR 1 {oracle_rec}\ndone\n", None),
                         *ours_replays])
        st = {"cursor": {"i386": 0}, "execs": 0, "agree": 0, "classes": {}, "findings": []}
        opts = {"chunk": 2, "max_min": 0, "max_inv": 0}
        df.run_chunk(e, df.TARGETS["msgq"], "msgq", "i386", 4, 2, opts, st, 0)
        return st, e

    def test_run_chunk_never_compares_a_record_with_a_gen_hash(self):
        st, e = self.chunk([("", PARKED), ("", PARKED)])
        self.assertEqual(st["classes"], {"replay-lost": 1})
        self.assertEqual(st["findings"], [{"face": "i386", "seed": 4, "case": 1, "class": "replay-lost",
                                           "sig": "replay-lost", "len": 2, "data": "0102", "lost": 1, "new": False,
                                           "detail": f"ours killed ({PARKED})"}])
        self.assertEqual(self.saved, [])
        self.assertEqual((st["cursor"]["i386"], st["agree"]), (2, 1))
        self.assertEqual(df.open_count(st["classes"]), 1, "an open class: the run fails")
        self.assertEqual(e.calls[-1][2], "replay-again-i386-ours-0")

    def test_run_chunk_compares_records_from_the_second_process(self):
        st, _ = self.chunk([("", PARKED), ("B 1\nC 1 cc\nR 1 post 400 = 0 le=0;\ndone\n", None)])
        self.assertEqual(st["classes"], {"mismatch": 1})
        self.assertEqual(st["findings"][0]["detail"], "oracle 'post 400 = 1 le=0' ours 'post 400 = 0 le=0'")

    def test_a_repeated_signature_on_another_face_is_named_and_stored_with_its_finding(self):
        # BC3 r7 (arm64ec's case 34136 counted but never printed) under main's dedup rule: the other face's
        # case is printed as SAME and listed in the existing finding, not saved as a new one
        rec_u = "B 1\nC 1 cc\nR 1 post 400 = 0 le=0;\ndone\n"
        st, _ = self.chunk([(rec_u, None)])
        e = fake_driver([("B 0\nC 0 aa\nB 1\nC 1 bb\ndone\n", None), ("B 0\nC 0 aa\nB 1\nC 1 cc\ndone\n", None),
                         ("X 0 00\nX 1 0102\n", None), ("B 1\nC 1 bb\nR 1 post 400 = 1 le=0;\ndone\n", None),
                         (rec_u, None)])
        st["cursor"]["x86_64"] = 0
        with contextlib.redirect_stdout(io.StringIO()) as out:
            df.run_chunk(e, df.TARGETS["msgq"], "msgq", "x86_64", 4, 2, {"chunk": 2, "max_min": 0, "max_inv": 0}, st, 0)
        self.assertEqual(st["classes"], {"mismatch": 2})
        self.assertEqual(len(st["findings"]), 1, "saved once")
        self.assertIn("SAME msgq x86_64 case 1: mismatch [", out.getvalue())
        self.assertEqual(st["findings"][0]["cases"], ["i386:1", "x86_64:1"])

    def test_a_known_class_counts_on_its_own_and_passes_the_run(self):
        o = "peek 400-ffff 0 deadwin = 0 le=1400 w=-2 msg=0 wp=0 lp=0;"
        st, _ = self.chunk([(f"B 1\nC 1 cc\nR 1 {o.replace('le=1400', 'le=0')}\ndone\n", None)], o)
        self.assertEqual(st["classes"], {"known:peek-dead-filter-lasterror": 1})
        self.assertEqual(df.open_count(st["classes"]), 0)
        with contextlib.redirect_stdout(io.StringIO()) as out, self.assertRaises(SystemExit) as ex:
            df.finish("msgq", st, "st.json", "done", 4, ["i386"], 2, "proof=-")
        self.assertEqual(ex.exception.code, 0)
        self.assertIn(" classes=known:peek-dead-filter-lasterror:1 ", out.getvalue())

    def test_regress_reports_a_lost_case_and_fails(self):
        e = fake_driver([("B 63\nC 63 aa\nR 63 x = 1;\ndone\n", None), ("", PARKED), ("", PARKED)])
        e.close = lambda: None
        cases = os.path.join(e.drive_c, "msgq.cases")
        with open(cases, "w") as f:
            f.write("# open: case 63\n63 0102\n")
        saved = df.Env, df.AppsLock, df.regress_path, df.signal.getsignal(df.signal.SIGTERM)
        df.Env = lambda *a: e
        df.AppsLock = lambda o: types.SimpleNamespace(__enter__=lambda: None, __exit__=lambda: None)
        df.regress_path = lambda t: cases
        try:
            with contextlib.redirect_stdout(io.StringIO()) as out, self.assertRaises(SystemExit) as ex:
                df.cmd_regress(["msgq"], {"faces": ["i386"]})
        finally:
            df.Env, df.AppsLock, df.regress_path = saved[:3]
            df.signal.signal(df.signal.SIGTERM, saved[3])
        self.assertEqual(ex.exception.code, 1)
        self.assertIn(f"LOST  msgq i386 regress 63: replay-lost ours killed ({PARKED})\n", out.getvalue())
        self.assertIn("DIFF-FUZZ REGRESS DONE: 1 failure(s)", out.getvalue())
        self.assertEqual([c[2] for c in e.calls], ["regress-i386-oracle-0", "regress-i386-ours-0",
                                                   "regress-again-i386-ours-0"])

    def test_minimisation_skips_a_candidate_without_records(self):
        e = fake_driver([("B 0\nC 0 aa\nR 0 x = 1;\ndone\n", None), ("", PARKED)])
        self.assertIsNone(df.still(e, "i386", "msgq", [b"\1"], "x"))


class CrashBothWine(unittest.TestCase):
    """BC3 r7 (seed 1 case 17746, seed 3 case 34833): a crash on both arms is known only when ours' arm crashed in a
    call whose handles are all Wine's objects (the probe's W line names each handle's owner)."""

    def test_rule(self):
        self.assertIn("BCryptHash", df.crash_both_wine("BCryptHash wine null"))
        self.assertIsNotNone(df.crash_both_wine("BCryptGetProperty wine null"))
        self.assertIsNotNone(df.crash_both_wine("BCryptDeriveKeyCapi wine wine"))
        for w in ("BCryptHash ours null", "BCryptHash pseudo null", "BCryptHash other null",
                  "BCryptDeriveKeyCapi wine ours", "BCryptDeriveKeyCapi pseudo wine",
                  "BCryptOpenAlgorithmProvider null null", "", "BCryptHash wine"):
            self.assertIsNone(df.crash_both_wine(w), w)

    def test_parse_keeps_the_in_flight_call(self):
        df.parse("B 5\nW BCryptOpenAlgorithmProvider null null\nT pre = 0 h1\nW BCryptGetProperty ours null\n"
                 "T getprop h1 = 0\nW BCryptHash wine null\n", {}, {})
        self.assertEqual(df.parse.last_w, "BCryptHash wine null")
        df.parse("B 5\nW BCryptHash wine null\nT bhash h3 = 0\n", {}, {})
        self.assertEqual(df.parse.last_w, "", "a call that returned is not in flight")
        res, recs = {}, {}
        self.assertEqual(df.parse("B 1\nW BCryptHash wine null\nT x = 0\nC 1 aa\nR 1 x = 0;\n", res, recs),
                         (1, True))
        self.assertEqual((res, recs), ({1: "aa"}, {1: "x = 0;"}), "W lines are not part of the record")

    WINE_CRASH = "B 1\nT open 2 MD4 8 = 0 h3\nW BCryptHash wine null\n"

    def chunk(self, ours_verbose, oracle_verbose=WINE_CRASH, target="bcrypt", stale=None):
        """run_chunk (aarch64) over cases 0 and 1; case 1 crashes on both arms. `stale`: inflight entries left by
        earlier replays (minimisation, the other face)."""
        crash = "B 0\nC 0 aa\nB 1\n"
        e = fake_driver([(crash, None), (crash, None), ("X 1 0102\n", None), (oracle_verbose, None),
                         (ours_verbose, None)])
        e.inflight.update(stale or {})
        st = {"cursor": {"aarch64": 0}, "execs": 0, "agree": 0, "classes": {}, "findings": []}
        opts = {"chunk": 2, "max_min": 0, "max_inv": 0}
        with contextlib.redirect_stdout(io.StringIO()) as out:
            df.run_chunk(e, df.TARGETS[target], target, "aarch64", 1, 2, opts, st, 0)
        return st, e, out.getvalue()

    def test_a_crash_in_a_call_on_wine_handles_is_known(self):
        st, e, out = self.chunk(self.WINE_CRASH)
        self.assertEqual(st["classes"], {"known:crash-both-wine-handle": 1})
        self.assertEqual(df.open_count(st["classes"]), 0)
        self.assertIn("known:crash-both-wine-handle aarch64 case 1: ours' arm crashed in BCryptHash on Wine's", out)
        self.assertIn("both arms crashed after 'open 2 MD4 8 = 0 h3'", out)
        self.assertEqual([c[:2] for c in e.calls], [("oracle", "gen"), ("ours", "gen"), ("oracle", "dump"),
                                                    ("oracle", "replay"), ("ours", "replay")])

    def test_a_crash_in_a_call_on_our_handle_stays_crash_both(self):
        for w in ("W BCryptHash ours null", "W BCryptEncrypt pseudo null", "W BCryptDeriveKeyCapi wine ours", ""):
            v = f"B 1\nT pre SHA256 0 = 0 h1\n{w}\n"
            st, _, out = self.chunk(v, v)
            self.assertEqual(st["classes"], {"crash-both": 1}, w)
            self.assertEqual(st["crash_both"][0]["case"], 1)
            self.assertIn("ours CRASH after 'pre SHA256 0 = 0 h1'", out)

    def test_a_stale_proof_is_never_borrowed(self):
        """REV-bc3r7 M1: the replay of ours' arm does not crash again; an older W line for the same case index
        (minimisation, the other face) must not prove it."""
        stale = {("ours", "aarch64", 1): "BCryptHash wine null", ("ours", "arm64ec", 1): "BCryptHash wine null"}
        st, e, _ = self.chunk("B 1\nT open 2 MD4 8 = 0 h3\nC 1 aa\ndone\n", stale=stale)
        self.assertEqual(st["classes"], {"crash-both": 1})
        self.assertNotIn(("ours", "aarch64", 1), e.inflight, "popped before the replay")

    def test_the_arms_must_crash_at_the_same_point(self):
        """REV-bc3r7 LOW 2: ours' arm dying earlier than the oracle's (say after heap damage of ours) is no proof."""
        st, _, _ = self.chunk("B 1\nT pre MD5 0 = 0 h1\nW BCryptHash wine null\n")
        self.assertEqual(st["classes"], {"crash-both": 1})
        st, _, _ = self.chunk(self.WINE_CRASH, "B 1\nT open 2 MD4 8 = 0 h3\nC 1 aa\ndone\n")
        self.assertEqual(st["classes"], {"crash-both": 1}, "the oracle did not crash again")

    def test_other_targets_replay_only_their_first_crash(self):
        """REV-bc3r7 LOW 3: no per-case replays (each Wine hang costs RUN_TIMEOUT) outside bcrypt."""
        e = fake_driver([("B 0\n", None), ("B 1\n", None), ("B 0\n", None), ("B 1\n", None),
                         ("X 0 01\n", None), ("B 0\nT x = 1\n", None)])
        st = {"cursor": {"i386": 0}, "execs": 0, "agree": 0, "classes": {}, "findings": []}
        with contextlib.redirect_stdout(io.StringIO()):
            df.run_chunk(e, df.TARGETS["msgq"], "msgq", "i386", 1, 2, {"chunk": 2, "max_min": 0, "max_inv": 0}, st, 0)
        self.assertEqual(st["classes"], {"crash-both": 2})
        self.assertEqual([c[:2] for c in e.calls][-2:], [("oracle", "dump"), ("oracle", "replay")])


PROBE = """import os, time
first = not os.path.exists("ran")
open("ran", "w").close()
if first:
    time.sleep(8)
print("B 5", flush=True)
print("C 5 aa", flush=True)
print("R 5 x = 1;", flush=True)
print("done", flush=True)
"""

DRIVER = """import functools, importlib.util, json, os, sys, types
spec = importlib.util.spec_from_file_location("df", sys.argv[1])
df = importlib.util.module_from_spec(spec)
spec.loader.exec_module(df)
root = sys.argv[2]
df.START_S = 3
df.watch = functools.partial(df.watch, park_gap=float(sys.argv[3]))
e = types.SimpleNamespace(drive_c=os.path.join(root, "c"), work=os.path.join(root, "work"),
                          wine=os.path.join(root, "wine"), exe={"i386": "dfz_msgq32.exe"}, run_env=dict(os.environ),
                          t={"ours": {}}, o={}, name="msgq", server=types.SimpleNamespace(ensure=lambda: None),
                          stats={"ours": {}}, levels={}, exit_crash=[], last_kill=None, lost_why={})
for name in ("probe", "run_cases", "replay", "note_exit_crash"):
    setattr(e, name, types.MethodType(getattr(df.Env, name), e))
e.inflight = {}
_, recs, lost = e.replay("i386", "ours", [(5, b"\\1")])
print(json.dumps([recs, lost, sorted(f for f in os.listdir(e.work) if f.endswith(".out"))]), flush=True)
"""


class GdiHalftoneUnwritten(unittest.TestCase):
    """BP4d gdi seed 76 case 1498 (2026-11-17): a HALFTONE StretchBlt from a mirrored source past its DIB's right
    edge, whose stretched image win32u leaves one column unwritten (heap garbage on both arms)."""

    CASE = bytes.fromhex(
        "36b2bc510e1058f515f8ca8e302da0f180ab22d94e49c4309ff56cfac4d1877fc9d10cef6dcb3119c3fa7ea7cfe00bdb"
        "6b00f2d5a910f7da8f4893cf09092b01b67a15e094dc4ff6323aa3e5090aeb4b7f32cce06204fe4b4885cd721a88eb16"
        "2cc67c377ce5a872de8e1bac55c0eff278d8f11f35d1af42346010aee44bfd17729e7fb2f0b8f6309b53549321579052"
        "9214282d23d7915a2f5f2ab85b36f3f96210ecca160edc1e2650383f861fcb35bcd786759afcd4b4aa01706f6b2a8b17"
        "2a3ae4a5a6e83fa0bdd836c77ea5f371f8179599e816056462f7c1c9f674041574ed5fa2671ec23f63494645e0bced3a"
        "ff36a85159b34321cf61e812")
    REC = ("dib 35x-29/32 6x22/1 h1 h1;stretch m4 440328 1;caps 32 -1;pixel ffffffff;line 1;line 1;gradient 0 1;"
           "poly 4 1;patblt 1;rect 1;cur 2;rect 1;setdib 8 8;bits0 4060 chg=1319 #{};deldc 1;"
           "bits1 88 chg=19 #23849c27923adb01;deldc 1;")

    def test_geometry(self):
        dims = [(35, 29), (6, 22)]
        gap = df._gdi_halftone_gap
        self.assertEqual(gap(dims, 0, 1, 17, 6, 34, 37, 9, -1, -6, 29), 23, "visrect 17..30, halftone writes 17..29: column 29, rows 6..28")
        self.assertFalse(gap(dims, 0, 1, 17, 6, 34, 37, 5, -1, -6, 29), "a mirrored source that fits: no shift")
        self.assertFalse(gap(dims, 0, 1, 17, 6, -6, 29, 9, -1, -6, 29), "no stretching: no halftone")
        self.assertFalse(gap(dims, 0, 1, 40, 6, 34, 37, 9, -1, -6, 29), "nothing visible")
        self.assertEqual(df._gdi_halftone_unwritten(self.CASE), {0: 92}, "23 pixels of a 32 bpp DIB 0")
        self.assertEqual(df._gdi_halftone_unwritten(self.CASE[:18]), {}, "the DIBs alone (6 + 12 bytes)")

    def test_rule_explains_only_the_bits(self):
        o, u = self.REC.format("ab3ae220bd0a9d99"), self.REC.format("09f41e649e8d6d6f")
        self.assertEqual(df.explained("gdi", o, u, self.CASE), {"gdi-halftone-unwritten"})
        self.assertIsNone(df.explained("gdi", o, u, self.CASE[:18]), "no gap in the input: a finding")
        self.assertIsNone(df.explained("gdi", o, u.replace("rect 1;cur", "rect 0;cur"), self.CASE))
        self.assertIsNone(df.explained("gdi", o, u.replace("bits0 4060", "bits0 4064"), self.CASE))
        self.assertIsNone(df.explained("gdi", o.replace("stretch m4", "stretch m3"), u.replace("stretch m4", "stretch m3"),
                                       self.CASE), "no HALFTONE stretch in the record")

    def test_rule_is_bounded_by_the_gap(self):
        """Only the gap's DIB, and a changed-byte difference within the gap's bytes (92)."""
        o, u = self.REC.format("ab3ae220bd0a9d99"), self.REC.format("09f41e649e8d6d6f")
        within = u.replace("chg=1319", "chg=1411")
        self.assertEqual(df.explained("gdi", o, within, self.CASE), {"gdi-halftone-unwritten"}, "1411 - 1319 = 92")
        self.assertIsNone(df.explained("gdi", o, u.replace("chg=1319", "chg=1412"), self.CASE), "93 bytes: past the gap")
        src = self.REC.format("ab3ae220bd0a9d99")
        self.assertIsNone(df.explained("gdi", src, src.replace("#23849c27923adb01", "#23849c27923adb02"), self.CASE),
                          "the source DIB (bits1) has no gap: a finding")


class Settle(unittest.TestCase):
    """wic seed 6 case 17925 (2026-11-14): 'unstable' named only Wine as the side that moves; settle() replays a
    candidate twice more per arm and names ours when ours' answer changes (between replays, or between its
    generation run and its replays)."""

    X, Y, Z = "post 400 = 1 le=0;", "post 400 = 0 le=0;", "post 400 = 2 le=0;"
    H = {X: "dd", Y: "ee", Z: "ff"}

    def setUp(self):
        self.saved = []
        self.orig = df.save_regression, df.SETTLE_CAP
        df.save_regression = lambda *a: self.saved.append(a) or True

    def tearDown(self):
        df.save_regression, df.SETTLE_CAP = self.orig

    def rr(self, r, i=1):
        return (f"B {i}\nC {i} {self.H[r]}\nR {i} {r}\ndone\n", None) if r else ("", PARKED)

    def chunk_outputs(self, gen_o, gen_u, rep_o, rep_u, extras, i=1):
        """Outputs for one chunk of cases i-1, i (gen differs on case i): gen, dump, replays, then the settle
        replays in order (oracle, ours) x SETTLE_REPLAYS (None: lost)."""
        return [(f"B {i - 1}\nC {i - 1} aa\nB {i}\nC {i} {gen_o}\ndone\n", None),
                (f"B {i - 1}\nC {i - 1} aa\nB {i}\nC {i} {gen_u}\ndone\n", None),
                (f"X {i - 1} 00\nX {i} 01{i:02x}\n", None), self.rr(rep_o, i), self.rr(rep_u, i),
                *[self.rr(r, i) for r in extras]]

    def go(self, outputs, chunks=1, max_min=4):
        e = fake_driver(outputs)
        st = {"cursor": {"i386": 0}, "execs": 0, "agree": 0, "classes": {}, "findings": []}
        opts = {"chunk": 2, "max_min": max_min, "max_inv": 8}
        with contextlib.redirect_stdout(io.StringIO()):
            for _ in range(chunks):
                df.run_chunk(e, df.TARGETS["msgq"], "msgq", "i386", 6, 2 * chunks, opts, st, 0)
        return st, e

    def test_ours_changing_between_replays_is_a_finding(self):
        X, Y = self.X, self.Y
        st, e = self.go(self.chunk_outputs("bb", "dd", X, X, [X, Y, X, X]))
        self.assertEqual(st["classes"], {"unstable-ours": 1})
        self.assertEqual(df.open_count(st["classes"]), 1, "not Wine's: the run fails")
        f = st["findings"][0]
        self.assertIn("ours changes between replays (1 oracle / 2 ours answers in 3/3 replays", f["detail"])
        self.assertEqual(f["cases"], ["i386:1"])
        self.assertEqual(f["answers"]["i386:1"], {"gen": {"oracle": "bb", "ours": "dd"}, "oracle": [X] * 3,
                                                  "ours": [X, Y, X], "data": "0101"})
        self.assertEqual(len(self.saved), 1)
        self.assertEqual([c[2] for c in e.calls][-4:], ["settle-1-0-i386-oracle-0", "settle-1-0-i386-ours-0",
                                                        "settle-1-1-i386-oracle-0", "settle-1-1-i386-ours-0"])
        self.assertEqual(len(e.calls), 9, "no minimisation of a case ours cannot repeat")

    def test_ours_generation_answer_differing_from_its_replay_is_ours(self):
        st, _ = self.go(self.chunk_outputs("dd", "cc", self.X, self.X, [self.X] * 4))
        self.assertEqual(st["classes"], {"unstable-ours": 1})
        self.assertIn("ours changes between its generation run and its replays", st["findings"][0]["detail"])

    def test_both_arms_moving_with_their_generation_run_is_process_history(self):
        """Only on a target whose ours arm runs Wine's code (wic): ours may move with Wine's history there."""
        with mock.patch.dict(df.TARGETS["msgq"], {"ours_reaches_wine": True}):
            st, _ = self.go(self.chunk_outputs("bb", "cc", self.X, self.X, [self.X] * 4))
        self.assertEqual(st["classes"], {"unstable": 1})
        self.assertEqual(df.open_count(st["classes"]), 0)
        self.assertTrue(df.TARGETS["wic"]["ours_reaches_wine"])

    def test_wine_unwritten_input_moving_both_arms_is_known(self):
        """BP4d gdi seed 76 case 1498 on arm64ec: every record agrees and both arms' generation hashes moved, on an
        input Wine's own code (which ours runs too) leaves partly unwritten. Ours moving alone stays ours'."""
        rule = {"wine_unwritten": [("test-unwritten", lambda d: True)]}
        with mock.patch.dict(df.TARGETS["msgq"], rule):
            st, _ = self.go(self.chunk_outputs("bb", "cc", self.X, self.X, [self.X] * 4))
        self.assertEqual(st["classes"], {"known:test-unwritten": 1})
        self.assertEqual(df.open_count(st["classes"]), 0)
        with mock.patch.dict(df.TARGETS["msgq"], rule):
            st, _ = self.go(self.chunk_outputs("dd", "cc", self.X, self.X, [self.X] * 4))
        self.assertEqual(st["classes"], {"unstable-ours": 1})
        with mock.patch.dict(df.TARGETS["msgq"], {"wine_unwritten": [("test-unwritten", lambda d: False)]}):
            st, _ = self.go(self.chunk_outputs("bb", "cc", self.X, self.X, [self.X] * 4))
        self.assertEqual(st["classes"], {"unstable-history": 1})

    # a GIF record ours and the oracle both produce: the container and a successful copy, like
    # wic seed 6 case 1632's records
    GIFREC = (f"{df._WIC_GIF};decoder 0;frames 0 1;frame 0;size 0 37x23;format 0 ab;res 0 96.00 96.00;convinit 0 0;"
              "conv copy 0,0 37x23 b32 s148 n3404 = 0;conv px #ab g=1")

    def _settle_known_input(self, rec, reaches_wine, prop=True):
        """settle() on a case whose six records all equal rec and whose only movement is ours'
        generation hash, with a known_input rule matching prop; returns the class."""
        e = types.SimpleNamespace(run_cases=lambda *a, **k: (None, {1: rec}))
        with mock.patch.dict(df.TARGETS["msgq"],
                             {"known_input": [("wic-gif-lastpixel-uninit", lambda d: prop)],
                              "ours_reaches_wine": reaches_wine}):
            return df.settle(e, "msgq", "i386", 1, b"x", rec, rec, "", "", ("h1", "h2"), ("h1", "h3"))[0]

    def test_only_a_generation_hash_moving_on_a_known_input_is_known(self):
        """wic seed 6 case 1632: six identical records, ours' generation hash alone differs; the GIF's
        last pixel is one Wine never writes (an input property), so the case is known -- but only where
        ours forwards the container to Wine, the record shows a successful copy, and it is not a crash."""
        self.assertEqual(self._settle_known_input(self.GIFREC, True), "known:wic-gif-lastpixel-uninit")
        # HIGH: on a target where ours decodes the container itself (ours_reaches_wine False), not known
        self.assertEqual(self._settle_known_input(self.GIFREC, False), "unstable-ours")
        # the property must match
        self.assertEqual(self._settle_known_input(self.GIFREC, True, prop=False), "unstable-ours")
        # MEDIUM: the property without a successful copy of the matching container is not excused
        self.assertEqual(self._settle_known_input(f"{df._WIC_GIF};decoder 80004005", True), "unstable-ours")
        self.assertEqual(self._settle_known_input(self.GIFREC.replace(df._WIC_GIF + ";", ""), True),
                         "unstable-ours", "the matching container must be present")
        # The copy must be the frame's own, the whole frame after a successful GetFrame
        self.assertEqual(self._settle_known_input(self.GIFREC.replace("conv copy 0,0 37x23", "conv copy 0,0 4x1"), True),
                         "unstable-ours", "a sub-rectangle need not hold the pixel the rule names")
        self.assertEqual(self._settle_known_input(self.GIFREC.replace(";frame 0;", ";frame 88982f50;"), True),
                         "unstable-ours", "no successful GetFrame, no frame copy")
        self.assertEqual(self._settle_known_input(self.GIFREC.replace("size 0 37x23", "size 0 38x23"), True),
                         "unstable-ours", "the copy must cover the frame's own size")
        # never known when the answer is a crash
        self.assertEqual(self._settle_known_input("CRASH c0000005 at 1", True), "unstable-ours")

    def test_wic2_gates_off_the_garbage_pixel_classes(self):
        """On wic2 ours decodes GIF/ICO/RLE itself, so the pixel classes excuse nothing.
        A GIF last-pixel difference is known on wic (ours forwards) and a finding on wic2."""
        g = df._WIC_GIF
        a = f"{g};tag copy 0,0 2x1 b32 s8 n8 = 0;tag px #11 g=133,154,147,16,0,0,0,0"
        b = f"{g};tag copy 0,0 2x1 b32 s8 n8 = 0;tag px #22 g=133,154,147,16,0,0,0,9"
        with mock.patch.object(df, "_wic_gif_last_unwritten", lambda d: True):
            self.assertTrue(df.explained("wic", a, b, b"GIF89a"))
            self.assertIsNone(df.explained("wic2", a, b, b"GIF89a"), "ours decodes the GIF under the switch")

    def test_both_arms_moving_elsewhere_is_open_unstable_history(self):
        """On msgq (ours' own queue) the same case is open and fails the run."""
        self.assertNotIn("ours_reaches_wine", df.TARGETS["msgq"])
        st, _ = self.go(self.chunk_outputs("bb", "cc", self.X, self.X, [self.X] * 4))
        self.assertEqual(st["classes"], {"unstable-history": 1})
        self.assertEqual(df.open_count(st["classes"]), 1)
        f = st["findings"][0]
        self.assertEqual((f["sig"], f["cases"]), ("ours i386 history", ["i386:1"]))
        self.assertEqual(f["answers"]["i386:1"]["gen"], {"oracle": "bb", "ours": "cc"})

    def test_both_arms_moving_between_replays_is_ours(self):
        X, Y, Z = self.X, self.Y, self.Z
        st, _ = self.go(self.chunk_outputs("bb", "cc", X, X, [Y, Z, X, X]))
        self.assertEqual(st["classes"], {"unstable-ours": 1})

    def test_a_known_class_is_matched_before_ours_is_called_unstable(self):
        o = "peek 400-ffff 0 deadwin = 0 le=1400 w=-2 msg=0 wp=0 lp=0;"
        k = o.replace("le=1400", "le=0")
        self.H.update({o: "a1", k: "a2"})
        st, _ = self.go(self.chunk_outputs("bb", "a1", o, o, [o, k, o, o]))
        self.assertEqual(st["classes"], {"known:peek-dead-filter-lasterror": 1})
        self.assertEqual((df.open_count(st["classes"]), st["findings"]), (0, []))

    def test_only_wine_moving_stays_unstable(self):
        X, Y = self.X, self.Y
        # only the oracle's generation run differs from its replays, which agree with ours
        st, _ = self.go(self.chunk_outputs("bb", "dd", X, X, [X] * 4))
        self.assertEqual(st["classes"], {"unstable": 1})
        self.assertEqual((df.open_count(st["classes"]), st["findings"]), (0, []))
        # Wine's fresh replays differ, where ours' arm runs Wine's code (wic): today's behaviour
        with mock.patch.dict(df.TARGETS["msgq"], {"ours_reaches_wine": True}):
            st, _ = self.go(self.chunk_outputs("bb", "dd", X, X, [Y, X, X, X]))
        self.assertEqual(st["classes"], {"unstable": 1})
        self.assertEqual((df.open_count(st["classes"]), st["findings"]), (0, []))
        self.assertEqual(self.saved, [])

    def test_wine_wobbling_does_not_hide_a_refusal(self):
        """On a target whose ours arm runs Wine's code (wic, wicg) the oracle's replays of
        the 58-byte bmp(37, 23, 24, 0) differ in one px item while ours refuses it three times: ours differs where
        the oracle is steady (the decoder), an open class, never "unstable"; every unstable case is kept."""
        o1 = "init 0;decoder 0;container 0 cdd2197f;frame 0;size 0 37x23;conv px #a1 g=1;"
        o2 = o1.replace("#a1 g=1", "#b2 g=2")
        u = "init 0;decoder 80004005;"
        self.H.update({o1: "a1", o2: "b2", u: "c3"})
        with mock.patch.dict(df.TARGETS["msgq"], {"ours_reaches_wine": True}):
            st, _ = self.go(self.chunk_outputs("bb", "cc", o1, u, [o2, u, o1, u]), max_min=0)
        self.assertEqual(st["classes"], {"oracle-moves-ours-differs": 1})
        self.assertEqual(df.open_count(st["classes"]), 1)
        f = st["findings"][0]
        self.assertIn("ours differs from the oracle at items 1:decoder 0", f["detail"])
        self.assertEqual(f["answers"]["i386:1"]["items"],
                         {"oracle_moves": [5], "ours_differs_where_steady": [1, 2, 3, 4]})
        # ours equal to one of the oracle's replays stays unstable, and the case is kept whole
        with mock.patch.dict(df.TARGETS["msgq"], {"ours_reaches_wine": True}):
            st, _ = self.go(self.chunk_outputs("bb", "cc", o1, o1, [o2, o1, o1, o1]))
        self.assertEqual(st["classes"], {"unstable": 1})
        self.assertEqual(st["unstable_cases"][0]["oracle"], [o1, o2, o1])
        self.assertEqual((st["unstable_cases"][0]["ours"], st["unstable_cases"][0]["case"]), ([o1] * 3, "i386:1"))

    def test_oracle_moving_where_ours_runs_its_own_code_is_open(self):
        """Ours stable, the oracle's fresh replays differing, on a target without
        ours_reaches_wine (wic2, msgq): an open class with a regression entry and the items that move."""
        X, Y = self.X, self.Y
        self.assertFalse(df.TARGETS["wic2"]["ours_reaches_wine"])
        st, _ = self.go(self.chunk_outputs("bb", "dd", X, X, [Y, X, X, X]))
        self.assertEqual(st["classes"], {"oracle-unstable": 1})
        self.assertEqual(df.open_count(st["classes"]), 1, "never unstable, never NOT_OURS")
        self.assertNotIn("oracle-unstable", df.NOT_OURS)
        self.assertEqual(len(self.saved), 1, "a regression entry")
        f = st["findings"][0]
        self.assertEqual(f["sig"], "oracle i386 unstable post N")
        self.assertIn("Wine moves at items 0:post 400; ours differs from oracle replay 0: none / 1: 0:post 400 / 2: none",
                      f["detail"])
        self.assertIn("ours differs only where Wine moves: yes", f["detail"])
        self.assertEqual(f["answers"]["i386:1"]["items"],
                         {"oracle_moves": [0], "ours_differs": [[], [0], []], "only_where_wine_moves": True})

    def test_oracle_unstable_says_when_ours_differs_where_wine_is_steady(self):
        seen = {"oracle": ["a 1;b 1", "a 1;b 2", "a 1;b 1"], "ours": ["a 9;b 1"] * 3}
        cls, detail, _, _ = df._oracle_unstable("i386", seen, "", "")
        self.assertEqual(cls, "oracle-unstable")
        self.assertIn("ours differs only where Wine moves: NO", detail)
        self.assertEqual(seen["items"], {"oracle_moves": [1], "ours_differs": [[0], [0, 1], [0]],
                                         "only_where_wine_moves": False})

    def test_every_forward_only_rule_exists(self):
        """FORWARD_ONLY gates rules by name; a renamed rule must not drop the gate."""
        names = {n for n, _ in df.TARGETS["wic"]["known"]}
        self.assertLessEqual(df.FORWARD_ONLY, names)
        self.assertLessEqual(set(df._KNOWN_INPUT_CONTAINER), df.FORWARD_ONLY)

    def test_both_steady_and_different_is_a_mismatch(self):
        X, Y = self.X, self.Y  # the oracle's generation hash differs from its replay (rule b): settle checks it
        st, _ = self.go(self.chunk_outputs("bb", "ee", X, Y, [X, Y, X, Y]), max_min=0)
        self.assertEqual(st["classes"], {"mismatch": 1})
        self.assertIn("stable on both arms (1 oracle / 1 ours answers in 3/3 replays", st["findings"][0]["detail"])

    def test_the_oracle_moved_path_can_end_unstable_ours(self):
        X, Y, Z = self.X, self.Y, self.Z
        st, _ = self.go(self.chunk_outputs("bb", "ee", X, Y, [X, Z, X, Y]))
        self.assertEqual(st["classes"], {"unstable-ours": 1})

    def test_a_lost_settle_replay_is_replay_lost(self):
        X = self.X
        st, _ = self.go(self.chunk_outputs("bb", "dd", X, X, [X, None, X, X]))
        self.assertEqual(st["classes"], {"replay-lost": 1})
        self.assertEqual(df.open_count(st["classes"]), 1)
        self.assertIn("settle replay of ours gave no record", st["findings"][0]["detail"])

    def test_a_crash_compares_without_its_addresses(self):
        a = "CRASH after 'post 400' 0 0x00007ffe1234 user32.PostMessageW+0x24 | 1 0x7ffe9999 probe+0x10"
        b = "CRASH after 'post 400' 0 0x00007ffe8888 user32.PostMessageW+0x2c | 1 0x7ffe0000 probe+0x18"
        self.assertEqual(df._settle_norm(a), df._settle_norm(b))
        self.assertEqual(df._settle_norm(a), "CRASH after 'post 400' 0 0x? user32.PostMessageW+? | 1 0x? probe+?")
        c = "CRASH after 'post 400' 0 0x00007ffe1234 ntdll.RtlRaiseException+0x8 | 1 0x7ffe9999 probe+0x10"
        self.assertNotEqual(df._settle_norm(a), df._settle_norm(c), "a different crash at one step stays different")
        self.assertNotEqual(df._settle_norm(a), df._settle_norm("CRASH after 'peek 400' 0 0x1"))
        self.assertEqual(df._settle_norm(self.X), self.X)

    def test_a_settle_replay_that_crashes_is_a_changing_answer(self):
        X = self.X
        out = self.chunk_outputs("bb", "dd", X, X, [X, None, X, X])
        out[-3] = ("B 1\n", None)  # ours' first settle replay starts case 1 and dies (no record line, no done)
        st, _ = self.go(out)
        self.assertEqual(st["classes"], {"unstable-ours": 1})
        f = st["findings"][0]
        self.assertEqual(f["sig"], "ours i386 between-replays crash-ours")
        self.assertTrue(f["answers"]["i386:1"]["ours"][1].startswith("CRASH"))
        self.assertEqual(df.open_count(st["classes"]), 1)

    def test_the_cap_counts_per_chunk(self):
        df.SETTLE_CAP = 1
        X, Y = self.X, self.Y
        out = self.chunk_outputs("bb", "dd", X, X, [X, Y, X, X]) + self.chunk_outputs("bb", "dd", X, X, [X, Y, X, X], i=3)
        st, e = self.go(out, chunks=2)
        self.assertEqual(st["classes"], {"unstable-ours": 2})
        self.assertNotIn("unsettled", st)
        self.assertEqual(len([c for c in e.calls if c[2].startswith("settle-")]), 8, "both chunks settled")

    def test_two_distinct_unstable_ours_cases_are_two_findings(self):
        X, Y = self.X, self.Y
        W = "peek 400-ffff 0 = 1 le=0;"
        self.H[W] = "a3"
        out = self.chunk_outputs("bb", "dd", X, X, [X, Y, X, X]) + self.chunk_outputs("bb", "a3", W, W, [W, X, W, W], i=3)
        st, _ = self.go(out, chunks=2)
        self.assertEqual(st["classes"], {"unstable-ours": 2})
        self.assertEqual([f["cases"] for f in st["findings"]], [["i386:1"], ["i386:3"]])
        self.assertNotEqual(st["findings"][0]["sig"], st["findings"][1]["sig"])

    def test_unstable_ours_cases_of_one_kind_share_a_finding(self):
        """The signature is face, how and _sig of ours' first two distinct answers."""
        X, Y, Z = self.X, self.Y, self.Z
        out = self.chunk_outputs("bb", "dd", X, X, [X, Y, X, X]) + self.chunk_outputs("bb", "dd", X, X, [X, Z, X, X], i=3)
        st, _ = self.go(out, chunks=2)
        self.assertEqual((st["classes"], len(st["findings"])), ({"unstable-ours": 2}, 1))
        f = st["findings"][0]
        self.assertEqual(f["sig"], "ours i386 between-replays " + df._sig(X, Y))
        self.assertEqual((f["cases"], sorted(f["answers"])), (["i386:1", "i386:3"], ["i386:1", "i386:3"]))
        self.assertEqual(f["answers"]["i386:3"]["ours"], [X, Z, X])

    def test_a_generation_only_move_is_signed_gen_vs_replay(self):
        st, _ = self.go(self.chunk_outputs("dd", "cc", self.X, self.X, [self.X] * 4))
        self.assertEqual(st["findings"][0]["sig"], "ours i386 gen-vs-replay")

    def test_past_the_cap_a_candidate_is_unsettled(self):
        df.SETTLE_CAP = 0
        st, e = self.go(self.chunk_outputs("bb", "dd", self.X, self.X, []))
        self.assertEqual((st["classes"], st["unsettled"]), ({"unsettled": 1}, ["i386:1"]))
        self.assertEqual(df.open_count(st["classes"]), 1)
        self.assertEqual(len(e.calls), 5, "no settle replays")

    def test_a_signature_seen_again_lists_its_case_in_the_stored_finding(self):
        X, Y = self.X, self.Y
        out = self.chunk_outputs("dd", "ee", X, Y, []) + self.chunk_outputs("dd", "ee", X, Y, [], i=3)
        st, _ = self.go(out, chunks=2, max_min=0)
        self.assertEqual((st["classes"], len(st["findings"]), len(self.saved)), ({"mismatch": 2}, 1, 1))
        self.assertEqual(st["findings"][0]["cases"], ["i386:1", "i386:3"])
        with contextlib.redirect_stdout(io.StringIO()) as o, self.assertRaises(SystemExit):
            df.finish("msgq", st, "st.json", "done", 6, ["i386"], 4, "proof=-")
        self.assertIn(" n=2 ids=i386:1,i386:3\n", o.getvalue())


class ParkedWatch(unittest.TestCase):
    """The queue runner's park: stop SIGSTOPs the driver and its probe for a quiet window (attempt 3 of msgq seed 4:
    a replay killed for "no output for 4164 s", the parked time). Driven through Env.replay, run_cases and
    Env.probe with a stand-in wine: a driver stopped with its probe for longer than the start bound (3 s here)
    must not kill the probe when both resume, and without park detection the re-run brings the batch back."""

    def run_parked(self, park_gap):
        root = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, root, True)
        for d in ("c", "work"):
            os.makedirs(os.path.join(root, d))
        with open(os.path.join(root, "probe.py"), "w") as f:
            f.write(PROBE)
        wine = os.path.join(root, "wine")
        with open(wine, "w") as f:
            f.write(f'#!/bin/sh\nshift\nexec "{sys.executable}" -I "{root}/probe.py" "$@"\n')
        os.chmod(wine, 0o755)
        d = subprocess.Popen([sys.executable, "-I", "-c", DRIVER, os.path.join(HERE, "diff-fuzz.py"), root,
                              str(park_gap)], stdout=subprocess.PIPE, text=True, start_new_session=True)
        t0 = time.monotonic()
        while time.monotonic() - t0 < 20 and not os.path.exists(os.path.join(root, "c", "ran")):
            time.sleep(0.1)
        time.sleep(1.5)  # the driver's first polls have run
        os.killpg(d.pid, df.signal.SIGSTOP)  # 5 s parked, past the 3 s start bound; the probe prints 1.5 s after
        time.sleep(5)
        os.killpg(d.pid, df.signal.SIGCONT)
        self.said = d.communicate(timeout=60)[0]
        recs, lost, outs = json.loads(self.said.splitlines()[-1])  # after the driver's notes
        with open(os.path.join(root, "work", "replay-i386-ours-0.out")) as f:
            return recs, lost, outs, f.read()

    def test_parked_time_does_not_count(self):
        recs, lost, outs, first = self.run_parked(1.5)
        self.assertEqual((recs, lost, outs), ({"5": "x = 1;"}, {}, ["replay-i386-ours-0.out"]))
        self.assertNotIn("TIMEOUT", first)
        self.assertRegex(self.said, r"(?m)^  watch: one poll took [5-7] s \(this driver was stopped\): the start and "
                                    r"total bounds move by [5-7] s$")

    def test_without_park_detection_the_rerun_brings_the_batch_back(self):
        recs, lost, outs, first = self.run_parked(1000)
        self.assertNotIn("watch: one poll", self.said)
        self.assertIn("TIMEOUT", first)
        self.assertEqual((recs, lost), ({"5": "x = 1;"}, {}))
        self.assertEqual(outs, ["replay-again-i386-ours-0.out", "replay-i386-ours-0.out"])


class MsgqRules(unittest.TestCase):
    O = "peek 400-ffff 0 deadwin = 0 le=1400 w=-2 msg=0 wp=0 lp=0;"

    def test_dead_filter_last_error_is_known(self):
        cls, _ = df.classify("msgq", self.O, self.O.replace("le=1400", "le=0"))
        self.assertEqual(cls, "known:peek-dead-filter-lasterror")

    def test_must_not_hide(self):
        for ours in (self.O.replace("= 0 le=1400", "= 1 le=0"),  # a message taken
                     self.O.replace("le=1400 w=-2 msg=0", "le=0 w=-2 msg=400")):  # another field
            self.assertEqual(df.classify("msgq", self.O, ours)[0], "mismatch", ours)
        for o, u in (("le=5", "le=0"), ("le=1400", "le=5")):  # only 0 or 1400 on each arm
            self.assertEqual(df.classify("msgq", self.O.replace("le=1400", o), self.O.replace("le=1400", u))[0],
                             "mismatch", (o, u))
        live = self.O.replace(" deadwin", "")
        self.assertEqual(df.classify("msgq", live, live.replace("le=1400", "le=0"))[0], "mismatch")


if __name__ == "__main__":
    sys.exit(0 if unittest.main(exit=False, verbosity=1).result.wasSuccessful() else 1)
