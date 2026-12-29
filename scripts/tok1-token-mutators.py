#!/usr/bin/env python3
"""tok1-token-mutators.py <patched wine tree>: TOK1's invalidation gate (docs/designs/tok1-token-open.md).

crates/vmmate-nt obj/tokopen.rs gives a kept process-token handle back only while the handle mirror's token
counters have not moved, so every server path that changes what an open_token or a token query could answer
must call vmm_ht_token_changed (patches-arm64ec 0025 and the TOK1 glue 0052). Run on a tree with the native
series applied (scripts/engine-patch-check.sh order). It fails when
- a server function stores a token pointer (x->token = ...), renews a token's modified_id or replaces its
  default DACL and is neither a known hooked mutator nor a known creation site;
- a known hooked mutator no longer calls vmm_ht_token_changed;
- one of the four calls Wine stubs today (NtAdjustGroupsToken, NtImpersonateAnonymousToken,
  NtSetInformationToken TokenSessionId and TokenIntegrityLevel) is no longer a stub: a rebase that
  implements one changes a token the counters do not see;
- the ntdll glue re-reads the caller's *handle for vmm_tokopen_opened (M2) or truncates NtClose's handle (L1);
- server/handle.c get_handle does not refuse a kept token handle, or close_handle's closing flag is set
  anywhere else or wider than a close from the owning process.
Exit 0 PASS, 1 FAIL (each line names the site)."""
import os
import re
import sys

HOOKED = {  # functions that change state an open or a token query reads: each must bump the counters
    ("server/named_pipe.c", "pipe_server_ioctl"),             # FSCTL_PIPE_IMPERSONATE: a thread's token
    ("server/process.c", "DECL_HANDLER(set_process_info)"),   # ProcessAccessToken: the primary token
    ("server/process.c", "DECL_HANDLER(grant_process_admin_token)"),
    ("server/token.c", "security_set_thread_token"),         # impersonation set or cleared
    ("server/token.c", "token_adjust_privileges"),
    ("server/token.c", "token_disable_privileges"),
    ("server/token.c", "DECL_HANDLER(set_token_default_dacl)"),
    ("server/token.c", "token_set_sd"),                      # the token's SD (TOK1)
}
CREATION = {  # an object no client holds a handle to yet
    ("server/process.c", "create_process"),
    ("server/thread.c", "init_thread_structure"),
    ("server/token.c", "create_token"),
}
MUTATION = re.compile(r"(?<![\w>.])(?!reply->|req->)\w+(?:->\w+)*->(token|default_dacl)\s*=(?!=)"
                      r"|allocate_luid\(\s*&\s*\w+->modified_id\s*\)")
FUNC = re.compile(r"^(DECL_HANDLER\(\s*\w+\s*\))|^[A-Za-z_][\w \*]*?\b(\w+)\s*\(")
HOOK = "vmm_ht_token_changed"


def functions(path):
    """(name, first line number, body text) per function: Wine opens and closes a body with a column-0 brace."""
    out, cand, start = [], None, None
    lines = open(path, encoding="utf-8", errors="replace").read().split("\n")
    for i, line in enumerate(lines):
        if start is None:
            m = FUNC.match(line)
            if m:
                # a prototype (one line ending in ';') opens nothing
                cand = None if line.rstrip().endswith(";") else ((m.group(1) or m.group(2)).replace(" ", ""), i)
            elif line.startswith("{"):
                start = i if cand else None
            elif line[:1].strip() or line.rstrip().endswith(";"):
                # other column-0 text (an initializer, a macro) or the end of a multi-line prototype
                cand = None
        elif line.startswith("}"):
            out.append((cand[0], cand[1] + 1, "\n".join(lines[start:i + 1])))
            cand, start = None, None
    return out


def body(src, signature):
    """A function's body without its comments."""
    m = re.search(signature + r"[^{;]*\n\{\n(.*?)\n\}", src, re.S)
    return re.sub(r"/\*.*?\*/", "", m.group(1), flags=re.S) if m else None


