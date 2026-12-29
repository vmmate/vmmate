// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Routing configuration, read once from the Unix environment when ntdll.so installs its
//! table (docs/designs/vmmate-nt.md "Kill switches"):
//!
//! | variable | meaning |
//! |---|---|
//! | `VMMATE_NT=0` | every system call goes to Wine (no table is replaced) |
//! | `VMMATE_NT_<FAMILY>=0` | one family to Wine (`TIME`, `OBJ`, `SYNC`, `WAIT`, `FILE`, ...) |
//! | `VMMATE_NT_OFF=NtA,NtB` | single system calls to Wine |
//! | `VMMATE_NT_ONLY=NtA,NtB` | only these served by Rust (bisecting) |
//! | `VMMATE_NT_ON=a,b` | features that are off by default, switched on (K7a: `file_condrv`; IO1: `io_skip`, `io_hints`; explicit tokens, wildcards ignored: `file_inproc`, `suspfast`) |
//! | `VMMATE_NPIPE_INPROC=0` | NPIPE kill switch: pipes' in-process data path and `io_done` off, in every process and the wineserver |
//! | `VMMATE_NT_OFF=afdfast\|msgq\|names\|hitcache\|io_done\|io_pool\|cring\|io_post\|ctxfast\|thr_self\|mmwg\|prio_local\|lifetime` | the kill switch of a feature that is on by default ([`DEFAULT_ON`]; in the wineserver's environment for its server side) |
//! | `VMMATE_NT_FALLBACK=NtA,..\|all` | the Rust entry is installed but always hands the call to Wine (measures the fall-through cost) |
//! | `VMMATE_NT_VERIFY=all\|<FAMILY>\|NtA,..` | run Wine and Rust for side-effect-free calls and compare |
//! | `VMMATE_NT_STATS=<dir>` | per-thread counters in `<dir>/<pid>.ntstats` (scripts/nt-stats.py) |
//! | `VMMATE_NT_COUNT=1` | with `STATS`: count every system call, not only served ones |
//! | `VMMATE_BOUNDARY_STATS=1` | boundary counters (crates/vmmate-bstats): one `boundary:` line per second on stderr; system calls counted when the hooks are on |
//! | `VMMATE_BOUNDARY_SYS=1` | with `VMMATE_BOUNDARY_STATS=1`: the dispatcher hooks on, so every system call is counted (costs the hook path per call) |
//! | `VMMATE_NT_TRACE=<dir>` | binary A/B trace in `<dir>/<pid>.nttrace` (scripts/nt-trace.py) |
//! | `VMMATE_NT_TRACE_MB=<n>` | trace file limit per process (default 256 MiB, sparse) |
//! | `VMMATE_NT_LOG=1` | one line per installed table on stderr |
//! | `VMMATE_NT_FAULT=1\|verify` | K6: Rust's host fault rules (or both, compared); unset: Wine's; engine manifests set 1 |
//! | `VMMATE_NT_SUSPEND=1\|verify` | K6: the suspend/exit signal order in Rust (or both, compared); unset: Wine's; engine manifests set 1 (K6g) |
//! | `VMMATE_NT_SUSPEND_WAIT=1` | NtSuspendThread returns once the target has stopped (waits on its context object, [`crate::fault::settle`]); unset: Wine's (returns when the signal is sent) |
//! | `VMMATE_NT_SUSPEND_WAIT_MS=<n>` | its budget, 1 to 5000 ms (default 100); a wait that runs out returns anyway, counted and logged |
//! | `VMMATE_NT_CONTEXT=1\|verify` | K6d: thread context views (context_to/from_server) in Rust (or both, compared); unset: Wine's; engine manifests set 1 (K6g) |
//! | `VMMATE_NT_KAPC=0` | K6e: system APCs run in the SIGUSR1 handler wherever it interrupted (Wine's way; default: deferred past host library code, [`crate::fault::kapc`]) |
//! | `VMMATE_NT_KAPC=all` | K6h, probes only: every SIGUSR1 inside a system call defers the system APCs (exercises the deferral and the server's rerouting, `kapcunix`) |
//! | `VMMATE_MALLOC_RELIEF=0` | no idle malloc relief thread ([`crate::relief`]; also off with `VMMATE_NT=0`) |
//! | `VMMATE_MALLOC_RELIEF_LOG=1` | one line per relief on stderr (footprint before/after, its CPU time) |
//! | `VMMATE_INSTALL_FAST=1\|<pieces>` | INST1: the per-file install path ([`crate::file::inst`]): unset: `files` (default on since r2); `1` every piece, or a list of `basic`, `chmod`, `parent`, `case`, `files` (those four), `reg` (part 2), `spin` (the server's burst spin, measurement only), `census` (counters and a census line at exit); a list replaces the default, so `reg` alone turns `files` off (name both: `files,reg`); `0`/`off` none (the kill switch, nothing runs) |
//! | `VMMATE_SERVER_WATCH=0` | no wineserver watch ([`crate::srvwatch`]: the process exits when its server connection closes); not tied to `VMMATE_NT` |
//! | directory `$WINEPREFIX/.vmmate-ntstats` | counters there (a `count-all` file in it: every call), without a variable |
//! | directory `$WINEPREFIX/.vmmate-nttrace` | the tracer there, without a variable |
//!
//! Parsing is pure (byte slices in, plain data out) so it is tested on the host.

use crate::family::{self, Family};

/// Opt-in features that are on without `VMMATE_NT_ON` (DF3, decided 2026-11-07: enable completed
/// features by default): afdfast, msgq, names (K9a) and hitcache (SQ1).
/// Each still goes off with `VMMATE_NT_OFF=<name>`, its family switch or `VMMATE_NT=0`, in the
/// process and, for its server side, in the wineserver's environment.
/// NPIPE adds io_done: the VSCodium renderer crash that kept it
/// opt-in is baseline (ref1 crashes the same way, 4/16 vs 7/20 starts).
/// IO1 part b adds io_pool (decided 2026-11-27: correct speed features default on;
/// `VMMATE_IO_POOL=0` stays its kill switch beside `VMMATE_NT_OFF=io_pool`).
/// U4 adds cring: the server's feed packet ring (K9e, both sides read
/// this switch: the server in `sync::cring::vmm_cring_srv_on`, the process in `sync::cring::on`),
/// and io_post: overlapped plain-file completions queued in the process (`io::post`).
/// T2 adds prio_local: a thread maps its own priority set and its start with no query
/// (`cpus.rs`; `VMMATE_NT_ON=prio_verify` also queries and counts disagreements).
/// OPT-PLAT-RT (decided 2026-11-27: correct speed features default on) adds ctxfast, thr_self and mmwg;
/// wwblock stays opt-in (kernel32:virtual test_write_watch fails with it), and suspfast stays off
/// by default (server default; explicit case-sensitive diagnostic opt-in
/// `VMMATE_NT_ON=suspfast` only, wildcards ignored).
pub const DEFAULT_ON: &[&[u8]] = &[
    b"afdfast",
    b"msgq",
    b"names",
    b"hitcache",
    b"io_done",
    b"io_pool",
    b"cring",
    b"io_post",
    b"prio_local",
    b"lifetime",
    b"ctxfast",
    b"thr_self",
    b"mmwg",
];

/// In-process file access features that ship off by default because an app could overwrite another
/// program's file; switched on together with `VMMATE_NT_ON=file_inproc` only.
pub const FILE_INPROC: &[&[u8]] = &[
    b"local_open",
    b"local_link",
    b"local_create",
    b"local_overwrite",
    b"dir_cache",
    b"hidden_bit",
    b"console_batch",
    b"pipe_condrv",
];

/// The `VMMATE_NT_ON` token that turns the [`FILE_INPROC`] group on (wildcards `all`, `*`, `1`
/// ignored).
pub const FILE_INPROC_SWITCH: &[u8] = b"file_inproc";

