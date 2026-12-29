#!/usr/bin/env python3 -I
"""Unit tests for scripts/engine-probes.py's --only handling (no engine, no environment): an unknown probe name
exits 2 with the unknown names and every known one before anything starts, ONLY_NAMES matches the probes main()
selects, and every --only caller in scripts/ and engine/ passes known names; lifeterm's plan (tests and env with
lifetime on and off).

usage: test-engine-probes.py   exit 0 when every test passes
"""
import contextlib
import importlib.util
import io
import os
import re
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
PROBES_PY = os.path.join(HERE, "engine-probes.py")
spec = importlib.util.spec_from_file_location("engine_probes", PROBES_PY)
ep = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ep)


def run(*args):
    """engine-probes.py with an empty HOME and no VMMATE_WINE_APP: no engine can be found, so a run that got past the
    --only check stops at the engine lookup (exit 1) and one refused by it never reached that far."""
    with tempfile.TemporaryDirectory(prefix="test-engine-probes-") as home:
        env = {k: v for k, v in os.environ.items() if not k.startswith("VMMATE_")}
        env["HOME"] = home
        p = subprocess.run([sys.executable, "-I", PROBES_PY, *args], env=env, capture_output=True, text=True,
                           timeout=60)
        left = os.listdir(home)
    return p, left


class Only(unittest.TestCase):
    def refused(self, *args):
        p, left = run(*args)
        self.assertEqual(p.returncode, 2, p.stdout + p.stderr)
        self.assertEqual(p.stdout, "", "the run started before the --only check")
        self.assertNotIn("no native engine", p.stderr, "the engine lookup ran before the --only check")
        self.assertEqual(left, [], "the run wrote to HOME before the --only check")
        known = [ln for ln in p.stderr.splitlines() if ln.startswith("known probe names: ")]
        self.assertEqual(len(known), 1, p.stderr)
        self.assertEqual(known[0][len("known probe names: "):].split(", "), sorted(ep.ONLY_NAMES))
        unknown = [ln for ln in p.stderr.splitlines() if "unknown --only probe name" in ln]
        self.assertEqual(len(unknown), 1, p.stderr)
        return unknown[0]

    def test_unknown_name_exits_2(self):
        line = self.refused("--only", "afdfast")
        self.assertIn("'afdfast'", line)

    def test_known_and_unknown_mix_exits_2(self):
        line = self.refused("--only", "msgqattach,afdfast,hitcach")
        self.assertIn("'afdfast'", line)
        self.assertIn("'hitcach'", line)
        self.assertNotIn("msgqattach", line)

    def test_empty_names_exit_2(self):
        self.refused("--only", "msgqattach,")
        self.refused("--only")

    def test_known_names_pass_the_check(self):
        for names in ("msgqattach", "hitcache,msgqattach,msgqshared", "gs_teb,ntmem,arm64_x18,hostleak-egress"):
            p, _ = run("--only", names)
            self.assertEqual(p.returncode, 1, names + ": " + p.stderr)
            self.assertIn("no native engine", p.stderr, names)

    def test_only_names_match_main(self):
        with open(PROBES_PY) as f:
            src = f.read()
        selected = set(re.findall(r'"([A-Za-z0-9_.-]+)" in only', src[src.index("\ndef main():"):]))
        stems = {e.removesuffix(".exe") for e, *_ in ep.PROBES + ep.PROBES_ARM64}
        self.assertEqual(ep.ONLY_NAMES - stems, selected - stems, "ONLY_NAMES and main()'s probes differ")
        self.assertLessEqual(stems, ep.ONLY_NAMES)
        self.assertIn("msgqattach", ep.ONLY_NAMES)
        self.assertIn("msgqshared", ep.ONLY_NAMES)
        self.assertIn("iocpfile", ep.ONLY_NAMES)
        self.assertIn('cc_sides("iocpfile", "iocpfile.c")', src)

    def test_usage_names_are_known(self):
        m = re.search(r"\[--only ([A-Za-z0-9_,.-]+?),\.\.\.\]", ep.__doc__)
        self.assertIsNotNone(m)
        self.assertLessEqual(set(m.group(1).split(",")), ep.ONLY_NAMES)

    def test_callers_pass_known_names(self):
        callers = []
        for top in ("scripts", "engine"):
            for d, dirs, files in os.walk(os.path.join(ROOT, top)):
                dirs[:] = [x for x in dirs if x not in ("target", "patches", "patches-arm64", "patches-lane")]
                for f in files:
                    path = os.path.join(d, f)
                    if not f.endswith((".sh", ".py")) or path in (PROBES_PY, os.path.abspath(__file__)):
                        continue
                    with open(path, errors="replace") as fh:
                        for n, ln in enumerate(fh, 1):
                            m = re.search(r"engine-probes\.py\S*\s.*?--only[ =]([^\s\"']+)", ln)
                            if m:
                                callers.append((os.path.relpath(path, ROOT), n, m.group(1)))
        self.assertGreaterEqual(len(callers), 3, callers)
        print("\n".join("--only caller %s:%d %s" % c for c in callers), file=sys.stderr)
        for path, n, names in callers:
            self.assertLessEqual(set(names.split(",")), ep.ONLY_NAMES, "%s:%d --only %s" % (path, n, names))



class LifetermPlan(unittest.TestCase):
    def test_lifetime_on_by_default_runs_the_kill_tests_with_the_lock_sleep(self):
        tests, env, on = ep.lifeterm_plan({"WINEPREFIX": "/p"})
        self.assertTrue(on)
        self.assertIn("rustkill", tests.split(","))
        self.assertIn("termnow", tests.split(","))
        self.assertEqual(env["VMMATE_TEST_LOCK_SLEEP_US"], "100")
        self.assertEqual(env["VMMATE_DEBUG_KILL"], "1")
        self.assertEqual(env["WINEPREFIX"], "/p")

    def test_a_run_env_sleep_wins(self):
        _, env, _ = ep.lifeterm_plan({"VMMATE_TEST_LOCK_SLEEP_US": "7"})
        self.assertEqual(env["VMMATE_TEST_LOCK_SLEEP_US"], "7")

    def test_lifetime_off_runs_only_the_plain_tests_unchanged(self):
        run_env = {"VMMATE_NT_OFF": "sync, lifetime"}
        tests, env, on = ep.lifeterm_plan(run_env)
        self.assertFalse(on)
        self.assertEqual(tests, "thread,term,heldseq,heldx")
        self.assertIs(env, run_env)