def main(tree):
    fail, seen = [], set()
    for rel in sorted("server/" + f for f in os.listdir(os.path.join(tree, "server")) if f.endswith((".c", ".h"))):
        p = os.path.join(tree, rel)
        for name, line, text in functions(p):
            key = (rel, name)
            if not (MUTATION.search(text) or key == ("server/token.c", "token_set_sd")):
                continue
            seen.add(key)
            if key in CREATION:
                continue
            if key not in HOOKED:
                fail.append(f"{rel}:{line}: {name} changes a token pointer, modified_id or default DACL and is not "
                            f"known to TOK1: give it an {HOOK} call, then add it to this gate")
            elif HOOK not in text:
                fail.append(f"{rel}:{line}: {name} changes a token without {HOOK}")
    for key in sorted(HOOKED - seen):
        fail.append(f"{key[0]}: {key[1]} not found: the server moved, recheck the token mutators and this gate")
    # what the in-process thread-token answer depends on (STATUS_NO_TOKEN while H_TOKEN_IMP is 0): in the
    # three files that hold thread tokens, every store through any pointer (reply->token is a handle)
    # raises the count right before it when the thread had none, and every clear lowers it only inside the
    # block that releases a token the thread had (a lowering on every clear would let RevertToSelf zero
    # the count under another thread's token)
    stores = 0
    lower = re.escape(f"{HOOK}( -1, 0 )")
    for rel in ("server/token.c", "server/named_pipe.c", "server/thread.c"):
        for name, line, text in functions(os.path.join(tree, rel)):
            text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
            for m in re.finditer(r"\b(\w+)->token\s*=\s*([^;=][^;]*?)\s*;", text):
                var, rhs = m.groups()
                if var in ("reply", "req") or (rel, name) in CREATION:
                    continue
                stores += 1
                before = text[:m.start()]
                if rhs == "NULL":
                    ok = re.search(r"if \(\s*" + var + r"->token\s*\)\s*\{[^{}]*" + lower + r"[^{}]*\}\s*$", before)
                    need = f"{HOOK}( -1, 0 ) inside the 'if ({var}->token)' block right before it"
                else:
                    need = f"{HOOK}( {var}->token ? 0 : 1, 0 ) before it"
                    ok = need[:-len(" before it")] in before
                if not ok:
                    fail.append(f"{rel}:{line}: {name} stores {var}->token = {rhs} without {need} "
                                f"(the in-process STATUS_NO_TOKEN trusts that count)")
        if rel == "server/thread.c":
            d = [t for n, _, t in functions(os.path.join(tree, rel)) if n == "destroy_thread"]
            pat = r"if \(\s*thread->token\s*\)\s*\{[^{}]*release_object\(\s*thread->token\s*\);[^{}]*" + lower + r"[^{}]*\}"
            if len(d) != 1 or not re.search(pat, d[0]):
                fail.append(f"{rel}: destroy_thread must lower the impersonation count ({HOOK}( -1, 0 )) inside the "
                            f"block that releases the thread's token")
    if stores < 3:
        fail.append(f"server: {stores} thread-token stores found (3 expected: two in security_set_thread_token, "
                    f"one in pipe_server_ioctl): the server moved, recheck this gate")

    def need_body(src, rel, signature, label):
        b = body(src, signature)
        if b is None:
            fail.append(f"{rel}: {label} not found: the glue moved, recheck this gate")
        return b or ""

    rel_sec, rel_srv = "dlls/ntdll/unix/security.c", "dlls/ntdll/unix/server.c"
    src = open(os.path.join(tree, rel_sec), encoding="utf-8", errors="replace").read()
    for fn in ("NtAdjustGroupsToken", "NtImpersonateAnonymousToken"):
        b = need_body(src, rel_sec, r"NTSTATUS WINAPI " + fn + r"\(", fn)
        if b and ("SERVER_START_REQ" in b or "FIXME" not in b):
            fail.append(f"{rel_sec}: {fn} is no longer a stub: the server it calls changes a "
                        f"token, so it needs an {HOOK} call, then this gate's update")
    setinfo = need_body(src, rel_sec, r"NTSTATUS WINAPI NtSetInformationToken\(", "NtSetInformationToken")
    for cls in ("TokenSessionId", "TokenIntegrityLevel"):
        m = re.search(r"case " + cls + r":(.*?)(?=\n    case |\n    default:)", setinfo, re.S)
        if setinfo and (not m or "SERVER_START_REQ" in m.group(1) or "stub" not in m.group(1)):
            fail.append(f"{rel_sec}: NtSetInformationToken({cls}) is no longer a stub: it needs "
                        f"an {HOOK} call in the server, then this gate's update")
    popen = need_body(src, rel_sec, r"NTSTATUS WINAPI NtOpenProcessTokenEx\(", "NtOpenProcessTokenEx")
    opened = re.findall(r"vmm_tokopen_opened\(([^;]*)\);", popen)
    if popen and (len(opened) != 1 or "*handle" in opened[0]):
        fail.append(f"{rel_sec}: vmm_tokopen_opened must be called once, with the reply's handle "
                    f"from a local, never from *handle")
    if "NtClose" in popen:
        fail.append(f"{rel_sec}: NtOpenProcessTokenEx must not call NtClose (the registry server's "
                    f"token request runs it under fd_cache_mutex: stale kept handles drain in NtClose)")
    tdef = need_body(src, rel_sec, r"NTSTATUS WINAPI NtOpenThreadTokenEx\(", "NtOpenThreadTokenEx")
    ask = "if ((ret = vmm_tokopen_thread( wine_server_obj_handle( thread ), &vmm_p ))) return ret;"
    done = "SERVER_END_REQ;\n    vmm_tokopen_thread_done( vmm_p, ret );"
    if tdef and (tdef.count(ask) != 1 or tdef.count("vmm_tokopen_thread(") != 1 or done not in tdef
                 or tdef.index(ask) > tdef.index("SERVER_START_REQ")):
        fail.append(f"{rel_sec}: NtOpenThreadTokenEx must ask exactly '{ask}' before its request and call "
                    f"vmm_tokopen_thread_done( vmm_p, ret ) after it (verify mode compares the answer)")
    srv = open(os.path.join(tree, rel_srv), encoding="utf-8", errors="replace").read()
    tok = need_body(srv, rel_srv, r"static char \*vmmsrv_token\(", "vmmsrv_token")
    if tok and ("NtClose" in tok or len(re.findall(r"vmm_tokopen_close\(", tok)) != 3):
        fail.append(f"{rel_srv}: vmmsrv_token closes its token handles with vmm_tokopen_close, then "
                    f"the raw close, never NtClose (its caller may hold fd_cache_mutex)")
    close = need_body(srv, rel_srv, r"NTSTATUS WINAPI GPT_IMPORT\(NtClose\)\(", "NtClose")
    drain = "while ((vmm_stale = vmm_tokopen_stale())) NtClose( wine_server_ptr_handle( vmm_stale ));"
    keep = re.search(r"vmm_tokopen_close\(\s*wine_server_obj_handle\(\s*handle\s*\)\s*\)", close)
    lock = close.find("server_enter_uninterrupted_section( &fd_cache_mutex")
    if close and not keep:
        fail.append(f"{rel_srv}: NtClose must pass wine_server_obj_handle( handle ) to "
                    f"vmm_tokopen_close (HandleToULong truncates)")
    if close and (close.count(drain) != 1 or lock < 0 or close.index(drain) > lock or (keep and keep.start() > lock)):
        fail.append(f"{rel_srv}: NtClose must drain stale kept handles ('{drain}') and ask "
                    f"vmm_tokopen_close before it takes fd_cache_mutex (a drain under it deadlocks)")
    rel_h = "server/handle.c"
    hsrc = open(os.path.join(tree, rel_h), encoding="utf-8", errors="replace").read()
    geth = need_body(hsrc, rel_h, r"static struct handle_entry \*get_handle\(", "get_handle")
    hide = "if (table->vmm_region >= 0 && vmm_ht_hidden( table->vmm_region, index, vmm_ht_closing )) return NULL;"
    if geth and (geth.count(hide) != 1 or geth.find("if (!entry->ptr) return NULL;") > geth.index(hide)
                 or not geth.rstrip().endswith("return entry;")):
        fail.append(f"{rel_h}: get_handle must refuse a kept token handle ('{hide}') after its live check "
                    f"and before it returns the entry")
    closeh = need_body(hsrc, rel_h, r"unsigned int close_handle\(", "close_handle")
    pin = (r"\n    vmm_ht_closing = !current \|\| current->process == process;\s*\n"
           r"    entry = get_handle\( process, handle \);\n    vmm_ht_closing = 0;\n")
    if closeh and (not re.search(pin, closeh) or len(re.findall(r"vmm_ht_closing\s*=", hsrc)) != 2):
        fail.append(f"{rel_h}: only close_handle may set vmm_ht_closing, to '!current || current->process == "
                    f"process' around its get_handle and back to 0 right after it")
    for f in fail:
        print("FAIL tok1 token mutators: " + f)
    if not fail:
        print(f"ok   tok1 token mutators: {len(seen)} mutating functions ({len(HOOKED)} hooked, "
              f"{len(seen) - len(HOOKED)} creation), {stores} thread-token stores counted, 4 stubs unchanged, glue pinned")
    return 1 if fail else 0


