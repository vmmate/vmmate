#!/bin/bash
# A lane's check before it hands in (speed-infra 2026-11-03; < 5 min on a warm worktree): every static gate
# (fmt, ffi header, gpu test guards, generated files, licences, engine scripts, patch series) and every clippy
# gate of the crates the branch affects (scripts/affected.py), all targets, under one light-build slot.
# The merge train's full scripts/check.sh runs the same static gates first and stops when they fail, so a
# branch that passes this does not burn a 20-35 min gate on fmt or clippy.
#   scripts/precheck.sh            static + affected clippy
#   scripts/precheck.sh --static   static gates only (no lock, no build)
# Ends "FAST GATES PASS" / "FAST GATES FAILED".
cd "$(dirname "$0")/.." || exit 1
case ${1:-} in
  --static) exec scripts/check.sh --static ;;
  '') exec scripts/with-lock.sh light-build scripts/check.sh --precheck ;;
  *) echo "usage: scripts/precheck.sh [--static]" >&2; exit 64 ;;
esac