class LsusholdsProbe(unittest.TestCase):
    CFG_X64 = "vmmate-x86: process config: pid 123 tso Hardware (asked Hardware, VMMATE_X86_TSO auto)\n"
    CFG_X64_CHILD = "vmmate-x86: process config: pid 124 tso Hardware (asked Hardware, VMMATE_X86_TSO auto)\n"
    CFG_X86 = "vmmate-x86: process config: pid 223 i386 tso Hardware nzcv_carrier on\n"
    CFG_X86_CHILD = "vmmate-x86: process config: pid 224 i386 tso Hardware nzcv_carrier on\n"
    STATS_THREAD = (
        "vmmate-x86: thread teb 0x7ff000: runs 10 native-exits 5 faults 0 kusd 0 "
        "flushes 0 emulated 1 ms native 0 ms | blocks 4\n"
    )
    STATS_TIER2 = "vmmate-x86: process: tier 2 regions 0 deopts 0 profile faults 0\n"
    STATS_PAIR = STATS_THREAD + STATS_TIER2
    WIN_BEGIN = "lsus routes child-window begin\n"
    WIN_END = "lsus routes child-window end\n"
    LSUS_OK = (
        "vmmate-x86: lsus: held 100 parks 80 withdrawn native 0 timeout 0 "
        "contexts 64 retired 0 ack avg 1.2 us max 4.5 us\n"
    )
    FREEZE_SMOKE = (
        "lsus freeze phase=smoke held_before=1000 held_after=1000 elapsed_ms=25 "
        "resume_before=1005 resume_after=2000\n"
    )
    FREEZE_HIGH = (
        "lsus freeze phase=high held_before=500 held_after=500 elapsed_ms=26 "
        "resume_before=501 resume_after=900\n"
    )
    FREEZE_XPROC = (
        "lsus freeze phase=xproc held_before=1500 held_after=1500 elapsed_ms=30 "
        "resume_before=1502 resume_after=2200\n"
    )
    SMOKE_OK = "lsus holds ok rounds=300 threads=64\n"
    ROUTES_OK = "lsus routes ok low_idx=12 high_idx=16384 xproc_tid=44\n"
    SERVER_SMOKE_OK = FREEZE_SMOKE + SMOKE_OK
    SERVER_ROUTES_OK = FREEZE_HIGH + FREEZE_XPROC + ROUTES_OK

    def is_x86(self, argv):
        return argv[1].endswith("_x86.exe")

    def cfg_for(self, argv, child=False, wrong_arch=False):
        i386 = self.is_x86(argv) ^ wrong_arch
        if i386:
            return self.CFG_X86_CHILD if child else self.CFG_X86
        return self.CFG_X64_CHILD if child else self.CFG_X64

    def server_smoke_err(self, argv):
        return self.cfg_for(argv) + self.STATS_PAIR

    def server_routes_err(self, argv):
        return (
            self.cfg_for(argv)
            + self.WIN_BEGIN
            + self.cfg_for(argv, child=True)
            + self.STATS_PAIR
            + self.WIN_END
            + self.STATS_PAIR
        )

    def run_mocked(self, responder, require_both=True, exes=("lsusholds_x64.exe", "lsusholds_x86.exe")):
        calls = []

        def fake_run(argv, env=None, cwd=None, stdin=None, capture_output=False, text=False, errors=None, timeout=None):
            calls.append((argv, dict(env or {}), stdin))
            res = responder(argv, env)
            if isinstance(res, BaseException):
                raise res
            rc, out, err = res
            return subprocess.CompletedProcess(argv, rc, out, err)

        with tempfile.TemporaryDirectory(prefix="test-lsusholds-") as drive_c:
            for name in exes:
                open(os.path.join(drive_c, name), "wb").close()
            buf = io.StringIO()
            with mock.patch.object(ep, "ARCH", "arm64"), \
                 mock.patch.object(ep.subprocess, "run", side_effect=fake_run), \
                 contextlib.redirect_stdout(buf):
                fails = ep.lsusholds_probe("/fake/wine", {"WINEPREFIX": "/p", "VMMATE_NT_ON": "all"},
                                           drive_c, require_both=require_both)
        return fails, calls, buf.getvalue()

    def good_responder(self, argv, env):
        if "--routes" in argv:
            return 0, self.SERVER_ROUTES_OK, self.server_routes_err(argv)
        if env.get("VMMATE_NT_ON") == "suspfast" and "VMMATE_NT_OFF" not in env:
            return 0, self.SMOKE_OK, self.cfg_for(argv) + self.LSUS_OK
        return 0, self.SERVER_SMOKE_OK, self.server_smoke_err(argv)

    def test_plan_sanitizes_inherited_nt_controls_and_gates_optin(self):
        dirty = {
            "WINEPREFIX": "/p",
            "VMMATE_AGENT": "1",
            "VMMATE_NT_FAULT": "1",
            "VMMATE_X86_TC": "0",
            "VMMATE_NT": "0",
            "VMMATE_NT_EXC": "0",
            "VMMATE_NT_OBJ": "0",
            "VMMATE_NT_ON": "all,suspfast",
            "VMMATE_NT_OFF": "all",
            "VMMATE_NT_ONLY": "NtYieldExecution",
            "VMMATE_NT_FALLBACK": "all",
            "VMMATE_STDERR_FD": "10",
            "VMMATE_X86_REPORT_EVERY": "500",
            "VMMATE_KEEP_STDERR": "1",
        }
        snapshot = dict(dirty)

        generic = ep.lsusholds_plan(dirty, require_both=False)
        self.assertEqual(dirty, snapshot, "lsusholds_plan must not mutate run_env")
        self.assertEqual([m[0] for m in generic], ["default", "default-routes", "control"])
        for name, args, env, kind, check in generic:
            self.assertEqual(kind, "server")
            self.assertEqual(env["VMMATE_X86_STATS"], "1")
            self.assertEqual(env["WINEPREFIX"], "/p")
            self.assertEqual(env["VMMATE_NT_FAULT"], "1")
            self.assertEqual(env["VMMATE_X86_TC"], "0")
            self.assertEqual(args, ["--routes"] if name == "default-routes" else ["--server"])
            self.assertEqual(check, "routes" if name == "default-routes" else "smoke")
            for k in (
                "VMMATE_NT", "VMMATE_NT_EXC", "VMMATE_NT_OBJ", "VMMATE_NT_ONLY",
                "VMMATE_NT_FALLBACK", "VMMATE_STDERR_FD",
                "VMMATE_X86_REPORT_EVERY", "VMMATE_KEEP_STDERR",
            ):
                self.assertNotIn(k, env)
            if name == "control":
                self.assertEqual(env.get("VMMATE_NT_ON"), "suspfast")
                self.assertEqual(env.get("VMMATE_NT_OFF"), "suspfast")
            else:
                self.assertNotIn("VMMATE_NT_ON", env)
                self.assertNotIn("VMMATE_NT_OFF", env)

        explicit = ep.lsusholds_plan(dirty, require_both=True)
        self.assertEqual([m[0] for m in explicit], ["default", "default-routes", "control", "optin"])
        _, args, env, kind, check = explicit[-1]
        self.assertEqual((args, kind, check), ([], "local", "smoke"))
        self.assertEqual(env.get("VMMATE_NT_ON"), "suspfast")
        self.assertEqual(env.get("VMMATE_STDERR_FD"), "10")
        self.assertEqual(env.get("VMMATE_X86_REPORT_EVERY"), "500")
        self.assertEqual(env.get("VMMATE_KEEP_STDERR"), "1")
        for k in ("VMMATE_NT", "VMMATE_NT_EXC", "VMMATE_NT_OBJ", "VMMATE_NT_OFF",
                  "VMMATE_NT_ONLY", "VMMATE_NT_FALLBACK"):
            self.assertNotIn(k, env)

    def assert_mode_fails(self, mode, cases):
        preds = {
            "default": lambda a, e: "--routes" not in a and "VMMATE_NT_ON" not in e,
            "control": lambda _a, e: e.get("VMMATE_NT_ON") == "suspfast" and e.get("VMMATE_NT_OFF") == "suspfast",
            "optin": lambda _a, e: e.get("VMMATE_NT_ON") == "suspfast" and "VMMATE_NT_OFF" not in e,
            "routes": lambda a, _e: "--routes" in a,
        }
        pred = preds[mode]
        for label, make_outcome in cases:
            def resp(argv, env, fn=make_outcome):
                return fn(argv) if pred(argv, env) else self.good_responder(argv, env)
            fails, _, _ = self.run_mocked(resp, require_both=True)
            self.assertEqual(fails, 2, label)

    def test_good_matrix_passes(self):
        fails, calls, _ = self.run_mocked(self.good_responder, require_both=False)
        self.assertEqual(fails, 0)
        self.assertEqual(len(calls), 6)
        self.assertEqual([c[2] for c in calls], [subprocess.DEVNULL] * 6)
        fails, calls, out = self.run_mocked(self.good_responder, require_both=True)
        self.assertEqual(fails, 0)
        self.assertEqual(len(calls), 8)
        # Verify server smoke uses --server, routes uses --routes, optin uses no extra arg.
        self.assertEqual([c[0][2:] for c in calls], [["--server"], ["--routes"], ["--server"], []] * 2)
        self.assertEqual([c[2] for c in calls], [subprocess.DEVNULL, subprocess.DEVNULL, subprocess.DEVNULL, None] * 2)
        routes_x64 = next(ln for ln in out.splitlines() if "lsusholds_x64.exe (default-routes):" in ln)
        self.assertIn("pids=123,124 stats=ok", routes_x64)
        self.assertIn("lsus freeze phase=high ", routes_x64)
        self.assertIn("lsus freeze phase=xproc ", routes_x64)
        self.assertIn("lsus routes ok ", routes_x64)
        smoke_x64 = next(ln for ln in out.splitlines() if "lsusholds_x64.exe (default):" in ln)
        self.assertIn("pids=123 stats=ok", smoke_x64)
        self.assertIn("lsus freeze phase=smoke ", smoke_x64)

        # Cumulative thread-exit rows, 32-bit wrap on resume, and host pid == guest tid all pass.
        lsus_early_zero = (
            "vmmate-x86: lsus: held 0 parks 0 withdrawn native 0 timeout 0 "
            "contexts 0 retired 0 ack avg 0.0 us max 0.0 us\n"
        )
        wrap_smoke = (
            "lsus freeze phase=smoke held_before=4294967295 held_after=4294967295 elapsed_ms=25 "
            "resume_before=4294967295 resume_after=7\n" + self.SMOKE_OK
        )
        def multi_resp(argv, env):
            if "--routes" in argv:
                # Host pid 44 equals guest xproc_tid=44: host and guest PIDs must never be compared.
                arch = " i386" if self.is_x86(argv) else ""
                err = (
                    f"vmmate-x86: process config: pid 44{arch} tso Hardware\n"
                    + self.WIN_BEGIN
                    + f"vmmate-x86: process config: pid 45{arch} tso Hardware\n"
                    + self.STATS_PAIR
                    + self.WIN_END
                    + self.STATS_PAIR
                )
                return 0, self.SERVER_ROUTES_OK, err
            if env.get("VMMATE_NT_ON") == "suspfast" and "VMMATE_NT_OFF" not in env:
                return 0, self.SMOKE_OK, self.cfg_for(argv) + lsus_early_zero + self.LSUS_OK + self.LSUS_OK
            return 0, wrap_smoke, self.server_smoke_err(argv)
        fails, _, _ = self.run_mocked(multi_resp, require_both=True)
        self.assertEqual(fails, 0)

    def test_negative_evidence_fails(self):
        # Bad default: active lsus row, zero-held active row, malformed row/tag, missing config.
        lsus_zero = self.LSUS_OK.replace("held 100", "held 0")
        self.assert_mode_fails("default", [
            (label, lambda a, f=fn: (0, self.SERVER_SMOKE_OK, f(a)))
            for label, fn in (
                ("default-active", lambda a: self.server_smoke_err(a) + self.LSUS_OK),
                ("default-active-zero", lambda a: self.server_smoke_err(a) + lsus_zero),
                ("default-malformed-lsus", lambda a: self.server_smoke_err(a) + "vmmate-x86: lsus: malformed\n"),
                ("default-malformed-tag", lambda a: self.server_smoke_err(a) + "vmmate-x86: lsus broken\n"),
                ("default-no-cfg", lambda _a: self.STATS_PAIR),
            )
        ])

        # Bad opt-in: missing row, zero counters, split across rows, malformed tag/row.
        lsus_split_a = self.LSUS_OK.replace("contexts 64", "contexts 0")
        lsus_split_b = self.LSUS_OK.replace("held 100", "held 0").replace("parks 80", "parks 0")
        self.assert_mode_fails("optin", [
            (label, lambda a, extra=tail: (0, self.SMOKE_OK, self.cfg_for(a) + extra))
            for label, tail in (
                ("optin-missing-lsus", ""),
                ("optin-zero-held", lsus_zero),
                ("optin-zero-parks", self.LSUS_OK.replace("parks 80", "parks 0")),
                ("optin-zero-contexts", lsus_split_a),
                ("optin-split-rows", lsus_split_a + lsus_split_b),
                ("optin-malformed", "vmmate-x86: lsus: broken\n"),
                ("optin-malformed-tag", self.LSUS_OK + "vmmate-x86: lsus broken\n"),
                ("optin-truncated", "vmmate-x86: lsus: held 100 parks 80 withdrawn native 0 timeout 0 contexts 64\n"),
            )
        ])

        # Missing or invalid --routes marker, nonzero rc, and timeout (otherwise valid T1/T2 evidence).
        freezes = self.FREEZE_HIGH + self.FREEZE_XPROC
        self.assert_mode_fails("routes", (
            ("routes-missing", lambda a: (0, freezes + self.SMOKE_OK, self.server_routes_err(a))),
            ("routes-low-high-idx", lambda a: (
                0, freezes + "lsus routes ok low_idx=12 high_idx=16383 xproc_tid=44\n", self.server_routes_err(a),
            )),
            ("routes-high-low-idx", lambda a: (
                0, freezes + "lsus routes ok low_idx=16384 high_idx=16385 xproc_tid=44\n", self.server_routes_err(a),
            )),
            ("routes-nonzero-rc", lambda a: (1, self.SERVER_ROUTES_OK, self.server_routes_err(a))),
            ("routes-timeout", lambda _a: subprocess.TimeoutExpired(["wine"], 120)),
        ))

        # Explicit --only lsusholds fails when a guest binary is missing.
        fails, _, _ = self.run_mocked(self.good_responder, require_both=True, exes=("lsusholds_x64.exe",))
        self.assertEqual(fails, 1)

    def test_t1_server_stats_and_routes_negatives(self):
        # Server smoke T1 negatives (config-only, ndll/periodic-only, missing/misordered/split stats,
        # non-anchored headers, wrong arch, extra/malformed config, unexpected bracket).
        smoke_cases = (
            ("config-only", lambda a: self.cfg_for(a)),
            ("periodic-and-ndll-only", lambda a: (
                self.cfg_for(a) + "vmmate-x86: report 1 pid 123 after 500 ms\nvmmate-x86: ndll: hits 5\n"
            )),
            ("missing-tier2", lambda a: self.cfg_for(a) + self.STATS_THREAD),
            ("missing-thread", lambda a: self.cfg_for(a) + self.STATS_TIER2),
            ("tier2-before-thread", lambda a: self.cfg_for(a) + self.STATS_TIER2 + self.STATS_THREAD),
            ("pair-before-config", lambda a: self.STATS_PAIR + self.cfg_for(a)),
            ("pair-split-across-config", lambda a: self.STATS_THREAD + self.cfg_for(a) + self.STATS_TIER2),
            ("substring-thread", lambda a: self.cfg_for(a) + "prefix " + self.STATS_THREAD + self.STATS_TIER2),
            ("trailing-tier2", lambda a: self.cfg_for(a) + self.STATS_THREAD + self.STATS_TIER2[:-1] + " extra\n"),
            ("wrong-arch", lambda a: self.cfg_for(a, wrong_arch=True) + self.STATS_PAIR),
            ("extra-config", lambda a: self.cfg_for(a) + self.cfg_for(a, child=True) + self.STATS_PAIR),
            ("malformed-config", lambda a: self.cfg_for(a) + "vmmate-x86: process config: broken\n" + self.STATS_PAIR),
            ("unexpected-bracket", lambda a: self.cfg_for(a) + self.WIN_BEGIN + self.STATS_PAIR),
        )
        self.assert_mode_fails("default", [
            (label, lambda a, f=fn: (0, self.SERVER_SMOKE_OK, f(a))) for label, fn in smoke_cases
        ])
        self.assert_mode_fails("control", [
            ("control-config-only", lambda a: (0, self.SERVER_SMOKE_OK, self.cfg_for(a))),
        ])

        # Routes T1 negatives: window brackets, cross-window borrowing, PID clash, wrong arch, missing stats.
        def r_err(a, pre=None, child=None, post=None, begin=self.WIN_BEGIN, end=self.WIN_END):
            pre = self.cfg_for(a) if pre is None else pre
            child = self.cfg_for(a, child=True) + self.STATS_PAIR if child is None else child
            post = self.STATS_PAIR if post is None else post
            return pre + begin + child + end + post

        routes_cases = (
            ("missing-brackets", lambda a: r_err(
                a, pre=self.cfg_for(a) + self.cfg_for(a, child=True), child=self.STATS_PAIR, begin="", end="",
            )),
            ("missing-end", lambda a: r_err(a, post="", end="")),
            ("duplicate-begin", lambda a: r_err(a, pre=self.cfg_for(a) + self.WIN_BEGIN)),
            ("misordered-brackets", lambda a: r_err(a, begin=self.WIN_END, end=self.WIN_BEGIN)),
            ("missing-parent-cfg", lambda a: r_err(a, pre="")),
            ("missing-child-output", lambda a: r_err(a, child="")),
            ("child-config-only", lambda a: r_err(a, child=self.cfg_for(a, child=True))),
            ("child-pair-before-cfg", lambda a: r_err(a, child=self.STATS_PAIR + self.cfg_for(a, child=True))),
            ("missing-parent-post-stats", lambda a: r_err(a, pre=self.cfg_for(a) + self.STATS_PAIR, post="")),
            ("pair-split-across-end", lambda a: r_err(
                a, child=self.cfg_for(a, child=True) + self.STATS_THREAD, post=self.STATS_TIER2,
            )),
            ("pid-clash", lambda a: r_err(a, child=self.cfg_for(a) + self.STATS_PAIR)),
            ("child-wrong-arch", lambda a: r_err(a, child=self.cfg_for(a, child=True, wrong_arch=True) + self.STATS_PAIR)),
            ("parent-wrong-arch", lambda a: r_err(a, pre=self.cfg_for(a, wrong_arch=True))),
            ("extra-post-cfg", lambda a: self.server_routes_err(a) + self.cfg_for(a, child=True)),
            ("routes-active-lsus", lambda a: self.server_routes_err(a) + self.LSUS_OK),
        )
        self.assert_mode_fails("routes", [
            (label, lambda a, f=fn: (0, self.SERVER_ROUTES_OK, f(a))) for label, fn in routes_cases
        ])

    def test_t2_freeze_proof_negatives(self):
        # Server smoke T2 negatives (default and control).
        smoke_bad_outs = (
            ("smoke-old-count-only", self.SMOKE_OK),
            ("smoke-wrong-phase", self.FREEZE_HIGH + self.SMOKE_OK),
            ("smoke-duplicate-phase", self.FREEZE_SMOKE + self.FREEZE_SMOKE + self.SMOKE_OK),
            ("smoke-held-moved", self.FREEZE_SMOKE.replace("held_after=1000", "held_after=1001") + self.SMOKE_OK),
            ("smoke-short-window", self.FREEZE_SMOKE.replace("elapsed_ms=25", "elapsed_ms=24") + self.SMOKE_OK),
            ("smoke-no-resume-move", self.FREEZE_SMOKE.replace("resume_after=2000", "resume_after=1005") + self.SMOKE_OK),
            ("smoke-ulong-overflow", (
                self.FREEZE_SMOKE.replace("held_before=1000", "held_before=4294967296")
                .replace("held_after=1000", "held_after=4294967296") + self.SMOKE_OK
            )),
            ("smoke-malformed", "lsus freeze phase=smoke broken\n" + self.SMOKE_OK),
        )
        self.assert_mode_fails("default", [
            (label, lambda a, out=bad_out: (0, out, self.server_smoke_err(a))) for label, bad_out in smoke_bad_outs
        ])
        self.assert_mode_fails("control", [
            ("control-old-marker", lambda a: (0, self.SMOKE_OK, self.server_smoke_err(a))),
        ])

        # Routes T2 negatives.
        routes_bad_outs = (
            ("routes-old-count-only", self.ROUTES_OK),
            ("routes-missing-xproc", self.FREEZE_HIGH + self.ROUTES_OK),
            ("routes-missing-high", self.FREEZE_XPROC + self.ROUTES_OK),
            ("routes-swapped-phases", self.FREEZE_XPROC + self.FREEZE_HIGH + self.ROUTES_OK),
            ("routes-high-moved", self.FREEZE_HIGH.replace("held_after=500", "held_after=501") + self.FREEZE_XPROC + self.ROUTES_OK),
            ("routes-xproc-short", self.FREEZE_HIGH + self.FREEZE_XPROC.replace("elapsed_ms=30", "elapsed_ms=10") + self.ROUTES_OK),
            ("routes-xproc-no-resume", self.FREEZE_HIGH + self.FREEZE_XPROC.replace("resume_after=2200", "resume_after=1502") + self.ROUTES_OK),
        )
        self.assert_mode_fails("routes", [
            (label, lambda a, out=bad_out: (0, out, self.server_routes_err(a))) for label, bad_out in routes_bad_outs
        ])


