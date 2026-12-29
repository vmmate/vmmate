#!/usr/bin/env python3
# mkpatch.py: generate the ntdll routing patch for vmmate-rtlsync (docs/designs/rtl-sync.md §5 step 3) from glue/
# and the hook lines below, against a Wine tree with the engine series applied:
#   WSRC=<cx/sources/wine with engine/patches* applied> POUT=<scratch dir> python3 -I glue/mkpatch.py > <patch>
# The patch adds dlls/ntdll/vmmate_rtlsync.c (the glue) and its two headers, routes each family export of
# sync.c to the crate while vmr_enabled (one line at the top of each body, after its declarations), decides
# at loader init beside the NTDLL_TLS_ERRNO bit, prints the counters in LdrShutdownProcess, and links the
# per-face staticlib (dlls/ntdll/libvmmate_rtlsync-<face>.a, built by
#   cargo rustc -p vmmate-rtlsync --release --target <face triple> --crate-type staticlib --features ntdll).
# SPDX-License-Identifier: LGPL-2.1-or-later
import os, re, shutil, subprocess, sys

HERE = os.path.dirname(os.path.realpath(__file__))
W = os.path.expanduser(os.environ.get("WSRC", "~/.vmmate/cache/cx-sources-26.3.0-pristine/wine"))
_CACHE = os.environ.get("VMMATE_SCRIPT_CACHE") or os.path.expanduser("~/.cache/vmmate-dev")
O = os.path.expanduser(os.environ.get("POUT", os.path.join(_CACHE, "rtl-sync/patchgen")))
shutil.rmtree(O, ignore_errors=True)
for side in "ab":
    os.makedirs(f"{O}/{side}/dlls/ntdll")
    for f in ("sync.c", "loader.c", "Makefile.in"):
        shutil.copy(f"{W}/dlls/ntdll/{f}", f"{O}/{side}/dlls/ntdll/{f}")
B = O + "/b/dlls/ntdll/"

# export -> the routed statement (the parameter names are sync.c's)
ROUTES = {
    "RtlRunOnceBeginInitialize": "return vmmate_rtlsync_run_once_begin( once, flags, context );",
    "RtlRunOnceComplete": "return vmmate_rtlsync_run_once_complete( once, flags, context );",
    "RtlpWaitForCriticalSection": "return vmmate_rtlsync_cs_wait( crit );",
    "RtlpUnWaitCriticalSection": "return vmmate_rtlsync_cs_unwait( crit );",
    "RtlEnterCriticalSection": "return vmmate_rtlsync_cs_enter( crit );",
    "RtlTryEnterCriticalSection": "return vmmate_rtlsync_cs_try_enter( crit );",
    "RtlLeaveCriticalSection": "return vmmate_rtlsync_cs_leave( crit );",
    "RtlAcquireSRWLockExclusive": "{ vmmate_rtlsync_srw_acquire_exclusive( lock ); return; }",
    "RtlAcquireSRWLockShared": "{ vmmate_rtlsync_srw_acquire_shared( lock ); return; }",
    "RtlReleaseSRWLockExclusive": "{ vmmate_rtlsync_srw_release_exclusive( lock ); return; }",
    "RtlReleaseSRWLockShared": "{ vmmate_rtlsync_srw_release_shared( lock ); return; }",
    "RtlTryAcquireSRWLockExclusive": "return vmmate_rtlsync_srw_try_acquire_exclusive( lock );",
    "RtlTryAcquireSRWLockShared": "return vmmate_rtlsync_srw_try_acquire_shared( lock );",
    "RtlWakeConditionVariable": "{ vmmate_rtlsync_cv_wake( variable ); return; }",
    "RtlWakeAllConditionVariable": "{ vmmate_rtlsync_cv_wake_all( variable ); return; }",
    "RtlSleepConditionVariableCS": "return vmmate_rtlsync_cv_sleep_cs( variable, crit, (const long long *)timeout );",
    "RtlSleepConditionVariableSRW": "return vmmate_rtlsync_cv_sleep_srw( variable, lock, (const long long *)timeout, flags );",
    "RtlWaitOnAddress": "return vmmate_rtlsync_wait_on_address( addr, cmp, size, (const long long *)timeout );",
    "RtlWakeAddressAll": "{ vmmate_rtlsync_wake_address_all( addr ); return; }",
    "RtlWakeAddressSingle": "{ vmmate_rtlsync_wake_address_single( addr ); return; }",
}
# the critical-section exports route only with VMMATE_RTLSYNC_CS=1 (vmr_cs_enabled; glue/vmmate_rtlsync_glue.c)
CS = {"RtlpWaitForCriticalSection", "RtlpUnWaitCriticalSection", "RtlEnterCriticalSection",
      "RtlTryEnterCriticalSection", "RtlLeaveCriticalSection"}
