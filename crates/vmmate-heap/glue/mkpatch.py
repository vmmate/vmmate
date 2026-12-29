#!/usr/bin/env python3
# mkpatch.py: regenerate the ntdll glue patch from glue/ (vmmate_heap_glue.c, vmmate_heap.h,
# vmmate_heap_glue.h), the hook lines below and the descriptor's ntdll.spec export, against a Wine tree with the engine series applied.
#   WSRC=<cx/sources/wine with engine/patches* applied> POUT=<scratch dir> python3 glue/mkpatch.py > <patch>
# SPDX-License-Identifier: LGPL-2.1-or-later
import re, shutil, os, subprocess, sys
G = os.path.dirname(os.path.abspath(__file__))
_CACHE = os.environ.get("VMMATE_SCRIPT_CACHE") or os.path.expanduser("~/.cache/vmmate-dev")
W = os.path.expanduser(os.environ.get("WSRC", os.path.join(_CACHE, "b1-heap/src/wine-11.0")))
O = os.path.expanduser(os.environ.get("POUT", os.path.join(_CACHE, "b1-heap/patchgen")))
shutil.rmtree(O, ignore_errors=True)
for f in ["heap.c", "loader.c", "ntdll_misc.h", "Makefile.in", "ntdll.spec"]:
    os.makedirs(O + "/a/dlls/ntdll", exist_ok=True); os.makedirs(O + "/b/dlls/ntdll", exist_ok=True)
    shutil.copy(f"{W}/dlls/ntdll/{f}", f"{O}/a/dlls/ntdll/{f}")
    shutil.copy(f"{W}/dlls/ntdll/{f}", f"{O}/b/dlls/ntdll/{f}")
B = O + "/b/dlls/ntdll/"
src = open(B + "heap.c").read()
fwd = {
 "RtlCreateHeap": ("if (vmh_decide() && !vmh_decline( flags, addr )) return vmh_RtlCreateHeap( flags, addr, total_size, commit_size, lock, params );"),
 "RtlDestroyHeap": "if (vmh_dispatch( handle )) return vmh_RtlDestroyHeap( handle );",
 "RtlAllocateHeap": "if (vmh_dispatch( handle )) return vmh_alloc( handle, flags, size );",
 "RtlFreeHeap": "if (vmh_dispatch( handle )) return vmh_free( handle, flags, ptr );",
 "RtlReAllocateHeap": "if (vmh_dispatch( handle )) return vmh_realloc( handle, flags, ptr, size );",
 "RtlCompactHeap": "if (vmh_dispatch( handle )) return vmh_RtlCompactHeap( handle, flags );",
 "RtlLockHeap": "if (vmh_dispatch( handle )) return vmh_RtlLockHeap( handle );",
 "RtlUnlockHeap": "if (vmh_dispatch( handle )) return vmh_RtlUnlockHeap( handle );",
 "RtlSizeHeap": "if (vmh_dispatch( handle )) return vmh_size( handle, flags, ptr );",
 "RtlValidateHeap": "if (vmh_dispatch( handle )) return vmh_RtlValidateHeap( handle, flags, ptr );",
 "RtlWalkHeap": "if (vmh_dispatch( handle )) return vmh_RtlWalkHeap( handle, entry_ptr );",
  "RtlQueryHeapInformation": "if (vmh_dispatch( handle )) return vmh_RtlQueryHeapInformation( handle, info_class, info, size_in, size_out );",
 "RtlSetHeapInformation": "if (vmh_dispatch( handle )) return vmh_RtlSetHeapInformation( handle, info_class, info, size );",
 "RtlGetUserInfoHeap": "if (vmh_dispatch( handle )) return vmh_RtlGetUserInfoHeap( handle, flags, ptr, user_value, user_flags );",
 "RtlSetUserValueHeap": "if (vmh_dispatch( handle )) return vmh_RtlSetUserValueHeap( handle, flags, ptr, user_value );",
 "RtlSetUserFlagsHeap": "if (vmh_dispatch( handle )) return vmh_RtlSetUserFlagsHeap( handle, flags, ptr, clear, set );",
}
for name, stmt in fwd.items():
    m = re.search(r"^[^\n;]*\bWINAPI (?:DECLSPEC_HOTPATCH )?" + name + r"\([^)]*\)\n\{\n", src, re.M)
    if not m: sys.exit("no " + name)
    # keep declarations first: insert after the leading declaration block
    body = m.end()
    lines = src[body:].split("\n")
    i = 0
    while lines[i].strip() and not lines[i].strip().startswith(("if", "TRACE", "return", "for", "while", "heap", "*", "/*", "SetLast", "valgrind", "switch")) and lines[i].rstrip().endswith(";") and "(" not in lines[i].split("=")[0]:
        i += 1
    ins = "    " + stmt + "\n"
    if i and lines[i].strip() == "": pass
    pos = body + sum(len(l) + 1 for l in lines[:i])
    src = src[:pos] + ("\n" if i else "") + ins + ("\n" if not i else "") + src[pos:] if False else src[:pos] + ins + src[pos:]