class LacksHelper(unittest.TestCase):
    def test_arm64_default_fails(self):
        buf = io.StringIO()
        with mock.patch.object(ep, "ARCH", "arm64"), \
             mock.patch.dict(os.environ, {}, clear=False), \
             contextlib.redirect_stdout(buf):
            os.environ.pop("VMMATE_PROBES_OLD_ENGINE", None)
            rc = ep.lacks("fileio fileio.exe: no listing or hidden bit answered")
        self.assertEqual(rc, 1)
        out = buf.getvalue().strip()
        self.assertTrue(out.startswith("FAIL  fileio fileio.exe: no listing or hidden bit answered"), out)
        self.assertIn("(VMMATE_PROBES_OLD_ENGINE=1 skips it on an older engine)", out)

    def test_arm64_old_engine_skips(self):
        buf = io.StringIO()
        with mock.patch.object(ep, "ARCH", "arm64"), \
             mock.patch.dict(os.environ, {"VMMATE_PROBES_OLD_ENGINE": "1"}), \
             contextlib.redirect_stdout(buf):
            rc = ep.lacks("capdev: engine without the capture gate")
        self.assertEqual(rc, 0)
        self.assertEqual(buf.getvalue().strip(), "SKIP  capdev: engine without the capture gate")

    def test_x86_64_skips(self):
        buf = io.StringIO()
        with mock.patch.object(ep, "ARCH", "x86_64"), \
             mock.patch.dict(os.environ, {}, clear=False), \
             contextlib.redirect_stdout(buf):
            os.environ.pop("VMMATE_PROBES_OLD_ENGINE", None)
            rc = ep.lacks("regfonts: engine without the registry font snapshot (patch 0020)")
        self.assertEqual(rc, 0)
        self.assertEqual(buf.getvalue().strip(), "SKIP  regfonts: engine without the registry font snapshot (patch 0020)")


