#!/usr/bin/env python3 -I
"""Verify the C headers of the Rust libraries linked into Wine against their `extern "C"`
exports: engine/winemagic/vmmate_display_api.h (crates/vmmate-display, libvmmate_display.dylib, which
winemagic.so loads at run time; also its boundary version),
engine/ntmem/vmmate_ntmem.h (crates/vmmate-ntmem, ntdll.so), engine/server/vmmate_server.h
(crates/vmmate-server) and engine/nt/vmmate_nt.h (crates/vmmate-nt, in ntdll.so through
vmmate-ntmem's staticlib). Same functions, same parameter and return types. Exit 1 on drift.
Usage: scripts/check-ffi.py [--root DIR] [crate-name ...]   (default: every pair)
--root reads the sources of another tree (an engine source drop) with this checkout's script,
which never runs code from that tree."""
import os, re, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ARGS = sys.argv[1:]
if ARGS[:1] == ["--root"]:
    if len(ARGS) < 2:
        sys.exit("--root needs a directory")
    ROOT, ARGS = os.path.abspath(ARGS[1]), ARGS[2:]
RUST = {"u64": "uint64_t", "u32": "uint32_t", "i32": "int32_t", "*mut c_void": "void *",
        "*const c_void": "const void *", "*const u8": "const uint8_t *", "*const i32": "const int32_t *",
        "*mut *mut c_void": "void **", "*mut u32": "uint32_t *", "*const u32": "const uint32_t *", "": "void",
        "*mut MemStatus": "struct vmm_memstatus *",  # memstatus.rs
        "Option<PlaceFn>": "vmm_place_fn",  # gpu.rs; and fswatch.rs's report callback:
        "Option<PreadvFn>": "vmm_io_preadv_fn",  # io/vec.rs
        "Option<Report>": "vmm_fsw_report_fn",  # typedef in the header (gpu.rs: PlaceFn)
        "usize": "size_t", "u8": "uint8_t", "*mut u8": "uint8_t *", "*const u64": "const uint64_t *",
        "*const libc::c_char": "const char *", "*mut libc::c_char": "char *", "i64": "int64_t", "*mut i64": "int64_t *",
        "*const *const libc::c_char": "const char * const *",
        "*const VmmSpawn": "const struct vmm_spawn *", "*mut i32": "int32_t *", "*mut u64": "uint64_t *",
        "*mut SpareReq": "struct vmm_spare_req *", "*mut Mbi": "struct vmm_mbi *", "*mut usize": "size_t *", "*const crate::vmplace::ReservedReq": "const struct vmm_reserved_req *",
        "*const Mbi": "const struct vmm_mbi *", "*mut MovedLock": "struct vmm_lease_lock *", "*mut *mut libc::c_char": "char **",
        "*mut libc::c_void": "void *", "*const u16": "const uint16_t *", "u16": "uint16_t", "*mut u16": "uint16_t *", "*mut LocalKey": "struct vmm_local_key *",
        "*const i64": "const int64_t *", "*const libc::c_void": "const void *",
        "*const host::Host": "const struct vmm_sync_host *",
        "*const host::ApcHost": "const struct vmm_sync_apc_host *", "*mut Rec": "struct vmm_view_rec *",
        "*const host::PortHost": "const struct vmm_sync_port_host *", "*const NpipeHost": "const struct vmm_npipe_host *",
        "*const NpipeSrv": "const struct vmm_npipe_srv *", "*mut NpipeSrv": "struct vmm_npipe_srv *", "EmitFn": "vmm_npipe_emit_fn",
        "*const FaultIn": "const struct vmm_fault_in *", "*const Ops": "const struct vmm_fault_ops *",
        "*mut Trace": "struct vmm_fault_trace *", "*const Trace": "const struct vmm_fault_trace *",
        "*const ExceptionRecord": "const void *",
        "*const SuspendOps": "const struct vmm_suspend_ops *", "*const SettleOps": "const struct vmm_settle_ops *", "*mut SuspendTrace": "struct vmm_suspend_trace *",
        "*mut Ticket": "struct vmm_tok_ticket *", "*mut VmmCpu": "struct vmm_cpu *", "*const MmcssReq": "const void *",
        "*mut VmmKdirCount": "struct vmm_kdir_count *", "*mut Srv": "struct vmm_cring_srv *", "*mut Pkt": "struct vmm_cring_pkt *",
        "*const Pkt": "const struct vmm_cring_pkt *", "*mut QpcUser": "struct vmm_qpc_user *", "*mut AfdSrv": "struct vmm_afd_srv *",
        "*mut MsgqSrv": "struct vmm_msgq_srv *", "*mut Msg": "struct vmm_msgq_msg *", "*mut DetachTimer": "struct vmm_msgq_timer *", "Check": "vmm_msgq_check",
        "*const Ticket": "const struct vmm_tok_ticket *",
        "*mut EcView": "struct vmm_lsus_ec *", "*const EcView": "const struct vmm_lsus_ec *",
        "*const LsusOps": "const struct vmm_lsus_ops *",
        "*mut OpenTicket": "struct vmm_tokopen_ticket *", "*const OpenTicket": "const struct vmm_tokopen_ticket *",
        "*mut ConReq": "struct vmm_con_req *", "ConFwd": "vmm_con_fwd",
        "Option<Bell>": "vmm_conring_bell_fn", "*mut Held": "struct vmm_conring_held *",
        "Option<FetchFn>": "vmm_shared_fds_fetch_fn",
        "Option<PreadFn>": "vmm_io_pread_fn",  # io/pool.rs
        "Option<KuserEnter>": "vmm_kuser_enter_fn", "Option<KuserLeave>": "vmm_kuser_leave_fn"}  # user_ffi.rs (C1)