/// Longest list value kept (bytes); longer lists are truncated at a comma.
pub const LIST_MAX: usize = 512;
/// Longest directory kept.
pub const PATH_MAX: usize = 512;
/// Per-environment switch directories under `$WINEPREFIX` (see [`Config::apply_prefix_dirs`]).
pub const STATS_DIR_NAME: &[u8] = b".vmmate-ntstats";
pub const TRACE_DIR_NAME: &[u8] = b".vmmate-nttrace";

#[derive(Clone, Copy)]
pub struct List {
    buf: [u8; LIST_MAX],
    len: usize,
    /// "all"
    pub all: bool,
}

impl List {
    pub const fn empty() -> List {
        List {
            buf: [0; LIST_MAX],
            len: 0,
            all: false,
        }
    }

    pub fn parse(v: &[u8]) -> List {
        let mut l = List::empty();
        let v = trim(v);
        if v.eq_ignore_ascii_case(b"all") || v == b"1" || v == b"*" {
            l.all = true;
            return l;
        }
        let mut n = v.len().min(LIST_MAX);
        if n < v.len() {
            // cut at the last comma that fits: never keep half a name
            n = v[..n].iter().rposition(|&c| c == b',').unwrap_or(0);
        }
        l.buf[..n].copy_from_slice(&v[..n]);
        l.len = n;
        l
    }

    pub fn is_empty(&self) -> bool {
        !self.all && self.len == 0
    }

    /// Whether `name` is in the list (exact, case-sensitive: NT names are fixed).
    pub fn has(&self, name: &[u8]) -> bool {
        self.all
            || self.buf[..self.len]
                .split(|&c| c == b',' || c == b' ')
                .any(|x| trim(x) == name)
    }

    /// Whether a family key is in the list (case-insensitive).
    pub fn has_family(&self, f: Family) -> bool {
        self.all
            || self.buf[..self.len]
                .split(|&c| c == b',' || c == b' ')
                .any(|x| trim(x).eq_ignore_ascii_case(f.key().as_bytes()))
    }
}

#[derive(Clone, Copy)]
pub struct Path {
    pub buf: [u8; PATH_MAX],
    pub len: usize,
}

impl Path {
    pub const fn empty() -> Path {
        Path {
            buf: [0; PATH_MAX],
            len: 0,
        }
    }