class WinecoreaudioBytes(unittest.TestCase):
    def test_reads_marks_from_winecoreaudio_wine_so(self):
        with tempfile.TemporaryDirectory(prefix="test-wca-") as td:
            bindir = os.path.join(td, "bin")
            unixdir = os.path.join(td, "lib", "wine", "aarch64-unix")
            os.makedirs(bindir)
            os.makedirs(unixdir)
            wine = os.path.join(bindir, "wine")
            open(wine, "wb").close()
            # Rust provider took winecoreaudio.so without Wine's marks; Wine's sits in winecoreaudio_wine.so
            with open(os.path.join(unixdir, "winecoreaudio.so"), "wb") as fh:
                fh.write(b"rust-provider-placeholder")
            marks = b"VMMATE_CAPTURE\0" + ep.RENDER_GATE_MARK + b"\0CoreAudio did not answer in\0"
            with open(os.path.join(unixdir, "winecoreaudio_wine.so"), "wb") as fh:
                fh.write(marks)
            got = ep.winecoreaudio_bytes(wine)
            self.assertIn(b"rust-provider-placeholder", got)
            self.assertIn(b"VMMATE_CAPTURE", got)
            self.assertIn(ep.RENDER_GATE_MARK, got)
            self.assertIn(b"CoreAudio did not answer in", got)