PAIRS = [("crates/vmmate-display", "engine/winemagic/vmmate_display_api.h"),
         ("crates/vmmate-ntmem", "engine/ntmem/vmmate_ntmem.h"),
         ("crates/vmmate-server", "engine/server/vmmate_server.h"),
         ("crates/vmmate-nt", "engine/nt/vmmate_nt.h")]


def norm(t):
    return re.sub(r"\s+", " ", t.replace("*", " * ")).replace(" *", "*").strip().replace("*", " *").strip()


def rust_sigs(crate):
    out = {}
    d = os.path.join(ROOT, crate, "src")
    # every module, including subdirectories (vmmate-nt's sync/ffi.rs)
    files = sorted(os.path.join(dp, f) for dp, _, fs in os.walk(d) for f in fs if f.endswith(".rs"))
    src = "".join(open(f).read() for f in files)
    for m in re.finditer(r'pub (?:unsafe )?extern "C" fn (vmm_\w+)\(([^)]*)\)\s*(?:->\s*([^{]+?))?\s*\{', src, re.S):
        name, params, ret = m.group(1), m.group(2), (m.group(3) or "").strip()
        types = [re.sub(r"\s+", " ", p.split(":", 1)[1]).strip() for p in params.split(",") if ":" in p]
        bad = [t for t in types + [ret] if t not in RUST]
        if bad:
            sys.exit(f"{name}: no C mapping for Rust type(s) {bad} (bool is not allowed across FFI; use i32)")
        out[name] = (norm(RUST[ret]), [norm(RUST[t]) for t in types])
    return out


def header_sigs(header):
    out = {}
    src = open(os.path.join(ROOT, header)).read()
    # plain prototypes, or vmmate_display_api.h's entry list: VMM_FN( ret, name without vmm_, ( params ) )
    protos = [m.groups() for m in re.finditer(r"^([\w ]+?\**)\s*(vmm_\w+)\(([^)]*)\);", src, re.M)]
    entries = [m.groups() for m in re.finditer(
        r"^[ \t]*VMM_FN\(\s*([\w ]+?\**)\s*,\s*(\w+)\s*,\s*\(([^)]*)\)\s*\)", src, re.M)]
    # every entry line must parse: one that does not would escape the check (and the loader)
    lines = re.findall(r"^[ \t]*VMM_FN\(", src, re.M)
    if len(lines) != len(entries):
        sys.exit(f"{header}: {len(lines)} VMM_FN entries, {len(entries)} parsed: write each as "
                 "VMM_FN( ret, name, ( params ) ) on one line")
    protos += [(r, "vmm_" + n, p) for r, n, p in entries]
    for ret, name, params in protos:
        types = [re.sub(r"\b\w+$", "", p.strip()).strip() for p in params.split(",")
                 if p.strip() and p.strip() != "void"]
        out[name] = (norm(ret), [norm(t) for t in types])
    return out


# Optional crate names restrict the check (the engine source drop has only vmmate-ntmem).
ONLY = ARGS
problems, total = [], 0
for crate, header in PAIRS:
    if ONLY and os.path.basename(crate) not in ONLY:
        continue
    r, h = rust_sigs(crate), header_sigs(header)
    problems += [f"{n}: in {crate}, missing from {header}" for n in r if n not in h]
    problems += [f"{n}: in {header}, not exported by {crate}" for n in h if n not in r]
    problems += [f"{n}: Rust {r[n]} != header {h[n]}" for n in r if n in h and r[n] != h[n]]
    total += len(r)
# winemagic loads vmmate-display at run time: both sides name the same boundary version.
if not ONLY or "vmmate-display" in ONLY:
    rs = re.search(r"pub const GLUE_ABI: u32 = (\d+);", open(os.path.join(ROOT, "crates/vmmate-display/src/lib.rs")).read())
    hs = re.search(r"#define VMMATE_DISPLAY_ABI (\d+)", open(os.path.join(ROOT, "engine/winemagic/vmmate_display.h")).read())
    if not rs or not hs or rs.group(1) != hs.group(1):
        problems.append(f"vmmate-display GLUE_ABI {rs and rs.group(1)} != vmmate_display.h VMMATE_DISPLAY_ABI {hs and hs.group(1)}")
if problems:
    print("FFI drift:\n  " + "\n  ".join(problems))
    sys.exit(1)
print(f"FFI ok: {total} functions match")