    fn parse(v: &[u8]) -> Path {
        let mut p = Path::empty();
        if v.len() < PATH_MAX && !v.is_empty() {
            p.buf[..v.len()].copy_from_slice(v);
            p.len = v.len();
        }
        p
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

#[derive(Clone, Copy)]
pub struct Config {
    /// `VMMATE_NT=0` clears it.
    pub enabled: bool,
    /// Families switched off (`VMMATE_NT_<KEY>=0`), as `Family::bit()`s.
    pub families_off: u32,
    pub off: List,
    pub only: List,
    /// `VMMATE_NT_ON`: opt-in features ([`Config::opted_in`]).
    pub on: List,
    pub fallback: List,
    pub verify: List,
    pub stats_dir: Path,
    pub count_all: bool,
    /// `VMMATE_BOUNDARY_STATS=1`, and `VMMATE_BOUNDARY_SYS=1` (count every system call).
    pub boundary: bool,
    pub boundary_sys: bool,
    pub trace_dir: Path,
    pub trace_mb: u32,
    pub log: bool,
    /// The idle malloc relief thread ([`crate::relief`]): `VMMATE_MALLOC_RELIEF=0` or
    /// `VMMATE_NT=0` clears it.
    pub malloc_relief: bool,
    /// `VMMATE_MALLOC_RELIEF_LOG=1`.
    pub relief_log: bool,
    /// The wineserver watch ([`crate::srvwatch`]): on unless `VMMATE_SERVER_WATCH=0` (a safety
    /// net, so `VMMATE_NT=0` keeps it).
    pub server_watch: bool,
    /// `VMMATE_NT_FAULT`: whose fault rules ntdll.so's signal handlers use
    /// ([`crate::fault`]: 0 Wine, 1 Rust, 2 verify); 0 with `VMMATE_NT=0` or `VMMATE_NT_EXC=0`.
    pub fault: u8,
    /// `VMMATE_NT_SUSPEND`: whose order ntdll.so's SIGUSR1 (suspend) and SIGQUIT (exit)
    /// handlers run ([`crate::fault::suspend`]: 0 Wine, 1 Rust, 2 verify); 0 as `fault`.
    pub suspend: u8,
    /// `VMMATE_NT_CONTEXT`: whose thread context conversions ntdll.so uses
    /// ([`crate::fault::context`]: 0 Wine, 1 Rust, 2 verify); 0 as `fault`.
    pub context: u8,
    /// `VMMATE_NT_SUSPEND_WAIT=1`: NtSuspendThread waits (at most this many ms,
    /// `VMMATE_NT_SUSPEND_WAIT_MS`) for the target to stop ([`crate::fault::settle`]); 0 off, also
    /// as `fault`.
    pub suspend_wait_ms: u32,
    /// `VMMATE_NT_FAULT_LOG=<file>`: verify-mode mismatches are also appended there (probes
    /// whose stderr is not kept).
    pub fault_log: Path,
    /// K6e: system APCs are kept out of a SIGUSR1 handler that interrupted host library code
    /// ([`crate::fault::kapc`]); `VMMATE_NT_KAPC=0` or `VMMATE_NT=0` clears it.
    pub kapc: bool,
    /// K6h: `VMMATE_NT_KAPC=all` (probes): every point inside a system call counts as unsafe.
    pub kapc_all: bool,
    /// ntdll's user-mode `RtlQueryPerformanceCounter` on aarch64/ARM64EC
    /// ([`crate::sys::time::vmm_nt_qpc_user`]): on unless `VMMATE_QPC_USER=0` or `VMMATE_NT=0`.
    pub qpc_user: bool,
    /// `VMMATE_CPU_TOPO` ([`crate::cpus`]): 0 for a value not listed here
    /// (`VMMATE_NT_ON=pecores` decides), 1 on (unset too, since the all-on build)
    /// (pecores plus MC1's cross-thread and process hints and the x86 CPUID hybrid leaves), 2 off
    /// (`0`/`off`: also over `VMMATE_NT_ON=pecores`, the A/B's off arm), 3 `trace`: on, and every
    /// thread's QoS change is logged on stderr.
    pub cpu_topo: u8,
    /// `VMMATE_QOS=0`: priorities keep Wine's Mach policies (as `VMMATE_NT_OFF=peprio`).
    pub qos_off: bool,
    /// RENDER-QOS: a thread that presents (D3D, GL, Vulkan) is lifted to
    /// USER_INITIATED 0 (on by default since 2026-11-27; `VMMATE_RENDER_QOS=0` is the kill switch).
    pub render_qos: bool,
    /// RENDER-QOS: the dispatcher lock is an `os_unfair_lock` with adaptive spin, so a QoS mix
    /// cannot invert priorities (`VMMATE_NT_UNFAIR_LOCK=1`, and always with `render_qos`, so on
    /// by default with it).
    pub unfair_lock: bool,
    /// YIELD-PARK: NtYieldExecution and Sleep(0) yield without priority
    /// depression (`VMMATE_NT_YIELD_PARK=swtch` or `1`), and with `1` a run of them longer
    /// than 50 us parks (50 us doubling, block B). On by default (=1) only with
    /// `VMMATE_SPIN_PARK=0` (SPIN-PARK replaced it: [`Config::yield_elide`]);
    /// `VMMATE_NT_YIELD_PARK=0` is Wine's `sched_yield`, `=swtch` only drops the depression.
    pub yield_swtch: bool,
    pub yield_park: bool,
    /// YIELD-PARK block B: the longest park of a run of yields, in 100 ns units
    /// (`VMMATE_NT_YIELD_PARK_MAX_US`, 50..=1000 us, default 400 us): parks double from 50 us
    /// up to it while the run lasts.
    pub yield_park_max: u32,
    /// Block B: a pause between two parked yields over this (100 ns units) restarts the run's
    /// parks at 50 us (`VMMATE_NT_YIELD_PARK_WORK_US`, 0..=1000 us, default 20 us; 0 never
    /// restarts, for screening the plain doubling against it).
    pub yield_park_work: u32,
    /// Block B: measure that pause in the thread's own CPU time instead of
    /// wall time (`VMMATE_NT_YIELD_PARK_WORK=cpu`), so a poller preempted between two yields
    /// keeps doubling.
    pub yield_park_work_cpu: bool,
    /// `VMMATE_NT_YIELD_PARK=yield`: parks as `=1`, but every yield that doesn't park stays
    /// Wine's `sched_yield` (`swtch_pri`, priority depressed) instead of `swtch()`; FFXIV lost
    /// 25-31 % with `=swtch` and `=1` in the 21 Nov screens.
    pub yield_depress: bool,
    /// SPIN-PARK (`VMMATE_SPIN_PARK`, on by default; `=0` or `=spin` turn this half
    /// off): with `VMMATE_NT_YIELD_PARK` unset, NtYieldExecution and Sleep(0) never park. They
    /// yield as Wine and Windows do, and a thread whose last yield trap found no other thread to run
    /// skips the trap for the next 20 us ([`crate::sync::wait::yield_execution`]).
    pub yield_elide: bool,
    /// SPIN-PARK's poll back-off (`sync::wait::poll_yield`): with
    /// `yield_elide`, a thread that only polls with yields for 2 ms parks each later yield.
    /// `VMMATE_SPIN_PARK_POLL=0` (or `VMMATE_SPIN_PARK=fast`) keeps the elision without it.
    pub yield_poll_park: bool,
    /// SPIN-PARK's NT half (MISMATCH-OS M2): after timeBeginPeriod(1), waits that sleep on the
    /// thread's TID word (MsgWait, alertable, server objects) reach their deadline in slices
    /// instead of one coalesced `os_sync` timeout ([`crate::sync::os::wait_sliced`]).
    pub precise_waits: bool,
    /// IO1 part a (`VMMATE_IO_STATS=1`, [`crate::io`]): counters of overlapped file I/O that Wine
    /// serves synchronously; needs the counters file (`VMMATE_NT_STATS` or the prefix's directory).
    pub io_stats: bool,
    /// IO1 part b (`VMMATE_IO_POOL`, [`crate::io::pool`]): overlapped reads of plain files run on a
    /// pread pool. `Some(true)` for `=1`, `Some(false)` for `=0` (wins over `VMMATE_NT_ON=io_pool` and
    /// the default), `None`: the `io_pool` feature switch decides.
    pub io_pool: Option<bool>,
    /// NPIPE (on by default; `VMMATE_NPIPE_INPROC=0` is the kill switch,
    /// docs/designs/k4b-io-pipes-console.md "K4b.2"): named and anonymous pipes' data path in the
    /// process ([`crate::file::npipe`]) and pipe I/O finished in its own request (`io_done`). Read in
    /// every process and in the wineserver (which then creates no ring); one piece alone goes off with
    /// `VMMATE_NT_OFF=io_done` or `VMMATE_NT_OFF=pipe_ring`.
    pub npipe_inproc: bool,
    /// TOK1 (on by default; `VMMATE_TOKEN_FAST=0` turns it off,
    /// [`crate::obj::tokopen`]): the process token opened again from a kept handle, and K7b's token
    /// query cache.
    pub token_fast: bool,
    /// TOK1's census line at exit (`tok1 pid N: ...`, [`crate::obj::tokopen`]): on whenever
    /// `VMMATE_TOKEN_FAST` is set, to any value, so both arms of an A/B
    /// show that the switch reached the process and which token opens it saw.
    pub token_census: bool,
    /// TOK1 verify mode (`VMMATE_TOKEN_FAST=verify`): on, with every kept-handle open, thread-token
    /// answer and K7b token query sent to the server and compared. The controller passes the product
    /// switch through but not VMMATE_NT_VERIFY, so the Mac's verify arm needs this spelling.
    pub token_verify: bool,
    /// CON1 (`VMMATE_CON_RING=1`, [`crate::file::conring`]): console writes
    /// through a per-console shared ring drained by conhost's ntdll instead of a server request each.
    pub con_ring: bool,
    /// CON3 (`VMMATE_SRV_SHM=1`, docs/designs/con3-srv-shm.md): the handle
    /// mirror, its doorbell and the view queues in objects the wineserver hands out as descriptors
    /// (crate::shmobj) instead of files in the server directory; srvguard's drive check.
    pub srv_shm: bool,
    /// INST1 (`VMMATE_INSTALL_FAST`, [`crate::file::inst`]): the pieces of
    /// the per-file install path that are on, as `INST_*` bits (unset: `files`; `0`/`off`: none; `1`:
    /// all; or a list of `basic`, `chmod`, `parent`, `case`, `files`, `reg`). 0 with `VMMATE_NT=0`; `VMMATE_NT_FILE=0` leaves
    /// only the registry bit (`reg`, part 2).
    pub install_fast: u32,
    /// INST1's census line at exit (`inst1 pid N: ...`, [`crate::file::inst`]): on when the value of
    /// `VMMATE_INSTALL_FAST` names `census` (`census` alone counts what
    /// the default would change, the off arm of an A/B).
    pub install_census: bool,
}

impl Config {
    pub const fn default() -> Config {
        Config {
            enabled: true,
            families_off: 0,
            off: List::empty(),
            only: List::empty(),
            on: List::empty(),
            fallback: List::empty(),
            verify: List::empty(),
            stats_dir: Path::empty(),
            count_all: false,
            boundary: false,
            boundary_sys: false,
            trace_dir: Path::empty(),
            trace_mb: 256,
            log: false,
            malloc_relief: true,
            relief_log: false,
            server_watch: true,
            fault: 0,
            suspend: 0,
            context: 0,
            suspend_wait_ms: 0,
            fault_log: Path::empty(),
            kapc: true,
            kapc_all: false,
            qpc_user: true,
            cpu_topo: 0,
            qos_off: false,
            render_qos: false,
            unfair_lock: false,
            yield_swtch: false,
            yield_park: false,
            yield_park_max: 4_000,
            yield_park_work: 200,
            yield_park_work_cpu: false,
            yield_depress: false,
            yield_elide: false,
            yield_poll_park: false,
            precise_waits: false,
            io_stats: false,
            io_pool: None,
            npipe_inproc: false,
            token_fast: false,
            token_census: false,
            token_verify: false,
            con_ring: false,
            srv_shm: false,
            install_fast: 0,
            install_census: false,
        }
    }

    /// Build from a lookup function (`getenv` in ntdll.so, a table in tests).
    pub fn from_env(get: &dyn Fn(&str) -> Option<&'static [u8]>) -> Config {
        let mut c = Config::default();
        let off = |v: Option<&[u8]>| {
            v.map(trim)
                .is_some_and(|v| v == b"0" || v.eq_ignore_ascii_case(b"off"))
        };
        c.enabled = !off(get("VMMATE_NT"));
        const PFX: &[u8] = b"VMMATE_NT_";
        for f in family::ALL {
            let mut name = [0u8; 32];
            let k = f.key().as_bytes();
            name[..PFX.len()].copy_from_slice(PFX);
            name[PFX.len()..PFX.len() + k.len()].copy_from_slice(k);
            let name = core::str::from_utf8(&name[..PFX.len() + k.len()]).unwrap_or("");
            if off(get(name)) {
                c.families_off |= f.bit();
            }
        }
        if let Some(v) = get("VMMATE_NT_OFF") {
            c.off = List::parse(v);
        }
        if let Some(v) = get("VMMATE_NT_ONLY") {
            c.only = List::parse(v);
        }
        if let Some(v) = get("VMMATE_NT_ON") {
            c.on = List::parse(v);
        }
        if let Some(v) = get("VMMATE_NT_FALLBACK") {
            c.fallback = List::parse(v);
        }
        if let Some(v) = get("VMMATE_NT_VERIFY") {
            c.verify = List::parse(v);
        }
        if let Some(v) = get("VMMATE_NT_STATS") {
            c.stats_dir = Path::parse(trim(v));
        }
        c.count_all = get("VMMATE_NT_COUNT").map(trim) == Some(b"1");
        c.boundary = vmmate_bstats::switch_on_in(vmmate_bstats::SWITCH, get);
        c.boundary_sys = c.boundary && vmmate_bstats::switch_on_in(vmmate_bstats::SWITCH_SYS, get);
        if let Some(v) = get("VMMATE_NT_TRACE") {
            c.trace_dir = Path::parse(trim(v));
        }
        if let Some(n) = get("VMMATE_NT_TRACE_MB").and_then(parse_u32) {
            c.trace_mb = n.clamp(1, 16 * 1024);
        }
        c.log = get("VMMATE_NT_LOG").map(trim) == Some(b"1");
        c.malloc_relief = c.enabled && !off(get("VMMATE_MALLOC_RELIEF"));
        c.relief_log = get("VMMATE_MALLOC_RELIEF_LOG").map(trim) == Some(b"1");
        c.server_watch = !off(get("VMMATE_SERVER_WATCH"));
        c.kapc = c.enabled && !off(get("VMMATE_NT_KAPC"));
        c.kapc_all = c.kapc && get("VMMATE_NT_KAPC").map(trim) == Some(b"all");
        c.qpc_user = c.enabled && !off(get("VMMATE_QPC_USER"));
        let topo = get("VMMATE_CPU_TOPO");
        c.cpu_topo = match topo.map(trim) {
            Some(b"1") | None => 1,
            Some(b"trace") => 3,
            v if off(v) => 2,
            _ => 0,
        };
        c.qos_off = off(get("VMMATE_QOS"));
        c.render_qos = !off(get("VMMATE_RENDER_QOS"));
        // SPIN-PARK: an explicit VMMATE_NT_YIELD_PARK keeps its mode; unset, yields
        // park only with VMMATE_SPIN_PARK=0 (or =spin, the x86 half alone)
        let sp = get("VMMATE_SPIN_PARK");
        let spin_park = !off(sp) && sp.map(trim) != Some(b"spin");
        let yp = get("VMMATE_NT_YIELD_PARK").map(trim);
        c.yield_depress = yp == Some(b"yield");
        c.yield_park = c.yield_depress
            || match yp {
                None => !spin_park,
                Some(v) => v != b"0" && v != b"swtch",
            };
        c.yield_swtch = c.yield_park || yp == Some(b"swtch");
        c.yield_elide = spin_park && yp.is_none();
        let poll = get("VMMATE_SPIN_PARK_POLL");
        c.yield_poll_park = c.yield_elide && sp.map(trim) != Some(b"fast") && !off(poll);
        c.precise_waits = spin_park;
        if let Some(us) = get("VMMATE_NT_YIELD_PARK_MAX_US").and_then(parse_u32) {
            c.yield_park_max = us.clamp(50, 1_000) * 10;
        }
        if let Some(us) = get("VMMATE_NT_YIELD_PARK_WORK_US").and_then(parse_u32) {
            c.yield_park_work = us.min(1_000) * 10;
        }
        c.yield_park_work_cpu = get("VMMATE_NT_YIELD_PARK_WORK").map(trim) == Some(b"cpu");
        // (a lifted render thread waiting on a DEFAULT holder needs the owned lock's priority
        // donation: RENDER-QOS turns it on, whatever VMMATE_NT_UNFAIR_LOCK says)
        c.unfair_lock = c.render_qos || get("VMMATE_NT_UNFAIR_LOCK").map(trim) == Some(b"1");
        c.io_stats = get("VMMATE_IO_STATS").map(trim) == Some(b"1");
        c.io_pool = match get("VMMATE_IO_POOL").map(trim) {
            Some(b"1") => Some(true),
            Some(b"0") => Some(false),
            _ => None,
        };
        c.npipe_inproc = c.enabled
            && get("VMMATE_NPIPE_INPROC")
                .map(trim)
                .is_none_or(|v| v != b"0" && !v.eq_ignore_ascii_case(b"off"));
        let token_fast = get("VMMATE_TOKEN_FAST");
        c.token_census = token_fast.is_some();
        c.token_verify = token_fast.map(trim) == Some(b"verify");
        c.token_fast = token_fast.map(trim) != Some(b"0");
        c.con_ring = c.enabled && get("VMMATE_CON_RING").map(trim) != Some(b"0");
        c.srv_shm = c.enabled && get("VMMATE_SRV_SHM").map(trim) != Some(b"0");
        let install_fast = get("VMMATE_INSTALL_FAST");
        c.install_census = install_fast.is_some_and(crate::file::inst::names_census);
        if c.enabled {
            // r2 (14 Nov): the file pieces are on by default; `0` or `off` is the kill switch
            c.install_fast =
                install_fast.map_or(crate::file::inst::INST_FILES, crate::file::inst::parse);
            if c.families_off & Family::File.bit() != 0 {
                c.install_fast &= crate::file::inst::INST_REG;
            }
        }
        if c.enabled && c.families_off & Family::Exc.bit() == 0 {
            c.fault = crate::fault::parse_mode(get("VMMATE_NT_FAULT"));
            c.suspend = crate::fault::parse_mode(get("VMMATE_NT_SUSPEND"));
            c.context = crate::fault::parse_mode(get("VMMATE_NT_CONTEXT"));
            c.suspend_wait_ms = crate::fault::settle::parse(
                get("VMMATE_NT_SUSPEND_WAIT"),
                get("VMMATE_NT_SUSPEND_WAIT_MS"),
            );
            if let Some(v) = get("VMMATE_NT_FAULT_LOG") {
                c.fault_log = Path::parse(trim(v));
            }
        }
        c
    }

    /// The per-environment switches (no variable needed, so the controller's environment
    /// allowlist and sandbox stay as they are): the directory `<prefix>/.vmmate-ntstats`
    /// turns the counters on there, with a `count-all` file in it counting every call;
    /// `<prefix>/.vmmate-nttrace` turns the tracer on there. The variables win.
    pub fn apply_prefix_dirs(&mut self, prefix: &[u8], exists: &dyn Fn(&[u8]) -> bool) {
        let prefix = trim(prefix);
        if prefix.is_empty() || prefix.len() + 32 >= PATH_MAX {
            return;
        }
        let join = |name: &[u8]| {
            let mut p = Path::empty();
            p.buf[..prefix.len()].copy_from_slice(prefix);
            p.buf[prefix.len()] = b'/';
            p.buf[prefix.len() + 1..prefix.len() + 1 + name.len()].copy_from_slice(name);
            p.len = prefix.len() + 1 + name.len();
            p
        };
        if self.stats_dir.is_empty() {
            let d = join(STATS_DIR_NAME);
            if exists(d.as_bytes()) {
                let mut f = d;
                const COUNT_ALL: &[u8] = b"/count-all";
                f.buf[f.len..f.len + COUNT_ALL.len()].copy_from_slice(COUNT_ALL);
                f.len += COUNT_ALL.len();
                self.count_all |= exists(f.as_bytes());
                self.stats_dir = d;
            }
        }
        if self.trace_dir.is_empty() {
            let d = join(TRACE_DIR_NAME);
            if exists(d.as_bytes()) {
                self.trace_dir = d;
            }
        }
    }

    /// Whether the Rust entry `name` of `family` is installed in the table.
    pub fn routes_to_rust(&self, name: &[u8], family: Family) -> bool {
        self.enabled
            && self.families_off & family.bit() == 0
            && !self.off.has(name)
            && (self.only.is_empty() || self.only.has(name))
    }

    /// Whether an opt-in feature is on (named in `VMMATE_NT_ON`, or one of [`DEFAULT_ON`]), and not
    /// switched off by the usual routing switches. `VMMATE_NT_ONLY` (a bisect of system calls)
    /// leaves the [`DEFAULT_ON`] features as they are; `VMMATE_NT_OFF=<name>` turns one off.
    pub fn opted_in(&self, name: &[u8], family: Family) -> bool {
        if self.on.has(name) {
            return self.routes_to_rust(name, family);
        }
        DEFAULT_ON.contains(&name)
            && self.enabled
            && self.families_off & family.bit() == 0
            && !self.off.has(name)
    }

    /// Whether an in-process file feature in [`FILE_INPROC`] is on: off by default, switched on
    /// only by the explicit `VMMATE_NT_ON=file_inproc` token (wildcards `all`, `*`, `1` ignored),
    /// and turned off by `VMMATE_NT_OFF=file_inproc`, `VMMATE_NT_OFF=<name>`, `VMMATE_NT_FILE=0`
    /// or `VMMATE_NT=0` (`VMMATE_NT_ONLY=<name>` keeps working).
    pub fn file_inproc(&self, name: &[u8]) -> bool {
        debug_assert!(FILE_INPROC.contains(&name));
        !self.on.all
            && self.on.has(FILE_INPROC_SWITCH)
            && !self.off.has(FILE_INPROC_SWITCH)
            && self.routes_to_rust(name, Family::File)
    }

    /// Tests: returns a copy with `name` added to `on`.
    #[cfg(test)]
    pub(crate) fn with_on(mut self, name: &[u8]) -> Self {
        if !self.on.all && !self.on.has(name) {
            let need = if self.on.len == 0 {
                name.len()
            } else {
                1 + name.len()
            };
            assert!(self.on.len + need <= LIST_MAX);
            if self.on.len != 0 {
                self.on.buf[self.on.len] = b',';
                self.on.len += 1;
            }
            self.on.buf[self.on.len..self.on.len + name.len()].copy_from_slice(name);
            self.on.len += name.len();
        }
        self
    }

    /// Whether an installed Rust entry always falls through to Wine.
    pub fn forced_fallback(&self, name: &[u8]) -> bool {
        self.fallback.has(name)
    }

    /// Whether an installed Rust entry is verified against Wine.
    pub fn verifies(&self, name: &[u8], family: Family) -> bool {
        self.verify.has(name) || self.verify.has_family(family)
    }

    /// `VMMATE_CPU_TOPO` unset, `1` or `trace`.
    pub fn cpu_topo_on(&self) -> bool {
        matches!(self.cpu_topo, 1 | 3)
    }

    /// Whether the dispatcher must call the per-syscall hooks (counting every call, tracing).
    pub fn hooks(&self) -> bool {
        (self.count_all && !self.stats_dir.is_empty()) || !self.trace_dir.is_empty()
    }
}

pub fn trim(v: &[u8]) -> &[u8] {
    let s = v
        .iter()
        .position(|c| !c.is_ascii_whitespace())
        .unwrap_or(v.len());
    let e = v
        .iter()
        .rposition(|c| !c.is_ascii_whitespace())
        .map_or(s, |e| e + 1);
    &v[s..e]
}

pub fn parse_u32(v: &[u8]) -> Option<u32> {
    let v = trim(v);
    if v.is_empty() || v.len() > 9 {
        return None;
    }
    v.iter().try_fold(0u32, |a, &c| {
        c.is_ascii_digit().then(|| a * 10 + (c - b'0') as u32)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(vars: &'static [(&'static str, &'static str)]) -> Config {
        Config::from_env(&|k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.as_bytes())
        })
    }

    /// CON4: vmmate-server reads the switch itself (it cannot depend on this crate); both must
    /// decide alike. Its kill switches name only VMMATE_NT_OFF keys (not VMMATE_NT_ONLY or a
    /// family switch, which CON3's routes_to_rust also honours), so only the switch bit is compared.
    #[test]
    fn vmmate_server_decides_the_switch_like_config() {
        let cases: &[&'static [(&'static str, &'static str)]] = &[
            &[],
            &[("VMMATE_SRV_SHM", "1")],
            &[("VMMATE_SRV_SHM", " 1 ")],
            &[("VMMATE_SRV_SHM", "1"), ("VMMATE_NT", "0")],
            &[("VMMATE_SRV_SHM", "1"), ("VMMATE_NT", " off ")],
            &[("VMMATE_SRV_SHM", "1"), ("VMMATE_NT", "1")],
            &[("VMMATE_SRV_SHM", "true")],
            &[("VMMATE_SRV_SHM", "1"), ("VMMATE_NT_OFF", "all")],
        ];
        for &vars in cases {
            let get = |k: &str| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.as_bytes())
            };
            assert_eq!(
                vmmate_server::shmobj::decide(&get) & 1 != 0,
                cfg(vars).srv_shm,
                "{vars:?}"
            );
        }
    }