# --selftest: each broken copy below must fail the gate
MUTANTS = [
    ("pipe hook raises nothing", "server/named_pipe.c",
     "vmm_ht_token_changed( current->token ? 0 : 1, 0 );", "vmm_ht_token_changed( 0, 0 );"),
    ("set-thread-token hook raises nothing", "server/token.c",
     "vmm_ht_token_changed( thread->token ? 0 : 1, 0 );", "vmm_ht_token_changed( 0, 0 );"),
    ("every clear lowers the count", "server/token.c",
     "            vmm_ht_token_changed( -1, 0 );  /* VMMate: K7b, a thread stops impersonating */\n        }\n        thread->token = NULL;",
     "        }\n        vmm_ht_token_changed( -1, 0 );\n        thread->token = NULL;"),
    ("a second store through another pointer", "server/token.c",
     "            thread->token = token;\n",
     "            thread->token = token;\n            { struct thread *other = thread; other->token = token; }\n"),
    ("destroy_thread lowers outside its release", "server/thread.c",
     "        vmm_ht_token_changed( -1, 0 );  /* VMMate: K7b */\n    }\n",
     "    }\n    vmm_ht_token_changed( -1, 0 );\n"),
    ("clearing a thread token lowers nothing", "server/token.c",
     "            vmm_ht_token_changed( -1, 0 );  /* VMMate: K7b, a thread stops impersonating */\n", ""),
    ("destroy_thread lowers nothing", "server/thread.c",
     "        vmm_ht_token_changed( -1, 0 );  /* VMMate: K7b */\n", ""),
    ("a hooked mutator lost its hook", "server/process.c",
     "                vmm_ht_token_changed( 0, 0 );  /* VMMate: K7b */\n", ""),
    ("glue serves any handle", "dlls/ntdll/unix/security.c",
     "vmm_tokopen_thread( wine_server_obj_handle( thread ), &vmm_p )", "vmm_tokopen_thread( 0xfffffffe, &vmm_p )"),
    ("verify compares nothing", "dlls/ntdll/unix/security.c",
     "    vmm_tokopen_thread_done( vmm_p, ret );", ""),
    ("the open re-reads *handle", "dlls/ntdll/unix/security.c",
     "vmm_tokopen_opened( &vmm_t, ret, vmm_h )",
     "vmm_tokopen_opened( &vmm_t, ret, wine_server_obj_handle( *handle ) )"),
    ("the drain back in the open", "dlls/ntdll/unix/security.c",
     "    if (vmm_tokopen_open(",
     "    while ((vmm_h = vmm_tokopen_stale())) NtClose( wine_server_ptr_handle( vmm_h ));\n    if (vmm_tokopen_open("),
    ("a stub implemented", "dlls/ntdll/unix/security.c",
     'FIXME( "TokenIntegrityLevel stub!\\n" );', "SERVER_START_REQ( set_token_integrity );"),
    ("NtClose truncates the handle", "dlls/ntdll/unix/server.c",
     "switch (vmm_tokopen_close( wine_server_obj_handle( handle )))",
     "switch (vmm_tokopen_close( HandleToULong( handle )))"),
    ("NtClose reshaped (a body not found)", "dlls/ntdll/unix/server.c",
     "NTSTATUS WINAPI GPT_IMPORT(NtClose)( HANDLE handle )", "NTSTATUS WINAPI GPT_IMPORT( NtClose )( HANDLE handle )"),
    ("the open reshaped (a body not found)", "dlls/ntdll/unix/security.c",
     "NTSTATUS WINAPI NtOpenProcessTokenEx(", "NTSTATUS WINAPI GPT_IMPORT(NtOpenProcessTokenEx)("),
    ("the drain under fd_cache_mutex", "dlls/ntdll/unix/server.c",
     "    while ((vmm_stale = vmm_tokopen_stale())) NtClose( wine_server_ptr_handle( vmm_stale ));\n", None),
    ("vmmsrv_token raw closes only", "dlls/ntdll/unix/server.c",
     "if (!vmm_tokopen_close( wine_server_obj_handle( proc ))) ", ""),
    ("get_handle serves kept handles", "server/handle.c",
     "    if (table->vmm_region >= 0 && vmm_ht_hidden( table->vmm_region, index, vmm_ht_closing )) return NULL;\n", ""),
    ("any process may close a kept handle", "server/handle.c",
     "vmm_ht_closing = !current || current->process == process;", "vmm_ht_closing = 1;"),
    ("the closing flag stays set", "server/handle.c", "    vmm_ht_closing = 0;\n    if (!entry)", "    if (!entry)"),
    ("another path sets the closing flag", "server/handle.c",
     "    if (!vmm_ht_drain_begin()) return;\n", "    if (!vmm_ht_drain_begin()) return;\n    vmm_ht_closing = 1;\n"),
    ("a token store in a new server file", "server/security_extra.c",
     None, "static void evil( struct thread *t, struct token *k )\n{\n    t->token = k;\n}\n"),
]
LOCK = "server_enter_uninterrupted_section( &fd_cache_mutex, &sigset );\n    /* vmmate: patch 0128"


