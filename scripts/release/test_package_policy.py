#!/usr/bin/env python3 -I
import contextlib
import datetime
import hashlib
import json
import os
import plistlib
import re
import runpy
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from typing import Any, Dict, Iterator
from unittest import mock

sys.dont_write_bytecode = True

REPO_ROOT = Path(__file__).resolve().parents[2]
POLICY_PATH, PACKAGE_SH, ENGINE_NOTICES_SH = (
    REPO_ROOT / "scripts/release/package_policy.py",
    REPO_ROOT / "scripts/package.sh",
    REPO_ROOT / "scripts/engine-notices.sh",
)
NOTICES_TSV, NOTICE_TEXTS_TSV, USER_COPY_README = (
    REPO_ROOT / "engine/notices.tsv",
    REPO_ROOT / "engine/notice-texts.tsv",
    REPO_ROOT / "engine/user-copy/README.txt",
)
PP = SimpleNamespace(**runpy.run_path(str(POLICY_PATH)))
PP_GLOBS = PP.validate_release_inputs.__globals__


def _sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


_SAMPLE_WINE_LICENSE = (
    b"Wine is free software; you can redistribute it and/or modify it under the terms of the "
    b"GNU Lesser General Public License as published by the Free Software Foundation.\n"
)
_SAMPLE_WINE_AUTHORS = (
    b"Wine is developed by the Wine project authors and contributors; see the Wine git history "
    b"for the complete list of copyright holders and contributors.\n"
)
_SAMPLE_LGPL21 = (
    b"GNU LESSER GENERAL PUBLIC LICENSE Version 2.1, February 1999. "
    b"Fixture LGPL-2.1 text used for offline package policy testing.\n"
)
_SAMPLE_CC0 = (
    b"CC0 1.0 Universal Public Domain Dedication. "
    b"Fixture CC0-1.0 text used for offline package policy testing without reading other repo files.\n"
)
_SAMPLE_NOTICE = (
    b"VMMate third-party notices and attributions.\n"
    b"This fixture NOTICE file carries no draft markers and satisfies the release policy byte check.\n"
)
_SAMPLE_LICENSING = (
    b"# VMMate Licensing\n\n"
    b"VMMate's own application code is licensed under GPL-3.0-or-later.\n"
    b"The Wine-derived engine and LGPL modules are licensed under LGPL-2.1-or-later.\n"
    b"Recipes and data files marked as public domain dedications use CC0-1.0.\n"
)
_GPL3_BYTES = (REPO_ROOT / "licenses/vmmate/GPL-3.0.txt").read_bytes()


def _write(path: Path, data: bytes, mode: int = 0o644) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    path.chmod(mode)
    return path


def _sources_tsv_bytes(files: Dict[str, bytes]) -> bytes:
    lines = ["# fixture SOURCES.tsv\n"]
    for fn, blob in sorted(files.items()):
        lines.append(f"vmmate\t{fn}\t{_sha256(blob)}\tfixture\n")
    return "".join(lines).encode("utf-8")


@contextlib.contextmanager
def _approved_env(fx: Dict[str, Any], head: str = "", clean: bool = True) -> Iterator[None]:
    h = head or fx["freeze"]
    with mock.patch.dict(
        PP._pi(),
        {"_git_repo_state": lambda _r: (h, clean), "_canonicalize_freeze": lambda _r, raw: raw.lower()},
    ):
        yield


def _build_fixture(
    tmp: Path, ver: str = "1.2.3", dt_s: str = "2026-12-23", build: str = "202612232147"
) -> Dict[str, Any]:
    repo, ext, app, freeze = tmp / "repo", tmp / "ext", tmp / "stage/vmmate.app", "a" * 40
    url = f"https://downloads.vmmate.com/releases/v{ver}/vmmate-{ver}-engine-source.tar.gz"
    _write(repo / "NOTICE", _SAMPLE_NOTICE)
    _write(repo / "LICENSE", _GPL3_BYTES)
    _write(repo / "LICENSING.md", _SAMPLE_LICENSING)
    vlics = {
        "GPL-3.0.txt": _GPL3_BYTES,
        "LGPL-2.1.txt": _SAMPLE_LGPL21,
        "CC0-1.0.txt": _SAMPLE_CC0,
    }
    for fn, blob in vlics.items():
        _write(repo / "licenses/vmmate" / fn, blob)
    _write(repo / "licenses/vmmate/SOURCES.tsv", _sources_tsv_bytes(vlics))
    offer_t = (
        f"Corresponding engine source for vmmate {ver} is available at:\n"
        f"vmmate version: {ver}\n"
        f"vmmate freeze: {freeze}\n"
        f"{url}\n"
    )
    offer_b = offer_t.encode("utf-8")
    offer_p = _write(ext / "source-offer.txt", offer_b)
    manifest = {
        "version": ver,
        "freeze": freeze,
        "date": dt_s,
        "offer_url": url,
        "offer_sha256": _sha256(offer_b),
    }
    manifest_p = _write(ext / "release.json", (json.dumps(manifest, sort_keys=True) + "\n").encode("utf-8"))
    shutil.copytree(repo / "licenses/vmmate", app / PP.VMMATE_LICENSES_REL)
    fx = {
        "repo": repo,
        "ext": ext,
        "app": app,
        "manifest": manifest,
        "manifest_p": manifest_p,
        "offer_p": offer_p,
        "freeze": freeze,
        "ver": ver,
        "build": build,
    }
    with _approved_env(fx):
        ev = PP.validate_release_inputs(str(repo), str(manifest_p), str(offer_p), freeze, ver)
        PP.stage_vmmate_legal_files(str(app), ev)
    _write(app / PP.WINE_LGPL_REL, (repo / "licenses/vmmate/LGPL-2.1.txt").read_bytes())
    _write(app / "Contents/Resources/licenses/Wine-LICENSE.txt", _SAMPLE_WINE_LICENSE)
    _write(app / "Contents/Resources/licenses/Wine-AUTHORS.txt", _SAMPLE_WINE_AUTHORS)
    _write(app / PP.NOTICES_REL, f"VMMate {ver}: licences\n{offer_t}".encode("utf-8"))
    for rel, bid in (
        ("Contents/Info.plist", "com.oleg.vmmate"),
        (PP.REQUIRED_LOADER_REL, "com.oleg.vmmate.xarch"),
        (PP.OPTIONAL_LOADER_RELS[0], "com.oleg.vmmate.xarch"),
    ):
        _write(
            app / rel,
            plistlib.dumps(
                {"CFBundleIdentifier": bid, "CFBundleShortVersionString": ver, "CFBundleVersion": build}
            ),
        )
    _write(
        app / PP.ENGINE_MANIFEST_REL,
        json.dumps({"name": "wine-test-pkg", "package": f"vmmate {ver} (scripts/package.sh)"}).encode("utf-8"),
    )
    _write(
        app / PP.PROVENANCE_REL,
        json.dumps(
            {
                "schema": 1,
                "version": ver,
                "build": build,
                "mode": "release",
                "freeze": freeze,
                "source": {"commit": freeze, "clean": True},
                "engine_stamp": {"present": True},
                "source_offer": {"state": "provided", "sha256": manifest["offer_sha256"]},
                "publishable": True,
            },
            sort_keys=True,
        ).encode("utf-8"),
    )
    return fx