    #[test]
    fn defaults_route_everything_to_rust() {
        let c = cfg(&[]);
        assert!(c.enabled);
        assert!(c.routes_to_rust(b"NtQueryPerformanceCounter", Family::Time));
        assert!(!c.forced_fallback(b"NtQueryPerformanceCounter"));
        assert!(!c.verifies(b"NtQueryPerformanceCounter", Family::Time));
        assert!(!c.hooks());
        assert_eq!(c.trace_mb, 256);
        assert_eq!(c.fault, 0);
    }

    #[test]
    fn fault_rules_switch() {
        assert_eq!(cfg(&[("VMMATE_NT_FAULT", "1")]).fault, 1);
        assert_eq!(cfg(&[("VMMATE_NT_FAULT", "verify")]).fault, 2);
        assert_eq!(
            cfg(&[("VMMATE_NT_FAULT", "1"), ("VMMATE_NT", "0")]).fault,
            0
        );
        assert_eq!(
            cfg(&[("VMMATE_NT_FAULT", "1"), ("VMMATE_NT_EXC", "0")]).fault,
            0
        );
        assert!(cfg(&[]).kapc);
        assert!(!cfg(&[("VMMATE_NT_KAPC", "0")]).kapc);
        assert!(!cfg(&[("VMMATE_NT", "0")]).kapc);
        assert!(!cfg(&[]).kapc_all);
        assert!(cfg(&[("VMMATE_NT_KAPC", "all")]).kapc_all);
        assert!(cfg(&[]).qpc_user);
        assert!(!cfg(&[("VMMATE_QPC_USER", "0")]).qpc_user);
        assert!(!cfg(&[("VMMATE_QPC_USER", "off")]).qpc_user);
        assert!(!cfg(&[("VMMATE_NT", "0")]).qpc_user);
        assert!(!cfg(&[]).io_stats);
        assert!(cfg(&[("VMMATE_IO_STATS", "1")]).io_stats);
        assert!(cfg(&[("VMMATE_IO_STATS", " 1")]).io_stats);
        assert!(!cfg(&[("VMMATE_IO_STATS", "0")]).io_stats);
        assert_eq!(cfg(&[]).io_pool, None);
        assert_eq!(cfg(&[("VMMATE_IO_POOL", "1")]).io_pool, Some(true));
        assert_eq!(cfg(&[("VMMATE_IO_POOL", "0")]).io_pool, Some(false));
        assert!(cfg(&[]).token_fast);
        assert!(!cfg(&[]).token_verify);
        assert!(!cfg(&[("VMMATE_TOKEN_FAST", " 0")]).token_fast);
        assert!(cfg(&[("VMMATE_TOKEN_FAST", "1")]).token_fast);
        assert!(cfg(&[("VMMATE_TOKEN_FAST", " 1")]).token_fast);
        assert!(!cfg(&[("VMMATE_TOKEN_FAST", "0")]).token_fast);
        assert!(!cfg(&[]).token_census);
        assert!(cfg(&[("VMMATE_TOKEN_FAST", "0")]).token_census);
        assert!(cfg(&[("VMMATE_TOKEN_FAST", "1")]).token_census);
        let v = cfg(&[("VMMATE_TOKEN_FAST", "verify")]);
        assert!(v.token_fast && v.token_verify && v.token_census);
        assert!(!cfg(&[("VMMATE_TOKEN_FAST", "1")]).token_verify);
        {
            use crate::file::inst::{INST_BASIC, INST_CASE, INST_CHMOD, INST_FILES, INST_REG};
            let fast = |vars| cfg(vars).install_fast;
            assert_eq!(fast(&[]), INST_FILES);
            assert_eq!(fast(&[("VMMATE_NT_FILE", "0")]), 0);
            assert_eq!(fast(&[("VMMATE_NT", "0")]), 0);
            assert_eq!(fast(&[("VMMATE_INSTALL_FAST", "1")]), INST_FILES | INST_REG);
            assert_eq!(fast(&[("VMMATE_INSTALL_FAST", "1")]), 31);
            assert_eq!(fast(&[("VMMATE_INSTALL_FAST", " 1")]), 31);
            assert_eq!(fast(&[("VMMATE_INSTALL_FAST", "0")]), 0);
            assert_eq!(fast(&[("VMMATE_INSTALL_FAST", " Off ")]), 0);
            assert_eq!(fast(&[("VMMATE_INSTALL_FAST", "basic")]), INST_BASIC);
            assert_eq!(
                fast(&[("VMMATE_INSTALL_FAST", "basic, chmod")]),
                INST_BASIC | INST_CHMOD
            );
            assert_eq!(
                fast(&[("VMMATE_INSTALL_FAST", "case reg")]),
                INST_CASE | INST_REG
            );
            assert_eq!(fast(&[("VMMATE_INSTALL_FAST", "files")]), INST_FILES);
            assert_eq!(
                fast(&[("VMMATE_INSTALL_FAST", "basic,nonsense,chmodx")]),
                INST_BASIC
            );
            assert_eq!(fast(&[("VMMATE_INSTALL_FAST", "true")]), 0);
            assert_eq!(fast(&[("VMMATE_INSTALL_FAST", "1"), ("VMMATE_NT", "0")]), 0);
            assert_eq!(
                fast(&[("VMMATE_INSTALL_FAST", "1"), ("VMMATE_NT_FILE", "0")]),
                INST_REG
            );
            assert_eq!(
                fast(&[("VMMATE_INSTALL_FAST", "files"), ("VMMATE_NT_FILE", "0")]),
                0
            );
            assert_eq!(
                fast(&[("VMMATE_INSTALL_FAST", "1"), ("VMMATE_NT_OBJ", "0")]),
                31
            );
            assert!(!cfg(&[]).install_census);
            assert!(!cfg(&[("VMMATE_INSTALL_FAST", "0")]).install_census);
            assert!(!cfg(&[("VMMATE_INSTALL_FAST", "1")]).install_census);
            assert!(!cfg(&[("VMMATE_INSTALL_FAST", "nonsense")]).install_census);
            assert!(cfg(&[("VMMATE_INSTALL_FAST", "census")]).install_census);
            assert!(cfg(&[("VMMATE_INSTALL_FAST", "files, Census")]).install_census);
            assert!(cfg(&[("VMMATE_INSTALL_FAST", "census"), ("VMMATE_NT", "0")]).install_census);
            assert!(!cfg(&[("VMMATE_TOKEN_FAST", "1")]).install_census);
        }
        assert!(cfg(&[]).con_ring, "on since the all-on build");
        assert!(cfg(&[("VMMATE_CON_RING", "1")]).con_ring);
        assert!(cfg(&[("VMMATE_CON_RING", " 1")]).con_ring);
        assert!(!cfg(&[("VMMATE_CON_RING", "1"), ("VMMATE_NT", "0")]).con_ring);
        assert!(
            cfg(&[]).srv_shm,
            "on by default (all-on); =0 is the kill switch"
        );
        assert!(!cfg(&[("VMMATE_SRV_SHM", "0")]).srv_shm);
        assert!(cfg(&[("VMMATE_SRV_SHM", "1")]).srv_shm);
        assert!(cfg(&[("VMMATE_SRV_SHM", "1 ")]).srv_shm);
        assert!(!cfg(&[("VMMATE_SRV_SHM", "1"), ("VMMATE_NT", "0")]).srv_shm);
        assert!(cfg(&[("VMMATE_NT_KAPC", "all")]).kapc);
        assert_eq!(cfg(&[("VMMATE_NT_SUSPEND", "1")]).suspend, 1);
        assert_eq!(cfg(&[("VMMATE_NT_SUSPEND", "verify")]).suspend, 2);
        assert_eq!(cfg(&[("VMMATE_NT_CONTEXT", "1")]).context, 1);
        assert_eq!(cfg(&[("VMMATE_NT_CONTEXT", "verify")]).context, 2);
        assert_eq!(cfg(&[]).suspend_wait_ms, 0);
        assert_eq!(cfg(&[("VMMATE_NT_SUSPEND_WAIT", "1")]).suspend_wait_ms, 100);
        assert_eq!(
            cfg(&[
                ("VMMATE_NT_SUSPEND_WAIT", "1"),
                ("VMMATE_NT_SUSPEND_WAIT_MS", "40")
            ])
            .suspend_wait_ms,
            40
        );
        assert_eq!(
            cfg(&[("VMMATE_NT_SUSPEND_WAIT", "1"), ("VMMATE_NT", "0")]).suspend_wait_ms,
            0
        );
        assert_eq!(
            cfg(&[("VMMATE_NT_CONTEXT", "1"), ("VMMATE_NT", "0")]).context,
            0
        );
        assert_eq!(cfg(&[("VMMATE_NT_FAULT", "1")]).suspend, 0);
        assert_eq!(
            cfg(&[("VMMATE_NT_SUSPEND", "1"), ("VMMATE_NT", "0")]).suspend,
            0
        );
    }