# a leading declaration the routed line may follow (sync.c's own style); its initialiser, if any, must be one of
# INIT, which have no side effect the routed path would repeat
DECL = re.compile(r"^    (?:(?:const|unsigned|struct|union)\s|(?:DWORD|NTSTATUS|BOOL|BOOLEAN|HANDLE|ULONG|LONG|int)\b).*;$")
INIT = {"{ lock }", "get_semaphore( crit )", "get_futex_queue( addr )", "*(int *)&variable->Ptr", "FALSE", "0", "5"}

src = open(B + "sync.c").read()

def sub(old, new):
    global src
    if src.count(old) != 1: sys.exit("hunk not found exactly once: " + old[:70])
    src = src.replace(old, new)

for name, stmt in ROUTES.items():
    m = re.search(r"^[^\n;]*\bWINAPI (?:DECLSPEC_HOTPATCH )?" + name + r"\((?:[^)]|\n)*\)\n\{\n", src, re.M)
    if not m: sys.exit("no " + name)
    lines = src[m.end():].split("\n")
    i = 0
    while DECL.match(lines[i]):
        init = lines[i].partition(" = ")[2].rstrip(";").strip()
        if init and init not in INIT: sys.exit(f"{name}: a declaration with an unchecked initialiser: {lines[i].strip()}")
        i += 1
    line = f"    if ({'vmr_cs_enabled' if name in CS else 'vmr_enabled'}) {stmt}\n"
    if i and lines[i] == "":
        ins = sum(len(l) + 1 for l in lines[:i + 1])
        text = line + "\n"
    elif i:
        ins = sum(len(l) + 1 for l in lines[:i])
        text = "\n" + line + "\n"
    else:
        ins = 0
        text = line + "\n"
    pos = m.end() + ins
    src = src[:pos] + text + src[pos:]

# RtlRunOnceExecuteOnce starts with a call to RtlRunOnceBeginInitialize, which would run before the route
sub("    DWORD ret = RtlRunOnceBeginInitialize( once, 0, context );\n",
    "    DWORD ret;\n\n"
    "    if (vmr_enabled) return vmmate_rtlsync_run_once_execute( once, (void *)func, param, context );\n"
    "    ret = RtlRunOnceBeginInitialize( once, 0, context );\n")
sub('#include "ntdll_misc.h"\n', '#include "ntdll_misc.h"\n#include "vmmate_rtlsync_glue.h"\n')
open(B + "sync.c", "w").write(src)

L = open(B + "loader.c").read()
def lsub(old, new):
    global L
    if L.count(old) != 1: sys.exit("loader.c hunk not found exactly once: " + old[:70])
    L = L.replace(old, new)
lsub("        RtlSetBits( peb->TlsBitmap, NTDLL_TLS_ERRNO, 1 );\n",
     "        RtlSetBits( peb->TlsBitmap, NTDLL_TLS_ERRNO, 1 );\n        vmr_decide();\n")
lsub("    TRACE(\"()\\n\");\n\n    process_detaching = TRUE;\n",
     "    TRACE(\"()\\n\");\n\n    vmr_shutdown();\n    process_detaching = TRUE;\n")
lsub('#include "ntdll_misc.h"\n', '#include "ntdll_misc.h"\n#include "vmmate_rtlsync_glue.h"\n')
open(B + "loader.c", "w").write(L)

M = open(B + "Makefile.in").read()
def msub(pat, repl):
    global M
    M, n = re.subn(pat, repl, M, count=1, flags=re.M)
    if n != 1: sys.exit("Makefile.in: no " + pat)
msub(r"^(i386_EXTRADLLFLAGS = .*)$", r"\1 dlls/ntdll/libvmmate_rtlsync-i386.a")
msub(r"^(x86_64_EXTRADLLFLAGS = .*)$",
     "\\1 dlls/ntdll/libvmmate_rtlsync-x86_64.a\n"
     "aarch64_EXTRADLLFLAGS = dlls/ntdll/libvmmate_rtlsync-aarch64.a\n"
     "arm64ec_EXTRADLLFLAGS = dlls/ntdll/libvmmate_rtlsync-arm64ec.a dlls/ntdll/libvmmate_rtlsync-aarch64.a")
if M.count("\tversion.rc \\\n") != 1: sys.exit("Makefile.in: no version.rc")
M = M.replace("\tversion.rc \\\n", "\tversion.rc \\\n\tvmmate_rtlsync.c \\\n")
open(B + "Makefile.in", "w").write(M)

shutil.copy(f"{HERE}/vmmate_rtlsync_glue.c", B + "vmmate_rtlsync.c")
shutil.copy(f"{HERE}/vmmate_rtlsync.h", B + "vmmate_rtlsync.h")
shutil.copy(f"{HERE}/vmmate_rtlsync_glue.h", B + "vmmate_rtlsync_glue.h")

d = subprocess.run(["diff", "-urN", "a", "b"], cwd=O, capture_output=True, text=True).stdout
sys.stdout.write(re.sub(r"^((?:---|\+\+\+) \S+)\t.*$", r"\1", d, flags=re.M))