class TestPackagePolicy(unittest.TestCase):
    def test_version_url_and_token_tables(self) -> None:
        for ok in ("0.1.0", "1.0.0", "999999999.999999999.999999999"):
            self.assertEqual(PP.validate_version(ok), ok)
        for bad in (
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.2.3-rc1",
            "1.2.3+1",
            "1000000000.0.0",
            "../1.2.3",
            "1.2.3\n",
            123,
            None,
        ):
            with self.assertRaises(PP.PolicyError, msg=f"version {bad!r}"):
                PP.validate_version(bad)
        for ok in (
            "https://downloads.vmmate.com/releases/v1.2.3/src.tar.gz",
            "https://downloads.vmmate.com:443/v1.2.3/src.tar.gz",
        ):
            self.assertEqual(PP.validate_immutable_https_url(ok), ok)
        for bad in (
            "",
            "http://downloads.vmmate.com/v1/s.tgz",
            "file:///tmp/s.tgz",
            "https://localhost/v1/s.tgz",
            "https://127.0.0.1/v1/s.tgz",
            "https://a.local/v1/s.tgz",
            "https://a.invalid/v1/s.tgz",
            "https://a.example/v1/s.tgz",
            "https://a.test/v1/s.tgz",
            "https://example.com/v1/s.tgz",
            "https://example.net/v1/s.tgz",
            "https://example.org/v1/s.tgz",
            "https://dl.example.com/v1/s.tgz",
            "https://a.b.example.net/v1/s.tgz",
            "https://dl.example.org/v1/s.tgz",
            "https://intranet/v1/s.tgz",
            "https://u@downloads.vmmate.com/v1/s.tgz",
            "https://downloads.vmmate.com:8443/v1/s.tgz",
            "https://downloads.vmmate.com:/v1/s.tgz",
            "https://downloads.vmmate.com:0443/v1/s.tgz",
            "https://Downloads.Vmmate.com/v1/s.tgz",
            "https://downloads.vmmate.com./v1/s.tgz",
            "https://downloads.vmmate.com/",
            "https://downloads.vmmate.com/releases/latest/s.tgz",
            "https://downloads.vmmate.com/org/main/s.tgz",
            "https://downloads.vmmate.com/refs/heads/r/s.tgz",
            "https://downloads.vmmate.com/v1/s.tgz?x=1",
            "https://downloads.vmmate.com/v1/s.tgz#f",
            "https://downloads.vmmate.com/v1/../x/s.tgz",
            "https://downloads.vmmate.com/v1/%2e%2e/x/s.tgz",
            "https://downloads.vmmate.com/v1/%2/s.tgz",
            "https://downloads.vmmate.com/v1/%ZZ/s.tgz",
            "https://downloads.vmmate.com/v1/s.tgz%",
            "https://downloads.vmmate.com/v1/%ff/s.tgz",
            "https://downloads.vmmate.com/v1/a%00b/s.tgz",
            "https://downloads.vmmate.com/v1/a%0ab/s.tgz",
            "https://downloads.vmmate.com/v1/a%7fb/s.tgz",
            "https://downloads.vmmate.com/v1/a%c2%80b/s.tgz",
            "https://downloads.vmmate.com/v1/a%2fb/s.tgz",
            "https://downloads.vmmate.com/v1/a%5cb/s.tgz",
            "https://downloads.vmmate.com/<VER>/s.tgz",
        ):
            with self.assertRaises(PP.PolicyError, msg=f"url {bad!r}"):
                PP.validate_immutable_https_url(bad)
        u = "https://downloads.vmmate.com/releases/v1.2.3/src.tar.gz"
        self.assertTrue(all(PP.offer_contains_exact_url_token(t, u) for t in (f"Get: {u}.", f"({u})", f'"{u}",')))
        self.assertFalse(
            any(
                PP.offer_contains_exact_url_token(t, u)
                for t in (
                    f"Get {u}.evil.com",
                    f"Get {u}/x",
                    f"Get {u}?q=1",
                    f"Get {u}#h",
                    f"Get x{u}",
                    f"Get {u}.zip",
                    f"Get {u},x",
                )
            )
        )

    def test_real_repo_drafts_and_cli_resolve(self) -> None:
        self.assertEqual(_sha256(_GPL3_BYTES), PP.GPL3_SHA256)
        PP.validate_notice_file(REPO_ROOT / "NOTICE")
        PP.validate_licensing_file(REPO_ROOT / "LICENSING.md")
        self.assertEqual((REPO_ROOT / "LICENSE").read_bytes(), _GPL3_BYTES)
        vdir = REPO_ROOT / "licenses/vmmate"
        rows, errs = PP._pi()["_parse_sources_tsv"](str(vdir))
        self.assertEqual(errs, [])
        smap = dict(rows)
        self.assertEqual(set(smap), set(PP.VMMATE_LICENSES))
        for fn in PP.VMMATE_LICENSES:
            self.assertEqual(_sha256((vdir / fn).read_bytes()), smap[fn])
        head, _ = PP._pi()["_git_repo_state"](str(REPO_ROOT))
        self.assertEqual(PP._pi()["_canonicalize_freeze"](str(REPO_ROOT), head[:12]), head)
        with tempfile.TemporaryDirectory(prefix="vmm-cli-") as d:
            tmp = Path(d).resolve()
            fx = _build_fixture(tmp)
            self.assertEqual(PP.validate_notice_file(_write(tmp / "NOTICE-clean", _SAMPLE_NOTICE)), _SAMPLE_NOTICE)
            draft_notice = _write(tmp / "NOTICE-draft", b"STATUS: DRAFT FOR LAWYER.\n" + _SAMPLE_NOTICE)
            with self.assertRaises(PP.PolicyError) as ctx:
                PP.validate_notice_file(draft_notice)
            self.assertIn("DRAFT FOR LAWYER", str(ctx.exception))
            sym_notice = tmp / "NOTICE-sym"
            sym_notice.symlink_to(tmp / "NOTICE-clean")
            for bad_n in (sym_notice, _write(tmp / "NOTICE-short", b"short\n"), _write(tmp / "NOTICE-stub", b"../NOTICE\n")):
                with self.assertRaises(PP.PolicyError):
                    PP.validate_notice_file(bad_n)
            p1 = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(POLICY_PATH),
                    "resolve-version",
                    "--mode",
                    "release",
                    "--root",
                    str(fx["repo"]),
                    "--release",
                    str(fx["manifest_p"]),
                ],
                capture_output=True,
                text=True,
            )
            p1_miss = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(POLICY_PATH),
                    "resolve-version",
                    "--mode",
                    "release",
                    "--root",
                    str(fx["repo"]),
                    "--cargo-version",
                    "0.1.0",
                ],
                capture_output=True,
                text=True,
            )
            p1_old = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(POLICY_PATH),
                    "resolve-version",
                    "--mode",
                    "release",
                    "--root",
                    str(fx["repo"]),
                    "--release",
                    str(fx["manifest_p"]),
                    "--require-release",
                ],
                capture_output=True,
                text=True,
            )
            p2 = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(POLICY_PATH),
                    "resolve-version",
                    "--mode",
                    "dev",
                    "--cargo-version",
                    "0.1.0",
                ],
                capture_output=True,
                text=True,
            )
            p3 = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(POLICY_PATH),
                    "check-release-inputs",
                    "--root",
                    str(REPO_ROOT),
                    "--release",
                    str(fx["manifest_p"]),
                    "--offer",
                    str(fx["offer_p"]),
                ],
                capture_output=True,
                text=True,
            )
            p3_grant = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(POLICY_PATH),
                    "check-release-inputs",
                    "--root",
                    str(fx["repo"]),
                    "--release",
                    str(fx["manifest_p"]),
                    "--offer",
                    str(fx["offer_p"]),
                    "--grant",
                    str(fx["offer_p"]),
                ],
                capture_output=True,
                text=True,
            )
            p4_shield = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(POLICY_PATH),
                    "stage-legal",
                    "--app",
                    str(fx["app"]),
                    "--root",
                    str(fx["repo"]),
                    "--release",
                    str(fx["manifest_p"]),
                    "--offer",
                    str(fx["offer_p"]),
                    "--shield-out",
                    str(tmp / "shield.txt"),
                ],
                capture_output=True,
                text=True,
            )
            p4_old = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(POLICY_PATH),
                    "verify-app",
                    "--app",
                    str(fx["app"]),
                    "--root",
                    str(fx["repo"]),
                    "--release",
                    str(fx["manifest_p"]),
                    "--offer",
                    str(fx["offer_p"]),
                    "--no-loader-plists",
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(
                (p1.returncode, p1.stdout.strip(), p2.returncode, p2.stdout.strip()), (0, "1.2.3", 0, "0.1.0")
            )
            self.assertTrue(all(p.returncode != 0 for p in (p1_miss, p1_old, p3, p3_grant, p4_shield, p4_old)))

    def test_release_inputs_and_app_tamper_tables(self) -> None:
        with tempfile.TemporaryDirectory(prefix="vmm-app-") as d:
            tmp = Path(d).resolve()
            fx = _build_fixture(tmp)
            with _approved_env(fx):
                res = PP.verify_release_app(
                    str(fx["app"]),
                    str(fx["repo"]),
                    str(fx["manifest_p"]),
                    str(fx["offer_p"]),
                    fx["freeze"],
                    fx["ver"],
                )
                self.assertEqual(
                    (res["version"], res["build"], res["freeze"], res["offer_sha256"]),
                    (fx["ver"], fx["build"], fx["freeze"], fx["manifest"]["offer_sha256"]),
                )
                self.assertNotIn("grant_sha256", res)
            with self.assertRaises(TypeError):
                PP.validate_release_inputs(
                    str(fx["repo"]),
                    str(fx["manifest_p"]),
                    str(fx["offer_p"]),
                    check_git_head=False,
                )
            with self.assertRaises(TypeError):
                PP.verify_release_app(
                    str(fx["app"]),
                    str(fx["repo"]),
                    str(fx["manifest_p"]),
                    str(fx["offer_p"]),
                    check_loader_plists=False,
                )
            with _approved_env(fx, clean=False):
                with self.assertRaises(PP.PolicyError):
                    PP.validate_release_inputs(str(fx["repo"]), str(fx["manifest_p"]), str(fx["offer_p"]))
                with self.assertRaises(PP.PolicyError):
                    PP.verify_release_app(
                        str(fx["app"]), str(fx["repo"]), str(fx["manifest_p"]), str(fx["offer_p"])
                    )
            sym_m = fx["ext"] / "sym.json"
            sym_m.symlink_to(fx["manifest_p"])
            in_m = _write(fx["repo"] / "in-repo.json", fx["manifest_p"].read_bytes())
            for mp in (
                "",
                "rel.json",
                str(sym_m),
                str(in_m),
                str(
                    _write(
                        fx["ext"] / "miss.json",
                        json.dumps({k: v for k, v in fx["manifest"].items() if k != "offer_sha256"}).encode(),
                    )
                ),
                str(_write(fx["ext"] / "extra.json", json.dumps({**fx["manifest"], "x": "1"}).encode())),
                str(
                    _write(
                        fx["ext"] / "grant-key.json",
                        json.dumps({**fx["manifest"], "grant_sha256": "0" * 64}).encode(),
                    )
                ),
                str(
                    _write(
                        fx["ext"] / "dup.json",
                        fx["manifest_p"]
                        .read_text()
                        .replace('"version":', '"version":"1.2.3","version":')
                        .encode(),
                    )
                ),
                str(
                    _write(fx["ext"] / "date.json", json.dumps({**fx["manifest"], "date": "2026-02-30"}).encode())
                ),
            ):
                with self.assertRaises(PP.PolicyError, msg=f"manifest {mp}"):
                    PP.load_release_manifest(mp, fx["repo"])
            in_m.unlink()
            with _approved_env(fx, head="b" * 40), self.assertRaises(PP.PolicyError):
                PP.validate_release_inputs(str(fx["repo"]), str(fx["manifest_p"]), str(fx["offer_p"]))
            for kw in ({"expected_freeze": "b" * 40}, {"expected_version": "9.9.9"}):
                with _approved_env(fx), self.assertRaises(PP.PolicyError):
                    PP.validate_release_inputs(str(fx["repo"]), str(fx["manifest_p"]), str(fx["offer_p"]), **kw)
            offer_hdr = f"vmmate version: {fx['ver']}\nvmmate freeze: {fx['freeze']}\n"
            for name, body in (
                ("ph", f"{offer_hdr}<TODO> {fx['manifest']['offer_url']}\n"),
                ("sub", f"{offer_hdr}{fx['manifest']['offer_url']}.evil\n"),
                ("draft", f"{offer_hdr}DRAFT FOR LAWYER {fx['manifest']['offer_url']}\n"),
            ):
                op = _write(fx["ext"] / f"o-{name}.txt", body.encode())
                om = _write(
                    fx["ext"] / f"m-{name}.json",
                    json.dumps({**fx["manifest"], "offer_sha256": _sha256(op.read_bytes())}).encode(),
                )
                with _approved_env(fx), self.assertRaises(PP.PolicyError, msg=f"offer {name}"):
                    PP.validate_release_inputs(str(fx["repo"]), str(om), str(op))
            sym_o = fx["ext"] / "sym-o.txt"
            sym_o.symlink_to(fx["offer_p"])
            in_o = _write(fx["repo"] / "o-in.txt", fx["offer_p"].read_bytes())
            for op in ("unresolved", "rel-offer.txt", sym_o, in_o):
                with _approved_env(fx), self.assertRaises(PP.PolicyError, msg=f"offer path {op}"):
                    PP.validate_release_inputs(str(fx["repo"]), str(fx["manifest_p"]), str(op))
            in_o.unlink()
            # Root LICENSE must equal licenses/vmmate/GPL-3.0.txt byte for byte, and GPL-3.0.txt must match GPL3_SHA256.
            lic_p = fx["repo"] / "LICENSE"
            gpl_p = fx["repo"] / "licenses/vmmate/GPL-3.0.txt"
            tsv_p = fx["repo"] / "licenses/vmmate/SOURCES.tsv"
            orig_tsv = tsv_p.read_bytes()
            flipped = bytes([_GPL3_BYTES[0] ^ 1]) + _GPL3_BYTES[1:]
            try:
                _write(lic_p, flipped)
                with _approved_env(fx), self.assertRaises(PP.PolicyError, msg="changed byte in LICENSE"):
                    PP.validate_release_inputs(str(fx["repo"]), str(fx["manifest_p"]), str(fx["offer_p"]))
                _write(lic_p, _GPL3_BYTES + b"\n")
                with _approved_env(fx), self.assertRaises(PP.PolicyError, msg="extra newline in LICENSE"):
                    PP.validate_release_inputs(str(fx["repo"]), str(fx["manifest_p"]), str(fx["offer_p"]))
                _write(gpl_p, flipped)
                _write(lic_p, flipped)
                _write(
                    tsv_p,
                    _sources_tsv_bytes(
                        {"GPL-3.0.txt": flipped, "LGPL-2.1.txt": _SAMPLE_LGPL21, "CC0-1.0.txt": _SAMPLE_CC0}
                    ),
                )
                with _approved_env(fx), self.assertRaises(PP.PolicyError, msg="modified GPL-3.0.txt sha256"):
                    PP.validate_release_inputs(str(fx["repo"]), str(fx["manifest_p"]), str(fx["offer_p"]))
            finally:
                _write(lic_p, _GPL3_BYTES)
                _write(gpl_p, _GPL3_BYTES)
                _write(tsv_p, orig_tsv)
            # LICENSING.md must exist, be regular, have no draft markers, and name all three licence IDs.
            lmd_p = fx["repo"] / "LICENSING.md"
            try:
                lmd_p.unlink()
                with _approved_env(fx), self.assertRaises(PP.PolicyError, msg="missing LICENSING.md"):
                    PP.validate_release_inputs(str(fx["repo"]), str(fx["manifest_p"]), str(fx["offer_p"]))
                for omit_id in ("GPL-3.0-or-later", "LGPL-2.1-or-later", "CC0-1.0"):
                    _write(lmd_p, _SAMPLE_LICENSING.decode("utf-8").replace(omit_id, "OTHER").encode("utf-8"))
                    with _approved_env(fx), self.assertRaises(PP.PolicyError, msg=f"LICENSING.md missing {omit_id}"):
                        PP.validate_release_inputs(str(fx["repo"]), str(fx["manifest_p"]), str(fx["offer_p"]))
                lmd_p.unlink()
                lmd_p.symlink_to(_write(fx["ext"] / "lmd-target.md", _SAMPLE_LICENSING))
                with _approved_env(fx), self.assertRaises(PP.PolicyError, msg="symlink LICENSING.md"):
                    PP.validate_release_inputs(str(fx["repo"]), str(fx["manifest_p"]), str(fx["offer_p"]))
            finally:
                if os.path.lexists(lmd_p):
                    lmd_p.unlink()
                _write(lmd_p, _SAMPLE_LICENSING)
            # Symlink-text stub in licenses/vmmate and leftover PolyForm/Apache/grant files refused.
            lgpl_p = fx["repo"] / "licenses/vmmate/LGPL-2.1.txt"
            try:
                _write(lgpl_p, b"../../LICENSE-MIT\n")
                with _approved_env(fx), self.assertRaises(PP.PolicyError, msg="symlink stub in LGPL-2.1.txt"):
                    PP.validate_release_inputs(str(fx["repo"]), str(fx["manifest_p"]), str(fx["offer_p"]))
            finally:
                _write(lgpl_p, _SAMPLE_LGPL21)
            for leftover in ("PolyForm-Shield-1.0.0.txt", "PolyForm-Countdown-1.0.0.txt", "Apache-2.0.txt", "grant-1.0.0.md"):
                extra_repo = _write(fx["repo"] / "licenses/vmmate" / leftover, b"leftover\n")
                try:
                    with _approved_env(fx), self.assertRaises(PP.PolicyError, msg=f"repo leftover {leftover}"):
                        PP.validate_release_inputs(str(fx["repo"]), str(fx["manifest_p"]), str(fx["offer_p"]))
                finally:
                    extra_repo.unlink()
                with _approved_env(fx):
                    ev = PP.validate_release_inputs(str(fx["repo"]), str(fx["manifest_p"]), str(fx["offer_p"]))
                stage_app = tmp / f"stage-leftover-{leftover}/vmmate.app"
                shutil.copytree(fx["repo"] / "licenses/vmmate", stage_app / PP.VMMATE_LICENSES_REL)
                _write(stage_app / PP.VMMATE_LICENSES_REL / leftover, b"leftover\n")
                with self.assertRaises(PP.PolicyError, msg=f"stage-legal leftover {leftover}"):
                    PP.stage_vmmate_legal_files(str(stage_app), ev)

            def mp_mut(a: Path, rel: str, k: str, v: str) -> None:
                p = a / rel
                d0 = plistlib.loads(p.read_bytes())
                d0[k] = v
                p.write_bytes(plistlib.dumps(d0))

            def mj_mut(a: Path, rel: str, fn: Any) -> None:
                p = a / rel
                d0 = json.loads(p.read_text("utf-8"))
                fn(d0)
                p.write_text(json.dumps(d0), "utf-8")

            muts = [
                ("app_ver", lambda a: mp_mut(a, "Contents/Info.plist", "CFBundleShortVersionString", "0.1.0")),
                ("ldr_bld", lambda a: mp_mut(a, PP.REQUIRED_LOADER_REL, "CFBundleVersion", "999")),
                (
                    "low_ver",
                    lambda a: mp_mut(a, PP.OPTIONAL_LOADER_RELS[0], "CFBundleShortVersionString", "9.9.9"),
                ),
                (
                    "eng_ver",
                    lambda a: mj_mut(
                        a,
                        PP.ENGINE_MANIFEST_REL,
                        lambda o: o.__setitem__("package", "vmmate 0.1.0 (scripts/package.sh)"),
                    ),
                ),
                (
                    "prov_off",
                    lambda a: mj_mut(
                        a,
                        PP.PROVENANCE_REL,
                        lambda o: o.__setitem__("source_offer", {"state": "provided", "sha256": "0" * 64}),
                    ),
                ),
                (
                    "prov_dirty",
                    lambda a: mj_mut(a, PP.PROVENANCE_REL, lambda o: o["source"].__setitem__("clean", False)),
                ),
                ("prov_frz", lambda a: mj_mut(a, PP.PROVENANCE_REL, lambda o: o.__setitem__("freeze", "b" * 40))),
                (
                    "bad_notices_hdr",
                    lambda a: _write(
                        a / PP.NOTICES_REL,
                        (a / PP.NOTICES_REL).read_text().replace(f"VMMate {fx['ver']}: licences", "wrong").encode(),
                    ),
                ),
                (
                    "bad_offer",
                    lambda a: _write(
                        a / PP.NOTICES_REL,
                        (a / PP.NOTICES_REL)
                        .read_text()
                        .replace(fx["manifest"]["offer_url"], fx["manifest"]["offer_url"] + ".evil")
                        .encode(),
                    ),
                ),
                (
                    "bad_license",
                    lambda a: _write(
                        a / PP.VMMATE_LICENSES_REL / "LICENSE",
                        (a / PP.VMMATE_LICENSES_REL / "LICENSE").read_bytes() + b"x",
                    ),
                ),
                (
                    "bad_licensing",
                    lambda a: _write(
                        a / PP.VMMATE_LICENSES_REL / "LICENSING.md",
                        (a / PP.VMMATE_LICENSES_REL / "LICENSING.md").read_bytes() + b"x",
                    ),
                ),
                ("missing_licensing", lambda a: (a / PP.VMMATE_LICENSES_REL / "LICENSING.md").unlink()),
                ("missing_sources_tsv", lambda a: (a / PP.VMMATE_LICENSES_REL / "SOURCES.tsv").unlink()),
                (
                    "leftover_polyform_shield",
                    lambda a: _write(a / PP.VMMATE_LICENSES_REL / "PolyForm-Shield-1.0.0.txt", b"stale\n"),
                ),
                (
                    "leftover_polyform_countdown",
                    lambda a: _write(a / PP.VMMATE_LICENSES_REL / "PolyForm-Countdown-1.0.0.txt", b"stale\n"),
                ),
                (
                    "leftover_apache",
                    lambda a: _write(a / PP.VMMATE_LICENSES_REL / "Apache-2.0.txt", b"stale\n"),
                ),
                ("leftover_grant", lambda a: _write(a / PP.VMMATE_LICENSES_REL / "grant-1.0.0.md", b"stale\n")),
                (
                    "bad_notice",
                    lambda a: _write(
                        a / PP.VMMATE_LICENSES_REL / "NOTICE",
                        (a / PP.VMMATE_LICENSES_REL / "NOTICE").read_bytes() + b"x",
                    ),
                ),
                ("lgpl_stub", lambda a: _write(a / PP.WINE_LGPL_REL, b"../../COPYING.LIB\n")),
            ]
            for label, fn in muts:
                cp = tmp / f"clone-{label}/vmmate.app"
                shutil.copytree(fx["app"], cp, symlinks=True)
                fn(cp)
                with _approved_env(fx), self.assertRaises(PP.PolicyError, msg=f"app tamper {label}"):
                    PP.verify_release_app(str(cp), str(fx["repo"]), str(fx["manifest_p"]), str(fx["offer_p"]))

    def test_build_monotonic_and_hardening(self) -> None:
        with tempfile.TemporaryDirectory(prefix="vmm-bld-") as d:
            tmp = Path(d).resolve()
            sd = tmp / ".vmmate/release-state"
            t1 = datetime.datetime(2026, 12, 22, 21, 47, tzinfo=datetime.timezone.utc)
            seq = [
                PP.allocate_build_number(str(sd), now=t)
                for t in (
                    t1,
                    t1,
                    datetime.datetime(2021, 1, 1, tzinfo=datetime.timezone.utc),
                    datetime.datetime(2027, 2, 3, 4, 5, tzinfo=datetime.timezone.utc),
                )
            ]
            self.assertEqual(seq, ["202612222147", "202612222148", "202612222149", "202702030405"])
            self.assertEqual(
                (stat.S_IMODE(sd.lstat().st_mode), stat.S_IMODE((sd / PP.STATE_FILE).lstat().st_mode)),
                (0o700, 0o600),
            )
            got = []
            for _ in range(3):
                procs = [
                    subprocess.Popen(
                        [sys.executable, "-I", "-B", str(POLICY_PATH), "allocate-build", "--state-dir", str(sd)],
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                    )
                    for _ in range(2)
                ]
                outs = [p.communicate(timeout=30) for p in procs]
                self.assertTrue(all(p.returncode == 0 for p in procs), msg=outs)
                got.extend(int(o[0].strip()) for o in outs)
            self.assertTrue(len(set(got)) == 6 and min(got) > int(seq[-1]))
            sf, lf, out_f, sym_d = (
                sd / PP.STATE_FILE,
                sd / PP.STATE_LOCK,
                _write(tmp / "out.json", b'{"schema":1,"last_build":1}\n', 0o600),
                tmp / "sym-sd",
            )
            _write(sf, b"{corrupt", 0o600)
            with self.assertRaises(PP.PolicyError):
                PP.allocate_build_number(str(sd), now=t1)
            self.assertEqual(sf.read_bytes(), b"{corrupt")
            for prep, target in (
                (lambda: _write(sf, json.dumps({"schema": 1, "last_build": (10**18) - 1}).encode(), 0o600), sd),
                (lambda: (sf.unlink(), sf.symlink_to(out_f)), sd),
                (lambda: (sf.unlink(), os.mkfifo(str(sf), 0o600)), sd),
                (lambda: (sf.unlink(), lf.unlink(), os.mkfifo(str(lf), 0o600)), sd),
                (lambda: (lf.unlink(), sd.chmod(0o755)), sd),
                (lambda: (sd.chmod(0o700), sym_d.symlink_to(sd)), sym_d),
            ):
                prep()
                with self.assertRaises(PP.PolicyError):
                    PP.allocate_build_number(str(target), now=t1)

    def test_build_calendar_rollover_and_non_real_recovery(self) -> None:
        with tempfile.TemporaryDirectory(prefix="vmm-bld-cal-") as d:
            tmp = Path(d).resolve()
            sd = tmp / ".vmmate/release-state"
            sf = sd / PP.STATE_FILE
            # Minute 59 -> next hour :00, hour 23:59 -> next day, month/leap/year rollovers.
            for label, seed_dt, want_next in (
                ("minute_59", datetime.datetime(2026, 12, 22, 21, 59, tzinfo=datetime.timezone.utc), "202612222200"),
                ("day_rollover", datetime.datetime(2026, 12, 22, 23, 59, tzinfo=datetime.timezone.utc), "202612230000"),
                ("apr_30", datetime.datetime(2026, 4, 30, 23, 59, tzinfo=datetime.timezone.utc), "202605010000"),
                ("leap_feb_28", datetime.datetime(2024, 2, 28, 23, 59, tzinfo=datetime.timezone.utc), "202402290000"),
                ("leap_feb_29", datetime.datetime(2024, 2, 29, 23, 59, tzinfo=datetime.timezone.utc), "202403010000"),
                ("nonleap_feb_28", datetime.datetime(2025, 2, 28, 23, 59, tzinfo=datetime.timezone.utc), "202503010000"),
                ("century_2100_feb_28", datetime.datetime(2100, 2, 28, 23, 59, tzinfo=datetime.timezone.utc), "210003010000"),
                ("year_rollover", datetime.datetime(2026, 12, 31, 23, 59, tzinfo=datetime.timezone.utc), "202701010000"),
            ):
                with self.subTest(rollover=label):
                    if sf.exists():
                        sf.unlink()
                    first = PP.allocate_build_number(str(sd), now=seed_dt)
                    self.assertEqual(first, seed_dt.strftime("%Y%m%d%H%M"))
                    second = PP.allocate_build_number(str(sd), now=seed_dt)
                    self.assertEqual(second, want_next)
            # Stored non-real last_build advances to the smallest real UTC time above it.
            earlier = datetime.datetime(2021, 1, 1, 0, 0, tzinfo=datetime.timezone.utc)
            for label, stored, now_dt, want in (
                ("old_1460", 202612221460, datetime.datetime(2026, 12, 22, 14, 59, tzinfo=datetime.timezone.utc), "202612221500"),
                ("old_1460_clock_ahead", 202612221460, datetime.datetime(2026, 12, 22, 15, 5, tzinfo=datetime.timezone.utc), "202612221505"),
                ("hour_23_min_60", 202612222360, earlier, "202612230000"),
                ("hour_24", 202612222400, earlier, "202612230000"),
                ("nonleap_feb_29", 202502291200, earlier, "202503010000"),
                ("apr_31", 202604310000, earlier, "202605010000"),
                ("day_00", 202604001200, earlier, "202604010000"),
                ("month_00", 202600151200, earlier, "202601010000"),
                ("month_13", 202613010000, earlier, "202701010000"),
                ("year_end_min_60", 202612312360, earlier, "202701010000"),
                ("short_legacy_clock_ahead", 1460, datetime.datetime(2026, 12, 22, 15, 5, tzinfo=datetime.timezone.utc), "202612221505"),
                ("pre_2020_floor", 201912312359, datetime.datetime(2019, 12, 31, 23, 59, tzinfo=datetime.timezone.utc), "202001010000"),
            ):
                with self.subTest(non_real=label):
                    _write(sf, json.dumps({"schema": 1, "last_build": stored}).encode(), 0o600)
                    got = PP.allocate_build_number(str(sd), now=now_dt)
                    self.assertEqual(got, want)
                    self.assertGreater(int(got), stored)
            # Max 12-digit UTC timestamp cannot advance further.
            max_raw = json.dumps({"schema": 1, "last_build": 999912312359}).encode()
            _write(sf, max_raw, 0o600)
            with self.assertRaises(PP.PolicyError):
                PP.allocate_build_number(str(sd), now=earlier)
            self.assertEqual(sf.read_bytes(), max_raw)

    def test_notary_table(self) -> None:
        with tempfile.TemporaryDirectory(prefix="vmm-notary-") as d:
            tmp = Path(d).resolve()
            art = _write(tmp / "up.zip", b"PK\x03\x04test")
            sha, sid = _sha256(art.read_bytes()), "2efe2717-52ef-43a5-96dc-0797e4ca1041"
            sub_p, log_p = tmp / "sub.json", tmp / "log.json"
            base_s, base_l = (
                {"id": sid, "status": "Accepted"},
                {
                    "jobId": sid,
                    "status": "Accepted",
                    "statusSummary": "Ready",
                    "statusCode": 0,
                    "sha256": sha,
                    "issues": [],
                },
            )
            for iss in ([], None):
                _write(sub_p, json.dumps(base_s).encode())
                _write(log_p, json.dumps({**base_l, "issues": iss}).encode())
                self.assertEqual(PP.extract_notary_submission_id(str(sub_p)), sid)
                res = PP.verify_notary_result(str(sub_p), str(log_p), str(art), 0, 0)[0]
                self.assertEqual((res["id"], res["sha256"]), (sid, sha))
            cases = [
                ("sub_rc", base_s, base_l, 1, 0),
                ("log_rc", base_s, base_l, 0, 1),
                (
                    "invalid",
                    {**base_s, "status": "Invalid"},
                    {
                        **base_l,
                        "status": "Invalid",
                        "statusCode": 2,
                        "issues": [{"severity": "error", "path": "a", "message": "unsigned"}],
                    },
                    0,
                    0,
                ),
                ("bad_jid", base_s, {**base_l, "jobId": "11111111-2222-3333-4444-555555555555"}, 0, 0),
                ("bad_sha", base_s, {**base_l, "sha256": "f" * 64}, 0, 0),
                ("no_sc", base_s, {k: v for k, v in base_l.items() if k != "statusCode"}, 0, 0),
                ("no_iss", base_s, {k: v for k, v in base_l.items() if k != "issues"}, 0, 0),
                *[(f"sc_{c!r}", base_s, {**base_l, "statusCode": c}, 0, 0) for c in (False, "0", 0.0, None, 1)],
                *[
                    (f"iss_{i}", base_s, {**base_l, "issues": v}, 0, 0)
                    for i, v in enumerate(([{"severity": "warning", "path": "x", "message": "w"}], {}, "none"))
                ],
            ]
            for name, so, lo, src, lrc in cases:
                _write(sub_p, json.dumps(so).encode())
                _write(log_p, json.dumps(lo).encode())
                with self.assertRaises(PP.PolicyError, msg=name) as ctx:
                    PP.verify_notary_result(str(sub_p), str(log_p), str(art), src, lrc)
                if name == "invalid":
                    self.assertIn("unsigned", str(ctx.exception))
            for fn in (
                lambda: log_p.unlink(),
                lambda: _write(log_p, b"{bad"),
                lambda: (log_p.unlink(), log_p.symlink_to(_write(tmp / "rl.json", json.dumps(base_l).encode()))),
            ):
                fn()
                with self.assertRaises(PP.PolicyError):
                    PP.verify_notary_result(str(sub_p), str(log_p), str(art), 0, 0)

    def test_static_contract_and_notices_table(self) -> None:
        pkg, eng, pol, readme = (
            PACKAGE_SH.read_text("utf-8"),
            ENGINE_NOTICES_SH.read_text("utf-8"),
            POLICY_PATH.read_text("utf-8"),
            USER_COPY_README.read_text("utf-8"),
        )
        for bad in ("published as the engine source drop", "published as part of the engine source drop"):
            self.assertNotIn(bad, pkg)
            self.assertNotIn(bad, eng)
            self.assertNotIn(bad, readme)
        for bad in ("published in VMMate's engine source drop", "notarized by Apple"):
            self.assertNotIn(bad, readme)
        for req in ("source offer", "sealed bundle"):
            self.assertIn(req, readme)
        for bad in ("--require-release", "--no-loader-plists"):
            self.assertNotIn(bad, pkg)
            self.assertNotIn(bad, pol)
        for req in (
            'python3 -I -B "$ROOT/scripts/release/package_policy.py"',
            "pkg_policy check-release-inputs",
            "pkg_policy stage-legal",
            'pkg_policy verify-app --app "$APP"',
            'pkg_policy verify-app --app "$w/unpacked/vmmate.app"',
            "notary_submit_and_verify app",
            "notary_submit_and_verify dmg",
            '--protect "$VMM_PKG_RELEASE"',
            '--protect "$BUILD_STATE_DIR"',
            '--artifact "$OUT/notary-log-dmg.json"',
            '--artifact "$OUT/notary-id-dmg.txt"',
            "This software uses code of FFmpeg",
            "printf follows Wine's msvcrt",
            "build|check-inputs|stage|sign|verify|notarize|archive",
            "release policy input check failed before build",
            '--offer "$RAW_SOURCE_OFFER"',
        ):
            self.assertIn(req, pkg)
        self.assertFalse(
            any(("notarytool submit" in l or "notarytool log" in l) and "|| true" in l for l in pkg.splitlines())
        )
        rows = [
            l.rstrip("\n").split("\t")
            for l in NOTICES_TSV.read_text("utf-8").splitlines()
            if l.strip() and not l.lstrip().startswith("#")
        ]
        self.assertTrue(all(len(c) == 5 and all(x.strip() for x in c) for c in rows))
        dns = [c for c in rows if c[0] == "lib/wine/aarch64-unix/dnsapi.so"]
        self.assertTrue(
            len(dns) == 1
            and "libc crate 0.2.177, MIT OR Apache-2.0" in dns[0][1]
            and dns[0][3] == "LGPL-2.1-or-later"
        )
        tmap = dict(
            l.rstrip("\n").split("\t")
            for l in NOTICE_TEXTS_TSV.read_text("utf-8").splitlines()
            if l.strip() and not l.lstrip().startswith("#")
        )
        self.assertEqual(tmap.get("lib/wine/aarch64-unix/dnsapi.so"), "vmmate/LGPL-2.1.txt")

    @staticmethod
    def _manifest_with(fx: Dict[str, Any], name: str, **updates: Any) -> Path:
        return _write(fx["ext"] / f"m-{name}.json", json.dumps({**fx["manifest"], **updates}).encode("utf-8"))

    @staticmethod
    def _validate_fx(
        fx: Dict[str, Any],
        manifest_p: Any = None,
        offer_p: Any = None,
        *extra: Any,
    ) -> Dict[str, Any]:
        return PP.validate_release_inputs(
            str(fx["repo"]),
            str(manifest_p or fx["manifest_p"]),
            str(offer_p or fx["offer_p"]),
            *extra,
        )

    @staticmethod
    def _verify_fx(fx: Dict[str, Any], app: Any = None, *extra: Any) -> Dict[str, str]:
        return PP.verify_release_app(
            str(app or fx["app"]),
            str(fx["repo"]),
            str(fx["manifest_p"]),
            str(fx["offer_p"]),
            *extra,
        )

    def test_draft_marker_wrapping_and_prerelease_regressions(self) -> None:
        lic_wrapped_draft = (
            "No release exists yet, so no grant is in force "
            "(sample-notes.md, DRAFT FOR\nLAWYER)."
        )
        notice_counsel = (
            "Placeholder attribution note for the example package (items 1\n"
            "and 2, pending review); the sample wording is a draft for\ncounsel."
        )
        with tempfile.TemporaryDirectory(prefix="vmm-draft-") as d:
            tmp = Path(d).resolve()
            fx = _build_fixture(tmp)
            lic_p, not_p, lmd_p = fx["repo"] / "LICENSE", fx["repo"] / "NOTICE", fx["repo"] / "LICENSING.md"
            orig_lic, orig_not, orig_lmd = lic_p.read_bytes(), not_p.read_bytes(), lmd_p.read_bytes()
            clean_lic, clean_not, clean_lmd = (
                orig_lic.decode("utf-8"),
                orig_not.decode("utf-8"),
                orig_lmd.decode("utf-8"),
            )
            for forbidden in (
                "approved-fixture",
                "draft for",
                "draft for counsel",
                "no grant is in force",
                "no licence has been granted",
            ):
                self.assertNotIn(forbidden, clean_lic.lower())
                self.assertNotIn(forbidden, clean_not.lower())
                self.assertNotIn(forbidden, clean_lmd.lower())
            with _approved_env(fx):
                self._validate_fx(fx, None, None, fx["freeze"], fx["ver"])
                self._verify_fx(fx, None, fx["freeze"], fx["ver"])
            try:
                for label, fragment in (
                    ("wrapped_license_draft", lic_wrapped_draft),
                    ("wrapped_mixed_case", "Status: Draft   for\t\nLawyer."),
                    ("no_release_no_grant", "No release exists yet, so no grant is in force."),
                    ("wrapped_no_grant", "No\nGrant  is\tin force."),
                    ("no_licence_granted", "No licence has been\ngranted to anyone yet."),
                    ("no_license_granted_us", "No license\nhas been granted."),
                    ("nothing_published", "Nothing in this\nrepository is published."),
                ):
                    with self.subTest(target="license", case=label):
                        _write(lic_p, f"{clean_lic}\n\n{fragment}\n".encode("utf-8"))
                        with _approved_env(fx), self.assertRaises(PP.PolicyError) as ctx:
                            self._validate_fx(fx)
                        self.assertIn("draft/pre-release marker", str(ctx.exception))
            finally:
                _write(lic_p, orig_lic)
            try:
                for label, fragment in (
                    ("multiline_notice_draft_for_counsel", notice_counsel),
                    ("draft_for_counsel", "The wording is a draft for counsel."),
                    ("wrapped_counsel", "Wording is Draft\nFor\tCounsel."),
                    ("wrapped_lawyer", "Note: DRAFT FOR\nLAWYER."),
                ):
                    _write(not_p, f"{clean_not}\n\n{fragment}\n".encode("utf-8"))
                    with self.subTest(target="notice_validate", case=label), self.assertRaises(PP.PolicyError):
                        PP.validate_notice_file(not_p)
                    with (
                        self.subTest(target="notice_inputs", case=label),
                        _approved_env(fx),
                        self.assertRaises(PP.PolicyError),
                    ):
                        self._validate_fx(fx)
            finally:
                _write(not_p, orig_not)
            try:
                for label, fragment in (
                    ("draft_for_counsel", "The wording is a draft for counsel."),
                    ("wrapped_lawyer", "Note: DRAFT FOR\nLAWYER."),
                    ("awaits_counsel", "Preamble awaits\ncounsel."),
                ):
                    _write(lmd_p, f"{clean_lmd}\n\n{fragment}\n".encode("utf-8"))
                    with self.subTest(target="licensing_validate", case=label), self.assertRaises(PP.PolicyError):
                        PP.validate_licensing_file(lmd_p)
                    with (
                        self.subTest(target="licensing_inputs", case=label),
                        _approved_env(fx),
                        self.assertRaises(PP.PolicyError),
                    ):
                        self._validate_fx(fx)
            finally:
                _write(lmd_p, orig_lmd)
            offer_hdr = (
                f"vmmate version: {fx['ver']}\nvmmate freeze: {fx['freeze']}\n{fx['manifest']['offer_url']}\n"
            )
            for label, tail in (
                ("wrapped_mixed", "Draft   for\nLawyer\n"),
                ("counsel", "Draft for\ncounsel\n"),
                ("no_grant", "No release exists yet, so no grant is in force.\n"),
            ):
                with self.subTest(target="offer", case=label):
                    op = _write(fx["ext"] / f"o-wrap-{label}.txt", (offer_hdr + tail).encode("utf-8"))
                    om = self._manifest_with(fx, f"wrap-{label}", offer_sha256=_sha256(op.read_bytes()))
                    with _approved_env(fx), self.assertRaises(PP.PolicyError):
                        self._validate_fx(fx, om, op)
            for label, tail in (
                ("wrapped_lawyer", "\nNote: Draft   FOR\nLawyer\n"),
                ("counsel", "\nNote: draft for\ncounsel\n"),
            ):
                with self.subTest(target="app_notices", case=label):
                    cp = tmp / f"clone-not-{label}/vmmate.app"
                    shutil.copytree(fx["app"], cp, symlinks=True)
                    _write(cp / PP.NOTICES_REL, (cp / PP.NOTICES_REL).read_bytes() + tail.encode("utf-8"))
                    with _approved_env(fx), self.assertRaises(PP.PolicyError):
                        self._verify_fx(fx, cp)

    def test_wine_license_and_authors_bundle_regressions(self) -> None:
        wine_rels = (
            "Contents/Resources/licenses/Wine-LICENSE.txt",
            "Contents/Resources/licenses/Wine-AUTHORS.txt",
        )
        with tempfile.TemporaryDirectory(prefix="vmm-wine-lic-") as d:
            tmp = Path(d).resolve()
            fx = _build_fixture(tmp)
            with _approved_env(fx):
                self.assertEqual(self._verify_fx(fx, None, fx["freeze"], fx["ver"])["version"], fx["ver"])
            sym_target = _write(tmp / "external-wine-legal.txt", _SAMPLE_WINE_LICENSE)
            cases = (
                ("missing", lambda p: p.unlink()),
                ("empty", lambda p: _write(p, b"")),
                ("whitespace", lambda p: _write(p, b"   \n" * 40)),
                ("short_stub", lambda p: _write(p, b"stub\n")),
                ("symlink_text_stub", lambda p: _write(p, b"../../LICENSE\n")),
                ("real_symlink", lambda p: (p.unlink(), p.symlink_to(sym_target))),
            )
            for rel in wine_rels:
                fname = Path(rel).name
                for label, mut in cases:
                    with self.subTest(file=fname, case=label):
                        cp = tmp / f"clone-{Path(rel).stem.lower()}-{label}/vmmate.app"
                        shutil.copytree(fx["app"], cp, symlinks=True)
                        mut(cp / rel)
                        with _approved_env(fx), self.assertRaises(PP.PolicyError):
                            self._verify_fx(fx, cp)

    def test_source_offer_cut_binding_and_url_regressions(self) -> None:
        with tempfile.TemporaryDirectory(prefix="vmm-cut-") as d:
            tmp = Path(d).resolve()
            fx = _build_fixture(tmp, ver="1.2.3")
            ver, frz = fx["ver"], fx["freeze"]
            for ok_url in (
                f"https://downloads.vmmate.com/releases/v{ver}/vmmate-{ver}-engine-source.tar.gz",
                f"https://downloads.vmmate.com/releases/{ver}/engine-source.tar.gz",
                f"https://downloads.vmmate.com/releases/{frz}/engine-source.tar.gz",
                "https://downloads.vmmate.com/releases/v1%2e2%2e3/engine-source.tar.gz",
            ):
                with self.subTest(kind="ok_url", url=ok_url):
                    self.assertEqual(PP.validate_immutable_https_url(ok_url), ok_url)
                    mp = self._manifest_with(fx, f"ok-{_sha256(ok_url.encode())[:8]}", offer_url=ok_url)
                    self.assertEqual(PP.load_release_manifest(str(mp), fx["repo"])["offer_url"], ok_url)
            for label, bad_url in (
                ("latest_tgz", f"https://downloads.vmmate.com/releases/v{ver}/latest.tar.gz"),
                ("vmmate_latest", f"https://downloads.vmmate.com/releases/v{ver}/vmmate-latest.tar.gz"),
                ("vmmate_nightly", f"https://downloads.vmmate.com/releases/v{ver}/vmmate-nightly.tar.gz"),
                ("pct_latest", f"https://downloads.vmmate.com/releases/v{ver}/%6catest.tar.gz"),
                ("pct_dash_latest", f"https://downloads.vmmate.com/releases/v{ver}/vmmate%2dlatest.tar.gz"),
                ("pct_mixed_latest", f"https://downloads.vmmate.com/releases/v{ver}/vmmate-la%74est%2etar%2egz"),
                ("double_pct_latest", f"https://downloads.vmmate.com/releases/v{ver}/%256catest.tar.gz"),
            ):
                mp = self._manifest_with(fx, f"mut-{label}", offer_url=bad_url)
                with self.subTest(kind="url_mutable", case=label), self.assertRaises(PP.PolicyError):
                    PP.validate_immutable_https_url(bad_url)
                with self.subTest(kind="manifest_mutable", case=label), self.assertRaises(PP.PolicyError):
                    PP.load_release_manifest(str(mp), fx["repo"])
            for label, bad_url in (
                (
                    "stale_v1_in_v2",
                    "https://downloads.vmmate.com/releases/v1.0.0/vmmate-1.0.0-engine-source.tar.gz",
                ),
                ("ver_substring_seg", f"https://downloads.vmmate.com/releases/v{ver}0/engine-source.tar.gz"),
                (
                    "ver_in_filename_only",
                    f"https://downloads.vmmate.com/releases/vmmate-{ver}-engine-source.tar.gz",
                ),
                ("no_cut_segment", "https://downloads.vmmate.com/releases/engine-source.tar.gz"),
                ("stale_freeze_seg", f"https://downloads.vmmate.com/releases/{'b' * 40}/engine-source.tar.gz"),
            ):
                with self.subTest(kind="manifest_cut_url", case=label):
                    mp = self._manifest_with(fx, f"url-{label}", offer_url=bad_url)
                    with self.assertRaises(PP.PolicyError):
                        PP.load_release_manifest(str(mp), fx["repo"])
            u = fx["manifest"]["offer_url"]
            for label, body in (
                ("missing_lines", f"Corresponding engine source for vmmate {ver} is available at:\n{u}\n"),
                ("mismatched_version", f"vmmate version: 1.0.0\nvmmate freeze: {frz}\n{u}\n"),
                ("stale_freeze", f"vmmate version: {ver}\nvmmate freeze: {'b' * 40}\n{u}\n"),
                ("short_freeze", f"vmmate version: {ver}\nvmmate freeze: {frz[:12]}\n{u}\n"),
                ("upper_freeze", f"vmmate version: {ver}\nvmmate freeze: {frz.upper()}\n{u}\n"),
                (
                    "dup_version_exact",
                    f"vmmate version: {ver}\nvmmate version: {ver}\nvmmate freeze: {frz}\n{u}\n",
                ),
                (
                    "dup_version_conflict",
                    f"vmmate version: {ver}\nvmmate version: 1.0.0\nvmmate freeze: {frz}\n{u}\n",
                ),
                ("dup_freeze_exact", f"vmmate version: {ver}\nvmmate freeze: {frz}\nvmmate freeze: {frz}\n{u}\n"),
                (
                    "dup_freeze_conflict",
                    f"vmmate version: {ver}\nvmmate freeze: {frz}\nvmmate freeze: {'b' * 40}\n{u}\n",
                ),
                ("indented_version", f"  vmmate version: {ver}\nvmmate freeze: {frz}\n{u}\n"),
                ("inline_version", f"Release vmmate version: {ver}\nvmmate freeze: {frz}\n{u}\n"),
                ("trailing_version", f"vmmate version: {ver} (rc1)\nvmmate freeze: {frz}\n{u}\n"),
            ):
                with self.subTest(kind="offer_cut", case=label):
                    op = _write(fx["ext"] / f"o-cut-{label}.txt", body.encode("utf-8"))
                    om = self._manifest_with(fx, f"cut-{label}", offer_sha256=_sha256(op.read_bytes()))
                    with _approved_env(fx), self.assertRaises(PP.PolicyError):
                        self._validate_fx(fx, om, op)
            with self.subTest(kind="stale_v1_in_v2", case="reuse_v1_offer_and_url"):
                v2_ver, v2_frz = "2.0.0", "b" * 40
                stale_v1_in_v2_m = self._manifest_with(fx, "v2-stale-v1", version=v2_ver, freeze=v2_frz)
                with _approved_env(fx, head=v2_frz), self.assertRaises(PP.PolicyError):
                    self._validate_fx(fx, stale_v1_in_v2_m)
            for label, extra in (
                ("dup_ver", "\nvmmate version: 1.0.0\n"),
                ("dup_frz", f"\nvmmate freeze: {'b' * 40}\n"),
            ):
                with self.subTest(kind="app_notices_cut", case=label):
                    cp = tmp / f"clone-not-cut-{label}/vmmate.app"
                    shutil.copytree(fx["app"], cp, symlinks=True)
                    _write(cp / PP.NOTICES_REL, (cp / PP.NOTICES_REL).read_bytes() + extra.encode("utf-8"))
                    with _approved_env(fx), self.assertRaises(PP.PolicyError):
                        self._verify_fx(fx, cp)


if __name__ == "__main__":
    unittest.main(verbosity=2)