    #[test]
    fn malloc_relief_switches() {
        let c = cfg(&[]);
        assert!(c.malloc_relief && !c.relief_log);
        assert!(!cfg(&[("VMMATE_MALLOC_RELIEF", "0")]).malloc_relief);
        assert!(!cfg(&[("VMMATE_MALLOC_RELIEF", "off")]).malloc_relief);
        assert!(!cfg(&[("VMMATE_NT", "0")]).malloc_relief);
        assert!(cfg(&[("VMMATE_MALLOC_RELIEF", "1")]).malloc_relief);
        assert!(cfg(&[("VMMATE_MALLOC_RELIEF_LOG", "1")]).relief_log);
    }

    #[test]
    fn cpu_topo_switches() {
        assert_eq!(cfg(&[]).cpu_topo, 1, "on since the all-on build");
        assert!(cfg(&[]).cpu_topo_on());
        assert_eq!(cfg(&[("VMMATE_CPU_TOPO", "1")]).cpu_topo, 1);
        assert_eq!(cfg(&[("VMMATE_CPU_TOPO", " 1 ")]).cpu_topo, 1);
        assert_eq!(cfg(&[("VMMATE_CPU_TOPO", "0")]).cpu_topo, 2);
        assert_eq!(cfg(&[("VMMATE_CPU_TOPO", "off")]).cpu_topo, 2);
        assert_eq!(cfg(&[("VMMATE_CPU_TOPO", "2")]).cpu_topo, 0);
        assert_eq!(cfg(&[("VMMATE_CPU_TOPO", "trace")]).cpu_topo, 3);
        assert!(cfg(&[("VMMATE_CPU_TOPO", "trace")]).cpu_topo_on());
        assert!(!cfg(&[("VMMATE_CPU_TOPO", "0")]).cpu_topo_on());
        assert!(!cfg(&[]).qos_off);
        assert!(cfg(&[("VMMATE_QOS", "0")]).qos_off);
        assert!(cfg(&[("VMMATE_QOS", "off")]).qos_off);
        assert!(!cfg(&[("VMMATE_QOS", "1")]).qos_off);
        assert!(
            cfg(&[]).render_qos && cfg(&[]).unfair_lock,
            "RENDER-QOS: on by default, with the owned lock"
        );
        assert!(cfg(&[("VMMATE_RENDER_QOS", "1")]).render_qos);
        let k = cfg(&[("VMMATE_RENDER_QOS", "0")]);
        assert!(!k.render_qos && !k.unfair_lock, "=0: the kill switch");
        assert!(!cfg(&[("VMMATE_RENDER_QOS", "off")]).render_qos);
        let u = cfg(&[("VMMATE_RENDER_QOS", "0"), ("VMMATE_NT_UNFAIR_LOCK", "1")]);
        assert!(u.unfair_lock && !u.render_qos);
        let c = cfg(&[]);
        assert!(
            c.yield_elide && !c.yield_park && !c.yield_swtch,
            "SPIN-PARK: on by default, yields never park"
        );
        // VMMATE_SPIN_PARK=0 (or =spin, the x86 half alone): YIELD-PARK's default as before
        for c in [
            cfg(&[("VMMATE_SPIN_PARK", "0")]),
            cfg(&[("VMMATE_SPIN_PARK", "off")]),
            cfg(&[("VMMATE_SPIN_PARK", "spin")]),
        ] {
            assert!(c.yield_park && c.yield_swtch && !c.yield_elide);
        }
        assert!(cfg(&[("VMMATE_SPIN_PARK", "yield")]).yield_elide);
        assert!(cfg(&[("VMMATE_SPIN_PARK", "1")]).yield_elide);
        assert!(cfg(&[]).yield_poll_park);
        let f = cfg(&[("VMMATE_SPIN_PARK", "fast")]);
        assert!(f.yield_elide && !f.yield_poll_park && f.precise_waits && !f.yield_park);
        assert!(!cfg(&[("VMMATE_SPIN_PARK", "0")]).yield_poll_park);
        let p = cfg(&[("VMMATE_SPIN_PARK_POLL", "0")]);
        assert!(p.yield_elide && !p.yield_poll_park);
        assert!(!cfg(&[("VMMATE_SPIN_PARK_POLL", "off")]).yield_poll_park);
        assert!(cfg(&[("VMMATE_SPIN_PARK_POLL", "1")]).yield_poll_park);
        assert!(!cfg(&[("VMMATE_NT_YIELD_PARK", "1")]).yield_poll_park);
        assert!(cfg(&[]).precise_waits);
        assert!(cfg(&[("VMMATE_SPIN_PARK", "yield")]).precise_waits);
        assert!(!cfg(&[("VMMATE_SPIN_PARK", "0")]).precise_waits);
        assert!(!cfg(&[("VMMATE_SPIN_PARK", "spin")]).precise_waits);
        assert!(cfg(&[("VMMATE_NT_YIELD_PARK", "1")]).precise_waits);
        // an explicit VMMATE_NT_YIELD_PARK keeps its mode, SPIN-PARK on or off
        for c in [
            cfg(&[("VMMATE_NT_YIELD_PARK", "0")]),
            cfg(&[("VMMATE_SPIN_PARK", "0"), ("VMMATE_NT_YIELD_PARK", "0")]),
        ] {
            assert!(
                !c.yield_park && !c.yield_swtch && !c.yield_elide,
                "=0: Wine's sched_yield"
            );
        }
        for c in [
            cfg(&[("VMMATE_NT_YIELD_PARK", "1")]),
            cfg(&[("VMMATE_SPIN_PARK", "0"), ("VMMATE_NT_YIELD_PARK", "1")]),
        ] {
            assert!(c.yield_park && c.yield_swtch && !c.yield_elide);
        }
        for c in [
            cfg(&[("VMMATE_NT_YIELD_PARK", "swtch")]),
            cfg(&[("VMMATE_SPIN_PARK", "0"), ("VMMATE_NT_YIELD_PARK", "swtch")]),
        ] {
            assert!(!c.yield_park && c.yield_swtch && !c.yield_elide);
        }
        assert_eq!(cfg(&[]).yield_park_max, 4_000);
        assert_eq!(
            cfg(&[("VMMATE_NT_YIELD_PARK_MAX_US", "800")]).yield_park_max,
            8_000
        );
        assert_eq!(
            cfg(&[("VMMATE_NT_YIELD_PARK_MAX_US", "5")]).yield_park_max,
            500
        );
        assert_eq!(
            cfg(&[("VMMATE_NT_YIELD_PARK_MAX_US", "99999")]).yield_park_max,
            10_000
        );
        assert_eq!(cfg(&[]).yield_park_work, 200);
        assert!(!cfg(&[]).yield_park_work_cpu);
        assert!(!cfg(&[]).yield_depress);
        let y = cfg(&[("VMMATE_NT_YIELD_PARK", "yield")]);
        assert!(y.yield_depress && y.yield_park && y.yield_swtch);
        assert!(!cfg(&[("VMMATE_NT_YIELD_PARK", "1")]).yield_depress);
        assert!(cfg(&[("VMMATE_NT_YIELD_PARK_WORK", "cpu")]).yield_park_work_cpu);
        assert!(!cfg(&[("VMMATE_NT_YIELD_PARK_WORK", "1")]).yield_park_work_cpu);
        assert_eq!(
            cfg(&[("VMMATE_NT_YIELD_PARK_WORK_US", "0")]).yield_park_work,
            0
        );
        assert_eq!(
            cfg(&[("VMMATE_NT_YIELD_PARK_WORK_US", "5000")]).yield_park_work,
            10_000
        );
        assert!(
            cfg(&[("VMMATE_RENDER_QOS", "1")]).unfair_lock,
            "RENDER-QOS implies the owned lock"
        );
        assert!(cfg(&[("VMMATE_RENDER_QOS", "1"), ("VMMATE_NT_UNFAIR_LOCK", "0")]).unfair_lock);
        assert!(cfg(&[("VMMATE_RENDER_QOS", "1"), ("VMMATE_NT_UNFAIR_LOCK", "1")]).unfair_lock);
    }