def selftest(tree):
    """Runs the gate on an unbroken copy (must pass) and on each mutant (must fail)."""
    import shutil
    import tempfile
    bad = []
    with tempfile.TemporaryDirectory() as tmp:
        def copy():
            d = os.path.join(tmp, "t")
            shutil.rmtree(d, ignore_errors=True)
            shutil.copytree(os.path.join(tree, "server"), os.path.join(d, "server"))
            os.makedirs(os.path.join(d, "dlls/ntdll/unix"))
            for f in ("security.c", "server.c"):
                shutil.copy(os.path.join(tree, "dlls/ntdll/unix", f), os.path.join(d, "dlls/ntdll/unix", f))
            return d
        out = sys.stdout
        sys.stdout = open(os.devnull, "w")
        try:
            if main(copy()) != 0:
                bad.append("the unbroken copy fails")
            for label, rel, old, new in MUTANTS:
                d = copy()
                p = os.path.join(d, rel)
                if old is None:
                    open(p, "w").write(new)
                else:
                    s = open(p, encoding="utf-8", errors="replace").read()
                    if old not in s or (new is None and LOCK not in s):
                        bad.append(f"mutant '{label}': its text is not in {rel} (update the mutant)")
                        continue
                    if new is None:  # moved below the lock instead of removed
                        s = s.replace(old, "", 1).replace(LOCK, LOCK.replace("\n", "\n" + old, 1), 1)
                    else:
                        s = s.replace(old, new, 1)
                    open(p, "w").write(s)
                if main(d) == 0:
                    bad.append(f"mutant '{label}' passes the gate")
        finally:
            sys.stdout.close()
            sys.stdout = out
    for b in bad:
        print("FAIL tok1 token mutators selftest: " + b)
    if not bad:
        print(f"ok   tok1 token mutators selftest: {len(MUTANTS)} broken copies fail the gate")
    return 1 if bad else 0


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--selftest":
        sys.exit(selftest(sys.argv[2]))
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    sys.exit(main(sys.argv[1]))
