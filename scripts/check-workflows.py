#!/usr/bin/env python3 -I
"""Static gate: pull requests from strangers run without secrets, on GitHub's machines, and can't write.

  scripts/check-workflows.py              check .github/workflows/
  scripts/check-workflows.py --self-test  check the rules on fixed examples
"""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ALLOW = {"checks.yml", "win-oracle.yml"}
TRIGGERS = {"checks.yml": {"pull_request", "push"}, "win-oracle.yml": {"workflow_dispatch"}}
RUNNER = re.compile(r"^(ubuntu|macos|windows)-[a-z0-9.-]+$")


def problems(name, text):
    out = []
    lines = [re.sub(r"(^|\s)#.*$", "", x) for x in text.splitlines()]
    body = "\n".join(lines)
    if name not in ALLOW:
        out.append("not on the list of reviewed workflows")
    m = re.search(r"(?m)^on:[ \t]*\n((?:[ \t]+.*\n|[ \t]*\n)+)", body + "\n")
    if not m:
        out.append("write 'on:' as a block, one trigger per line")
    else:
        got = set(re.findall(r"(?m)^  ([a-z_]+):", m.group(1)))
        if not got or got - TRIGGERS.get(name, set()):
            out.append("trigger not allowed: " + ", ".join(sorted(got - TRIGGERS.get(name, set())) or ["none found"]))
    if "pull_request_target" in body or "workflow_run" in body:
        out.append("pull_request_target and workflow_run give a stranger's code our rights")
    if re.search(r"\bsecrets\b\s*[.\[:]|\bsecrets\b\s*\)|GITHUB_TOKEN|github\.token", body):
        out.append("uses a secret or token")
    if not re.search(r"(?m)^permissions:\s*\n  contents: read\s*$", body):
        out.append("needs top-level 'permissions: contents: read'")
    if len(re.findall(r"\bpermissions\b", body)) != 1 or re.search(r":\s*write(-all)?\b", body):
        out.append("asks for more than read access")
    if re.search(r"(?m)^\s*(environment|container|services)\s*:", body):
        out.append("environment, container and services aren't allowed")
    for r in re.findall(r"(?m)^\s*runs-on:\s*(.*?)\s*$", body):
        for one in ([r] if "matrix." not in r else []):
            if not RUNNER.match(one):
                out.append("runs-on %r is not a GitHub machine" % one)
    if "self-hosted" in body:
        out.append("self-hosted machines are never used")
    for u in re.findall(r"(?m)^\s*(?:- )?uses:\s*(\S+)", body):
        if not re.match(r"^actions/[a-z-]+(/[a-z-]+)*@[0-9a-f]{40}$", u):
            out.append("%s: only GitHub's own actions, pinned to a full commit" % u)
    if re.search(r"(?m)^\s*(?:- )?run:.*\$\{\{", body) or any("${{" in b for b in run_blocks(lines)):
        out.append("${{ }} inside a run step: pass it through env instead")
    return out


def run_blocks(lines):
    blocks, i = [], 0
    while i < len(lines):
        m = re.match(r"^(\s*)(- )?run:\s*[|>]", lines[i])
        if not m:
            i += 1
            continue
        ind = len(m.group(1)) + len(m.group(2) or "")
        j = i + 1
        while j < len(lines) and (not lines[j].strip() or len(lines[j]) - len(lines[j].lstrip()) > ind):
            j += 1
        blocks.append("\n".join(lines[i + 1:j]))
        i = j
    return blocks


GOOD = """name: checks
on:
  pull_request:
permissions:
  contents: read
jobs:
  a:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@%s
      - run: |
          echo ok
""" % ("0" * 40)


def self_test():
    assert problems("checks.yml", GOOD) == [], problems("checks.yml", GOOD)
    bad = {
        "other file": ("new.yml", GOOD),
        "target": ("checks.yml", GOOD.replace("pull_request:", "pull_request_target:")),
        "secret": ("checks.yml", GOOD.replace("echo ok", "echo $X").replace("- run", "- env: {X: '${{ secrets.A }}'}\n        run")),
        "write": ("checks.yml", GOOD.replace("contents: read", "contents: write")),
        "no permissions": ("checks.yml", GOOD.replace("permissions:\n  contents: read\n", "")),
        "own machine": ("checks.yml", GOOD.replace("ubuntu-latest", "[self-hosted, macOS]")),
        "tag pin": ("checks.yml", GOOD.replace("0" * 40, "v7")),
        "stranger's action": ("checks.yml", GOOD.replace("actions/checkout", "someone/thing")),
        "injection": ("checks.yml", GOOD.replace("echo ok", "echo ${{ github.head_ref }}")),
    }
    for what, (name, text) in bad.items():
        assert text != GOOD or name != "checks.yml", what
        assert problems(name, text), "not caught: " + what
    print("check-workflows self-test: ok (%d refused)" % len(bad))


def main():
    if sys.argv[1:] == ["--self-test"]:
        self_test()
        return 0
    d, bad = os.path.join(ROOT, ".github", "workflows"), 0
    for name in sorted(os.listdir(d)):
        with open(os.path.join(d, name), encoding="utf-8") as f:
            for p in problems(name, f.read()):
                print("%s: %s" % (name, p))
                bad = 1
    if not bad:
        print("workflows: ok")
    return bad


if __name__ == "__main__":
    sys.exit(main())