    #[test]
    fn server_watch_switch() {
        assert!(cfg(&[]).server_watch);
        assert!(cfg(&[("VMMATE_NT", "0")]).server_watch);
        assert!(!cfg(&[("VMMATE_SERVER_WATCH", "0")]).server_watch);
        assert!(!cfg(&[("VMMATE_SERVER_WATCH", "off")]).server_watch);
    }

    #[test]
    fn kill_switches() {
        assert!(!cfg(&[("VMMATE_NT", "0")]).routes_to_rust(b"NtYieldExecution", Family::Wait));
        assert!(!cfg(&[("VMMATE_NT", " off ")]).enabled);
        assert!(cfg(&[("VMMATE_NT", "1")]).enabled);
        let c = cfg(&[("VMMATE_NT_TIME", "0")]);
        assert!(!c.routes_to_rust(b"NtQuerySystemTime", Family::Time));
        assert!(c.routes_to_rust(b"NtYieldExecution", Family::Wait));
        let c = cfg(&[("VMMATE_NT_OFF", "NtQuerySystemTime, NtYieldExecution")]);
        assert!(!c.routes_to_rust(b"NtQuerySystemTime", Family::Time));
        assert!(!c.routes_to_rust(b"NtYieldExecution", Family::Wait));
        assert!(c.routes_to_rust(b"NtQueryPerformanceCounter", Family::Time));
        assert!(!cfg(&[("VMMATE_NT_OFF", "all")]).routes_to_rust(b"NtClose", Family::Obj));
        let c = cfg(&[("VMMATE_NT_ONLY", "NtYieldExecution")]);
        assert!(c.routes_to_rust(b"NtYieldExecution", Family::Wait));
        assert!(!c.routes_to_rust(b"NtQuerySystemTime", Family::Time));
    }