def sub(old, new):
    global src
    if old not in src: sys.exit("no hunk for: " + old[:60])
    src = src.replace(old, new, 1)
# thread detach: with vmh on, Wine's process_heap is never set (vmh made the process heap)
sub("void heap_thread_detach(void)\n{\n    struct heap *heap;\n", "void heap_thread_detach(void)\n{\n    struct heap *heap;\n\n    if (vmh_enabled)\n    {\n        vmh_thread_detach();\n        return;\n    }\n")
# a heap vmh_decline left to Wine while vmh is on: private, not the process heap, in no list
sub("    if (process_heap) flags |= HEAP_PRIVATE;\n    if (!process_heap || !total_size", "    if (process_heap || vmh_enabled) flags |= HEAP_PRIVATE;\n    if ((!process_heap && !vmh_enabled) || !total_size")
sub("    if (!process_heap)  /* do it by hand", "    if (!process_heap && !vmh_enabled)  /* do it by hand")
sub("    /* remove it from the per-process list */\n    RtlEnterCriticalSection( &process_heap->cs );\n    list_remove( &heap->entry );\n    RtlLeaveCriticalSection( &process_heap->cs );\n",
    "    /* remove it from the per-process list */\n    if (process_heap)\n    {\n        RtlEnterCriticalSection( &process_heap->cs );\n        list_remove( &heap->entry );\n        RtlLeaveCriticalSection( &process_heap->cs );\n    }\n")
src = src.replace("    ULONG total = 1;  /* main heap */\n    struct list *ptr;\n", "    ULONG total = 1;  /* main heap */\n    struct list *ptr;\n\n    if (vmh_enabled) return vmh_RtlGetProcessHeaps( count, heaps );\n", 1)
# include
src = src.replace('#include "ntdll_misc.h"\n', '#include "ntdll_misc.h"\n#include "vmmate_heap_glue.h"\n', 1)
open(B + "heap.c", "w").write(src)
L = open(B + "loader.c").read()
L = L.replace("        RtlSetBits( peb->TlsBitmap, NTDLL_TLS_ERRNO, 1 );\n", "        RtlSetBits( peb->TlsBitmap, NTDLL_TLS_ERRNO, 1 );\n        vmh_tls_init();\n", 1)
L = L.replace('#include "ntdll_misc.h"\n', '#include "ntdll_misc.h"\n#include "vmmate_heap_glue.h"\n', 1)
open(B + "loader.c", "w").write(L)
M = open(B + "Makefile.in").read()
for arch in ("i386", "x86_64", "aarch64", "arm64ec"):
    lib = f"dlls/ntdll/libvmmate_heap-{arch}.a"
    # the ARM64X ntdll.dll is one link that takes arm64ec_EXTRADLLFLAGS only: it needs the aarch64 face too
    if arch == "arm64ec":
        lib += " dlls/ntdll/libvmmate_heap-aarch64.a"
    if re.search(rf"^{arch}_EXTRADLLFLAGS =", M, flags=re.M):
        M = re.sub(rf"^({arch}_EXTRADLLFLAGS =.*)$", lambda m: m.group(1) + " " + lib, M, count=1, flags=re.M)
    else:
        M = M.replace("EXTRADLLFLAGS = -nodefaultlibs\n", f"EXTRADLLFLAGS = -nodefaultlibs\n{arch}_EXTRADLLFLAGS = {lib}\n", 1)
M = M.replace("\theap.c \\\n", "\theap.c \\\n", 1)
M = re.sub(r"(SOURCES = \\\n(?:\t.*\\\n)*?)(\tversion\.c \\\n|\tvirtual\.c \\\n)", lambda m: m.group(1) + "\tvmmate_heap.c \\\n" + m.group(2), M, count=1)
open(B + "Makefile.in", "w").write(M)
# the x64 JIT's descriptor (glue vmh_tls_init, docs/designs/x64-heap-binding.md): data, ARM64EC side
S = open(B + "ntdll.spec").read()
S += "\n# vmmate-heap: the x64 JIT's heap binding descriptor\n@ extern -arch=arm64ec vmmate_heap_x64_abi\n"
open(B + "ntdll.spec", "w").write(S)
g = open(G + "/vmmate_heap_glue.c").read()
open(B + "vmmate_heap.c", "w").write(g)
shutil.copy(G + "/vmmate_heap.h", B + "vmmate_heap.h")
shutil.copy(G + "/vmmate_heap_glue.h", B + "vmmate_heap_glue.h")

d = subprocess.run(["diff", "-urN", "a", "b"], cwd=O, capture_output=True, text=True).stdout
sys.stdout.write(re.sub(r"^((?:---|\+\+\+) \S+)\t.*$", r"\1", d, flags=re.M))