class SummaryAndExitCodes(unittest.TestCase):
    def test_counting_report_and_incomplete(self):
        s = ep.RunSummary(["a", "b", "c", "d"], only=False)
        out = io.StringIO()
        with contextlib.redirect_stdout(out), s.capture():
            with s.probe("a"):
                print("PASS  a one")
                print("XFAIL a two")
                print("XPASS a three")
                print("INFO  a ignored")
                print("KNOWN a ignored")
                print("PASSED ignored")
                print("      indented FAIL ignored")
            with s.probe("b"):
                print("SKIP  b: host reason")
                print("SKIP  b second: offline")
            with s.probe("c"):
                print("FAIL  c broken")
        self.assertEqual(s.counts, {"PASS": 1, "FAIL": 1, "XFAIL": 1, "XPASS": 1, "SKIP": 2})
        self.assertEqual(s.skipped, ["b: host reason", "b second: offline"])
        self.assertEqual(s.no_result(), ["d"])

        rep = io.StringIO()
        s.print_report(incomplete=False, file=rep)
        lines = rep.getvalue().splitlines()
        self.assertEqual(lines, [
            "engine-probes: 1 PASS, 1 FAIL, 1 XFAIL, 1 XPASS, 2 SKIP",
            "skipped: b: host reason",
            "skipped: b second: offline",
            "no result: d",
        ])

        rep_inc = io.StringIO()
        s.print_report(incomplete=True, file=rep_inc)
        self.assertIn("INCOMPLETE", rep_inc.getvalue().splitlines()[0])

    def test_exit_codes_only_vs_default(self):
        # default run: skips do not change exit code
        s = ep.RunSummary(["a", "b"], only=False)
        with contextlib.redirect_stdout(io.StringIO()), s.capture():
            with s.probe("a"):
                print("PASS  a ok")
            with s.probe("b"):
                print("SKIP  b: host reason")
        self.assertEqual(s.exit_code(0), 0)

        # default run: a probe with no row exits 1
        s = ep.RunSummary(["a", "b"], only=False)
        with contextlib.redirect_stdout(io.StringIO()), s.capture():
            with s.probe("a"):
                print("PASS  a ok")
        self.assertEqual(s.exit_code(0), 1)

        # --only: skip-only probe with no failure exits 3
        s = ep.RunSummary(["a", "b"], only=True)
        with contextlib.redirect_stdout(io.StringIO()), s.capture():
            with s.probe("a"):
                print("PASS  a ok")
            with s.probe("b"):
                print("SKIP  b: host reason")
        self.assertEqual(s.exit_code(0), 3)

        # --only: probe with PASS and SKIP exits 0
        s = ep.RunSummary(["hostleak"], only=True)
        with contextlib.redirect_stdout(io.StringIO()), s.capture():
            with s.probe("hostleak"):
                print("PASS  hostleak hostleak.exe: ok")
                print("SKIP  hostleak-egress hostleak.exe connected socket: offline")
        self.assertEqual(s.exit_code(0), 0)

        # --only: probe with no row exits 1 even when another probe only skipped
        s = ep.RunSummary(["a", "b"], only=True)
        with contextlib.redirect_stdout(io.StringIO()), s.capture():
            with s.probe("b"):
                print("SKIP  b: host reason")
        self.assertEqual(s.exit_code(0), 1)

        # --only: failure beats skip-only (exits 1, not 3)
        s = ep.RunSummary(["a", "b"], only=True)
        with contextlib.redirect_stdout(io.StringIO()), s.capture():
            with s.probe("a"):
                print("FAIL  a bad")
            with s.probe("b"):
                print("SKIP  b: host reason")
        self.assertEqual(s.exit_code(1), 1)