    #[test]
    fn default_on_features_and_their_kill_switches() {
        for (name, fam) in [
            (&b"afdfast"[..], Family::Net),
            (b"msgq", Family::Wait),
            (b"names", Family::Section),
            (b"hitcache", Family::Wm),
            (b"io_done", Family::File),
            (b"cring", Family::Sync),
            (b"io_post", Family::File),
            (b"prio_local", Family::Proc),
            (b"lifetime", Family::Obj),
            (b"ctxfast", Family::Exc),
            (b"thr_self", Family::Obj),
            (b"mmwg", Family::Proc),
        ] {
            assert!(cfg(&[]).opted_in(name, fam));
            assert!(cfg(&[("VMMATE_NT_ON", "file_condrv")]).opted_in(name, fam));
            assert!(
                !cfg(&[(
                    "VMMATE_NT_OFF",
                    "afdfast msgq names hitcache io_done cring io_post ctxfast thr_self mmwg prio_local lifetime"
                )])
                .opted_in(name, fam)
            );
            assert!(!cfg(&[("VMMATE_NT", "0")]).opted_in(name, fam));
            assert!(!cfg(&[("VMMATE_NT_OFF", "all")]).opted_in(name, fam));
            assert!(cfg(&[("VMMATE_NT_ONLY", "NtQuerySystemTime")]).opted_in(name, fam));
        }
        assert!(!DEFAULT_ON.contains(&&b"suspfast"[..]));
        assert!(!cfg(&[]).opted_in(b"suspfast", Family::Exc));
        assert!(cfg(&[("VMMATE_NT_ON", "all")]).opted_in(b"file_condrv", Family::File));
        assert!(cfg(&[("VMMATE_NT_ON", "*")]).opted_in(b"file_condrv", Family::File));
        assert!(cfg(&[("VMMATE_NT_ON", "1")]).opted_in(b"file_condrv", Family::File));
        assert!(
            !cfg(&[
                ("VMMATE_NT_ON", "file_condrv"),
                ("VMMATE_NT_ONLY", "NtQuerySystemTime")
            ])
            .opted_in(b"file_condrv", Family::File)
        );
        assert!(!cfg(&[("VMMATE_NT_NET", "0")]).opted_in(b"afdfast", Family::Net));
        assert!(!cfg(&[("VMMATE_NT_SYNC", "0")]).opted_in(b"cring", Family::Sync));
        assert!(!cfg(&[("VMMATE_NT_OFF", "cring")]).opted_in(b"cring", Family::Sync));
        assert!(cfg(&[("VMMATE_NT_OFF", "cringdata")]).opted_in(b"cring", Family::Sync));
        assert!(!cfg(&[("VMMATE_NT_OFF", "io_post")]).opted_in(b"io_post", Family::File));
        assert!(!cfg(&[("VMMATE_NT_FILE", "0")]).opted_in(b"io_post", Family::File));
        assert!(cfg(&[("VMMATE_NT_OFF", "cring")]).opted_in(b"io_post", Family::File));
        assert!(!cfg(&[("VMMATE_NT_OFF", "prio_local")]).opted_in(b"prio_local", Family::Proc));
        assert!(!cfg(&[]).opted_in(b"prio_verify", Family::Proc));
        assert!(cfg(&[("VMMATE_NT_ON", "prio_verify")]).opted_in(b"prio_verify", Family::Proc));
        assert!(!cfg(&[]).opted_in(b"file_condrv", Family::File));
        assert!(cfg(&[("VMMATE_NT_ON", "file_condrv")]).opted_in(b"file_condrv", Family::File));
    }

