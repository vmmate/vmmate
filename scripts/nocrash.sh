#!/usr/bin/env bash
# nocrash.sh: run a command under vmmate's host crash handler (`vmmate nocrash`, hostcrash.rs), so a
# crash of it or of anything it starts is written to our logs ($WINEPREFIX's crash directory, else
# ~/.vmmate/logs/host-crashes) and never reaches macOS's ReportCrash: no .ips, no "quit unexpectedly"
# or Diagnostics Reporter dialog on the person's screen (TP1, 2026-11-10: 110 wine aborts from a
# harness put ~12 "Diagnostics Reporter is not open anymore" dialogs up). Harness parents use it:
# queue-runner.py jobs, detach.sh jobs, check.sh, and any direct wine/harness run by hand.
#
# Usage: scripts/nocrash.sh <cmd> [args...]   (exit status: the command's; 128+N for signal N)
# The handler binary: $VMMATE_NOCRASH_BIN, else the controller's host copy ~/.vmmate/libexec/envhost,
# else the newest per-build copy there, else ~/Projects/vmmate/target/release/vmmate. Without one,
# or with VMMATE_NOCRASH=0, the command runs bare (a warning says so). Nested calls run bare too
# (VMMATE_NOCRASH_ACTIVE: the outer handler already holds the ports the command inherits). The handler
# path alone sets VMMATE_NOCRASH_ACTIVE; the no-handler fallback sets VMMATE_NOCRASH=0 instead, so the
# tests' port-clearing helpers do not step aside with no handler behind them and a re-exec under
# nocrash.sh (check.sh's) still runs bare at once.
set -u
[ $# -gt 0 ] || { echo "usage: nocrash.sh <cmd> [args...]" >&2; exit 64; }
if [ "${VMMATE_NOCRASH:-1}" = 0 ] || [ -n "${VMMATE_NOCRASH_ACTIVE:-}" ]; then exec "$@"; fi
H=${VMMATE_HOME:-$HOME/.vmmate}
pick() {
  local c
  for c in "${VMMATE_NOCRASH_BIN:-}" "$H/libexec/envhost" \
           $(ls -t "$H"/libexec/envhost-* 2>/dev/null | grep -v -E '\.(leader|stamp)$' | head -1) \
           "$HOME/Projects/vmmate/target/release/vmmate"; do
    [ -n "$c" ] && [ -f "$c" ] && [ -x "$c" ] && [ ! -L "$c" ] || continue
    # it must answer nocrash (an older or foreign binary does not): checked on a no-op
    "$c" nocrash -- /usr/bin/true </dev/null >/dev/null 2>&1 && { echo "$c"; return 0; }
  done
  return 1
}
if ! B=$(pick); then
  echo "nocrash.sh: warning: no vmmate binary with 'nocrash' found; running without the crash handler" >&2
  VMMATE_NOCRASH=0 exec "$@"
fi
VMMATE_NOCRASH_ACTIVE=1 exec "$B" nocrash -- "$@"