class FpxProbe(unittest.TestCase):
    def run_fpx(self, responder, exes=("fpxx64.exe", "fpx32.exe"), bits=("", "x64", "32"), arch="arm64"):
        calls = []

        def fake_run(argv, env=None, cwd=None, stdout=None, stderr=None, timeout=None):
            calls.append((argv, dict(env or {})))
            rc, out = responder(argv, env or {})
            return subprocess.CompletedProcess(argv, rc, out.encode(), b"")

        with tempfile.TemporaryDirectory(prefix="test-fpx-") as drive_c:
            for name in exes:
                open(os.path.join(drive_c, name), "wb").close()
            buf = io.StringIO()
            with mock.patch.object(ep, "ARCH", arch), \
                 mock.patch.object(ep, "BITS", bits), \
                 mock.patch.object(ep.subprocess, "run", side_effect=fake_run), \
                 contextlib.redirect_stdout(buf):
                fails = ep.fpx_probe("/fake/wine", {"WINEPREFIX": "/p", "VMMATE_X86_EXACT_DE": "1"}, drive_c)
        return fails, calls, buf.getvalue()

    def test_default_allows_only_denormal_line_and_exact_de_requires_all_pass(self):
        def resp(argv, env):
            arch = "i386" if argv[1].endswith("32.exe") else "x64"
            if env.get("VMMATE_X86_EXACT_DE") == "1":
                return 0, f"PASS all\nFPX-ENGINE {arch}: 186 passed, 0 failed, 0 expected to differ\n"
            return 1, f"{ep.FPX_ALLOWED_DE_FAIL}\nFPX-ENGINE {arch}: 185 passed, 1 failed, 0 expected to differ\n"

        fails, calls, out = self.run_fpx(resp)
        self.assertEqual(fails, 0, out)
        self.assertEqual(len(calls), 4)
        self.assertNotIn("VMMATE_X86_EXACT_DE", calls[0][1])
        self.assertEqual(calls[1][1].get("VMMATE_X86_EXACT_DE"), "1")
        self.assertIn(f"XFAIL fpx fpxx64.exe (default): {ep.FPX_ALLOWED_DE_FAIL}", out)
        self.assertIn("PASS  fpx fpxx64.exe (default):", out)
        self.assertIn("PASS  fpx fpxx64.exe (exact_de):", out)
        self.assertNotIn("FAIL  fpx fpx.exe", out)
        self.assertNotIn("SKIP  fpx fpx.exe", out)

    def test_other_failure_in_default_fails(self):
        def resp(argv, env):
            arch = "i386" if argv[1].endswith("32.exe") else "x64"
            if env.get("VMMATE_X86_EXACT_DE") == "1":
                return 0, f"FPX-ENGINE {arch}: 186 passed, 0 failed, 0 expected to differ\n"
            return 1, f"FAIL unmasked3.sse.denormal.mxcsr_sticky_flags got 0x1 want 0x2\nFPX-ENGINE {arch}: 185 passed, 1 failed, 0 expected to differ\n"

        fails, _, out = self.run_fpx(resp, exes=("fpxx64.exe",))
        self.assertEqual(fails, 2, out)
        self.assertIn("FAIL  fpx fpxx64.exe (default):", out)
        self.assertIn("FAIL  fpx fpx32.exe: not built", out)

    def test_exact_de_rejects_denormal_failure(self):
        def resp(argv, env):
            arch = "i386" if argv[1].endswith("32.exe") else "x64"
            return 1, f"{ep.FPX_ALLOWED_DE_FAIL}\nFPX-ENGINE {arch}: 185 passed, 1 failed, 0 expected to differ\n"

        fails, _, out = self.run_fpx(resp, exes=("fpxx64.exe", "fpx32.exe"))
        self.assertEqual(fails, 2, out)
        self.assertIn("PASS  fpx fpxx64.exe (default):", out)
        self.assertIn(f"FAIL  fpx fpxx64.exe (exact_de): {ep.FPX_ALLOWED_DE_FAIL}", out)
        self.assertIn("FAIL  fpx fpxx64.exe (exact_de): exit 1", out)


class UnbuiltAndNdllPerfGate(unittest.TestCase):
    def test_unbuilt_counts_as_failure(self):
        s = ep.RunSummary(["svcstart"], only=True)
        out = io.StringIO()
        with contextlib.redirect_stdout(out), s.capture():
            with s.probe("svcstart"):
                rc = ep.unbuilt("svcstart", "svcstart_x64")
        self.assertEqual(rc, 1)
        self.assertEqual(out.getvalue().strip(), "FAIL  svcstart svcstart_x64.exe: not built")
        self.assertEqual(s.counts["FAIL"], 1)
        self.assertEqual(s.counts["SKIP"], 0)
        self.assertEqual(s.exit_code(rc), 1)

    def test_lsusholds_missing_binary_fails_even_when_require_both_false(self):
        t = LsusholdsProbe()
        fails, _, out = t.run_mocked(t.good_responder, require_both=False, exes=("lsusholds_x64.exe",))
        self.assertEqual(fails, 1, out)
        self.assertIn("FAIL  lsusholds lsusholds_x86.exe: not built", out)
        self.assertNotIn("SKIP", out)

    def test_ndll_perf_gate_missing_inputs_fails_never_skips(self):
        gate = os.path.join(HERE, "ndll-perf-gate.sh")
        with tempfile.TemporaryDirectory(prefix="test-ndll-gate-") as home:
            env = {k: v for k, v in os.environ.items() if not k.startswith(("VMMATE_NDLL_PERF_", "VMMATE_GATE_"))}
            env["HOME"] = home
            p = subprocess.run(["bash", gate], env=env, capture_output=True, text=True, timeout=30)
        combined = p.stdout + p.stderr
        self.assertEqual(p.returncode, 1, combined)
        self.assertNotIn("SKIP", combined)
        fail_lines = [ln for ln in p.stdout.splitlines() if ln.startswith("FAIL  ndll perf: ")]
        self.assertEqual(len(fail_lines), 4, combined)
        for token in ("Wine.app", "bases/win64-ref1", "tools/winegcc/winegcc", "sources/wine/include"):
            self.assertTrue(any(token in ln and ln.endswith(" missing") for ln in fail_lines), (token, fail_lines))
        for var in ("VMMATE_NDLL_PERF_REF", "VMMATE_NDLL_PERF_BASE",
                    "VMMATE_NDLL_PERF_WINE_BUILD", "VMMATE_NDLL_PERF_WINE_SRC"):
            self.assertIn(var, p.stdout)