    #[test]
    fn npipe_kill_switch() {
        assert!(cfg(&[]).npipe_inproc, "NPIPE is on by default");
        assert!(cfg(&[("VMMATE_NPIPE_INPROC", "1")]).npipe_inproc);
        assert!(!cfg(&[("VMMATE_NPIPE_INPROC", "0")]).npipe_inproc);
        assert!(!cfg(&[("VMMATE_NPIPE_INPROC", " off")]).npipe_inproc);
        assert!(!cfg(&[("VMMATE_NT", "0")]).npipe_inproc);
    }

    #[test]
    fn prefixes_do_not_match() {
        let c = cfg(&[("VMMATE_NT_OFF", "NtQuerySystemTime")]);
        assert!(c.routes_to_rust(b"NtQuerySystemTimeEx", Family::Time));
        assert!(c.routes_to_rust(b"NtQuerySystem", Family::Time));
    }

    #[test]
    fn verify_and_fallback() {
        let c = cfg(&[("VMMATE_NT_VERIFY", "time"), ("VMMATE_NT_FALLBACK", "all")]);
        assert!(c.verifies(b"NtQuerySystemTime", Family::Time));
        assert!(!c.verifies(b"NtYieldExecution", Family::Wait));
        assert!(c.forced_fallback(b"NtYieldExecution"));
        let c = cfg(&[("VMMATE_NT_VERIFY", "all")]);
        assert!(c.verifies(b"NtYieldExecution", Family::Wait));
        let c = cfg(&[("VMMATE_NT_VERIFY", "NtYieldExecution")]);
        assert!(c.verifies(b"NtYieldExecution", Family::Wait));
        assert!(!c.verifies(b"NtQuerySystemTime", Family::Time));
    }

    #[test]
    fn boundary_switches() {
        let c = cfg(&[]);
        assert!(!c.boundary && !c.boundary_sys);
        let c = cfg(&[("VMMATE_BOUNDARY_STATS", "1")]);
        assert!(c.boundary && !c.boundary_sys);
        let c = cfg(&[("VMMATE_BOUNDARY_STATS", "1"), ("VMMATE_BOUNDARY_SYS", "1")]);
        assert!(c.boundary && c.boundary_sys);
        assert!(!cfg(&[("VMMATE_BOUNDARY_SYS", "1")]).boundary_sys);
        assert!(!cfg(&[("VMMATE_BOUNDARY_STATS", "0")]).boundary);
    }

    #[test]
    fn hooks_and_paths() {
        assert!(!cfg(&[("VMMATE_NT_COUNT", "1")]).hooks());
        let c = cfg(&[("VMMATE_NT_COUNT", "1"), ("VMMATE_NT_STATS", "/tmp/x")]);
        assert!(c.hooks());
        assert_eq!(c.stats_dir.as_bytes(), b"/tmp/x");
        assert!(!cfg(&[("VMMATE_NT_STATS", "/tmp/x")]).hooks());
        let c = cfg(&[
            ("VMMATE_NT_TRACE", "/tmp/t"),
            ("VMMATE_NT_TRACE_MB", "99999"),
        ]);
        assert!(c.hooks());
        assert_eq!(c.trace_mb, 16 * 1024);
        assert_eq!(cfg(&[("VMMATE_NT_TRACE_MB", "x")]).trace_mb, 256);
    }

    #[test]
    fn long_lists_cut_at_a_comma() {
        let mut s = String::new();
        while s.len() < LIST_MAX + 100 {
            s.push_str("NtQueryInformationFile,");
        }
        let l = List::parse(s.as_bytes());
        assert!(l.len <= LIST_MAX);
        assert!(l.has(b"NtQueryInformationFile"));
        assert!(!l.buf[..l.len].ends_with(b"NtQuery"));
    }

    #[test]
    fn prefix_directories() {
        let have =
            |set: &'static [&'static str]| move |p: &[u8]| set.iter().any(|x| x.as_bytes() == p);
        let mut c = cfg(&[]);
        c.apply_prefix_dirs(
            b"/p",
            &have(&["/p/.vmmate-ntstats", "/p/.vmmate-ntstats/count-all"]),
        );
        assert_eq!(c.stats_dir.as_bytes(), b"/p/.vmmate-ntstats");
        assert!(c.count_all && c.hooks());
        assert!(c.trace_dir.is_empty());
        let mut c = cfg(&[]);
        c.apply_prefix_dirs(b"/p", &have(&["/p/.vmmate-ntstats", "/p/.vmmate-nttrace"]));
        assert!(!c.count_all);
        assert_eq!(c.trace_dir.as_bytes(), b"/p/.vmmate-nttrace");
        // the variables win; no prefix, no directories: nothing
        let mut c = cfg(&[("VMMATE_NT_STATS", "/x")]);
        c.apply_prefix_dirs(b"/p", &have(&["/p/.vmmate-ntstats"]));
        assert_eq!(c.stats_dir.as_bytes(), b"/x");
        let mut c = cfg(&[]);
        c.apply_prefix_dirs(b"", &|_| true);
        c.apply_prefix_dirs(b"/q", &|_| false);
        assert!(c.stats_dir.is_empty() && c.trace_dir.is_empty());
        let long = [b'a'; PATH_MAX];
        c.apply_prefix_dirs(&long, &|_| true);
        assert!(c.stats_dir.is_empty());
    }

    #[test]
    fn numbers() {
        assert_eq!(parse_u32(b" 12 "), Some(12));
        assert_eq!(parse_u32(b""), None);
        assert_eq!(parse_u32(b"1x"), None);
        assert_eq!(parse_u32(b"9999999999"), None);
    }
}