class FileioFileshareWmstressProbes(unittest.TestCase):
    def test_fileio_default_zero_counters_and_nonzero_dir_local_fails(self):
        def run_case(default_stats, console_default_stats="", console_out=None):
            calls = []

            def fake_run(argv, env=None, cwd=None, stdout=None, stderr=None, timeout=None):
                if argv[0].endswith("wineserver"):
                    return subprocess.CompletedProcess(argv, 0, b"", b"")
                out_arg = argv[2]
                mode = out_arg.rsplit("-", 1)[1].removesuffix(".txt")
                calls.append((mode, dict(env or {})))
                with open(os.path.join(cwd, out_arg[3:]), "wb") as fh:
                    fh.write(b"line 1\n== end\n")
                stats = {
                    "wine": "dir-local 0 hidden-local 0",
                    "default": default_stats,
                    "k4": "dir-local 5 dir-server 1 hidden-local 3 hidden-server 1",
                    "obj0": "dir-local 0 hidden-local 0",
                    "verify": "file-verified 6 file-vdiff 0",
                    "named": "dir-local 0 hidden-local 0",
                }[mode]
                if stderr is not None and stderr != subprocess.DEVNULL:
                    stderr.write(f"vmmate-nt: file pid 1: {stats}\n")
                return subprocess.CompletedProcess(argv, 0, b"", b"")

            def fake_pty(argv, env, cwd, err, timeout):
                name = os.path.basename(err.name)
                mode = name.removeprefix("fc-fileio-").removesuffix(".log")
                stats = {
                    "wine": "console-nowait 0 console-mode-local 0",
                    "default": console_default_stats or "console-nowait 0 console-mode-local 0 conring-write 0",
                    "k4": "console-nowait 10 console-waited 1 console-mode-local 5 console-mode-server 1",
                    "k4-2": "console-nowait 10 console-waited 1 console-mode-local 5 console-mode-server 1",
                    "k4-3": "console-nowait 10 console-waited 1 console-mode-local 5 console-mode-server 1",
                    "k4-4": "console-nowait 10 console-waited 1 console-mode-local 5 console-mode-server 1",
                    "nobatch": "console-nowait 0 console-mode-local 0",
                    "nomode": "console-nowait 10 console-mode-local 0",
                    "verify": "file-verified 4 file-vdiff 0",
                }[mode]
                err.write(f"vmmate-nt: file pid 2: {stats}\n")
                return 0, (console_out or {}).get(mode, b"hello\r\r\n== end\r\r\n")

            with tempfile.TemporaryDirectory(prefix="test-fileio-") as drive_c:
                open(os.path.join(drive_c, "fileio.exe"), "wb").close()
                buf = io.StringIO()
                with mock.patch.object(ep, "ARCH", "arm64"), \
                     mock.patch.object(ep, "BITS", ("",)), \
                     mock.patch.object(ep.subprocess, "run", side_effect=fake_run), \
                     mock.patch.object(ep, "run_on_pty", side_effect=fake_pty), \
                     contextlib.redirect_stdout(buf):
                    fails = ep.fileio_probe("/fake/bin/wine", {"WINEPREFIX": "/p"}, drive_c)
            return fails, calls, buf.getvalue()

        fails, calls, out = run_case("dir-local 0 hidden-local 0")
        self.assertEqual(fails, 0, out)
        by_mode = dict(calls)
        self.assertNotIn("VMMATE_NT_ON", by_mode["default"])
        self.assertEqual(by_mode["k4"].get("VMMATE_NT_ON"), "file_inproc")
        self.assertEqual(by_mode["named"].get("VMMATE_NT_ON"), "file_inproc")
        self.assertEqual(by_mode["named"].get("VMMATE_NT_OFF"), ep.FILE_INPROC_NAMES)
        def_row = next(ln for ln in out.splitlines() if "fileio fileio.exe default" in ln)
        self.assertTrue(def_row.startswith("PASS  "), def_row)
        self.assertIn("; not checked here, off by default: listings in the process, hidden bit from the cache", def_row)
        con_row = next(ln for ln in out.splitlines() if "fileio fileio.exe console default" in ln)
        self.assertTrue(con_row.startswith("PASS  "), con_row)
        self.assertIn("; not checked here, off by default: writes completed at once, mode answered in the process, console ring", con_row)

        fails, _, out = run_case("dir-local 1 hidden-local 0")
        self.assertEqual(fails, 1, out)
        def_row = next(ln for ln in out.splitlines() if "fileio fileio.exe default" in ln)
        self.assertTrue(def_row.startswith("FAIL  "), def_row)
        self.assertIn("dir-local 1", def_row)
        self.assertIn("; not checked here, off by default: listings in the process, hidden bit from the cache", def_row)

        # one extra carriage return: expected only where console writes are batched
        extra, lost = b"hello\r\r\r\n== end\r\r\n", b"hell\r\r\r\n== end\r\r\n"
        for mode, text, tag in (("k4-2", extra, "XFAIL"), ("verify", extra, "XFAIL"), ("default", extra, "FAIL"),
                                ("nobatch", extra, "FAIL"), ("k4-2", lost, "FAIL")):
            fails, _, out = run_case("dir-local 0 hidden-local 0", console_out={mode: text})
            row = next(ln for ln in out.splitlines() if f"fileio fileio.exe console {mode:7}:" in ln)
            self.assertTrue(row.startswith(tag + "  "), row)
            self.assertEqual(fails, tag == "FAIL", out)

    def test_fileshare_default_fails_when_open_local_nonzero(self):
        def run_case(off_stats):
            def fake_run(argv, env=None, cwd=None, stdout=None, stderr=None, timeout=None):
                if argv[0].endswith("wineserver"):
                    return subprocess.CompletedProcess(argv, 0, b"", b"")
                out_arg = argv[2]
                mode = out_arg.rsplit("-", 1)[1].removesuffix(".txt")
                with open(os.path.join(cwd, out_arg[3:]), "wb") as fh:
                    fh.write(b"case 1\n== end\n")
                stats = {
                    "off": off_stats,
                    "named": "open-local 0 create-local 0 rename-local 0 link-local 0 overwrite-local 0",
                    "local": "open-local 12 rename-local 2 link-local 1 create-local 5 overwrite-local 3",
                    "nocreate": "open-local 10 create-local 0",
                    "fallbk": "open-local 10 create-local 0 create-local-fallback 4",
                    "nowrite": "open-local 10 overwrite-local 0",
                    "file0": "open-local 0 create-local 0 rename-local 0 link-local 0 overwrite-local 0",
                    "verify": "file-verified 20 file-vdiff 0 file-vraced 0",
                }[mode]
                if stderr is not None and stderr != subprocess.DEVNULL:
                    stderr.write(f"vmmate-nt: file pid 1: {stats}\n")
                return subprocess.CompletedProcess(argv, 0, b"", b"")

            with tempfile.TemporaryDirectory(prefix="test-fileshare-") as drive_c:
                open(os.path.join(drive_c, "fileshare.exe"), "wb").close()
                buf = io.StringIO()
                with mock.patch.object(ep, "ARCH", "arm64"), \
                     mock.patch.object(ep, "BITS", ("",)), \
                     mock.patch.object(ep.subprocess, "run", side_effect=fake_run), \
                     contextlib.redirect_stdout(buf):
                    fails = ep.fileshare_probe("/fake/bin/wine", {"WINEPREFIX": "/p"}, drive_c)
            return fails, buf.getvalue()

        fails, out = run_case("open-local 0 create-local 0 rename-local 0 link-local 0 overwrite-local 0")
        self.assertEqual(fails, 0, out)
        off_row = next(ln for ln in out.splitlines() if "fileshare fileshare.exe off" in ln)
        self.assertTrue(off_row.startswith("PASS  "), off_row)
        self.assertIn("; not checked here, off by default: files opened, created, renamed, linked and overwritten in the process", off_row)

        fails, out = run_case("open-local 1 create-local 0")
        self.assertEqual(fails, 1, out)
        off_row = next(ln for ln in out.splitlines() if "fileshare fileshare.exe off" in ln)
        self.assertTrue(off_row.startswith("FAIL  "), off_row)
        self.assertIn("open-local 1", off_row)

    def test_wmstress_control_fails_when_control_exits_0_and_handles_timeout(self):
        def run_case(ctrl_rc, ctrl_text, verify1_timeout=False):
            def fake_run(argv, env=None, cwd=None, stdout=None, stderr=None, timeout=None):
                if argv[0].endswith("wineserver"):
                    return subprocess.CompletedProcess(argv, 0, b"", b"")
                out_path = os.path.join(cwd, argv[2][3:])
                if len(argv) > 4 and argv[4] == "hang":
                    with open(out_path, "w") as fh:
                        fh.write(ctrl_text)
                    return subprocess.CompletedProcess(argv, ctrl_rc, b"", b"")
                if verify1_timeout and argv[2].endswith("-1.txt"):
                    raise subprocess.TimeoutExpired(argv, timeout)
                with open(out_path, "w") as fh:
                    fh.write("thread 0: ops 10 reads 2 paints 3\nleft invalid after quiescing: 0\n== end\n")
                if stderr is not None and stderr != subprocess.DEVNULL:
                    hits = ",".join(["0"] * 15 + ["7", "0"])
                    stderr.write(f"userfast-stats pid=1 hits={hits} misses=0 verify_bad=0 races=0\n")
                return subprocess.CompletedProcess(argv, 0, b"", b"")

            with tempfile.TemporaryDirectory(prefix="test-wmstress-") as drive_c:
                buf = io.StringIO()
                with mock.patch.object(ep, "ARCH", "arm64"), \
                     mock.patch.object(ep, "BITS", ("",)), \
                     mock.patch.object(ep.subprocess, "run", side_effect=fake_run), \
                     contextlib.redirect_stdout(buf):
                    fails = ep.wmstress_probe("/fake/bin/wine", {"WINEPREFIX": "/p"}, drive_c)
            return fails, buf.getvalue()

        fails, out = run_case(3, "deadlock: thread(s) still running, barrier count 3\n")
        self.assertEqual(fails, 0, out)
        ctrl_row = next(ln for ln in out.splitlines() if "wmstress wmstress.exe control:" in ln)
        self.assertTrue(ctrl_row.startswith("PASS  "), ctrl_row)

        fails, out = run_case(0, "left invalid after quiescing: 0\n== end\n")
        self.assertEqual(fails, 1, out)
        ctrl_row = next(ln for ln in out.splitlines() if "wmstress wmstress.exe control:" in ln)
        self.assertTrue(ctrl_row.startswith("FAIL  "), ctrl_row)

        fails, out = run_case(3, "deadlock: thread(s) still running, barrier count 3\n", verify1_timeout=True)
        self.assertEqual(fails, 1, out)
        main_row = next(ln for ln in out.splitlines() if "wmstress wmstress.exe 20 s:" in ln)
        self.assertTrue(main_row.startswith("FAIL  "), main_row)
        self.assertIn("exit timeout", main_row)


class SuspackFrozen(unittest.TestCase):
    """suspack_timeout_run stops and continues the child a stand-in program names, and leaves nothing stopped."""
    PROG = r'''
import os, subprocess, sys
name = "suspack-frozen-%s-1" % sys.argv[2]
kid = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(120)", "child", name])
def state(): return subprocess.run(["ps", "-o", "stat=", "-p", str(kid.pid)], capture_output=True, text=True).stdout.strip()[:1]
def ask(what, who):
    print(what, who, flush=True)
    return sys.stdin.readline().strip()
print("kid", kid.pid, flush=True)
if sys.argv[1] == "unknown":
    print(ask("freeze", "suspack-frozen-%s-none" % sys.argv[2]), flush=True); kid.kill(); sys.exit(0)
if sys.argv[1] == "die-before": os._exit(3)
if sys.argv[1] == "die-asking":
    print("freeze", name, flush=True); os._exit(3)
print(ask("freeze", name), state(), flush=True)
if sys.argv[1] == "die": os._exit(3)
print(ask("thaw", name), "stopped" if state() == "T" else "runs", flush=True)
if sys.argv[1] == "die-after": os._exit(3)
kid.kill()
print("suspack ok", flush=True)
'''

    def go(self, mode):
        with tempfile.TemporaryDirectory(prefix="test-suspack-") as d:
            env = {"PATH": "/usr/bin:/bin", "WINEPREFIX": d}
            code, out, err = ep.suspack_timeout_run([sys.executable, "-c", self.PROG, mode], env, d, limit=60)
        self.assertEqual(err, "")
        pid = next(ln.split()[1] for ln in out if ln.startswith("kid"))
        return code, out, subprocess.run(["ps", "-o", "stat=", "-p", pid], capture_output=True, text=True).stdout.strip()

    def test_stops_and_continues(self):
        code, out, left = self.go("ok")
        self.assertEqual((code, out[-1]), (0, "suspack ok"), out)
        self.assertIn("done T", out)
        self.assertIn("done runs", out)

    def test_no_such_child(self):
        code, out, _ = self.go("unknown")
        self.assertEqual((code, out[-1]), (0, "no"), out)

    def test_program_dies_with_its_child_stopped(self):
        code, out, left = self.go("die")
        self.assertEqual(code, 3, out)
        self.assertIn("done T", out)
        self.assertIn(left[:1], ("", "Z"))

    def test_program_dies_with_its_child_running(self):
        for mode in ("die-before", "die-after"):
            with self.subTest(mode):
                t0 = time.monotonic()
                code, out, left = self.go(mode)
                self.assertEqual(code, 3, out)
                self.assertIn(left[:1], ("", "Z"))
                self.assertLess(time.monotonic() - t0, 50)

    def test_program_dies_while_the_child_is_looked_up(self):
        real = ep.frozen_pids

        def slow(name):
            pids = real(name)
            if name.endswith("-1"):
                time.sleep(2)
            return pids

        t0 = time.monotonic()
        with mock.patch.object(ep, "frozen_pids", side_effect=slow):
            code, out, left = self.go("die-asking")
        self.assertEqual(code, 3, out)
        self.assertIn(left[:1], ("", "Z"))
        self.assertLess(time.monotonic() - t0, 50)


if __name__ == "__main__":
    sys.exit(0 if unittest.main(exit=False, verbosity=1).result.wasSuccessful() else 1)
